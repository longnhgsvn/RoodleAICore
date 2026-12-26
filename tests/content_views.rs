// Test tich hop Askama reference views course/content (roadmap
// `content-views`, P3 order 32).
//
// File nay la nguon chinh; crate `roodle-route-course` nhung qua
// `crates/roodle-route-course/tests/content_views.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-course --test content_views \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Smoke SSR: `GET /courses`, `GET /course/{id}` tra 200 HTML; content page
//   200; khong ton tai 404; chua dang nhap 401 problem+json.
// - Handler chi goi service (CourseService/ActivityService), map view-model
//   Askama; khong SQL trong route/view.
// - Form CSRF: POST cookie session thieu/sai `_csrf` -> 403; dung -> 303
//   redirect; API token Bearer mien CSRF (khong dua cookie).
// - Noi dung page HTML duoc sanitize (script bi loai) truoc khi render.
// - RBAC: student khong co `content.manage` -> POST 403; khac org -> 404.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use roodle_core::{AppError, Capability, RequestContext, UserId};
use roodle_course::{
    ActivityContentInput, ActivityService, CompletionMode, CourseService, CreateActivityInput,
    DisplayMode, PageContentInput, PageFormat,
};
use roodle_identity::{AuthConfig, AuthService, CreateApiTokenInput};
use roodle_route_course::{
    pages_router, AuthContext, AuthFuture, CourseAuthProvider, CoursePagesState,
};
use roodle_core::OrgId;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tower::ServiceExt;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "content_views: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("khong ket noi duoc ROODLE_DB_TEST_URL");
    let db_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(&pool)
        .await
        .expect("khong doc duoc current_database()");
    assert!(
        is_allowed_test_database(&db_name),
        "REFUSE: DB '{db_name}' khong nam trong allowlist test"
    );
    println!("content_views: using database={db_name}");
    Some(pool)
}

async fn fresh_schema(pool: &PgPool) {
    sqlx::query("drop schema if exists public cascade")
        .execute(pool)
        .await
        .expect("drop schema public");
    sqlx::query("create schema public")
        .execute(pool)
        .await
        .expect("create schema public");
    roodle_db::migrations::run(pool)
        .await
        .expect("migrator run tren fresh DB phai thanh cong");
}

/// Provider xac thuc that cho test: dung `AuthService` (API token Bearer hoac
/// cookie session), giong composition root `roodle-server`.
#[derive(Clone)]
struct TestAuthProvider {
    auth: AuthService,
}

