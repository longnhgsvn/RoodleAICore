// Test tich hop service + REST API identity (roadmap `identity-service-api`,
// P3 order 27, deliverable `tests/identity_api.rs`).
//
// File nay la nguon chinh; crate `roodle-route-identity` nhung qua
// `crates/roodle-route-identity/tests/identity_api.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-identity --test identity_api \
//   -- --nocapture --test-threads=1
// ```
//
// - Can `ROODLE_DB_TEST_URL` tro DB test sach; khong set thi test in `SKIP` va
//   tra ve (unit/guard van chay).
// - Test reset `schema public` roi chay `roodle_db::migrations::run`
//   (0001+0002+0003).
// - Chi chap nhan DB `roodle_test`, `roodle_test*` hoac ten chua `test`;
//   any database name that does not contain `test` is rejected.
// - Kiem chung: CRUD org/user/role/cohort qua service (validate email/username,
//   hash Argon2id, disable thu hoi session/token, org isolation, phan quyen
//   401/403/404), REST `/api/v1` tra `application/problem+json` cho moi loi,
//   DTO khong lo password_hash, CSRF guard cho cookie session.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, DomainError, OrgId, Pagination, RequestContext, UserId,
};
use roodle_db::migrations;
use roodle_identity::{
    hash_password, verify_password, AssignRoleInput, AuthConfig, AuthService, CohortId,
    CohortService, CreateApiTokenInput, CreateCohortInput, CreateOrgInput, CreateRoleInput,
    CreateUserInput, LoginInput, OrgService, RbacService, RoleArchetype, RoleService, ScopeRef,
    UpdateCohortInput, UpdateOrgInput, UpdateRoleInput, UpdateUserInput, UserService, UserStatus,
};
use roodle_route_identity::{api_router, IdentityApiState};
use serde_json::json;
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
                "identity_api: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("identity_api: using database={db_name}");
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
    migrations::run(pool)
        .await
        .expect("migrator run tren fresh DB phai thanh cong");
}

fn base_auth_config() -> AuthConfig {
    AuthConfig::new([77u8; 32]).with_cookie_secure(false)
}

/// Seed user + gan role mau theo site (fixture bootstrap, khong di qua API).
async fn seed_user_with_role(
    pool: &PgPool,
    org_id: OrgId,
    username: &str,
    password: &str,
    role_shortname: &str,
) -> UserId {
    let password_hash = hash_password(password).expect("hash password");
    let email = format!("{username}@lab.test");
    let user_id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, password_hash, display_name, status) \
         values ($1, $2, $3, $4, $5, 'active') returning id",
    )
    .bind(org_id.get())
    .bind(username)
    .bind(&email)
    .bind(&password_hash)
    .bind(username)
    .fetch_one(pool)
    .await
    .expect("insert user fixture");

    let role_id: i64 =
        sqlx::query_scalar("select id from roodle_role where org_id = $1 and shortname = $2")
            .bind(org_id.get())
            .bind(role_shortname)
            .fetch_one(pool)
            .await
            .expect("tim role mau (phai seed_default_roles truoc)");

    let rbac = RbacService::new(pool.clone());
    rbac.assign_role(AssignRoleInput {
        org_id,
        user_id: UserId::new(user_id),
        role_id,
        scope: ScopeRef::site(),
        granted_by: None,
        expires_at: None,
    })
    .await
    .expect("assign role fixture");

    UserId::new(user_id)
}

async fn create_token(
    auth: &AuthService,
    org_id: OrgId,
    user_id: UserId,
    name: &str,
) -> String {
    auth.create_api_token(CreateApiTokenInput {
        org_id,
        user_id,
        name,
        scopes: Capability::ALL,
        expires_at: None,
        ip: None,
        user_agent: Some("identity-api-test/1.0"),
    })
    .await
    .expect("create api token")
    .raw_token
}

struct TestClock {
    at: Arc<std::sync::Mutex<DateTime<Utc>>>,
}

impl TestClock {
    fn new() -> Self {
        Self {
            at: Arc::new(std::sync::Mutex::new(Utc::now())),
        }
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.at.lock().unwrap()
    }
}

fn ctx_for(org_id: OrgId, user_id: UserId) -> RequestContext {
    let mut ctx = RequestContext::for_actor(org_id, user_id);
    ctx.now = Utc::now();
    ctx
}

// ---------------------------------------------------------------------------
// HTTP test helpers
// ---------------------------------------------------------------------------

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

async fn call_json(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<serde_json::Value>,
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

async fn read_json(response: Response) -> (StatusCode, serde_json::Value, String) {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("doc body");
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value, content_type)
}

fn assert_problem(
    status: StatusCode,
    body: &serde_json::Value,
    content_type: &str,
    expected_status: u16,
    expected_code: &str,
) {
    assert_eq!(
        status.as_u16(),
        expected_status,
        "status sai, body: {body}"
    );
    assert_eq!(
        content_type, "application/problem+json",
        "content-type phai la application/problem+json, body: {body}"
    );
    assert_eq!(body["status"], expected_status, "body: {body}");
    assert_eq!(body["code"], expected_code, "body: {body}");
    assert!(
        body["type"]
            .as_str()
            .is_some_and(|value| value.starts_with("urn:roodle:problem:")),
        "thieu type urn:roodle:problem:*: {body}"
    );
    assert!(
        body["title"].as_str().is_some_and(|value| !value.is_empty()),
        "thieu title: {body}"
    );
    assert!(
        body["instance"].as_str().is_some(),
        "thieu instance: {body}"
    );
}

