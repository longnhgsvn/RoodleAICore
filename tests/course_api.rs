// Test tich hop REST `/api/v1` course/category/section (roadmap
// `course-category-service-api`, P3 order 28).
//
// File nay la nguon chinh; crate `roodle-route-course` nhung qua
// `crates/roodle-route-course/tests/course_api.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-course --test course_api \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - CRUD category/course/section qua REST, optimistic lock version 409
//   problem+json, publish/archive, validate ngay 422.
// - List course co cursor pagination (`?cursor=&limit=`, `next_cursor`).
// - Auth that qua `AuthService` (API token Bearer + cookie session), CSRF
//   guard cho mutation cookie session, 401/403/404 problem+json.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use roodle_core::{AppError, Capability, RequestContext, UserId};
use roodle_course::CourseService;
use roodle_identity::{
    AuthConfig, AuthService, CreateApiTokenInput,
};
use roodle_route_course::{
    api_router, AuthContext, AuthFuture, CourseApiState, CourseAuthProvider,
};
use roodle_core::OrgId;
use serde_json::{json, Value};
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
                "course_api: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("course_api: using database={db_name}");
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
/// cookie session), giong composition root `roodle-server` se lam.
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
                    let ctx = RequestContext::new(
                        request_id,
                        api.org_id,
                        Some(api.user_id),
                        now,
                    )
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
    AuthConfig::new([91u8; 32]).with_cookie_secure(false)
}

struct Fixture {
    org_a: OrgId,
    admin_a: UserId,
    admin_a_token: String,
    student_a_token: String,
    admin_a_session_cookie: String,
    admin_a_csrf: String,
    admin_b_token: String,
}

async fn seed_fixture(pool: &PgPool, auth: &AuthService) -> Fixture {
    async fn make_org(pool: &PgPool, slug: &str) -> OrgId {
        let id: i64 = sqlx::query_scalar(
            "insert into roodle_org (slug, name) values ($1, $2) returning id",
        )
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
            user_agent: Some("course-api-test/1.0"),
        })
        .await
        .expect("create token")
        .raw_token
    }

    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;
    let admin_caps = [
        "course.read",
        "course.create",
        "course.update",
        "course.delete",
    ];
    let admin_a_role = make_role(pool, org_a, "admin", &admin_caps).await;
    let student_a_role = make_role(pool, org_a, "student", &["course.read"]).await;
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
            user_agent: Some("course-api-test/1.0"),
        })
        .await
        .expect("login admin_a");
    let admin_a_session_cookie = format!("roodle_session={}", login.raw_token);
    let admin_a_csrf = login.session.csrf_token.clone();

    Fixture {
        org_a,
        admin_a,
        admin_a_token,
        student_a_token,
        admin_a_session_cookie,
        admin_a_csrf,
        admin_b_token,
    }
}

struct CallOptions<'a> {
    method: &'a str,
    uri: &'a str,
    bearer: Option<&'a str>,
    cookie: Option<&'a str>,
    csrf: Option<&'a str>,
    body: Option<&'a [u8]>,
}