impl CourseAuthProvider for TestAuthProvider {
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, _method: &'a Method) -> AuthFuture<'a> {
        Box::pin(async move {
            let now = Utc::now();
            let request_id = headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| uuid::Uuid::parse_str(raw.trim()).ok())
                .unwrap_or_else(uuid::Uuid::new_v4);

            if let Some(raw_auth) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            {
                let trimmed = raw_auth.trim();
                if trimmed.to_ascii_lowercase().starts_with("bearer") {
                    let token = trimmed[6..].trim();
                    let api = self.auth.authenticate_api_token(token).await?;
                    let ctx = RequestContext::new(request_id, api.org_id, Some(api.user_id), now)
                        .with_allowed_capabilities(api.scopes.clone());
                    return Ok(AuthContext::new(ctx));
                }
            }

            let cookie_name = self.auth.config().cookie_name.as_str();
            let raw_token = cookie_value(headers, cookie_name)
                .or_else(|| cookie_value(headers, roodle_identity::SESSION_COOKIE_NAME))
                .ok_or(AppError::Unauthorized)?;
            let session = self.auth.authenticate_session(&raw_token).await?;
            let ctx = RequestContext::new(
                request_id,
                session.org_id,
                Some(session.user_id),
                now,
            );
            Ok(AuthContext::with_csrf(ctx, session.csrf_token))
        })
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE).iter() {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let Some((k, v)) = pair.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn base_auth_config() -> AuthConfig {
    AuthConfig::new([92u8; 32]).with_cookie_secure(false)
}

struct Fixture {
    org_a: OrgId,
    course_a: i64,
    activity_a: i64,
    admin_a: UserId,
    admin_a_token: String,
    admin_a_cookie: String,
    admin_a_csrf: String,
    student_a_token: String,
    admin_b_token: String,
}

async fn seed_fixture(pool: &PgPool, auth: &AuthService) -> Fixture {
    async fn make_org(pool: &PgPool, slug: &str) -> OrgId {
        let id: i64 =
            sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
                .bind(slug)
                .bind(format!("Org {slug}"))
                .fetch_one(pool)
                .await
                .expect("insert org");
        OrgId::new(id)
    }

    async fn make_role(pool: &PgPool, org: OrgId, shortname: &str, caps: &[&str]) -> i64 {
        let role_id: i64 = sqlx::query_scalar(
            "insert into roodle_role (org_id, shortname, name, archetype) \
             values ($1, $2, $2, 'custom') returning id",
        )
        .bind(org.get())
        .bind(shortname)
        .fetch_one(pool)
        .await
        .expect("insert role");
        for cap in caps {
            sqlx::query("insert into roodle_role_capability (role_id, capability) values ($1, $2)")
                .bind(role_id)
                .bind(*cap)
                .execute(pool)
                .await
                .expect("insert capability");
        }
        role_id
    }

    async fn make_user(
        pool: &PgPool,
        org: OrgId,
        username: &str,
        password: Option<&str>,
        role_id: i64,
    ) -> UserId {
        let hash = password.map(|raw| roodle_identity::hash_password(raw).expect("hash"));
        let user_id: i64 = sqlx::query_scalar(
            "insert into roodle_user (org_id, username, email, password_hash, display_name, status) \
             values ($1, $2, $3, $4, $2, 'active') returning id",
        )
        .bind(org.get())
        .bind(username)
        .bind(format!("{username}@lab.test"))
        .bind(hash)
        .fetch_one(pool)
        .await
        .expect("insert user");
        sqlx::query(
            "insert into roodle_user_role (org_id, user_id, role_id, scope_type, scope_id) \
             values ($1, $2, $3, 'site', 0)",
        )
        .bind(org.get())
        .bind(user_id)
        .bind(role_id)
        .execute(pool)
        .await
        .expect("assign role");
        UserId::new(user_id)
    }

    async fn token_for(auth: &AuthService, org: OrgId, user: UserId, name: &str) -> String {
        auth.create_api_token(CreateApiTokenInput {
            org_id: org,
            user_id: user,
            name,
            scopes: Capability::ALL,
            expires_at: None,
            ip: None,
            user_agent: Some("content-views-test/1.0"),
        })
        .await
        .expect("create token")
        .raw_token
    }

    async fn make_course(pool: &PgPool, org: OrgId, slug: &str, code: &str, title: &str) -> i64 {
        let cat_id: i64 = sqlx::query_scalar(
            "insert into roodle_category (org_id, name, slug) values ($1, $2, $3) returning id",
        )
        .bind(org.get())
        .bind(format!("Khoa {slug}"))
        .bind(slug)
        .fetch_one(pool)
        .await
        .expect("insert category");
        sqlx::query_scalar(
            "insert into roodle_course (org_id, category_id, code, title, summary, status) \
             values ($1, $2, $3, $4, $5, 'published') returning id",
        )
        .bind(org.get())
        .bind(cat_id)
        .bind(code)
        .bind(title)
        .bind("Mo ta khoa hoc")
        .fetch_one(pool)
        .await
        .expect("insert course")
    }

    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;

    let admin_caps = [
        "course.read",
        "course.create",
        "course.update",
        "content.read",
        "content.manage",
    ];
    let admin_a_role = make_role(pool, org_a, "admin", &admin_caps).await;
    let student_a_role = make_role(pool, org_a, "student", &["course.read", "content.read"]).await;
    let admin_b_role = make_role(pool, org_b, "admin", &admin_caps).await;

    let admin_a = make_user(pool, org_a, "admin_a", Some("matkhau-lab-1"), admin_a_role).await;
    let student_a = make_user(pool, org_a, "student_a", None, student_a_role).await;
    let admin_b = make_user(pool, org_b, "admin_b", None, admin_b_role).await;

    let admin_a_token = token_for(auth, org_a, admin_a, "admin-a").await;
    let student_a_token = token_for(auth, org_a, student_a, "student-a").await;
    let admin_b_token = token_for(auth, org_b, admin_b, "admin-b").await;

    let login = auth
        .login(roodle_identity::LoginInput {
            org_id: org_a,
            identifier: "admin_a",
            password: "matkhau-lab-1",
            ip: None,
            user_agent: Some("content-views-test/1.0"),
        })
        .await
        .expect("login admin_a");
    let admin_a_cookie = format!("{}={}", auth.config().cookie_name, login.raw_token);
    let admin_a_csrf = login.session.csrf_token.clone();

    let course_a = make_course(pool, org_a, "cntt", "CS101", "Nhap mon CNTT").await;
    // Section de kiem tra cay noi dung khoa hoc.
    sqlx::query(
        "insert into roodle_course_section (org_id, course_id, title, \"position\") \
         values ($1, $2, 'Chuong 1', 1)",
    )
    .bind(org_a.get())
    .bind(course_a)
    .execute(pool)
    .await
    .expect("insert section");

    // Tao activity page bang service that (register handler built-in).
    let ctx = RequestContext::for_actor(org_a, admin_a);
    let activities = ActivityService::new(pool.clone());
    let detail = activities
        .create_activity(
            &ctx,
            roodle_core::CourseId::new(course_a),
            CreateActivityInput {
                section_id: None,
                kind: roodle_course::ActivityKind::page(),
                title: "Bai doc 1".to_string(),
                visible: Some(true),
                position: None,
                completion_mode: CompletionMode::None,
                availability: serde_json::json!({}),
                content: ActivityContentInput::Page(PageContentInput {
                    content: "<h1>Bai 1</h1><p>Noi dung ban dau</p>".to_string(),
                    format: PageFormat::Html,
                    display: DisplayMode::Open,
                }),
            },
        )
        .await
        .expect("tao activity page");
    let activity_a = detail.activity.id.get();

    Fixture {
        org_a,
        course_a,
        activity_a,
        admin_a,
        admin_a_token,
        admin_a_cookie,
        admin_a_csrf,
        student_a_token,
        admin_b_token,
    }
}

struct CallOptions<'a> {
    method: &'a str,
    uri: &'a str,
    bearer: Option<&'a str>,
    cookie: Option<&'a str>,
    form: Option<&'a str>,
}

