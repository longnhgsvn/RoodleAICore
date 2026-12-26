// Test tich hop REST `/api/v1` enrollment (roadmap `enrollment-service-api`,
// P3 order 29).
//
// File nay la nguon chinh; crate `roodle-route-course` nhung qua
// `crates/roodle-route-course/tests/enrollment_api.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-course --test enrollment_api \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung: POST enroll 201 + outbox, POST trung 409 problem+json, list cursor,
// suspend/complete/withdraw state machine (transition sai 409 invalid_transition),
// validate start/end 422, 401/403/404, org isolation.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use roodle_core::{AppError, Capability, OrgId, RequestContext, UserId};
use roodle_course::CourseService;
use roodle_identity::{AuthConfig, AuthService, CreateApiTokenInput};
use roodle_route_course::{
    api_router, AuthContext, AuthFuture, CourseApiState, CourseAuthProvider,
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
                "enrollment_api: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("enrollment_api: using database={db_name}");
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
            let raw_auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(AppError::Unauthorized)?;
            let trimmed = raw_auth.trim();
            if !trimmed.to_ascii_lowercase().starts_with("bearer") {
                return Err(AppError::Unauthorized);
            }
            let token = trimmed[6..].trim();
            let api = self.auth.authenticate_api_token(token).await?;
            let ctx = RequestContext::new(request_id, api.org_id, Some(api.user_id), now)
                .with_allowed_capabilities(api.scopes.clone());
            Ok(AuthContext::new(ctx))
        })
    }
}

fn base_auth_config() -> AuthConfig {
    AuthConfig::new([92u8; 32]).with_cookie_secure(false)
}

struct Fixture {
    org_a: OrgId,
    admin_a_token: String,
    learner_a: UserId,
    learner_token: String,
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

    async fn make_user(pool: &PgPool, org: OrgId, username: &str, role_id: i64) -> UserId {
        let user_id: i64 = sqlx::query_scalar(
            "insert into roodle_user (org_id, username, email, display_name, status) \
             values ($1, $2, $3, $2, 'active') returning id",
        )
        .bind(org.get())
        .bind(username)
        .bind(format!("{username}@lab.test"))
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
            user_agent: Some("enrollment-api-test/1.0"),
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
        "enrollment.read",
        "enrollment.manage",
    ];
    let admin_a_role = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_b_role = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role = make_role(pool, org_a, "student", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_a_role).await;
    let learner_a = make_user(pool, org_a, "learner_a", student_role).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_b_role).await;

    let admin_a_token = token_for(auth, org_a, admin_a, "admin-a").await;
    let learner_token = token_for(auth, org_a, learner_a, "learner-a").await;
    let admin_b_token = token_for(auth, org_b, admin_b, "admin-b").await;

    Fixture {
        org_a,
        admin_a_token,
        learner_a,
        learner_token,
        admin_b_token,
    }
}

