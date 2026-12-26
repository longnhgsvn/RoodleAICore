// Test tich hop admin toi thieu (roadmap `admin-minimal`, P5 order 49).
//
// File nay la nguon chinh; crate `roodle-route-admin-min` nhung qua
// `crates/roodle-route-admin-min/tests/admin_min.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-admin-min --test admin_min \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// 1. Admin tao user/course (kem category/publish)/setting qua REST
//    `/api/v1/admin/*`; response khong lo password_hash; audit append-only ghi
//    du thao tac (admin.user.create, admin.course.create, admin.course.publish,
//    setting.upsert, setting.delete) voi actor dung.
// 2. User thuong (student/guest) khong truy cap duoc admin: moi route
//    `/api/v1/admin/*` va `/manage/*` tra 403; an danh tra 401.
// 3. Cung service layer: SSR `/manage/*` tao duoc user/course/setting, form
//    CSRF cookie session (thieu `_csrf` -> 403, dung -> 303).
// 4. Admin route count stays within the documented budget (<= 40 HTTP
//    operations, <= 20 paths), with only `/api/v1/admin` or `/manage` prefixes.

use std::collections::HashSet;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use roodle_core::{AppError, Capability, OrgId, RequestContext, UserId};
use roodle_course::CourseService;
use roodle_identity::{
    hash_password, AssignRoleInput, AuthConfig, AuthService, CreateApiTokenInput, LoginInput,
    OrgService, RbacService, RoleService, ScopeRef, SettingService, UserService,
};
use roodle_reporting::audit::{fetch_audit_logs, AuditQuery};
use roodle_reporting::AuditRecorder;
use roodle_route_admin_min::{
    api_router_without_fallback, pages_router, AdminAuthProvider, AdminState, AuthContext,
    AuthFuture, ADMIN_ROUTE_BUDGET, ADMIN_ROUTE_PATH_BUDGET,
};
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
                "admin_min: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("admin_min: using database={db_name}");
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

fn base_auth_config() -> AuthConfig {
    AuthConfig::new([93u8; 32]).with_cookie_secure(false)
}

/// Provider that dung `AuthService` (API token Bearer hoac cookie session),
/// giong composition root `roodle-server`.
#[derive(Clone)]
struct TestAuthProvider {
    auth: AuthService,
}

impl AdminAuthProvider for TestAuthProvider {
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

struct Fixture {
    org_a: OrgId,
    admin_a: UserId,
    admin_a_token: String,
    admin_a_cookie: String,
    admin_a_csrf: String,
    student_a_token: String,
    student_a_cookie: String,
    admin_b_token: String,
}

async fn seed_fixture(pool: &PgPool, auth: &AuthService) -> Fixture {
    let org_a_id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('org-a', 'Org A') returning id")
            .fetch_one(pool)
            .await
            .expect("insert org a");
    let org_b_id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('org-b', 'Org B') returning id")
            .fetch_one(pool)
            .await
            .expect("insert org b");
    let org_a = OrgId::new(org_a_id);
    let org_b = OrgId::new(org_b_id);

    let rbac = RbacService::new(pool.clone());
    rbac.seed_default_roles(org_a).await.expect("seed roles a");
    rbac.seed_default_roles(org_b).await.expect("seed roles b");

    async fn make_user(
        pool: &PgPool,
        org: OrgId,
        username: &str,
        password: Option<&str>,
        role_shortname: &str,
    ) -> UserId {
        let hash = password.map(|raw| hash_password(raw).expect("hash"));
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
        let role_id: i64 =
            sqlx::query_scalar("select id from roodle_role where org_id = $1 and shortname = $2")
                .bind(org.get())
                .bind(role_shortname)
                .fetch_one(pool)
                .await
                .expect("find seeded role");
        let rbac = RbacService::new(pool.clone());
        rbac.assign_role(AssignRoleInput {
            org_id: org,
            user_id: UserId::new(user_id),
            role_id,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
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
            user_agent: Some("admin-min-test/1.0"),
        })
        .await
        .expect("create token")
        .raw_token
    }

    let admin_a = make_user(pool, org_a, "admin_a", Some("matkhau-lab-1"), "admin").await;
    let student_a = make_user(pool, org_a, "student_a", Some("matkhau-lab-2"), "student").await;
    let admin_b = make_user(pool, org_b, "admin_b", None, "admin").await;

    let admin_a_login = auth
        .login(LoginInput {
            org_id: org_a,
            identifier: "admin_a",
            password: "matkhau-lab-1",
            ip: None,
            user_agent: Some("admin-min-test/1.0"),
        })
        .await
        .expect("login admin_a");
    let student_a_login = auth
        .login(LoginInput {
            org_id: org_a,
            identifier: "student_a",
            password: "matkhau-lab-2",
            ip: None,
            user_agent: Some("admin-min-test/1.0"),
        })
        .await
        .expect("login student_a");

    Fixture {
        org_a,
        admin_a,
        admin_a_token: token_for(auth, org_a, admin_a, "admin-a").await,
        admin_a_cookie: format!(
            "{}={}",
            admin_a_login.cookie.name, admin_a_login.cookie.value
        ),
        admin_a_csrf: admin_a_login.session.csrf_token.clone(),
        student_a_token: token_for(auth, org_a, student_a, "student-a").await,
        student_a_cookie: format!(
            "{}={}",
            student_a_login.cookie.name, student_a_login.cookie.value
        ),
        admin_b_token: token_for(auth, org_b, admin_b, "admin-b").await,
    }
}

fn build_app(pool: &PgPool, auth: &AuthService) -> Router {
    let state = AdminState::new(
        TestAuthProvider { auth: auth.clone() },
        UserService::new(pool.clone()),
        OrgService::new(pool.clone()),
        RoleService::new(pool.clone()),
        SettingService::new(pool.clone()),
        CourseService::new(pool.clone()),
        AuditRecorder::new(pool.clone()),
    );
    Router::new()
        .merge(api_router_without_fallback(state.clone()))
        .merge(pages_router(state))
}

struct CallOptions<'a> {
    method: &'a str,
    uri: &'a str,
    bearer: Option<&'a str>,
    cookie: Option<&'a str>,
    csrf: Option<&'a str>,
    form: Option<&'a str>,
    json: Option<&'a str>,
}