async fn call(app: &Router, opts: CallOptions<'_>) -> Response {
    let mut builder = Request::builder().method(opts.method).uri(opts.uri);
    if let Some(token) = opts.bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(cookie) = opts.cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if opts.form.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let body = match opts.form {
        Some(form) => Body::from(form.to_string()),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("build request");
    app.clone().oneshot(request).await.expect("oneshot")
}

struct Reply {
    status: StatusCode,
    content_type: String,
    location: String,
    body: String,
}

async fn read(reply: Response) -> Reply {
    let status = reply.status();
    let content_type = reply
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let location = reply
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(reply.into_body(), usize::MAX)
        .await
        .expect("doc body");
    let body = String::from_utf8_lossy(&bytes).to_string();
    Reply {
        status,
        content_type,
        location,
        body,
    }
}

fn assert_html(reply: &Reply) {
    assert!(
        reply.content_type.starts_with("text/html"),
        "content-type phai text/html, got '{}'",
        reply.content_type
    );
}

#[tokio::test]
async fn ssr_course_content_pages_render_and_csrf_form() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;

    let state = CoursePagesState::new(
        TestAuthProvider { auth: auth.clone() },
        CourseService::new(pool.clone()),
    );
    let app = pages_router(state);

    let admin = fx.admin_a_token.as_str();
    let student = fx.student_a_token.as_str();
    let other_org = fx.admin_b_token.as_str();
    let cookie = fx.admin_a_cookie.as_str();
    let csrf = fx.admin_a_csrf.as_str();

    // --- 401 khi khong co credential ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/courses",
                bearer: None,
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // --- Smoke /courses = 200 HTML ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/courses",
                bearer: Some(admin),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "GET /courses: {}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Danh sach") || reply.body.contains("Danh sách"));
    assert!(reply.body.contains("Nhap mon CNTT"));
    assert!(
        reply.body.contains(&format!("href=\"/course/{}\"", fx.course_a)),
        "danh sach phai co link chi tiet khoa hoc"
    );

    // --- Smoke /course/{id} = 200 HTML (kem section + activity + form CSRF) ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!("/course/{}", fx.course_a),
                bearer: None,
                cookie: Some(cookie),
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "GET /course/{}: {}",
        fx.course_a,
        reply.body
    );
    assert_html(&reply);
    assert!(reply.body.contains("Nhap mon CNTT"));
    assert!(reply.body.contains("Chuong 1"));
    assert!(reply.body.contains("Bai doc 1"));
    assert!(
        reply
            .body
            .contains(&format!("/course/{}/content/{}", fx.course_a, fx.activity_a)),
        "chi tiet khoa hoc phai co link noi dung"
    );
    assert!(
        reply
            .body
            .contains(&format!("name=\"_csrf\" value=\"{csrf}\"")),
        "form phai co token CSRF cua phien"
    );

    // --- GET content page = 200 HTML ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!("/course/{}/content/{}", fx.course_a, fx.activity_a),
                bearer: Some(admin),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "GET content: {}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Bai doc 1"));
    assert!(reply.body.contains("<p>Noi dung ban dau</p>"));

    // --- POST thieu CSRF (cookie session) = 403 ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content", fx.course_a),
                bearer: None,
                cookie: Some(cookie),
                form: Some("title=Thieu+csrf&kind=page&content=abc"),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert_html(&reply);

    // --- POST sai CSRF = 403 ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content", fx.course_a),
                bearer: None,
                cookie: Some(cookie),
                form: Some("_csrf=sai-token&title=Sai+csrf&kind=page&content=abc"),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    // --- POST dung CSRF tao page (co script -> se bi sanitize khi hien thi) ---
    let form = format!(
        "_csrf={csrf}&title=Trang+moi&kind=page&content=%3Cb%3EXin+chao%3C%2Fb%3E%3Cscript%3Ealert(1)%3C%2Fscript%3E"
    );
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content", fx.course_a),
                bearer: None,
                cookie: Some(cookie),
                form: Some(&form),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let location = reply.location.clone();
    let prefix = format!("/course/{}/content/", fx.course_a);
    assert!(
        location.starts_with(&prefix),
        "Location phai tro toi trang noi dung moi: {location}"
    );
    let new_activity_id: i64 = location[prefix.len()..]
        .split('?')
        .next()
        .expect("activity id")
        .parse()
        .expect("activity id la so");

    // --- GET trang moi: noi dung HTML da sanitize ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &location,
                bearer: Some(admin),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("<b>Xin chao</b>"), "{}", reply.body);
    assert!(
        !reply.body.contains("<script>alert(1)</script>"),
        "script phai bi ammonia loai bo"
    );

    // --- POST sua noi dung: thieu CSRF 403, du CSRF 303 ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content/{}", fx.course_a, new_activity_id),
                bearer: None,
                cookie: Some(cookie),
                form: Some("title=Sua&content=moi&version=1"),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    let form = format!("_csrf={csrf}&title=Trang+da+sua&content=%3Cp%3ENoi+dung+moi%3C%2Fp%3E&version=1");
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content/{}", fx.course_a, new_activity_id),
                bearer: None,
                cookie: Some(cookie),
                form: Some(&form),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=saved"), "{}", reply.location);

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!(
                    "/course/{}/content/{}?ok=saved",
                    fx.course_a, new_activity_id
                ),
                bearer: Some(admin),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Trang da sua"));
    assert!(reply.body.contains("<p>Noi dung moi</p>"));
    assert!(reply.body.contains("Da luu") || reply.body.contains("Đã lưu"));

    // --- Bearer token mien CSRF (khong dua cookie trinh duyet) ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content", fx.course_a),
                bearer: Some(admin),
                cookie: None,
                form: Some("title=Trang+bearer&kind=page&content=x"),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);

    // --- RBAC: student khong co content.manage -> 403 ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/course/{}/content", fx.course_a),
                bearer: Some(student),
                cookie: None,
                form: Some("title=Khong+quyen&kind=page&content=x"),
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    // student van xem duoc trang (course.read + content.read@site)
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!("/course/{}", fx.course_a),
                bearer: Some(student),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // --- Khac org -> 404 HTML ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!("/course/{}", fx.course_a),
                bearer: Some(other_org),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_html(&reply);

    // --- Khong ton tai -> 404 HTML ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/course/999999",
                bearer: Some(admin),
                cookie: None,
                form: None,
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_html(&reply);

    let _ = fx.org_a;
    let _ = fx.admin_a;
}
