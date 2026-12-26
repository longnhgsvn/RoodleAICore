// Test hoi quy CSRF / cookie / brute-force / API token / org isolation
// (roadmap order 51, `security-audit`, deliverable `tests/security/`).
//
// Chay:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test_security?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-identity \
//       --test security_org_isolation -- --nocapture --test-threads=1
//
// File nay nhung vao crate `roodle-route-identity` qua
// `crates/roodle-route-identity/tests/security_org_isolation.rs`.
//
// - Can `ROODLE_DB_TEST_URL` tro DB test sach (ten chua `test` hoac roodle_test);
//   khong set thi test in SKIP va tra ve.
// - Test reset `schema public` trong DB test do roi chay `roodle_db::migrations::run`.
// - Any database name that does not contain `test` is rejected.
//
// Kiem chung:
// - CSRF: thieu/sai token -> 403; dung token session -> OK; token gan session.
// - Cookie: HttpOnly, SameSite=Lax, Secure khi cau hinh; dang nhap lai sinh
//   session + CSRF moi (khong co dinh phien).
// - Brute force: 5 lan sai -> lan sau bi 429.
// - API token: luu hash khong luu raw, scope gioi han capability, revoke hieu
//   luc ngay, khong revoke duoc token cua org khac.
// - Org isolation: org A khong doc/ghi duoc du lieu org B (404), khong liet ke
//   cheo, khong gia mao actor org khac (403).
// - Audit log khong chua mat khau / raw token.

use std::net::IpAddr;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use roodle_core::{
    Capability, FixedClock, OrgId, Pagination, RequestContext, UserId,
};
use roodle_db::migrations;
use roodle_identity::{
    hash_password, AuthConfig, AuthService, CreateApiTokenInput, LoginInput, RateLimitPolicy,
    RoleService, SessionCookie, UserService,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "security_org_isolation: SKIP - chua set ROODLE_DB_TEST_URL \
                 (vi du postgresql:///roodle_test_security?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(6)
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
    println!("security_org_isolation: using database={db_name}");
    Some(pool)
}

fn base_config() -> AuthConfig {
    AuthConfig::new([7u8; 32])
        .with_session_ttl(Duration::hours(1))
        .with_rate_limit(RateLimitPolicy {
            max_failures: 5,
            window: Duration::minutes(15),
        })
}

async fn seed_tenant(pool: &PgPool, slug: &str, username: &str, password_hash: &str) -> (i64, i64, i64) {
    let org_id: i64 = sqlx::query_scalar(
        "insert into roodle_org (slug, name) values ($1, $2) returning id",
    )
    .bind(slug)
    .bind(format!("Org {slug}"))
    .fetch_one(pool)
    .await
    .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, password_hash, display_name, status) \
         values ($1, $2, $3, $4, $5, 'active') returning id",
    )
    .bind(org_id)
    .bind(username)
    .bind(format!("{username}@{slug}.test"))
    .bind(password_hash)
    .bind(format!("User {username}"))
    .fetch_one(pool)
    .await
    .unwrap();
    let role_id: i64 = sqlx::query_scalar(
        "insert into roodle_role (org_id, shortname, name, archetype) \
         values ($1, 'admin', 'Admin', 'admin') returning id",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .unwrap();
    for capability in [
        "user.read",
        "user.manage",
        "role.manage",
        "course.read",
        "course.create",
    ] {
        sqlx::query("insert into roodle_role_capability (role_id, capability) values ($1, $2)")
            .bind(role_id)
            .bind(capability)
            .execute(pool)
            .await
            .unwrap();
    }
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
    (org_id, user_id, role_id)
}

fn login_input<'a>(org_id: i64, identifier: &'a str, password: &'a str, ip: &'a str) -> LoginInput<'a> {
    LoginInput {
        org_id: OrgId::new(org_id),
        identifier,
        password,
        ip: Some(ip.parse::<IpAddr>().unwrap()),
        user_agent: Some("security-audit-test/1.0"),
    }
}

fn ctx(org_id: i64, actor: Option<i64>) -> RequestContext {
    let now: DateTime<Utc> = Utc::now();
    RequestContext::new(
        Uuid::new_v4(),
        OrgId::new(org_id),
        actor.map(UserId::new),
        now,
    )
}