async fn call(app: &Router, opts: CallOptions<'_>) -> Response {
    let mut builder = Request::builder().method(opts.method).uri(opts.uri);
    if let Some(token) = opts.bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(cookie) = opts.cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(csrf) = opts.csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
    if opts.body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let body = match opts.body {
        Some(bytes) => Body::from(bytes.to_vec()),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("build request");
    app.clone().oneshot(request).await.expect("oneshot")
}

async fn call_bearer(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Response {
    let raw = body.map(|value| serde_json::to_vec(&value).unwrap());
    call(
        app,
        CallOptions {
            method,
            uri,
            bearer,
            cookie: None,
            csrf: None,
            body: raw.as_deref(),
        },
    )
    .await
}

async fn read_json(response: Response) -> (StatusCode, Value, String) {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("doc body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, content_type)
}

fn assert_problem(status: StatusCode, body: &Value, content_type: &str, expected: u16, code: &str) {
    assert_eq!(status.as_u16(), expected, "status sai, body: {body}");
    assert_eq!(content_type, "application/problem+json", "content-type sai: {body}");
    assert_eq!(body["status"], expected, "body: {body}");
    assert_eq!(body["code"], code, "body: {body}");
    assert!(
        body["type"].as_str().is_some_and(|v| v.starts_with("urn:roodle:problem:")),
        "thieu type: {body}"
    );
    assert!(body["instance"].as_str().is_some(), "thieu instance: {body}");
}

#[test]
fn unit_auth_context_helpers() {
    let ctx = RequestContext::for_actor(OrgId::new(1), UserId::new(2));
    let auth = AuthContext::with_csrf(ctx.clone(), "abc");
    assert_eq!(auth.csrf_token.as_deref(), Some("abc"));
    assert!(AuthContext::new(ctx).csrf_token.is_none());
}

#[tokio::test]
async fn api_course_crud_cursor_pagination_and_optimistic_lock() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;

    let state = CourseApiState::new(
        TestAuthProvider { auth: auth.clone() },
        CourseService::new(pool.clone()),
    );
    let app = api_router(state);
    let admin = fx.admin_a_token.as_str();

    // --- 401 khi khong co credential (problem+json) ---
    let (status, body, ct) =
        read_json(call_bearer(&app, "GET", "/api/v1/courses", None, None).await).await;
    assert_problem(status, &body, &ct, 401, "unauthorized");

    // --- 404 route la ---
    let (status, body, ct) =
        read_json(call_bearer(&app, "GET", "/api/v1/khong-co", Some(admin), None).await).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // --- Category create ---
    let (status, cat, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/categories",
            Some(admin),
            Some(json!({ "name": "Khoa học", "slug": "khoa-hoc" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao category: {cat}");
    assert_eq!(ct, "application/json");
    let cat_id = cat["id"].as_i64().expect("cat id");

    // --- Course create: validate ngay sai -> 422 ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/courses",
            Some(admin),
            Some(json!({
                "category_id": cat_id,
                "code": "BAD1",
                "title": "Sai ngày",
                "start_at": "2026-06-01T00:00:00Z",
                "end_at": "2026-01-01T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 422, "invalid_value");

    // --- Course create hop le ---
    let (status, course, _) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/courses",
            Some(admin),
            Some(json!({
                "category_id": cat_id,
                "code": "CS101",
                "title": "Nhập môn CNTT",
                "summary": "tóm tắt",
                "start_at": "2026-01-01T00:00:00Z",
                "end_at": "2026-06-01T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao course: {course}");
    let course_id = course["id"].as_i64().unwrap();
    assert_eq!(course["version"], 1);
    assert_eq!(course["status"], "draft");

    // --- PATCH version 1 -> 200, version 2 ---
    let (status, patched, _) = read_json(
        call_bearer(
            &app,
            "PATCH",
            &format!("/api/v1/courses/{course_id}"),
            Some(admin),
            Some(json!({ "version": 1, "title": "Nhập môn CNTT (sửa)" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sua course: {patched}");
    assert_eq!(patched["version"], 2);
    assert_eq!(patched["title"], "Nhập môn CNTT (sửa)");

    // --- PATCH version cu -> 409 problem+json ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "PATCH",
            &format!("/api/v1/courses/{course_id}"),
            Some(admin),
            Some(json!({ "version": 1, "title": "Không ghi" })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 409, "conflict");

    // --- Publish version lech -> 409 ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &format!("/api/v1/courses/{course_id}/publish"),
            Some(admin),
            Some(json!({ "version": 1 })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 409, "conflict");

    // --- Publish version 2 -> 200, published, version 3 ---
    let (status, published, _) = read_json(
        call_bearer(
            &app,
            "POST",
            &format!("/api/v1/courses/{course_id}/publish"),
            Some(admin),
            Some(json!({ "version": 2 })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "publish: {published}");
    assert_eq!(published["status"], "published");
    assert_eq!(published["version"], 3);

    // --- Section create/list/update ---
    let (status, section, _) = read_json(
        call_bearer(
            &app,
            "POST",
            &format!("/api/v1/courses/{course_id}/sections"),
            Some(admin),
            Some(json!({
                "title": "Tuần 1",
                "start_at": "2026-01-01T00:00:00Z",
                "end_at": "2026-01-08T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao section: {section}");
    let section_id = section["id"].as_i64().unwrap();
    assert_eq!(section["position"], 0);
    assert_eq!(section["visible"], true);

    let (status, section2, _) = read_json(
        call_bearer(
            &app,
            "POST",
            &format!("/api/v1/courses/{course_id}/sections"),
            Some(admin),
            Some(json!({ "title": "Tuần 2", "visible": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao section 2: {section2}");
    assert_eq!(section2["position"], 1);

    let (status, updated_section, _) = read_json(
        call_bearer(
            &app,
            "PATCH",
            &format!("/api/v1/courses/{course_id}/sections/{section_id}"),
            Some(admin),
            Some(json!({ "position": 5, "visible": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sua section: {updated_section}");
    assert_eq!(updated_section["position"], 5);
    assert_eq!(updated_section["visible"], false);

    let (status, sections, _) = read_json(
        call_bearer(
            &app,
            "GET",
            &format!("/api/v1/courses/{course_id}/sections"),
            Some(admin),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sections["items"].as_array().unwrap().len(), 2);
    // Tuần 2 (position 1) dung truoc Tuần 1 (position 5).
    assert_eq!(sections["items"][0]["title"], "Tuần 2");

    // --- Archive version 3 -> 200, version 4 ---
    let (status, archived, _) = read_json(
        call_bearer(
            &app,
            "POST",
            &format!("/api/v1/courses/{course_id}/archive"),
            Some(admin),
            Some(json!({ "version": 3 })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "archive: {archived}");
    assert_eq!(archived["status"], "archived");
    assert_eq!(archived["version"], 4);

    // Sua course archived -> 422 rule_violation.
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "PATCH",
            &format!("/api/v1/courses/{course_id}"),
            Some(admin),
            Some(json!({ "version": 4, "title": "X" })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 422, "rule_violation");

    // --- Cursor pagination list course: tao them 4 course ---
    for code in ["CS201", "CS202", "CS203", "CS204"] {
        let (status, created, _) = read_json(
            call_bearer(
                &app,
                "POST",
                "/api/v1/courses",
                Some(admin),
                Some(json!({ "category_id": cat_id, "code": code, "title": format!("Khóa {code}") })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "tao {code}: {created}");
    }

    let mut seen: Vec<i64> = Vec::new();
    let mut cursor: Option<i64> = None;
    let mut pages = 0;
    loop {
        let uri = match cursor {
            Some(c) => format!("/api/v1/courses?limit=2&cursor={c}"),
            None => "/api/v1/courses?limit=2".to_string(),
        };
        let (status, page, _) =
            read_json(call_bearer(&app, "GET", &uri, Some(admin), None).await).await;
        assert_eq!(status, StatusCode::OK, "list course: {page}");
        assert_eq!(page["limit"], 2);
        for item in page["items"].as_array().unwrap() {
            seen.push(item["id"].as_i64().unwrap());
        }
        pages += 1;
        match page["next_cursor"].as_i64() {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(pages < 10, "cursor loop khong ket thuc");
    }
    assert_eq!(seen.len(), 5, "phai thay du 5 course: {seen:?}");
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    assert_eq!(seen, sorted);
    let mut unique = sorted.clone();
    unique.dedup();
    assert_eq!(unique.len(), seen.len(), "cursor khong duoc trung ban ghi");
    assert_eq!(pages, 3);

    // Loc status=published: chi course da archive -> rong (chi 1 course va archived).
    let (status, page, _) = read_json(
        call_bearer(
            &app,
            "GET",
            "/api/v1/courses?status=published",
            Some(admin),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 0);

    // Loc status=draft: 4 course moi.
    let (status, page, _) = read_json(
        call_bearer(
            &app,
            "GET",
            "/api/v1/courses?status=draft&limit=100",
            Some(admin),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 4);
    assert!(page["next_cursor"].is_null());

    // Cursor + filter category_id.
    let (status, page, _) = read_json(
        call_bearer(
            &app,
            "GET",
            "/api/v1/categories?limit=1",
            Some(admin),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert!(page["next_cursor"].is_null());

    // --- Phan quyen: student chi doc duoc, tao category -> 403 ---
    let student = fx.student_a_token.as_str();
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/categories",
            Some(student),
            Some(json!({ "name": "X", "slug": "x" })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 403, "forbidden");

    let (status, _, _) = read_json(
        call_bearer(&app, "GET", "/api/v1/courses", Some(student), None).await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "student co course.read van list duoc");

    // --- Org isolation: admin org B khong thay course org A -> 404 ---
    let other = fx.admin_b_token.as_str();
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "GET",
            &format!("/api/v1/courses/{course_id}"),
            Some(other),
            None,
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // --- CSRF: cookie session mutation thieu token -> 403; co token -> 201 ---
    let (status, body, ct) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/categories",
                bearer: None,
                cookie: Some(&fx.admin_a_session_cookie),
                csrf: None,
                body: Some(br#"{"name":"Cookie","slug":"cookie"}"#),
            },
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 403, "forbidden");

    let raw = serde_json::to_vec(&json!({ "name": "Cookie", "slug": "cookie" })).unwrap();
    let (status, body, _) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/categories",
                bearer: None,
                cookie: Some(&fx.admin_a_session_cookie),
                csrf: Some(&fx.admin_a_csrf),
                body: Some(&raw),
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "cookie + csrf: {body}");

    // --- JSON sai -> 400, id path sai -> 400 ---
    let (status, body, ct) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/courses",
                bearer: Some(admin),
                cookie: None,
                csrf: None,
                body: Some(b"{not json"),
            },
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 400, "bad_request");

    let (status, body, ct) = read_json(
        call_bearer(&app, "GET", "/api/v1/courses/abc", Some(admin), None).await,
    )
    .await;
    assert_problem(status, &body, &ct, 422, "invalid_value");

    // --- limit > 100 bi kep ve 100 ---
    let (status, page, _) = read_json(
        call_bearer(&app, "GET", "/api/v1/courses?limit=1000", Some(admin), None).await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "limit clamp: {page}");
    assert_eq!(page["limit"], 100, "limit phai kep ve 100: {page}");

    // --- API token scope: token chi course.read khong duoc tao category (403),
    // du nguoi so huu token co role admin ---
    let read_only = auth
        .create_api_token(CreateApiTokenInput {
            org_id: fx.org_a,
            user_id: fx.admin_a,
            name: "admin-read-only",
            scopes: &[Capability::CourseRead],
            expires_at: None,
            ip: None,
            user_agent: Some("course-api-test/1.0"),
        })
        .await
        .expect("create read-only token")
        .raw_token;
    let (status, page, _) = read_json(
        call_bearer(&app, "GET", "/api/v1/courses", Some(&read_only), None).await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token course.read doc duoc: {page}");
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/categories",
            Some(&read_only),
            Some(json!({ "name": "Scope", "slug": "scope" })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 403, "forbidden");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|value| value.contains("scope") || value.contains("course.create")),
        "detail phai neu thieu scope: {body}"
    );

    // --- Fixture sanity ---
    assert_eq!(fx.org_a, OrgId::new(1));
    assert!(fx.admin_a.get() > 0);
}