impl<'a> Default for CallOptions<'a> {
    fn default() -> Self {
        Self {
            method: "GET",
            uri: "/",
            bearer: None,
            cookie: None,
            csrf: None,
            form: None,
            json: None,
        }
    }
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
    if opts.form.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    if opts.json.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let body = match (opts.form, opts.json) {
        (Some(form), _) => Body::from(form.to_string()),
        (_, Some(json)) => Body::from(json.to_string()),
        _ => Body::empty(),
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

fn json_body(reply: &Reply) -> Value {
    serde_json::from_str(&reply.body).unwrap_or_else(|err| {
        panic!("body khong phai JSON ({err}): {}", reply.body);
    })
}

// ---------------------------------------------------------------------------
// Test 1: admin tao user/course/setting + audit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn admin_creates_user_course_and_setting_with_audit() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;
    let app = build_app(&pool, &auth);
    let admin = fx.admin_a_token.as_str();

    // --- Tao user ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/admin/users",
                bearer: Some(admin),
                json: Some(
                    &json!({
                        "username": "new_user",
                        "email": "new_user@lab.test",
                        "password": "matkhau-lab-3",
                        "display_name": "Nguoi Dung Moi"
                    })
                    .to_string(),
                ),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "body={}", reply.body);
    let created_user = json_body(&reply);
    assert_eq!(created_user["username"], "new_user");
    assert!(created_user["password_hash"].is_null(), "khong duoc lo password_hash");
    assert!(!reply.body.contains("matkhau-lab-3"));
    let created_user_id = created_user["id"].as_i64().expect("id user");