// ---------------------------------------------------------------------------
// Test service layer (DB)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn service_crud_org_user_role_cohort_with_rbac() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;

    let orgs = OrgService::new(pool.clone());
    let org_a = orgs
        .create_org_system(CreateOrgInput {
            slug: "lab-a".into(),
            name: "Lab A".into(),
            settings: Some(json!({"plan": "core"})),
        })
        .await
        .expect("tao org a");
    let org_b = orgs
        .create_org_system(CreateOrgInput {
            slug: "lab-b".into(),
            name: "Lab B".into(),
            settings: None,
        })
        .await
        .expect("tao org b");
    assert!(matches!(
        orgs.create_org_system(CreateOrgInput {
            slug: "lab-a".into(),
            name: "Trung slug".into(),
            settings: None,
        })
        .await,
        Err(AppError::Conflict { .. })
    ));
    assert!(matches!(
        orgs.create_org_system(CreateOrgInput {
            slug: "BAD SLUG".into(),
            name: "Sai slug".into(),
            settings: None,
        })
        .await,
        Err(AppError::Domain(DomainError::InvalidValue { field: "slug", .. }))
    ));
    assert!(matches!(
        orgs.create_org_system(CreateOrgInput {
            slug: "lab-settings".into(),
            name: "Sai settings".into(),
            settings: Some(json!([1, 2, 3])),
        })
        .await,
        Err(AppError::Domain(DomainError::InvalidValue { field: "settings", .. }))
    ));

    let rbac = RbacService::new(pool.clone());
    rbac.seed_default_roles(org_a.id).await.unwrap();
    rbac.seed_default_roles(org_b.id).await.unwrap();

    let admin_a = seed_user_with_role(&pool, org_a.id, "admin_a", "AdminPass123", "admin").await;
    let ctx_a = ctx_for(org_a.id, admin_a);

    // Org update + org isolation (chi thay org cua minh).
    let renamed = orgs
        .update_org(
            &ctx_a,
            org_a.id,
            UpdateOrgInput {
                name: Some("Lab A2".into()),
                settings: Some(json!({"plan": "core", "lang": "vi"})),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "Lab A2");
    assert_eq!(renamed.settings["lang"], "vi");
    assert!(matches!(
        orgs.get_org(&ctx_a, org_b.id).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        orgs.update_org(
            &ctx_a,
            org_b.id,
            UpdateOrgInput {
                name: Some("Hack".into()),
                ..Default::default()
            }
        )
        .await,
        Err(AppError::NotFound)
    ));
    let visible_orgs = orgs.list_orgs(&ctx_a, Pagination::default()).await.unwrap();
    assert_eq!(visible_orgs.len(), 1);
    assert_eq!(visible_orgs[0].id, org_a.id);

    let users = UserService::new(pool.clone());
    let bob = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "bob".into(),
                email: " Bob@Lab.Test ".into(),
                password: Some("BobPass1234".into()),
                display_name: "Bob".into(),
                locale: None,
                timezone: Some("Asia/Ho_Chi_Minh".into()),
                status: None,
            },
        )
        .await
        .expect("tao bob");
    assert_eq!(bob.email, "bob@lab.test");
    assert_eq!(bob.status, UserStatus::Active);
    assert!(bob.has_password);
    assert_eq!(bob.org_id, org_a.id);
    assert_eq!(bob.locale, "vi");
    assert_eq!(bob.timezone, "Asia/Ho_Chi_Minh");

    // Password duoc hash Argon2id, DB khong luu plaintext.
    let hash: Option<String> = sqlx::query_scalar(
        "select password_hash from roodle_user where org_id = $1 and id = $2",
    )
    .bind(org_a.id.get())
    .bind(bob.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    let hash = hash.expect("password_hash phai co");
    assert!(hash.starts_with("$argon2"), "hash khong phai argon2: {hash}");
    assert!(verify_password("BobPass1234", &hash));
    assert!(!hash.contains("BobPass1234"));

    // Validate + trung unique (khong phan biet hoa thuong).
    let dup_username = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "BOB".into(),
                email: "bob-other@lab.test".into(),
                password: Some("BobPass1234".into()),
                display_name: "Bob 2".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(matches!(dup_username, Err(AppError::Conflict { .. })));
    let dup_email = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "bob2".into(),
                email: "BOB@LAB.TEST".into(),
                password: Some("BobPass1234".into()),
                display_name: "Bob 3".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(matches!(dup_email, Err(AppError::Conflict { .. })));
    let bad_email = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "carol".into(),
                email: "not-an-email".into(),
                password: Some("CarolPass123".into()),
                display_name: "Carol".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(matches!(
        bad_email,
        Err(AppError::Domain(DomainError::InvalidValue { field: "email", .. }))
    ));
    let bad_username = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "bad name".into(),
                email: "bad-name@lab.test".into(),
                password: Some("CarolPass123".into()),
                display_name: "Bad".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(matches!(
        bad_username,
        Err(AppError::Domain(DomainError::InvalidValue { field: "username", .. }))
    ));
    let short_password = users
        .create_user(
            &ctx_a,
            CreateUserInput {
                username: "shortpw".into(),
                email: "shortpw@lab.test".into(),
                password: Some("short".into()),
                display_name: "Short".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(matches!(
        short_password,
        Err(AppError::Domain(DomainError::RuleViolation { rule: "password", .. }))
    ));

    // Update user (mot phan truong) + doi mat khau.
    let updated_bob = users
        .update_user(
            &ctx_a,
            bob.id,
            UpdateUserInput {
                display_name: Some("Bob Updated".into()),
                email: Some("bob2@lab.test".into()),
                new_password: Some("NewBobPass99".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated_bob.display_name, "Bob Updated");
    assert_eq!(updated_bob.email, "bob2@lab.test");
    let hash2: Option<String> = sqlx::query_scalar(
        "select password_hash from roodle_user where org_id = $1 and id = $2",
    )
    .bind(org_a.id.get())
    .bind(bob.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    let hash2 = hash2.unwrap();
    assert!(verify_password("NewBobPass99", &hash2));
    assert!(!verify_password("BobPass1234", &hash2));

    // Org isolation: user org B khong doc/ghi duoc tu ctx org A.
    let bob_b: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name) \
         values ($1, 'bob', 'bob@lab.test', 'Bob B') returning id",
    )
    .bind(org_b.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        users.get_user(&ctx_a, UserId::new(bob_b)).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        users
            .update_user(&ctx_a, UserId::new(bob_b), UpdateUserInput::default())
            .await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        users.disable_user(&ctx_a, UserId::new(bob_b)).await,
        Err(AppError::NotFound)
    ));
    let list_a = users.list_users(&ctx_a, Pagination::default()).await.unwrap();
    assert!(list_a.iter().all(|user| user.org_id == org_a.id));
    assert!(list_a.iter().any(|user| user.id == bob.id));
    assert!(!list_a.iter().any(|user| user.id == UserId::new(bob_b)));

    // Disable: thu hoi session + API token trong cung transaction.
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let login = auth
        .login(LoginInput {
            org_id: org_a.id,
            identifier: "bob2@lab.test",
            password: "NewBobPass99",
            ip: None,
            user_agent: Some("identity-api-test/1.0"),
        })
        .await
        .expect("bob login truoc khi khoa");
    assert!(auth.authenticate_session(&login.raw_token).await.is_ok());
    let bob_token = auth
        .create_api_token(CreateApiTokenInput {
            org_id: org_a.id,
            user_id: bob.id,
            name: "bob-course-read",
            scopes: &[Capability::CourseRead],
            expires_at: None,
            ip: None,
            user_agent: None,
        })
        .await
        .unwrap();
    assert!(auth.authenticate_api_token(&bob_token.raw_token).await.is_ok());

    let disabled = users.disable_user(&ctx_a, bob.id).await.unwrap();
    assert_eq!(disabled.status, UserStatus::Disabled);
    assert!(
        auth.authenticate_session(&login.raw_token).await.is_err(),
        "session bob phai bi huy sau khi disable"
    );
    assert!(
        auth.authenticate_api_token(&bob_token.raw_token).await.is_err(),
        "api token bob phai bi thu hoi sau khi disable"
    );
    let remaining_sessions: i64 = sqlx::query_scalar(
        "select count(*) from roodle_session where org_id = $1 and user_id = $2",
    )
    .bind(org_a.id.get())
    .bind(bob.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_sessions, 0);
    let login_after = auth
        .login(LoginInput {
            org_id: org_a.id,
            identifier: "bob2@lab.test",
            password: "NewBobPass99",
            ip: None,
            user_agent: None,
        })
        .await;
    assert!(matches!(login_after, Err(AppError::Unauthorized)));

    // Phan quyen trong service: an danh 401, teacher 403 khi tao user.
    let anon_ctx = RequestContext::anonymous(org_a.id);
    let anon_create = users
        .create_user(
            &anon_ctx,
            CreateUserInput {
                username: "ghost".into(),
                email: "ghost@lab.test".into(),
                password: None,
                display_name: "Ghost".into(),
                locale: None,
                timezone: None,
                status: None,
            },
        )
        .await;
    assert!(
        matches!(&anon_create, Err(err) if err.http_status() == 401),
        "an danh phai 401, gap: {anon_create:?}"
    );
    let anon_get = users.get_user(&anon_ctx, bob.id).await;
    assert!(
        matches!(&anon_get, Err(err) if err.http_status() == 401),
        "an danh phai 401, gap: {anon_get:?}"
    );

    let teacher_a =
        seed_user_with_role(&pool, org_a.id, "teacher_a", "TeacherPass123", "teacher").await;
    let teacher_ctx = ctx_for(org_a.id, teacher_a);
    assert!(matches!(
        users
            .create_user(
                &teacher_ctx,
                CreateUserInput {
                    username: "nope".into(),
                    email: "nope@lab.test".into(),
                    password: None,
                    display_name: "Nope".into(),
                    locale: None,
                    timezone: None,
                    status: None,
                },
            )
            .await,
        Err(AppError::Forbidden { .. })
    ));
    assert!(users.get_user(&teacher_ctx, bob.id).await.is_ok());

    // Roles: CRUD + rang buoc xoa.
    let roles = RoleService::new(pool.clone());
    let admin_role_a: i64 =
        sqlx::query_scalar("select id from roodle_role where org_id = $1 and shortname = 'admin'")
            .bind(org_a.id.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(matches!(
        roles.delete_role(&ctx_a, admin_role_a).await,
        Err(AppError::Unprocessable { .. })
    ));
    let custom = roles
        .create_role(
            &ctx_a,
            CreateRoleInput {
                shortname: "assistant".into(),
                name: "Tro giang".into(),
                archetype: None,
                capabilities: vec![
                    "course.read".into(),
                    "course.read".into(),
                    "user.read".into(),
                ],
            },
        )
        .await
        .expect("tao role custom");
    assert_eq!(custom.archetype, RoleArchetype::Custom);
    assert_eq!(custom.capabilities, vec!["course.read", "user.read"]);
    assert!(matches!(
        roles
            .create_role(
                &ctx_a,
                CreateRoleInput {
                    shortname: "assistant".into(),
                    name: "Trung shortname".into(),
                    archetype: None,
                    capabilities: vec![],
                },
            )
            .await,
        Err(AppError::Conflict { .. })
    ));
    assert!(matches!(
        roles
            .create_role(
                &ctx_a,
                CreateRoleInput {
                    shortname: "badmin".into(),
                    name: "Sai capability".into(),
                    archetype: None,
                    capabilities: vec!["BAD-CAP".into()],
                },
            )
            .await,
        Err(AppError::Domain(DomainError::InvalidValue { field: "capability", .. }))
    ));
    let updated_role = roles
        .update_role(
            &ctx_a,
            custom.id,
            UpdateRoleInput {
                name: Some("Tro giang 2".into()),
                capabilities: Some(vec!["course.read".into(), "grade.read".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated_role.name, "Tro giang 2");
    assert_eq!(updated_role.capabilities, vec!["course.read", "grade.read"]);
    let all_roles = roles.list_roles(&ctx_a, Pagination::default()).await.unwrap();
    assert_eq!(all_roles.len(), 5);
    assert!(all_roles.iter().all(|role| role.org_id == org_a.id));

    let role_b: i64 = sqlx::query_scalar(
        "insert into roodle_role (org_id, shortname, name, archetype) \
         values ($1, 'custom_b', 'Role B', 'custom') returning id",
    )
    .bind(org_b.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        roles.get_role(&ctx_a, role_b).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        roles.delete_role(&ctx_a, role_b).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        roles.update_role(&ctx_a, role_b, UpdateRoleInput::default()).await,
        Err(AppError::NotFound)
    ));

    roles.delete_role(&ctx_a, custom.id).await.unwrap();
    assert!(matches!(
        roles.get_role(&ctx_a, custom.id).await,
        Err(AppError::NotFound)
    ));

    // Role dang duoc gan -> Conflict khi xoa.
    let assigned_role = roles
        .create_role(
            &ctx_a,
            CreateRoleInput {
                shortname: "assistant2".into(),
                name: "Tro giang 3".into(),
                archetype: None,
                capabilities: vec!["course.read".into()],
            },
        )
        .await
        .unwrap();
    rbac.assign_role(AssignRoleInput {
        org_id: org_a.id,
        user_id: teacher_a,
        role_id: assigned_role.id,
        scope: ScopeRef::site(),
        granted_by: Some(admin_a),
        expires_at: None,
    })
    .await
    .unwrap();
    assert!(matches!(
        roles.delete_role(&ctx_a, assigned_role.id).await,
        Err(AppError::Conflict { .. })
    ));

    // Cohorts: CRUD + thanh vien + org isolation.
    let cohorts = CohortService::new(pool.clone());
    let cohort = cohorts
        .create_cohort(
            &ctx_a,
            CreateCohortInput {
                name: "K2026".into(),
                code: Some("k2026".into()),
                description: Some("Khoa 2026".into()),
                visible: None,
            },
        )
        .await
        .expect("tao cohort");
    assert_eq!(cohort.member_count, 0);
    assert!(cohort.visible);
    assert!(matches!(
        cohorts
            .create_cohort(
                &ctx_a,
                CreateCohortInput {
                    name: "k2026".into(),
                    code: None,
                    description: None,
                    visible: None,
                },
            )
            .await,
        Err(AppError::Conflict { .. })
    ));
    assert!(matches!(
        cohorts
            .create_cohort(
                &ctx_a,
                CreateCohortInput {
                    name: "Khac".into(),
                    code: Some("K2026".into()),
                    description: None,
                    visible: None,
                },
            )
            .await,
        Err(AppError::Conflict { .. })
    ));
    assert!(cohorts
        .add_member(&ctx_a, cohort.id, teacher_a)
        .await
        .unwrap());
    assert!(
        !cohorts
            .add_member(&ctx_a, cohort.id, teacher_a)
            .await
            .unwrap(),
        "them thanh vien phai idempotent"
    );
    let members = cohorts
        .list_members(&ctx_a, cohort.id, Pagination::default())
        .await
        .unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, teacher_a);
    assert_eq!(
        cohorts.get_cohort(&ctx_a, cohort.id).await.unwrap().member_count,
        1
    );
    assert!(matches!(
        cohorts
            .add_member(&ctx_a, cohort.id, UserId::new(bob_b))
            .await,
        Err(AppError::NotFound)
    ));

    let updated_cohort = cohorts
        .update_cohort(
            &ctx_a,
            cohort.id,
            UpdateCohortInput {
                name: Some("K2026A".into()),
                visible: Some(false),
                code: None,
                description: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(updated_cohort.name, "K2026A");
    assert!(!updated_cohort.visible);
    assert_eq!(updated_cohort.code.as_deref(), Some("k2026"));
    assert_eq!(updated_cohort.member_count, 1);

    let cohort_b: i64 = sqlx::query_scalar(
        "insert into roodle_cohort (org_id, name) values ($1, 'B cohort') returning id",
    )
    .bind(org_b.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        cohorts.get_cohort(&ctx_a, CohortId::new(cohort_b)).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        cohorts
            .remove_member(&ctx_a, CohortId::new(cohort_b), teacher_a)
            .await,
        Err(AppError::NotFound)
    ));

    assert!(cohorts
        .remove_member(&ctx_a, cohort.id, teacher_a)
        .await
        .unwrap());
    assert!(!cohorts
        .remove_member(&ctx_a, cohort.id, teacher_a)
        .await
        .unwrap());
    cohorts.delete_cohort(&ctx_a, cohort.id).await.unwrap();
    assert!(matches!(
        cohorts.get_cohort(&ctx_a, cohort.id).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        cohorts.delete_cohort(&ctx_a, cohort.id).await,
        Err(AppError::NotFound)
    ));

    // Teacher khong co user.manage -> khong tao duoc cohort/role.
    assert!(matches!(
        cohorts
            .create_cohort(
                &teacher_ctx,
                CreateCohortInput {
                    name: "TeacherCohort".into(),
                    code: None,
                    description: None,
                    visible: None,
                },
            )
            .await,
        Err(AppError::Forbidden { .. })
    ));
    assert!(matches!(
        roles
            .create_role(
                &teacher_ctx,
                CreateRoleInput {
                    shortname: "t_role".into(),
                    name: "T".into(),
                    archetype: None,
                    capabilities: vec![],
                },
            )
            .await,
        Err(AppError::Forbidden { .. })
    ));

    // Clock rieng van hoat dong (service nhan Clock de test tat dinh).
    let clock = Arc::new(TestClock::new());
    let user_service = UserService::with_clock(pool.clone(), clock);
    let _ctx_clock = &user_service.clock().now();
    let _ = ctx_for(org_a.id, admin_a);

    println!(
        "identity_api: service CRUD org/user/role/cohort + phan quyen PASS \
         (org_a={} org_b={} bob={})",
        org_a.id.get(),
        org_b.id.get(),
        bob.id.get()
    );
}

// ---------------------------------------------------------------------------
// Test REST API end-to-end (+ problem+json + CSRF + tenant isolation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_identity_end_to_end_problem_json() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;

    let orgs = OrgService::new(pool.clone());
    let org_a = orgs
        .create_org_system(CreateOrgInput {
            slug: "api-a".into(),
            name: "API A".into(),
            settings: None,
        })
        .await
        .unwrap();
    let org_b = orgs
        .create_org_system(CreateOrgInput {
            slug: "api-b".into(),
            name: "API B".into(),
            settings: None,
        })
        .await
        .unwrap();
    let rbac = RbacService::new(pool.clone());
    rbac.seed_default_roles(org_a.id).await.unwrap();
    rbac.seed_default_roles(org_b.id).await.unwrap();

    let admin_a = seed_user_with_role(&pool, org_a.id, "admin_a", "AdminPass123", "admin").await;
    let teacher_a =
        seed_user_with_role(&pool, org_a.id, "teacher_a", "TeacherPass123", "teacher").await;
    let admin_b = seed_user_with_role(&pool, org_b.id, "admin_b", "AdminPass123", "admin").await;

    let auth = AuthService::new(pool.clone(), base_auth_config());
    let admin_a_token = create_token(&auth, org_a.id, admin_a, "admin-a").await;
    let teacher_a_token = create_token(&auth, org_a.id, teacher_a, "teacher-a").await;
    let admin_b_token = create_token(&auth, org_b.id, admin_b, "admin-b").await;

    let state = IdentityApiState::new(
        auth.clone(),
        UserService::new(pool.clone()),
        orgs.clone(),
        RoleService::new(pool.clone()),
        CohortService::new(pool.clone()),
    );
    let app = api_router(state);

    // 1. An danh -> 401 problem+json.
    let response = call_json(&app, "GET", "/api/v1/users", None, None).await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 401, "unauthorized");
    assert_eq!(body["instance"], "/api/v1/users");

    // 2. Teacher thieu user.manage -> 403 problem+json.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/users",
        Some(&teacher_a_token),
        Some(json!({
            "username": "evil",
            "email": "evil@lab.test",
            "display_name": "Evil"
        })),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 403, "forbidden");
    assert_eq!(body["instance"], "/api/v1/users");

    // 3. Admin tao user -> 201, DTO khong lo password_hash/password.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/users",
        Some(&admin_a_token),
        Some(json!({
            "username": "carol",
            "email": "Carol@Lab.Test",
            "password": "CarolPass123",
            "display_name": "Carol"
        })),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert!(ct.starts_with("application/json"), "ct: {ct}");
    assert_eq!(body["username"], "carol");
    assert_eq!(body["email"], "carol@lab.test");
    assert_eq!(body["status"], "active");
    assert_eq!(body["has_password"], true);
    assert_eq!(body["org_id"], org_a.id.get());
    assert!(body.get("password_hash").is_none());
    assert!(body.get("password").is_none());
    assert!(!body.to_string().contains("argon2"));
    let carol_id = body["id"].as_i64().expect("id carol");
    assert!(carol_id > 0);

    // 4. JSON sai cu phap -> 400 problem+json (khong phai text cua axum).
    let response = call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/api/v1/users",
            bearer: Some(&admin_a_token),
            cookie: None,
            csrf: None,
            body: Some(b"{not json"),
        },
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 400, "bad_request");

    // 5. Email sai -> 422 problem+json kem errors[] theo truong.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/users",
        Some(&admin_a_token),
        Some(json!({
            "username": "dave",
            "email": "bad-email",
            "display_name": "Dave"
        })),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 422, "invalid_value");
    assert_eq!(body["errors"][0]["field"], "email");

    // 6. Trung username -> 409 problem+json.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/users",
        Some(&admin_a_token),
        Some(json!({
            "username": "carol",
            "email": "carol2@lab.test",
            "display_name": "Carol 2"
        })),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 409, "conflict");

    // 7. PATCH user -> 200 (doi display_name + mat khau), GET lai thay ket qua.
    let uri = format!("/api/v1/users/{carol_id}");
    let response = call_json(
        &app,
        "PATCH",
        &uri,
        Some(&admin_a_token),
        Some(json!({"display_name": "Carol 2", "new_password": "CarolPass999"})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["display_name"], "Carol 2");
    assert_eq!(body["email"], "carol@lab.test");
    let response = call_json(&app, "GET", &uri, Some(&admin_a_token), None).await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["display_name"], "Carol 2");

    // 8. Org B tao user qua API; org A khong doc/disable duoc (404), list khong lo.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/users",
        Some(&admin_b_token),
        Some(json!({
            "username": "erin",
            "email": "erin@lab.test",
            "display_name": "Erin"
        })),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let erin_id = body["id"].as_i64().unwrap();

    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/users/{erin_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    let response = call_json(
        &app,
        "POST",
        &format!("/api/v1/users/{erin_id}/disable"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    let response = call_json(&app, "GET", "/api/v1/users?limit=5", Some(&admin_a_token), None).await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pagination"]["limit"], 5);
    let items = body["items"].as_array().expect("items array");
    assert!(!items.is_empty());
    assert!(items.iter().all(|item| item["org_id"] == org_a.id.get()));
    assert!(!items.iter().any(|item| item["id"] == erin_id));

    // 9. Disable carol -> 200 status disabled.
    let response = call_json(
        &app,
        "POST",
        &format!("/api/v1/users/{carol_id}/disable"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"], "disabled");

    // 10. Path/query sai dinh dang -> 422/400 problem+json.
    let response = call_json(&app, "GET", "/api/v1/users/0", Some(&admin_a_token), None).await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 422, "invalid_value");
    let response = call_json(&app, "GET", "/api/v1/users/abc", Some(&admin_a_token), None).await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 422, "invalid_value");
    let response = call_json(
        &app,
        "GET",
        "/api/v1/users?limit=abc",
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 400, "bad_request");

    // 11. Route khong ton tai -> 404 problem+json.
    let response = call_json(&app, "GET", "/api/v1/khong-co", Some(&admin_a_token), None).await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");
    assert_eq!(body["instance"], "/api/v1/khong-co");

    // 12. Roles CRUD qua API.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/roles",
        Some(&admin_a_token),
        Some(json!({
            "shortname": "assistant",
            "name": "Tro giang",
            "capabilities": ["course.read", "grade.read"]
        })),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["shortname"], "assistant");
    assert_eq!(body["archetype"], "custom");
    assert_eq!(body["capabilities"], json!(["course.read", "grade.read"]));
    let role_id = body["id"].as_i64().unwrap();

    let response = call_json(&app, "GET", "/api/v1/roles?limit=10", Some(&admin_a_token), None).await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|role| role["id"] == role_id));
    assert!(body["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|role| role["org_id"] == org_a.id.get()));

    let response = call_json(
        &app,
        "PATCH",
        &format!("/api/v1/roles/{role_id}"),
        Some(&admin_a_token),
        Some(json!({"name": "Tro giang 2", "capabilities": ["course.read"]})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "Tro giang 2");
    assert_eq!(body["capabilities"], json!(["course.read"]));

    let response = call_json(
        &app,
        "DELETE",
        &format!("/api/v1/roles/{role_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/roles/{role_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // Xoa role mau -> 422 problem+json.
    let admin_role_a: i64 =
        sqlx::query_scalar("select id from roodle_role where org_id = $1 and shortname = 'admin'")
            .bind(org_a.id.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    let response = call_json(
        &app,
        "DELETE",
        &format!("/api/v1/roles/{admin_role_a}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 422, "unprocessable");

    // 13. Orgs: chi thay org minh, sua duoc org minh, tao org moi, org khac 404.
    let response = call_json(&app, "GET", "/api/v1/orgs", Some(&admin_a_token), None).await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["id"], org_a.id.get());

    let response = call_json(
        &app,
        "PATCH",
        &format!("/api/v1/orgs/{}", org_a.id.get()),
        Some(&admin_a_token),
        Some(json!({"name": "API A2", "settings": {"theme": "light"}})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "API A2");
    assert_eq!(body["settings"]["theme"], "light");

    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/orgs/{}", org_b.id.get()),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    let response = call_json(
        &app,
        "POST",
        "/api/v1/orgs",
        Some(&admin_a_token),
        Some(json!({"slug": "api-c", "name": "API C", "settings": {"k": 1}})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["slug"], "api-c");
    let response = call_json(
        &app,
        "POST",
        "/api/v1/orgs",
        Some(&admin_a_token),
        Some(json!({"slug": "api-d", "name": "API D", "settings": [1, 2]})),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 422, "invalid_value");

    // 14. Cohorts CRUD + thanh vien qua API.
    let response = call_json(
        &app,
        "POST",
        "/api/v1/cohorts",
        Some(&admin_a_token),
        Some(json!({"name": "K2026", "code": "k2026", "description": "Khoa 2026"})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["name"], "K2026");
    assert_eq!(body["member_count"], 0);
    let cohort_id = body["id"].as_i64().unwrap();

    let response = call_json(
        &app,
        "PATCH",
        &format!("/api/v1/cohorts/{cohort_id}"),
        Some(&admin_a_token),
        Some(json!({"name": "K2026A", "visible": false})),
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "K2026A");
    assert_eq!(body["visible"], false);

    let response = call_json(
        &app,
        "POST",
        &format!("/api/v1/cohorts/{cohort_id}/members"),
        Some(&admin_a_token),
        Some(json!({"user_id": teacher_a.get()})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/cohorts/{cohort_id}/members"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["id"], teacher_a.get());
    assert!(body["items"][0].get("password_hash").is_none());

    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/cohorts/{cohort_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["member_count"], 1);

    let response = call_json(
        &app,
        "DELETE",
        &format!("/api/v1/cohorts/{cohort_id}/members/{}", teacher_a.get()),
        Some(&admin_a_token),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/missing-{cohort_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    let response = call_json(
        &app,
        "DELETE",
        &format!("/api/v1/cohorts/{cohort_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/cohorts/{cohort_id}"),
        Some(&admin_a_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // Org B khong thay cohort cua org A.
    let response = call_json(
        &app,
        "GET",
        &format!("/api/v1/cohorts/{cohort_id}"),
        Some(&admin_b_token),
        None,
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // 15. CSRF guard: cookie session mutation thieu X-CSRF-Token -> 403 problem+json,
    // co token -> thanh cong.
    let login = auth
        .login(LoginInput {
            org_id: org_a.id,
            identifier: "admin_a",
            password: "AdminPass123",
            ip: None,
            user_agent: Some("identity-api-test/1.0"),
        })
        .await
        .expect("admin cookie login");
    let cookie = format!("roodle_session={}", login.raw_token);
    let payload = serde_json::to_vec(&json!({"name": "CookieCohort"})).unwrap();
    let response = call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/api/v1/cohorts",
            bearer: None,
            cookie: Some(&cookie),
            csrf: None,
            body: Some(&payload),
        },
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 403, "forbidden");

    let response = call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/api/v1/cohorts",
            bearer: None,
            cookie: Some(&cookie),
            csrf: Some(&login.session.csrf_token),
            body: Some(&payload),
        },
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["name"], "CookieCohort");

    // 16. API token scope: token chi user.read duoc doc users, khong duoc tao role
    // (403 problem+json) du admin_a co role admin.
    let scoped_token = auth
        .create_api_token(CreateApiTokenInput {
            org_id: org_a.id,
            user_id: admin_a,
            name: "admin-user-read-only",
            scopes: &[Capability::UserRead],
            expires_at: None,
            ip: None,
            user_agent: Some("identity-api-test/1.0"),
        })
        .await
        .expect("create scoped token")
        .raw_token;
    let response = call_json(
        &app,
        "GET",
        "/api/v1/users?limit=5",
        Some(&scoped_token),
        None,
    )
    .await;
    let (status, body, _) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "token user.read doc users: {body}");
    let response = call_json(
        &app,
        "POST",
        "/api/v1/roles",
        Some(&scoped_token),
        Some(json!({ "shortname": "scoped_role", "name": "Scoped Role" })),
    )
    .await;
    let (status, body, ct) = read_json(response).await;
    assert_problem(status, &body, &ct, 403, "forbidden");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|value| value.contains("scope") || value.contains("role.manage")),
        "detail phai neu thieu scope: {body}"
    );

    println!(
        "identity_api: REST /api/v1 users/roles/orgs/cohorts + problem+json + CSRF + tenant PASS \
         (org_a={} org_b={})",
        org_a.id.get(),
        org_b.id.get()
    );
}

#[test]
fn auth_login_logout_session_cookie_csrf() {
    // Test độc lập: đăng nhập qua REST tạo session cookie, mutation cookie cần
    // X-CSRF-Token, logout thu hồi session.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let Some(pool) = connect_test_db().await else {
            return;
        };
        fresh_schema(&pool).await;
        let orgs = OrgService::new(pool.clone());
        let org = orgs
            .create_org_system(CreateOrgInput {
                slug: "auth-api".into(),
                name: "Auth API".into(),
                settings: None,
            })
            .await
            .unwrap();
        let rbac = RbacService::new(pool.clone());
        rbac.seed_default_roles(org.id).await.unwrap();
        let admin = seed_user_with_role(&pool, org.id, "admin_auth", "AdminPass123", "admin").await;
        let _ = admin;

        let auth = AuthService::new(pool.clone(), base_auth_config());
        let state = IdentityApiState::new(
            auth.clone(),
            UserService::new(pool.clone()),
            orgs.clone(),
            RoleService::new(pool.clone()),
            CohortService::new(pool.clone()),
        );
        let app = api_router(state);

        // 1) Sai mật khẩu -> 401 problem+json.
        let bad_body = json!({
            "org_id": org.id.get(),
            "identifier": "admin_auth",
            "password": "sai-mat-khau"
        });
        let response = call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/auth/login",
                bearer: None,
                cookie: None,
                csrf: None,
                body: Some(serde_json::to_string(&bad_body).unwrap().as_bytes()),
            },
        )
        .await;
        let (status, body, ct) = read_json(response).await;
        assert_problem(status, &body, &ct, 401, "unauthorized");

        // 2) Đăng nhập đúng -> 200 + Set-Cookie + csrf_token.
        let good_body = json!({
            "org_id": org.id.get(),
            "identifier": "admin_auth",
            "password": "AdminPass123"
        });
        let response = call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/auth/login",
                bearer: None,
                cookie: None,
                csrf: None,
                body: Some(serde_json::to_string(&good_body).unwrap().as_bytes()),
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let set_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .expect("phai co Set-Cookie")
            .to_string();
        assert!(set_cookie.starts_with("roodle_session="), "set-cookie: {set_cookie}");
        let (status, body, _ct) = read_json(response).await;
        assert_eq!(status, StatusCode::OK);
        let csrf = body["csrf_token"].as_str().expect("csrf_token").to_string();
        assert_eq!(body["username"], "admin_auth");
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        // 3) Session cookie đọc users -> 200.
        let response = call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/api/v1/users",
                bearer: None,
                cookie: Some(&cookie_pair),
                csrf: None,
                body: None,
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // 4) Mutation cookie thiếu CSRF -> 403 problem+json.
        let new_role = json!({"shortname": "csrf_role", "name": "CSRF Role"});
        let role_bytes = serde_json::to_vec(&new_role).unwrap();
        let response = call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/roles",
                bearer: None,
                cookie: Some(&cookie_pair),
                csrf: None,
                body: Some(&role_bytes),
            },
        )
        .await;
        let (status, body, ct) = read_json(response).await;
        assert_problem(status, &body, &ct, 403, "forbidden");

        // 5) Mutation cookie có CSRF -> 201.
        let response = call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/roles",
                bearer: None,
                cookie: Some(&cookie_pair),
                csrf: Some(&csrf),
                body: Some(&role_bytes),
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);

        // 6) Logout -> 204 + xóa cookie; session cũ hết hiệu lực.
        let response = call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/auth/logout",
                bearer: None,
                cookie: Some(&cookie_pair),
                csrf: Some(&csrf),
                body: None,
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = call(
            &app,
            CallOptions {
                method: "GET",
                uri: "/api/v1/users",
                bearer: None,
                cookie: Some(&cookie_pair),
                csrf: None,
                body: None,
            },
        )
        .await;
        let (status, body, ct) = read_json(response).await;
        assert_problem(status, &body, &ct, 401, "unauthorized");

        println!("identity_api: auth login/logout + cookie session + CSRF PASS");
    });
}