async fn call_bearer(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let body = match body {
        Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("oneshot")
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

fn assert_problem(status: StatusCode, body: &Value, ct: &str, expected: u16, code: &str) {
    assert_eq!(status.as_u16(), expected, "status sai, body: {body}");
    assert_eq!(ct, "application/problem+json", "content-type sai: {body}");
    assert_eq!(body["status"], expected, "body: {body}");
    assert_eq!(body["code"], code, "body: {body}");
}

#[tokio::test]
async fn api_enrollment_enroll_duplicate_409_and_state_machine() {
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
    let learner_token = fx.learner_token.as_str();
    let admin_b = fx.admin_b_token.as_str();

    // --- 401 khi khong co credential ---
    let (status, body, ct) =
        read_json(call_bearer(&app, "GET", "/api/v1/courses/1/enrollments", None, None).await).await;
    assert_problem(status, &body, &ct, 401, "unauthorized");

    // --- Tao category + course qua REST ---
    let (status, cat, _) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/categories",
            Some(admin),
            Some(json!({ "name": "Khoa hoc", "slug": "khoa-hoc" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao category: {cat}");
    let cat_id = cat["id"].as_i64().unwrap();
    let (status, course, _) = read_json(
        call_bearer(
            &app,
            "POST",
            "/api/v1/courses",
            Some(admin),
            Some(json!({
                "category_id": cat_id,
                "code": "ENR101",
                "title": "Khoá ghi danh",
                "start_at": "2026-01-01T00:00:00Z",
                "end_at": "2026-06-01T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tao course: {course}");
    let course_id = course["id"].as_i64().unwrap();
    let enroll_uri = format!("/api/v1/courses/{course_id}/enrollments");

    // --- Enroll hop le -> 201 ---
    let (status, e1, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(admin),
            Some(json!({
                "user_id": fx.learner_a.get(),
                "source": "manual",
                "start_at": "2026-01-01T00:00:00Z",
                "end_at": "2026-06-01T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "enroll: {e1}");
    assert_eq!(ct, "application/json");
    assert_eq!(e1["status"], "active");
    assert_eq!(e1["source"], "manual");
    assert_eq!(e1["user_id"], fx.learner_a.get());
    let enrollment_id = e1["id"].as_i64().unwrap();

    // Outbox confirmed da ghi.
    let confirmed: i64 = sqlx::query_scalar(
        "select count(*) from roodle_outbox where event_type = 'enrollment.confirmed' and aggregate_id = $1",
    )
    .bind(enrollment_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(confirmed, 1);
    assert_eq!(e1["id"], json!(enrollment_id));

    // --- Enroll trung -> 409 Conflict problem+json ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(admin),
            Some(json!({ "user_id": fx.learner_a.get(), "source": "manual" })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 409, "conflict");
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_enrollment where course_id = $1 and user_id = $2",
    )
    .bind(course_id)
    .bind(fx.learner_a.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "unique (course_id, user_id) giu 1 dong");

    // --- Validate start/end -> 422 invalid_value ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(admin),
            Some(json!({
                "user_id": fx.learner_a.get() + 1000,
                "start_at": "2026-02-01T00:00:00Z",
                "end_at": "2026-01-01T00:00:00Z"
            })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 422, "invalid_value");

    // --- List cursor ---
    let (status, list, _) =
        read_json(call_bearer(&app, "GET", &format!("{enroll_uri}?limit=1"), Some(admin), None).await)
            .await;
    assert_eq!(status, StatusCode::OK, "list: {list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["limit"], 1);
    assert!(list["next_cursor"].is_null());

    // --- Suspend -> 200, suspend lan nua -> 422 invalid_transition ---
    let suspend_uri = format!("{enroll_uri}/{enrollment_id}/suspend");
    let (status, suspended, _) =
        read_json(call_bearer(&app, "POST", &suspend_uri, Some(admin), None).await).await;
    assert_eq!(status, StatusCode::OK, "suspend: {suspended}");
    assert_eq!(suspended["status"], "suspended");
    let (status, body, ct) =
        read_json(call_bearer(&app, "POST", &suspend_uri, Some(admin), None).await).await;
    assert_problem(status, &body, &ct, 409, "invalid_transition");

    // --- Resume -> active; withdraw -> withdrawn + outbox withdrawn ---
    let resume_uri = format!("{enroll_uri}/{enrollment_id}/resume");
    let (status, resumed, _) =
        read_json(call_bearer(&app, "POST", &resume_uri, Some(admin), None).await).await;
    assert_eq!(status, StatusCode::OK, "resume: {resumed}");
    assert_eq!(resumed["status"], "active");
    let withdraw_uri = format!("{enroll_uri}/{enrollment_id}/withdraw");
    let (status, withdrawn, _) =
        read_json(call_bearer(&app, "POST", &withdraw_uri, Some(admin), None).await).await;
    assert_eq!(status, StatusCode::OK, "withdraw: {withdrawn}");
    assert_eq!(withdrawn["status"], "withdrawn");
    let withdrawn_events: i64 = sqlx::query_scalar(
        "select count(*) from roodle_outbox where event_type = 'enrollment.withdrawn' and aggregate_id = $1",
    )
    .bind(enrollment_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(withdrawn_events, 1);
    let (status, body, ct) =
        read_json(call_bearer(&app, "POST", &withdraw_uri, Some(admin), None).await).await;
    assert_problem(status, &body, &ct, 409, "invalid_transition");

    // Complete tren enrollment khac (active) -> completed + completed_at.
    // Tao learner thu 2 qua DB truc tiep (fixture).
    let learner2: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name, status) \
         values ($1, 'learner_2', 'learner_2@lab.test', 'learner_2', 'active') returning id",
    )
    .bind(fx.org_a.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    // API enroll must reject failing enrollment for nonexistent? learner2 exists now.
    let (status, e2, _) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(admin),
            Some(json!({ "user_id": learner2, "source": "sync" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "enroll learner2: {e2}");
    assert_eq!(e2["source"], "sync");
    let e2_id = e2["id"].as_i64().unwrap();
    let complete_uri = format!("{enroll_uri}/{e2_id}/complete");
    let (status, completed, _) =
        read_json(call_bearer(&app, "POST", &complete_uri, Some(admin), None).await).await;
    assert_eq!(status, StatusCode::OK, "complete: {completed}");
    assert_eq!(completed["status"], "completed");
    assert!(!completed["completed_at"].is_null());

    // --- Phan quyen 403 + org isolation 404 ---
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(learner_token),
            Some(json!({ "user_id": learner2 })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 403, "forbidden");
    let (status, body, ct) =
        read_json(call_bearer(&app, "GET", &enroll_uri, Some(admin_b), None).await).await;
    assert_problem(status, &body, &ct, 404, "not_found");
    let (status, body, ct) = read_json(
        call_bearer(
            &app,
            "POST",
            &enroll_uri,
            Some(admin_b),
            Some(json!({ "user_id": learner2 })),
        )
        .await,
    )
    .await;
    assert_problem(status, &body, &ct, 404, "not_found");

    // --- Id sai dinh dang -> 422 invalid_value ---
    let (status, body, ct) =
        read_json(call_bearer(&app, "POST", &format!("/api/v1/courses/{course_id}/enrollments/abc/suspend"), Some(admin), None).await).await;
    assert_problem(status, &body, &ct, 422, "invalid_value");
}