    // --- Tao danh muc ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/admin/categories",
                bearer: Some(admin),
                json: Some(
                    &json!({"name": "Khoa hoc lab", "slug": "khoa-hoc-lab"}).to_string(),
                ),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "body={}", reply.body);
    let category_id = json_body(&reply)["id"].as_i64().expect("id category");

    // --- Tao course ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/admin/courses",
                bearer: Some(admin),
                json: Some(
                    &json!({
                        "category_id": category_id,
                        "code": "LAB101",
                        "title": "Khoa hoc lab 101",
                        "summary": "Mo ta ngan"
                    })
                    .to_string(),
                ),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "body={}", reply.body);
    let course = json_body(&reply);
    assert_eq!(course["code"], "LAB101");
    assert_eq!(course["status"], "draft");
    let course_id = course["id"].as_i64().expect("id course");
    let version = course["version"].as_i64().expect("version");

    // --- Publish course ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/admin/courses/{course_id}/publish"),
                bearer: Some(admin),
                json: Some(&json!({"version": version}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);
    assert_eq!(json_body(&reply)["status"], "published");

    // --- Tao setting ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: "/api/v1/admin/settings/site/site_name",
                bearer: Some(admin),
                json: Some(&json!({"value": {"text": "Roodle Lab"}}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);
    assert_eq!(json_body(&reply)["value"]["text"], "Roodle Lab");

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/api/v1/admin/settings/site/site_name",
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);
    assert_eq!(json_body(&reply)["key"], "site_name");

    // Gia tri khong phai JSON object bi tu choi (422).
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: "/api/v1/admin/settings/site/bad",
                bearer: Some(admin),
                json: Some(&json!({"value": "khong-phai-object"}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "body={}", reply.body);

    // CSRF cho cookie session: thieu header -> 403, dung -> 200.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: "/api/v1/admin/settings/site/csrf_key",
                cookie: Some(&fx.admin_a_cookie),
                json: Some(&json!({"value": {"ok": true}}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: "/api/v1/admin/settings/site/csrf_key",
                cookie: Some(&fx.admin_a_cookie),
                csrf: Some(&fx.admin_a_csrf),
                json: Some(&json!({"value": {"ok": true}}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);

    // --- Xoa setting ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "DELETE",
                uri: "/api/v1/admin/settings/site/site_name",
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/api/v1/admin/settings/site/site_name",
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    // --- Org update ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "PATCH",
                uri: "/api/v1/admin/org",
                bearer: Some(admin),
                json: Some(&json!({"name": "Org A (admin)"}).to_string()),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);
    assert_eq!(json_body(&reply)["name"], "Org A (admin)");

    // --- Role tao/xoa ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/admin/roles",
                bearer: Some(admin),
                json: Some(
                    &json!({
                        "shortname": "assistant",
                        "name": "Tro giang",
                        "capabilities": ["course.read"]
                    })
                    .to_string(),
                ),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "body={}", reply.body);
    let role_id = json_body(&reply)["id"].as_i64().expect("id role");
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "DELETE",
                uri: &format!("/api/v1/admin/roles/{role_id}"),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);

    // --- Audit: du thao tac, dung actor, khong chua mat khau ---
    let entries = fetch_audit_logs(
        &pool,
        &AuditQuery::for_org(fx.org_a).with_limit(200),
    )
    .await
    .expect("doc audit log");
    let actions: HashSet<&str> = entries.iter().map(|entry| entry.action.as_str()).collect();
    for expected in [
        "admin.user.create",
        "admin.category.create",
        "admin.course.create",
        "admin.course.publish",
        "admin.org.update",
        "admin.role.create",
        "admin.role.delete",
        "setting.upsert",
        "setting.delete",
    ] {
        assert!(actions.contains(expected), "thieu audit action {expected}; co {actions:?}");
    }
    let user_create = entries
        .iter()
        .find(|entry| entry.action == "admin.user.create")
        .expect("audit admin.user.create");
    assert_eq!(user_create.actor_id, Some(fx.admin_a.get()));
    assert_eq!(user_create.entity_id, Some(created_user_id));
    let audit_json = serde_json::to_string(user_create).expect("serialize audit");
    assert!(!audit_json.contains("matkhau-lab-3"), "audit khong duoc chua mat khau");

    // User tao bang admin API dang nhap duoc (mat khau da hash dung).
    let login = auth
        .login(LoginInput {
            org_id: fx.org_a,
            identifier: "new_user",
            password: "matkhau-lab-3",
            ip: None,
            user_agent: Some("admin-min-test/1.0"),
        })
        .await
        .expect("user moi dang nhap duoc");
    assert_eq!(login.session.username, "new_user");

    // Cach ly org: admin org B khong thay/khong tao duoc trong org A.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: &format!("/api/v1/admin/users/{created_user_id}"),
                bearer: Some(&fx.admin_b_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Test 2: user thuong khong truy cap duoc admin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_admin_cannot_access_admin_routes() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;
    let app = build_app(&pool, &auth);

    let student = fx.student_a_token.as_str();
    let routes = [
        ("GET", "/api/v1/admin/org"),
        ("PATCH", "/api/v1/admin/org"),
        ("GET", "/api/v1/admin/users"),
        ("POST", "/api/v1/admin/users"),
        ("GET", "/api/v1/admin/users/1"),
        ("PATCH", "/api/v1/admin/users/1"),
        ("POST", "/api/v1/admin/users/1/disable"),
        ("GET", "/api/v1/admin/roles"),
        ("POST", "/api/v1/admin/roles"),
        ("GET", "/api/v1/admin/roles/1"),
        ("PATCH", "/api/v1/admin/roles/1"),
        ("DELETE", "/api/v1/admin/roles/1"),
        ("GET", "/api/v1/admin/categories"),
        ("POST", "/api/v1/admin/categories"),
        ("GET", "/api/v1/admin/courses"),
        ("POST", "/api/v1/admin/courses"),
        ("POST", "/api/v1/admin/courses/1/publish"),
        ("GET", "/api/v1/admin/settings"),
        ("GET", "/api/v1/admin/settings/site/k"),
        ("PUT", "/api/v1/admin/settings/site/k"),
        ("DELETE", "/api/v1/admin/settings/site/k"),
        ("GET", "/manage"),
        ("GET", "/manage/org"),
        ("POST", "/manage/org"),
        ("GET", "/manage/users"),
        ("POST", "/manage/users"),
        ("GET", "/manage/roles"),
        ("POST", "/manage/roles"),
        ("GET", "/manage/courses"),
        ("POST", "/manage/courses"),
        ("GET", "/manage/settings"),
        ("POST", "/manage/settings"),
    ];

    for (method, uri) in routes {
        // An danh -> 401 problem+json.
        let reply = read(
            call(
                &app,
                CallOptions {
                    method,
                    uri,
                    ..Default::default()
                },
            )
            .await,
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "an danh {method} {uri} phai 401, got {}",
            reply.status
        );
        assert!(
            reply.content_type.starts_with("application/problem+json"),
            "{method} {uri} phai problem+json"
        );

        // Student -> 403 problem+json (ke ca GET khoa hoc).
        let reply = read(
            call(
                &app,
                CallOptions {
                    method,
                    uri,
                    bearer: Some(student),
                    ..Default::default()
                },
            )
            .await,
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "student {method} {uri} phai 403, got {}",
            reply.status
        );
        assert!(
            reply.content_type.starts_with("application/problem+json"),
            "{method} {uri} phai problem+json"
        );
    }

    // Student cookie session cung bi chan o /manage (403 problem+json tu extractor).
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/manage",
                cookie: Some(&fx.student_a_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // Khong co mutation nao cua student den duoc DB.
    let settings_count: i64 = sqlx::query_scalar("select count(*) from roodle_setting")
        .fetch_one(&pool)
        .await
        .expect("count setting");
    assert_eq!(settings_count, 0);
    let user_count: i64 = sqlx::query_scalar("select count(*) from roodle_user")
        .fetch_one(&pool)
        .await
        .expect("count user");
    assert_eq!(user_count, 3, "chi 3 user fixture, student khong tao duoc");
}

// ---------------------------------------------------------------------------
// Test 3: SSR /manage tao duoc user/course/setting + CSRF form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ssr_manage_pages_create_records_with_csrf() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;
    let app = build_app(&pool, &auth);
    let cookie = fx.admin_a_cookie.as_str();
    let csrf = fx.admin_a_csrf.as_str();

    // GET /manage = 200 HTML, co nav va form cua trang.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/manage",
                cookie: Some(cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body={}", reply.body);
    assert!(reply.content_type.starts_with("text/html"));
    assert!(reply.body.contains("Quản trị tối thiểu"));

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/manage/users",
                cookie: Some(cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("name=\"_csrf\""));

    // POST /manage/users thieu _csrf -> 403.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/manage/users",
                cookie: Some(cookie),
                form: Some(
                    "username=ssr_user&email=ssr_user%40lab.test&display_name=SSR+User",
                ),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // POST /manage/users dung _csrf -> 303.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/manage/users",
                cookie: Some(cookie),
                form: Some(&format!(
                    "_csrf={csrf}&username=ssr_user&email=ssr_user%40lab.test&display_name=SSR+User"
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "body={}", reply.body);
    assert_eq!(reply.location, "/manage/users?ok=created");

    // POST /manage/courses: tao nhanh danh muc + khoa hoc.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/manage/courses",
                cookie: Some(cookie),
                form: Some(&format!(
                    "_csrf={csrf}&new_category_name=SSR+Cat&new_category_slug=ssr-cat&code=SSR101&title=SSR+Course"
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "body={}", reply.body);

    // POST /manage/settings.
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/manage/settings",
                cookie: Some(cookie),
                form: Some(&format!(
                    "_csrf={csrf}&scope=site&key=ssr_flag&value=%7B%22enabled%22%3Atrue%7D"
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "body={}", reply.body);

    // Kiem tra du lieu that trong DB.
    let ssr_user: i64 =
        sqlx::query_scalar("select count(*) from roodle_user where username = 'ssr_user'")
            .fetch_one(&pool)
            .await
            .expect("count ssr_user");
    assert_eq!(ssr_user, 1);
    let ssr_course: i64 =
        sqlx::query_scalar("select count(*) from roodle_course where code = 'SSR101'")
            .fetch_one(&pool)
            .await
            .expect("count ssr course");
    assert_eq!(ssr_course, 1);
    let ssr_setting: i64 = sqlx::query_scalar(
        "select count(*) from roodle_setting where scope = 'site' and key = 'ssr_flag'",
    )
    .fetch_one(&pool)
    .await
    .expect("count ssr setting");
    assert_eq!(ssr_setting, 1);

    // Audit co thao tac tu SSR.
    let entries = fetch_audit_logs(&pool, &AuditQuery::for_org(fx.org_a).with_limit(100))
        .await
        .expect("doc audit");
    let actions: HashSet<&str> = entries.iter().map(|entry| entry.action.as_str()).collect();
    assert!(actions.contains("admin.user.create"));
    assert!(actions.contains("admin.category.create"));
    assert!(actions.contains("admin.course.create"));
    assert!(actions.contains("setting.upsert"));
}

// ---------------------------------------------------------------------------
// Test 4: admin route budget and path prefix
// ---------------------------------------------------------------------------

fn source_of(relative: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|err| panic!("khong doc duoc {relative}: {err}"))
}

fn extract_route_paths(source: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut rest = source;
    while let Some(pos) = rest.find(".route(") {
        let after = &rest[pos + ".route(".len()..];
        let trimmed = after.trim_start();
        if let Some(stripped) = trimmed.strip_prefix('"') {
            if let Some(end) = stripped.find('"') {
                paths.push(stripped[..end].to_string());
            }
        }
        rest = after;
    }
    paths
}

fn count_http_methods(source: &str, start_marker: &str, end_marker: &str) -> usize {
    let start = source
        .find(start_marker)
        .unwrap_or_else(|| panic!("thieu marker {start_marker}"));
    let rest = &source[start..];
    let end = rest
        .find(end_marker)
        .unwrap_or_else(|| panic!("thieu marker {end_marker}"));
    let block = &rest[..end];
    let mut count = 0usize;
    for token in ["get(", "post(", "patch(", "put(", "delete("] {
        let mut index = 0usize;
        while let Some(pos) = block[index..].find(token) {
            let abs = index + pos;
            let prev = block[..abs].chars().last();
            let boundary = match prev {
                Some(ch) => !(ch.is_alphanumeric() || ch == '_'),
                None => true,
            };
            if boundary {
                count += 1;
            }
            index = abs + token.len();
        }
    }
    count
}

#[test]
fn admin_route_count_is_within_scope() {
    let api_src = source_of("src/api.rs");
    let pages_src = source_of("src/pages.rs");

    let paths = [extract_route_paths(&api_src), extract_route_paths(&pages_src)].concat();
    let method_count = count_http_methods(
        &api_src,
        "pub fn api_router_without_fallback",
        ".with_state(state)",
    ) + count_http_methods(&pages_src, "pub fn pages_router", ".with_state(state)");

    assert!(
        paths.len() <= ADMIN_ROUTE_PATH_BUDGET,
        "so duong dan admin ({}) vuot nguong {}",
        paths.len(),
        ADMIN_ROUTE_PATH_BUDGET
    );
    assert!(
        method_count <= ADMIN_ROUTE_BUDGET,
        "so thao tac HTTP admin ({}) vuot nguong {}",
        method_count,
        ADMIN_ROUTE_BUDGET
    );
    assert!(
        method_count >= paths.len(),
        "dem method ({method_count}) phai >= so duong dan ({})",
        paths.len()
    );
    for path in &paths {
        assert!(
            path.starts_with("/api/v1/admin") || path.starts_with("/manage"),
            "route ngoai prefix admin core: {path}"
        );
        assert!(
            !path.starts_with("/admin/") && path != "/admin",
            "khong duoc dung prefix /admin: {path}"
        );
    }
    println!(
        "admin-min routes: paths={} methods={} (budget paths<={} methods<={})",
        paths.len(),
        method_count,
        ADMIN_ROUTE_PATH_BUDGET,
        ADMIN_ROUTE_BUDGET
    );
}
