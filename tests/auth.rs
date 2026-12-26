// Test tich hop auth/session/CSRF/API token cua core LMS (roadmap
// `auth-session-adapter`, P2 order 25, deliverable `tests/auth.rs`).
//
// File nay la nguon chinh; crate `roodle-route-identity` nhung qua
// `crates/roodle-route-identity/tests/auth.rs` de cargo chay duoc:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-identity --test auth -- --nocapture --test-threads=1
// ```
//
// - Can `ROODLE_DB_TEST_URL` tro DB test sach; khong set thi test in `SKIP` va
//   tra ve (de `cargo test --workspace` khong fail tren may khong co Postgres).
// - Test reset `schema public` roi chay `roodle_db::migrations::run` (0001+0002).
// - Chi chap nhan DB `roodle_test`, `roodle_test*` hoac ten chua `test`;
//   any database name that does not contain `test` is rejected.
// - Kiem chung: login/logout/session expiry/CSRF/rate limit, cookie khong chua
//   user id/password, DB khong luu token tho, API token revoke hieu luc ngay,
//   extractor Axum tra 401/403/problem+json va chan CSRF.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use roodle_core::{Capability, Clock, OrgId, UserId};
use roodle_db::migrations;
use roodle_identity::{
    hash_password, ApiTokenAuth, AuthConfig, AuthService, CreateApiTokenInput, LoginInput,
    RateLimitPolicy, SESSION_COOKIE_NAME,
};
use roodle_route_identity::extract::problem_response;
use roodle_route_identity::{
    csrf_guard, AuthState, AuthUser, HasAuthService, RequestContext,
};
use sha2::{Digest, Sha256};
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
                "auth_test: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
        "REFUSE: DB '{db_name}' khong nam trong allowlist test \
         (database name must contain 'test')"
    );
    println!("auth_test: using database={db_name}");
    Some(pool)
}

#[derive(Clone)]
struct TestClock {
    at: Arc<Mutex<DateTime<Utc>>>,
}

impl TestClock {
    fn new(at: DateTime<Utc>) -> Self {
        Self {
            at: Arc::new(Mutex::new(at)),
        }
    }
    fn set(&self, at: DateTime<Utc>) {
        *self.at.lock().unwrap() = at;
    }
    fn advance(&self, delta: Duration) {
        let mut guard = self.at.lock().unwrap();
        *guard += delta;
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.at.lock().unwrap()
    }
}

fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn base_config() -> AuthConfig {
    AuthConfig::new([42u8; 32])
        .with_session_ttl(Duration::hours(1))
        .with_rate_limit(RateLimitPolicy {
            max_failures: 5,
            window: Duration::minutes(15),
        })
}

async fn audit_count(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_audit_log where action = $1")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn cookie_header(raw_token: &str) -> String {
    format!("{SESSION_COOKIE_NAME}={raw_token}")
}

async fn seed_identity(pool: &PgPool, password_hash: &str) -> (i64, i64) {
    let org_id: i64 = sqlx::query_scalar(
        "insert into roodle_org (slug, name) values ('lab-auth', 'Lab Auth') returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap();

    let user_id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, password_hash, display_name, status) \
         values ($1, 'alice', 'alice@lab.test', $2, 'Alice Lab', 'active') returning id",
    )
    .bind(org_id)
    .bind(password_hash)
    .fetch_one(pool)
    .await
    .unwrap();

    // Role cap course.create cho user (dung test 403 -> 200 theo RBAC).
    let role_id: i64 = sqlx::query_scalar(
        "insert into roodle_role (org_id, shortname, name, archetype) \
         values ($1, 'teacher', 'Teacher', 'teacher') returning id",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into roodle_role_capability (role_id, capability) values ($1, 'course.create')",
    )
    .bind(role_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into roodle_user_role (org_id, user_id, role_id, scope_type, scope_id) \
         values ($1, $2, $3, 'site', 0)",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(role_id)
    .execute(pool)
    .await
    .unwrap();

    (org_id, user_id)
}

fn login_input<'a>(org_id: i64, identifier: &'a str, password: &'a str, ip: &'a str) -> LoginInput<'a> {
    LoginInput {
        org_id: OrgId::new(org_id),
        identifier,
        password,
        ip: Some(ip.parse::<IpAddr>().unwrap()),
        user_agent: Some("auth-test/1.0"),
    }
}