#[tokio::test]
async fn security_audit_csrf_cookie_bruteforce_token_org_isolation() {
    let Some(pool) = connect_test_db().await else {
        return;
    };

    // --- 0. Fresh DB ---------------------------------------------------------
    sqlx::raw_sql("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("reset schema public");
    migrations::run(&pool).await.expect("chay migration core");

    let password = "MatKhau-SecAudit-2026!";
    let password_hash = hash_password(password).unwrap_or_else(|e| panic!("hash: {e:?}"));
    let (org_a, alice, _role_a) = seed_tenant(&pool, "sec-org-a", "alice", &password_hash).await;
    let (org_b, bob, role_b) = seed_tenant(&pool, "sec-org-b", "bob", &password_hash).await;
    println!("seeded org_a={org_a} alice={alice} org_b={org_b} bob={bob}");

    let clock = Arc::new(FixedClock::new(Utc::now()));
    let auth = AuthService::with_clock(pool.clone(), base_config(), clock);

    // --- 1. Cookie flags + CSRF ---------------------------------------------
    let login = auth
        .login(login_input(org_a, "alice", password, "10.0.0.1"))
        .await
        .expect("dang nhap alice");
    let cookie = login.cookie.to_set_cookie_header();
    assert!(cookie.contains("HttpOnly"), "cookie phai HttpOnly: {cookie}");
    assert!(cookie.contains("SameSite=Lax"), "cookie phai SameSite=Lax: {cookie}");
    assert!(cookie.contains("Path=/"), "cookie phai Path=/: {cookie}");
    let secure_cookie = SessionCookie {
        name: "roodle_session".into(),
        value: "opaque".into(),
        max_age_seconds: 60,
        secure: true,
    }
    .to_set_cookie_header();
    assert!(
        secure_cookie.contains("; Secure"),
        "cookie secure phai co co Secure: {secure_cookie}"
    );

    // Thieu CSRF token -> 403.
    let missing = auth
        .authenticate_session_with_csrf(&login.raw_token, None)
        .await
        .expect_err("thieu CSRF phai bi chan");
    assert_eq!(missing.http_status(), 403);
    // Sai CSRF token -> 403.
    let wrong = auth
        .authenticate_session_with_csrf(&login.raw_token, Some("sai-token"))
        .await
        .expect_err("sai CSRF phai bi chan");
    assert_eq!(wrong.http_status(), 403);
    // Dung CSRF token + session -> OK, dung org/actor.
    let ok = auth
        .authenticate_session_with_csrf(&login.raw_token, Some(&login.session.csrf_token))
        .await
        .expect("CSRF dung phai qua");
    assert_eq!(ok.org_id, OrgId::new(org_a));
    assert_eq!(ok.user_id, UserId::new(alice));
    assert!(ok.has_capability(Capability::UserRead));

    // Dang nhap lan 2: session va CSRF token moi (khong co dinh phien).
    let login2 = auth
        .login(login_input(org_a, "alice", password, "10.0.0.1"))
        .await
        .expect("dang nhap lan 2");
    assert_ne!(login.raw_token, login2.raw_token, "moi lan dang nhap phai sinh session moi");
    assert_ne!(
        login.session.csrf_token, login2.session.csrf_token,
        "CSRF token phai khac nhau theo session"
    );
    assert_ne!(login.session.sid_hash, login2.session.sid_hash);

    // --- 2. Brute force: 5 lan sai -> 429 -----------------------------------
    for attempt in 0..5 {
        let err = auth
            .login(login_input(org_a, "alice", "sai-mat-khau", "10.9.9.9"))
            .await
            .expect_err("sai mat khau");
        assert_eq!(err.http_status(), 401, "lan sai {attempt}");
    }
    let limited = auth
        .login(login_input(org_a, "alice", password, "10.9.9.9"))
        .await
        .expect_err("lan thu 6 phai bi gioi han");
    assert_eq!(limited.http_status(), 429, "phai tra 429 khi bi rate limit");
    // IP khac van dang nhap binh thuong (khong khoa toan bo tai khoan).
    auth.login(login_input(org_a, "alice", password, "10.0.0.2"))
        .await
        .expect("IP khac khong bi anh huong");

    // --- 3. API token: hash, scope, revoke, cross-org ------------------------
    let scopes = [Capability::CourseRead];
    let created = auth
        .create_api_token(CreateApiTokenInput {
            org_id: OrgId::new(org_a),
            user_id: UserId::new(alice),
            name: "sec-audit-token",
            scopes: &scopes,
            expires_at: None,
            ip: Some("10.0.0.1".parse().unwrap()),
            user_agent: Some("security-audit-test/1.0"),
        })
        .await
        .expect("tao API token");
    let stored_hash: String =
        sqlx::query_scalar("select token_hash from roodle_api_token where id = $1")
            .bind(created.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_hash, created.token_hash, "DB phai luu hash");
    assert_ne!(stored_hash, created.raw_token, "DB khong duoc luu raw token");

    let principal = auth
        .authenticate_api_token(&created.raw_token)
        .await
        .expect("xac thuc API token");
    assert_eq!(principal.org_id, OrgId::new(org_a));
    assert_eq!(principal.user_id, UserId::new(alice));
    assert!(principal.has_capability(Capability::CourseRead));
    assert!(
        !principal.has_capability(Capability::UserManage),
        "token scope hep khong duoc co user.manage"
    );

    // Token scope gioi han RequestContext: thieu user.read -> 403 du role co.
    let users = UserService::new(pool.clone());
    let token_ctx = ctx(org_a, Some(alice)).with_allowed_capabilities(principal.scopes.clone());
    let denied = users
        .get_user(&token_ctx, UserId::new(alice))
        .await
        .expect_err("token thieu scope phai 403");
    assert_eq!(denied.http_status(), 403);

    // Role co user.read: doc duoc trong org A.
    let full_ctx = ctx(org_a, Some(alice));
    let me = users
        .get_user(&full_ctx, UserId::new(alice))
        .await
        .expect("doc user cung org");
    assert_eq!(me.org_id, OrgId::new(org_a));

    // Revoke dung org khac khong co tac dung.
    auth.revoke_api_token(OrgId::new(org_b), created.id)
        .await
        .expect("revoke idempotent");
    assert!(
        auth.authenticate_api_token(&created.raw_token).await.is_ok(),
        "org khac khong duoc revoke token org A"
    );
    // Revoke dung org -> hieu luc ngay.
    auth.revoke_api_token(OrgId::new(org_a), created.id)
        .await
        .expect("revoke token org A");
    let revoked = auth
        .authenticate_api_token(&created.raw_token)
        .await
        .expect_err("token da revoke phai 401");
    assert_eq!(revoked.http_status(), 401);

    // --- 4. Org isolation ----------------------------------------------------
    let cross = users
        .get_user(&full_ctx, UserId::new(bob))
        .await
        .expect_err("org A khong duoc doc user org B");
    assert_eq!(cross.http_status(), 404, "phai 404 de khong lo ton tai");
    let list = users
        .list_users(&full_ctx, Pagination::new(100, 0).unwrap())
        .await
        .expect("list users org A");
    assert!(
        list.iter().all(|u| u.org_id == OrgId::new(org_a)),
        "list khong duoc lan org B"
    );
    assert!(
        !list.iter().any(|u| u.id == UserId::new(bob)),
        "khong duoc thay bob cua org B"
    );

    let roles = RoleService::new(pool.clone());
    let role_list = roles
        .list_roles(&full_ctx, Pagination::new(100, 0).unwrap())
        .await
        .expect("list roles org A");
    assert!(role_list.iter().all(|r| r.org_id == OrgId::new(org_a)));
    assert!(!role_list.iter().any(|r| r.id == role_b), "khong duoc thay role org B");

    // Gia mao actor org B trong ctx org A -> 403.
    let spoof = ctx(org_a, Some(bob));
    let spoof_err = users
        .get_user(&spoof, UserId::new(alice))
        .await
        .expect_err("actor org B trong ctx org A phai 403");
    assert_eq!(spoof_err.http_status(), 403);

    // --- 5. Audit log khong chua mat khau / raw token ------------------------
    let audit_text: String = sqlx::query_scalar(
        "select coalesce(string_agg(coalesce(before::text, '') || ' ' || coalesce(after::text, ''), ' '), '') \
         from roodle_audit_log",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !audit_text.contains(password),
        "audit log khong duoc chua mat khau"
    );
    assert!(
        !audit_text.contains(&created.raw_token),
        "audit log khong duoc chua raw API token"
    );
    assert!(
        !audit_text.contains(&login.raw_token),
        "audit log khong duoc chua raw session token"
    );
    assert!(
        !audit_text.contains(&login.session.csrf_token),
        "audit log khong duoc chua CSRF token"
    );

    let failed_logins: i64 = sqlx::query_scalar(
        "select count(*) from roodle_audit_log where action = 'auth.login_failed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(failed_logins >= 5, "phai ghi audit login failed: {failed_logins}");

    println!("security_org_isolation: PASS");
}