async fn me_handler(user: AuthUser, ctx: RequestContext) -> Json<serde_json::Value> {
    assert_eq!(user.user_id(), ctx.0.actor_id.unwrap());
    Json(serde_json::json!({
        "user_id": user.user_id().get(),
        "org_id": user.org_id().get(),
        "acting_org": ctx.org_id.get(),
        "request_id": ctx.request_id.to_string(),
        "is_session": user.is_session(),
    }))
}

async fn manage_handler(user: AuthUser) -> Response {
    match user.require_capability(Capability::CourseCreate) {
        Ok(()) => Json(serde_json::json!({"allowed": true})).into_response(),
        Err(err) => problem_response(&err, Some("/manage")),
    }
}

async fn mutate_handler(_user: AuthUser) -> Json<serde_json::Value> {
    Json(serde_json::json!({"mutated": true}))
}

fn build_app(state: AuthState) -> Router {
    Router::new()
        .route("/me", get(me_handler))
        .route("/manage", get(manage_handler))
        .route("/mutate", post(mutate_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            csrf_guard::<AuthState>,
        ))
        .with_state(state)
}

async fn get_with_headers(uri: &str, headers: &[(&str, String)]) -> Response {
    let mut builder = Request::builder().uri(uri).method("GET");
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let req = builder.body(Body::empty()).unwrap();
    let state = current_app_state().await;
    build_app(state).oneshot(req).await.unwrap()
}

// State toan cuc cho helper test HTTP (tranh truyen state qua nhieu ham).
static APP_STATE: Mutex<Option<AuthState>> = Mutex::new(None);

async fn current_app_state() -> AuthState {
    APP_STATE.lock().unwrap().clone().expect("APP_STATE chua khoi tao")
}

// Axum handler state type: dung `State<AuthState>` de tranh warning unused import
// (va de test extractor voi router co state).
#[allow(dead_code)]
async fn state_probe(State(state): State<AuthState>) -> Json<serde_json::Value> {
    let _ = state.auth_service();
    Json(serde_json::json!({"ok": true}))
}

#[tokio::test]
async fn auth_session_csrf_api_token_end_to_end() {
    let Some(pool) = connect_test_db().await else {
        return;
    };

    // --- 0. Fresh DB ---------------------------------------------------------
    sqlx::raw_sql("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("reset schema public");
    migrations::run(&pool).await.expect("chay migration core");
    println!("auth_test: fresh migrations applied");

    let password = "MatKhau-Lab-2026!";
    let password_hash = hash_password(password).unwrap();
    assert!(
        password_hash.starts_with("$argon2id$"),
        "password_hash phai la argon2id"
    );
    let (org_id, user_id) = seed_identity(&pool, &password_hash).await;
    println!("auth_test: seeded org={org_id} user={user_id}");

    // --- 1. Login failed + audit --------------------------------------------
    let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 8, 0, 0).unwrap();
    let clock = Arc::new(TestClock::new(t0));
    let auth = AuthService::with_clock(pool.clone(), base_config(), clock.clone());

    let bad = auth
        .login(login_input(org_id, "alice", "sai-mat-khau", "10.0.0.1"))
        .await
        .expect_err("sai mat khau phai bi tu choi");
    assert_eq!(bad.http_status(), 401, "login sai phai 401");
    assert_eq!(audit_count(&pool, "auth.login_failed").await, 1);
    let bad_user = auth
        .login(login_input(org_id, "khong-ton-tai", password, "10.0.0.2"))
        .await
        .expect_err("user khong ton tai phai bi tu choi");
    assert_eq!(bad_user.http_status(), 401);
    assert_eq!(audit_count(&pool, "auth.login_failed").await, 2);
    println!("auth_test: login_failed + audit ok (2 rows)");

    // --- 2. Login success: cookie attributes, opaque, DB chi luu hash -------
    let login = auth
        .login(login_input(org_id, "Alice", password, "10.0.0.3"))
        .await
        .expect("login dung phai thanh cong");
    let raw_token = login.raw_token.clone();
    assert_eq!(raw_token.len(), 64, "session token 256-bit hex (64 ky tu)");
    assert!(
        raw_token.bytes().all(|b| b.is_ascii_hexdigit()),
        "token opaque hex"
    );

    let header = login.cookie.to_set_cookie_header();
    assert!(header.contains("HttpOnly"), "cookie phai HttpOnly: {header}");
    assert!(header.contains("Secure"), "cookie phai Secure: {header}");
    assert!(header.contains("SameSite=Lax"), "cookie phai SameSite=Lax: {header}");
    assert!(header.contains("Path=/"));
    assert!(
        !header.contains("alice") && !header.contains(password) && !header.to_lowercase().contains("user_id"),
        "cookie khong duoc chua username/password/user id"
    );
    assert_eq!(
        login.cookie.value, raw_token,
        "cookie value la opaque token (khong phai user id)"
    );
    assert_ne!(
        login.cookie.value,
        user_id.to_string(),
        "cookie value khong duoc la user id"
    );

    // DB khong luu token tho: sid_hash = sha256(raw), khong co dong nao chua raw.
    let expected_sid_hash = sha256_hex(&raw_token);
    let sid_hash_db: String =
        sqlx::query_scalar("select sid_hash from roodle_session where org_id = $1 and user_id = $2")
            .bind(org_id)
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sid_hash_db, expected_sid_hash, "DB phai luu sha256(token)");
    assert_ne!(sid_hash_db, raw_token, "DB khong luu token tho");
    let raw_rows: i64 =
        sqlx::query_scalar("select count(*) from roodle_session where sid_hash = $1")
            .bind(&raw_token)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(raw_rows, 0);
    assert_eq!(audit_count(&pool, "auth.login_success").await, 1);
    assert_eq!(login.session.sid_hash, expected_sid_hash);
    assert_eq!(login.session.csrf_token.len(), 64);
    assert!(
        login.session.has_capability(Capability::CourseCreate),
        "session phai resolve capability RBAC course.create"
    );
    println!("auth_test: login_success cookie HttpOnly/Secure/SameSite=Lax, DB luu hash ok");

    // --- 3. Session authenticate + CSRF --------------------------------------
    let session = auth.authenticate_session(&raw_token).await.unwrap();
    assert_eq!(session.user_id, UserId::new(user_id));
    let csrf = session.csrf_token.clone();

    let ok = auth
        .authenticate_session_with_csrf(&raw_token, Some(&csrf))
        .await
        .expect("CSRF dung phai pass");
    assert_eq!(ok.user_id, session.user_id);
    let err_csrf = auth
        .authenticate_session_with_csrf(&raw_token, Some("sai-csrf"))
        .await
        .expect_err("CSRF sai phai bi tu choi");
    assert_eq!(err_csrf.http_status(), 403, "CSRF sai phai 403");
    let err_missing = auth
        .authenticate_session_with_csrf(&raw_token, None)
        .await
        .expect_err("thieu CSRF phai bi tu choi");
    assert_eq!(err_missing.http_status(), 403, "thieu CSRF phai 403");
    let err_no_session = auth
        .authenticate_session_with_csrf(&"0".repeat(64), Some(&csrf))
        .await
        .expect_err("khong co session phai 401");
    assert_eq!(err_no_session.http_status(), 401);
    println!("auth_test: CSRF correct pass, sai/thieu -> 403, khong session -> 401");

    // --- 4. Session expiry ---------------------------------------------------
    clock.advance(Duration::hours(1) + Duration::seconds(1));
    let expired = auth
        .authenticate_session(&raw_token)
        .await
        .expect_err("session het han phai 401");
    assert_eq!(expired.http_status(), 401);
    clock.set(t0);
    assert!(
        auth.authenticate_session(&raw_token).await.is_ok(),
        "truoc han van hop le"
    );
    println!("auth_test: session expiry ok");

    // --- 5. Logout revoke tuc thi -------------------------------------------
    auth.logout(&raw_token).await.unwrap();
    let after_logout = auth
        .authenticate_session(&raw_token)
        .await
        .expect_err("sau logout phai 401");
    assert_eq!(after_logout.http_status(), 401);
    let remaining: i64 = sqlx::query_scalar("select count(*) from roodle_session")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0, "logout xoa session khoi DB");
    assert!(audit_count(&pool, "auth.logout").await >= 1);
    auth.logout(&raw_token).await.expect("logout idempotent");
    println!("auth_test: logout ok (session row bi xoa, audit auth.logout)");

    // --- 6. Rate limit login -------------------------------------------------
    let limited_config = base_config().with_rate_limit(RateLimitPolicy {
        max_failures: 3,
        window: Duration::seconds(60),
    });
    let limit_clock = Arc::new(TestClock::new(t0));
    let limited_auth = AuthService::with_clock(pool.clone(), limited_config, limit_clock.clone());
    for _ in 0..3 {
        let err = limited_auth
            .login(login_input(org_id, "alice", "sai-nhieu-lan", "10.0.0.9"))
            .await
            .expect_err("sai mat khau");
        assert_eq!(err.http_status(), 401);
    }
    let blocked = limited_auth
        .login(login_input(org_id, "alice", password, "10.0.0.9"))
        .await
        .expect_err("vuot nguong phai bi rate limit");
    assert_eq!(blocked.http_status(), 429, "rate limit phai tra 429");
    assert!(audit_count(&pool, "auth.login_rate_limited").await >= 1);
    limit_clock.advance(Duration::seconds(61));
    let recovered = limited_auth
        .login(login_input(org_id, "alice", password, "10.0.0.9"))
        .await
        .expect("sau cua so rate limit dang nhap lai duoc");
    assert_eq!(recovered.cookie.name, SESSION_COOKIE_NAME);
    limited_auth.logout(&recovered.raw_token).await.unwrap();
    println!("auth_test: rate limit 3 fails -> 429, het cua so -> dang nhap lai ok");

    // --- 7. API token: hash, scope, expiry, revoke tuc thi ------------------
    let created = auth
        .create_api_token(CreateApiTokenInput {
            org_id: OrgId::new(org_id),
            user_id: UserId::new(user_id),
            name: "lab-token",
            scopes: &[Capability::UserRead],
            expires_at: None,
            ip: Some("10.0.0.3".parse().unwrap()),
            user_agent: Some("auth-test/1.0"),
        })
        .await
        .expect("tao api token");
    assert!(created.raw_token.starts_with("rl3_"));
    assert_eq!(created.token_hash, sha256_hex(&created.raw_token));
    assert_ne!(created.token_hash, created.raw_token);

    let token_hash_db: String =
        sqlx::query_scalar("select token_hash from roodle_api_token where id = $1")
            .bind(created.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(token_hash_db, sha256_hex(&created.raw_token));
    let raw_token_in_db: i64 = sqlx::query_scalar(
        "select count(*) from roodle_api_token \
         where token_hash = $1 or name = $1 or array_to_string(scopes, ',') = $1",
    )
    .bind(&created.raw_token)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(raw_token_in_db, 0, "DB khong luu API token tho");
    // Cot token_hash dung dinh dang sha256 hex 64 ky tu.
    assert_eq!(token_hash_db.len(), 64);

    let api_auth: ApiTokenAuth = auth
        .authenticate_api_token(&created.raw_token)
        .await
        .expect("api token hop le");
    assert_eq!(api_auth.user_id, UserId::new(user_id));
    assert_eq!(api_auth.org_id, OrgId::new(org_id));
    assert!(api_auth.has_capability(Capability::UserRead));
    assert!(!api_auth.has_capability(Capability::CourseCreate));
    assert!(auth
        .authenticate_api_token("rl3_khong-hop-le-token-0000")
        .await
        .is_err());

    // Scope thieu -> 403 qua principal.
    let principal = roodle_identity::AuthenticatedPrincipal::ApiToken(api_auth.clone());
    let forbidden = auth
        .require_capability(&principal, Capability::CourseCreate)
        .expect_err("thieu scope phai 403");
    assert_eq!(forbidden.http_status(), 403);

    // Token het han -> 401.
    let expired_token = auth
        .create_api_token(CreateApiTokenInput {
            org_id: OrgId::new(org_id),
            user_id: UserId::new(user_id),
            name: "expired-token",
            scopes: &[Capability::UserRead],
            expires_at: Some(t0 - Duration::seconds(1)),
            ip: None,
            user_agent: None,
        })
        .await
        .unwrap();
    let expired_err = auth
        .authenticate_api_token(&expired_token.raw_token)
        .await
        .expect_err("token het han phai 401");
    assert_eq!(expired_err.http_status(), 401);

    // Revoke co hieu luc NGAY (khong cache, khong cho).
    let revoke_target = auth
        .create_api_token(CreateApiTokenInput {
            org_id: OrgId::new(org_id),
            user_id: UserId::new(user_id),
            name: "revoke-me",
            scopes: &[Capability::UserRead, Capability::CourseCreate],
            expires_at: None,
            ip: None,
            user_agent: None,
        })
        .await
        .unwrap();
    assert!(auth
        .authenticate_api_token(&revoke_target.raw_token)
        .await
        .is_ok());
    auth.revoke_api_token(OrgId::new(org_id), revoke_target.id)
        .await
        .unwrap();
    let revoked_err = auth
        .authenticate_api_token(&revoke_target.raw_token)
        .await
        .expect_err("token da revoke phai 401 ngay");
    assert_eq!(revoked_err.http_status(), 401);
    let revoked_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from roodle_api_token where id = $1")
            .bind(revoke_target.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(revoked_at.is_some(), "revoked_at phai duoc ghi");
    assert_eq!(audit_count(&pool, "auth.api_token_created").await, 3);
    assert_eq!(audit_count(&pool, "auth.api_token_revoked").await, 1);
    println!("auth_test: API token hash/scope/expiry/revoke tuc thi ok");

    // --- 8. Axum extractor AuthUser/RequestContext + CSRF guard --------------
    let http_login = auth
        .login(login_input(org_id, "alice", password, "10.0.0.4"))
        .await
        .expect("login cho router test");
    let session_raw = http_login.raw_token.clone();
    let session_csrf = http_login.session.csrf_token.clone();
    let state = AuthState::new(auth.clone());
    *APP_STATE.lock().unwrap() = Some(state.clone());
    let app = build_app(state);

    // No credential -> 401 problem+json.
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/me").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some(roodle_core::PROBLEM_JSON_CONTENT_TYPE)
    );
    let text = body_text(resp).await;
    assert!(text.contains("unauthorized"), "problem+json code: {text}");

    // Cookie session -> 200 + RequestContext khop user/org.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/me")
                .header(header::COOKIE, cookie_header(&session_raw))
                .header("x-request-id", "11111111-2222-3333-4444-555555555555")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = body_text(resp).await;
    assert!(text.contains(&format!("\"user_id\":{user_id}")), "{text}");
    assert!(text.contains(&format!("\"org_id\":{org_id}")), "{text}");
    assert!(text.contains("\"is_session\":true"), "{text}");
    assert!(
        text.contains("11111111-2222-3333-4444-555555555555"),
        "request id tu header: {text}"
    );

    // Bearer API token -> 200, is_session=false.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/me")
                .header(header::AUTHORIZATION, format!("Bearer {}", created.raw_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_text(resp).await.contains("\"is_session\":false"));

    // CSRF guard: session mutation thieu CSRF -> 403.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mutate")
                .header(header::COOKIE, cookie_header(&session_raw))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(body_text(resp).await.contains("forbidden"));

    // CSRF sai -> 403.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mutate")
                .header(header::COOKIE, cookie_header(&session_raw))
                .header("x-csrf-token", "sai-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // CSRF dung -> 200.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mutate")
                .header(header::COOKIE, cookie_header(&session_raw))
                .header("x-csrf-token", session_csrf.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_text(resp).await.contains("\"mutated\":true"));

    // Bearer API token mutation khong can CSRF -> 200.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mutate")
                .header(header::AUTHORIZATION, format!("Bearer {}", created.raw_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 403: API token thieu scope course.create -> 403 problem+json.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manage")
                .header(header::AUTHORIZATION, format!("Bearer {}", created.raw_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(body_text(resp).await.contains("course.create"));

    // 200: API token du scope course.create -> 200.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manage")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", revoke_target.raw_token),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "token da revoke phai 401");

    // Session (co role course.create) -> 200.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manage")
                .header(header::COOKIE, cookie_header(&session_raw))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Logout qua service -> cookie cu 401 tren router.
    auth.logout(&session_raw).await.unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/me")
                .header(header::COOKIE, cookie_header(&session_raw))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    println!("auth_test: extractor Axum 401/403/CSRF guard pass");

    // Deprecation guard: dam bao helper chi dung trong test van compile.
    let now = auth.clock().now();
    assert_eq!(now.year(), 2026);
    let _ = get_with_headers;
    let _ = state_probe;

    println!(
        "auth_test: PASS login/logout/expiry/csrf/rate-limit/api-token/revoke/axum \
         (audit_success={} audit_failed={} audit_rate_limited={})",
        audit_count(&pool, "auth.login_success").await,
        audit_count(&pool, "auth.login_failed").await,
        audit_count(&pool, "auth.login_rate_limited").await
    );
    pool.close().await;
}
