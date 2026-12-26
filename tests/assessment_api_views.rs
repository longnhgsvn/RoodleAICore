// Test tich hop API REST + Askama reference views cho mien danh gia (roadmap
// `assessment-api-views`, P4 order 41).
//
// File nay la nguon chinh; crate `roodle-route-assessment` nhung qua
// `crates/roodle-route-assessment/tests/assessment_api_views.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-assessment --test assessment_api_views \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - REST /api/v1/assignments, /gradebook, /attendance, /quizzes: CRUD + state
//   machine qua service that; problem+json 401/403/404/409/422; org isolation.
// - CSRF: mutation cookie session thieu X-CSRF-Token -> 403; dung -> 201.
// - SSR Askama: trang assignment, gradebook, attendance, quiz, attempt tra
//   200 HTML; form co `_csrf`; POST thieu/sai CSRF -> 403; dung -> 303; RBAC
//   (student khong ghi diem) va org khac -> 404 HTML.
// - OpenAPI cua mien danh gia co du path chinh va property snake_case.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::{DateTime, Utc};
use roodle_assessment::{
    AssignmentService, BankVisibility, CreateBankInput, CreateGradeCategoryInput,
    CreateGradeItemInput, CreateQuestionInput, GradebookService, QuestionBankService,
    QuizService,
};
use roodle_core::{AppError, Capability, OrgId, RequestContext, UserId};
use roodle_identity::{AuthConfig, AuthService, CreateApiTokenInput};
use roodle_route_assessment::{
    api_router, pages_router, AssessmentApiState, AssessmentAuthProvider, AuthContext, AuthFuture,
};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "assessment_api_views: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(12)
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
    println!("assessment_api_views: using database={db_name}");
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

/// Provider xac thuc that cho test: dung `AuthService` (Bearer API token hoac
/// cookie session), giong composition root `roodle-server`.
#[derive(Clone)]
struct TestAuthProvider {
    auth: AuthService,
}

impl AssessmentAuthProvider for TestAuthProvider {
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, _method: &'a Method) -> AuthFuture<'a> {
        Box::pin(async move {
            let now = Utc::now();
            let request_id = headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
                .unwrap_or_else(Uuid::new_v4);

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
    AuthConfig::new([93u8; 32]).with_cookie_secure(false)
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    student_a: UserId,
    student_b: UserId,
    course_a: i64,
    assignment_activity_a: i64,
    quiz_activity_a: i64,
    question_a: i64,
    admin_a_token: String,
    student_a_token: String,
    admin_b_token: String,
    admin_a_cookie: String,
    admin_a_csrf: String,
    student_a_cookie: String,
    student_a_csrf: String,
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
            user_agent: Some("assessment-api-views-test/1.0"),
        })
        .await
        .expect("create token")
        .raw_token
    }

    async fn session_for(
        auth: &AuthService,
        org: OrgId,
        identifier: &str,
        password: &str,
    ) -> (String, String) {
        let login = auth
            .login(roodle_identity::LoginInput {
                org_id: org,
                identifier,
                password,
                ip: None,
                user_agent: Some("assessment-api-views-test/1.0"),
            })
            .await
            .expect("login");
        let cookie = format!("{}={}", auth.config().cookie_name, login.raw_token);
        (cookie, login.session.csrf_token)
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

    async fn make_activity(pool: &PgPool, org: OrgId, course: i64, kind: &str, title: &str) -> i64 {
        sqlx::query_scalar(
            "insert into roodle_activity \
               (org_id, course_id, kind, title, visible, status, completion_mode) \
             values ($1, $2, $3, $4, true, 'published', 'manual') returning id",
        )
        .bind(org.get())
        .bind(course)
        .bind(kind)
        .bind(title)
        .fetch_one(pool)
        .await
        .expect("insert activity")
    }

    async fn enroll(pool: &PgPool, org: OrgId, course: i64, user: UserId) {
        sqlx::query(
            "insert into roodle_enrollment (org_id, course_id, user_id, status, source) \
             values ($1, $2, $3, 'active', 'manual')",
        )
        .bind(org.get())
        .bind(course)
        .bind(user.get())
        .execute(pool)
        .await
        .expect("insert enrollment");
    }

    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;

    let admin_caps = [
        "course.read",
        "content.read",
        "content.manage",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
    ];
    let student_caps = ["course.read", "assessment.read", "grade.read"];
    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role_a = make_role(pool, org_a, "student", &student_caps).await;

    let admin_a = make_user(pool, org_a, "admin_a", Some("matkhau-lab-1"), admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", None, admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", Some("matkhau-lab-2"), student_role_a).await;
    let student_b = make_user(pool, org_a, "student_b", None, student_role_a).await;

    let admin_a_token = token_for(auth, org_a, admin_a, "admin-a").await;
    let student_a_token = token_for(auth, org_a, student_a, "student-a").await;
    let admin_b_token = token_for(auth, org_b, admin_b, "admin-b").await;
    let (admin_a_cookie, admin_a_csrf) =
        session_for(auth, org_a, "admin_a", "matkhau-lab-1").await;
    let (student_a_cookie, student_a_csrf) =
        session_for(auth, org_a, "student_a", "matkhau-lab-2").await;

    let course_a = make_course(pool, org_a, "cntt", "CS101", "Nhap mon CNTT").await;
    enroll(pool, org_a, course_a, student_a).await;
    enroll(pool, org_a, course_a, student_b).await;

    let assignment_activity_a =
        make_activity(pool, org_a, course_a, "assignment", "Bai tap 1").await;
    let quiz_activity_a = make_activity(pool, org_a, course_a, "quiz", "Quiz 1").await;

    // Ngan hang + cau hoi qua service that.
    let at: DateTime<Utc> = Utc::now();
    let admin_ctx = RequestContext::new(Uuid::new_v4(), org_a, Some(admin_a), at);
    let qbank = QuestionBankService::new(pool.clone());
    let bank = qbank
        .create_bank(
            &admin_ctx,
            CreateBankInput {
                course_id: Some(roodle_core::CourseId::new(course_a)),
                name: "Ngan hang quiz".to_string(),
                visibility: BankVisibility::Course,
            },
        )
        .await
        .expect("create bank");
    let question = qbank
        .create_question(
            &admin_ctx,
            CreateQuestionInput {
                bank_id: bank.id,
                qtype: "multichoice".to_string(),
                name: "Cau 1".to_string(),
                payload: json!({
                    "prompt": "Chon dap an dung",
                    "choices": [
                        {"id": "a", "text": "Dap an A", "correct": true},
                        {"id": "b", "text": "Dap an B", "correct": false}
                    ],
                    "single": true
                }),
                schema_version: None,
                status: None,
            },
        )
        .await
        .expect("create question");

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        student_b,
        course_a,
        assignment_activity_a,
        quiz_activity_a,
        question_a: question.id,
        admin_a_token,
        student_a_token,
        admin_b_token,
        admin_a_cookie,
        admin_a_csrf,
        student_a_cookie,
        student_a_csrf,
    }
}

struct CallOptions<'a> {
    method: &'a str,
    uri: &'a str,
    bearer: Option<&'a str>,
    cookie: Option<&'a str>,
    csrf_header: Option<&'a str>,
    form: Option<&'a str>,
    json: Option<&'a Value>,
}

impl<'a> Default for CallOptions<'a> {
    fn default() -> Self {
        Self {
            method: "GET",
            uri: "/",
            bearer: None,
            cookie: None,
            csrf_header: None,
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
    if let Some(csrf) = opts.csrf_header {
        builder = builder.header("x-csrf-token", csrf);
    }
    let body = if let Some(json) = opts.json {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(json).expect("json"))
    } else if let Some(form) = opts.form {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        Body::from(form.to_string())
    } else {
        Body::empty()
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

async fn read_json(reply: Response) -> (StatusCode, String, Value) {
    let reply = read(reply).await;
    let value: Value = serde_json::from_str(&reply.body)
        .unwrap_or_else(|_| panic!("khong parse duoc JSON: {}", reply.body));
    (reply.status, reply.content_type, value)
}

fn assert_html(reply: &Reply) {
    assert!(
        reply.content_type.starts_with("text/html"),
        "content-type phai text/html, got '{}'",
        reply.content_type
    );
}

#[tokio::test]
async fn api_assessment_end_to_end() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;

    let state = AssessmentApiState::new(
        TestAuthProvider { auth: auth.clone() },
        AssignmentService::new(pool.clone()),
    );
    let app = api_router(state);
    let admin = fx.admin_a_token.as_str();
    let student = fx.student_a_token.as_str();
    let other_org = fx.admin_b_token.as_str();
    let cookie = fx.admin_a_cookie.as_str();
    let csrf = fx.admin_a_csrf.as_str();

    // --- 401 problem+json khi khong co credential ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/assignments/{}", fx.assignment_activity_a),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // --- Assignment: admin tao cau hinh ---
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/assignments",
                bearer: Some(admin),
                json: Some(&json!({
                    "activity_id": fx.assignment_activity_a,
                    "max_attempts": 3,
                    "submission_types": ["online_text"]
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["activity_id"], json!(fx.assignment_activity_a));
    assert_eq!(body["max_attempts"], json!(3));

    // GET assignment
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/assignments/{}", fx.assignment_activity_a),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["activity_id"], json!(fx.assignment_activity_a));

    // Org khac -> 404
    let (status, _, _) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/assignments/{}", fx.assignment_activity_a),
                bearer: Some(other_org),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Student khong co assessment.manage -> 403 khi tao assignment
    let (status, _, _) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/assignments",
                bearer: Some(student),
                json: Some(&json!({
                    "activity_id": fx.assignment_activity_a,
                    "max_attempts": 1,
                    "submission_types": ["online_text"]
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Student nop bai
    let (status, _, submission) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/api/v1/assignments/{}/submit",
                    fx.assignment_activity_a
                ),
                bearer: Some(student),
                json: Some(&json!({"text_content": "Bai lam cua em"})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{submission}");
    let submission_id = submission["id"].as_i64().expect("submission id");
    assert_eq!(submission["status"], json!("submitted"));

    // Admin cham bai
    let (status, _, graded) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/assignments/submissions/{submission_id}/grade"),
                bearer: Some(admin),
                json: Some(&json!({"grade": 8.5, "feedback": "Tot"})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{graded}");
    assert_eq!(graded["status"], json!("graded"));
    assert_eq!(graded["grade"], json!(8.5));

    // --- Gradebook ---
    let (status, _, category) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/courses/{}/categories", fx.course_a),
                bearer: Some(admin),
                json: Some(&json!({
                    "name": "Giua ky",
                    "weight": "100",
                    "aggregation": "sum"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{category}");
    let category_id = category["id"].as_i64().expect("category id");

    let (status, _, item) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/courses/{}/items", fx.course_a),
                bearer: Some(admin),
                json: Some(&json!({
                    "category_id": category_id,
                    "name": "Bai tap 1",
                    "grade_type": "value",
                    "max_points": "10",
                    "weight": "100"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    let item_id = item["id"].as_i64().expect("item id");

    let (status, _, grade) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/items/{item_id}/grades"),
                bearer: Some(admin),
                json: Some(&json!({"user_id": fx.student_a.get(), "score": "8"})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grade}");
    assert_eq!(
        grade["raw_score"].as_str().and_then(|v| v.parse::<f64>().ok()),
        Some(8.0),
        "{grade}"
    );
    let grade_id = grade["id"].as_i64().expect("grade id");

    // Sua diem voi version lech -> 409 problem+json
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/items/{item_id}/grades"),
                bearer: Some(admin),
                json: Some(&json!({
                    "user_id": fx.student_a.get(),
                    "expected_version": 99,
                    "score": "9"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // Lich su diem
    let (status, _, history) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/gradebook/grades/{grade_id}/history"),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert!(history.as_array().map(|a| !a.is_empty()).unwrap_or(false));

    // Teacher thay 2 hoc vien; student chi thay chinh minh
    let (status, _, teacher_view) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/gradebook/courses/{}", fx.course_a),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{teacher_view}");
    assert_eq!(teacher_view["audience"], json!("teacher"));
    assert_eq!(teacher_view["rows"].as_array().map(|a| a.len()), Some(2));

    let (status, _, student_view) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/gradebook/courses/{}", fx.course_a),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{student_view}");
    assert_eq!(student_view["audience"], json!("student"));
    assert_eq!(student_view["rows"].as_array().map(|a| a.len()), Some(1));
    assert_eq!(student_view["rows"][0]["user_id"], json!(fx.student_a.get()));

    // --- Attendance ---
    let (status, _, session) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/attendance/courses/{}/sessions", fx.course_a),
                bearer: Some(admin),
                json: Some(&json!({
                    "title": "Buoi 1",
                    "starts_at": "2026-01-05T01:00:00Z",
                    "ends_at": "2026-01-05T02:30:00Z"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let session_id = session["id"].as_i64().expect("session id");

    let (status, _, record) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/attendance/sessions/{session_id}/records"),
                bearer: Some(admin),
                json: Some(&json!({"user_id": fx.student_a.get(), "status": "present"})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{record}");
    assert_eq!(record["status"], json!("present"));

    let (status, _, record) = read_json(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: &format!(
                    "/api/v1/attendance/sessions/{session_id}/records/{}",
                    fx.student_a.get()
                ),
                bearer: Some(admin),
                json: Some(&json!({"status": "late", "note": "Di tre"})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["status"], json!("late"));

    let (status, _, list) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/attendance/courses/{}/sessions", fx.course_a),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().map(|a| a.len()), Some(1));

    let (status, _, report) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/attendance/courses/{}/report", fx.course_a),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["sessions_count"], json!(1));
    assert_eq!(report["recorded"], json!(1));

    let (status, _, student_report) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/attendance/courses/{}/report", fx.course_a),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{student_report}");
    assert_eq!(student_report["audience"], json!("student"));
    assert_eq!(
        student_report["per_student"].as_array().map(|a| a.len()),
        Some(1)
    );

    // --- Quiz ---
    let (status, _, quiz) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/quizzes",
                bearer: Some(admin),
                json: Some(&json!({
                    "activity_id": fx.quiz_activity_a,
                    "max_attempts": 2,
                    "grading_method": "highest",
                    "time_limit_secs": 1800
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{quiz}");
    assert_eq!(quiz["grading_method"], json!("highest"));

    let (status, _, set_questions) = read_json(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: &format!("/api/v1/quizzes/{}/questions", fx.quiz_activity_a),
                bearer: Some(admin),
                json: Some(&json!({
                    "questions": [
                        {"question_id": fx.question_a, "position": 0, "max_marks": "5"}
                    ]
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set_questions}");
    assert_eq!(set_questions.as_array().map(|a| a.len()), Some(1));

    let (status, _, attempt) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/quizzes/{}/attempts", fx.quiz_activity_a),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{attempt}");
    let attempt_id = attempt["id"].as_i64().expect("attempt id");
    assert_eq!(attempt["status"], json!("in_progress"));

    let (status, _, saved) = read_json(
        call(
            &app,
            CallOptions {
                method: "PUT",
                uri: &format!("/api/v1/quizzes/attempts/{attempt_id}/questions/1"),
                bearer: Some(student),
                json: Some(&json!({"response": {"selected": ["a"]}})),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["response"]["selected"][0], json!("a"));

    let (status, _, submitted) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/quizzes/attempts/{attempt_id}/submit"),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{submitted}");
    assert_eq!(submitted["status"], json!("submitted"));

    let (status, _, graded_attempt) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/quizzes/attempts/{attempt_id}/grade"),
                bearer: Some(admin),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{graded_attempt}");
    assert_eq!(graded_attempt["status"], json!("graded"));
    assert_eq!(
        graded_attempt["total_score"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok()),
        Some(5.0),
        "{graded_attempt}"
    );

    let (status, _, events) = read_json(
        call(
            &app,
            CallOptions {
                uri: &format!("/api/v1/quizzes/attempts/{attempt_id}/events"),
                bearer: Some(student),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    assert!(events.as_array().map(|a| a.len() >= 3).unwrap_or(false));

    // --- CSRF cho cookie session: thieu header -> 403, co header -> 201 ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/courses/{}/categories", fx.course_a),
                cookie: Some(cookie),
                json: Some(&json!({
                    "name": "Cuoi ky",
                    "weight": "100",
                    "aggregation": "sum"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/gradebook/courses/{}/categories", fx.course_a),
                cookie: Some(cookie),
                csrf_header: Some(csrf),
                json: Some(&json!({
                    "name": "Cuoi ky",
                    "weight": "100",
                    "aggregation": "sum"
                })),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);

    // --- OpenAPI cua mien danh gia ---
    let doc = serde_json::to_value(roodle_route_assessment::openapi()).expect("openapi json");
    let paths = doc["paths"].as_object().expect("paths");
    for path in [
        "/api/v1/assignments",
        "/api/v1/assignments/{activity_id}",
        "/api/v1/assignments/{activity_id}/submit",
        "/api/v1/gradebook/courses/{course_id}",
        "/api/v1/gradebook/items/{item_id}/grades",
        "/api/v1/attendance/courses/{course_id}/sessions",
        "/api/v1/attendance/sessions/{session_id}/records",
        "/api/v1/quizzes",
        "/api/v1/quizzes/{activity_id}/attempts",
        "/api/v1/quizzes/attempts/{attempt_id}/submit",
    ] {
        assert!(paths.contains_key(path), "OpenAPI thieu path {path}");
    }
    let _ = (fx.org_a, fx.org_b, fx.admin_a, fx.admin_b, fx.student_b);
}

#[tokio::test]
async fn ssr_assessment_pages_render_and_csrf() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = AuthService::new(pool.clone(), base_auth_config());
    let fx = seed_fixture(&pool, &auth).await;

    // Seed assignment + gradebook item + quiz cau hinh qua service that.
    let admin_ctx = RequestContext::new(
        Uuid::new_v4(),
        fx.org_a,
        Some(fx.admin_a),
        Utc::now(),
    );
    let assignments = AssignmentService::new(pool.clone());
    assignments
        .create_assignment(
            &admin_ctx,
            roodle_assessment::CreateAssignmentInput {
                activity_id: roodle_core::ActivityId::new(fx.assignment_activity_a),
                due_at: None,
                cutoff_at: None,
                max_attempts: 3,
                submission_types: vec![roodle_assessment::SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("create assignment");
    let gradebook = GradebookService::new(pool.clone());
    let category = gradebook
        .create_category(
            &admin_ctx,
            CreateGradeCategoryInput {
                course_id: roodle_core::CourseId::new(fx.course_a),
                name: "Giua ky".to_string(),
                weight: rust_decimal::Decimal::from(100),
                aggregation: roodle_assessment::GradeAggregation::Sum,
                position: 0,
            },
        )
        .await
        .expect("create category");
    let item = gradebook
        .create_grade_item(
            &admin_ctx,
            CreateGradeItemInput {
                course_id: roodle_core::CourseId::new(fx.course_a),
                category_id: Some(category.id),
                activity_id: None,
                name: "Bai tap 1".to_string(),
                grade_type: roodle_assessment::GradeType::Value,
                max_points: rust_decimal::Decimal::from(10),
                weight: rust_decimal::Decimal::from(100),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect("create item");
    let quizzes = QuizService::new(pool.clone());
    quizzes
        .create_quiz(
            &admin_ctx,
            roodle_assessment::CreateQuizInput {
                activity_id: roodle_core::ActivityId::new(fx.quiz_activity_a),
                time_limit_secs: Some(1800),
                max_attempts: 2,
                grading_method: roodle_assessment::QuizGradingMethod::Highest,
                shuffle_answers: false,
                shuffle_questions: false,
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("create quiz");
    quizzes
        .set_quiz_questions(
            &admin_ctx,
            roodle_core::ActivityId::new(fx.quiz_activity_a),
            &[roodle_assessment::QuizQuestionInput {
                question_id: fx.question_a,
                position: 0,
                max_marks: rust_decimal::Decimal::from(5),
            }],
        )
        .await
        .expect("set quiz questions");

    let state = AssessmentApiState::new(
        TestAuthProvider { auth: auth.clone() },
        AssignmentService::new(pool.clone()),
    );
    let app = pages_router(state);
    let admin_cookie = fx.admin_a_cookie.as_str();
    let admin_csrf = fx.admin_a_csrf.as_str();
    let student_cookie = fx.student_a_cookie.as_str();
    let student_csrf = fx.student_a_csrf.as_str();
    let other_org = fx.admin_b_token.as_str();

    // --- 401 khi chua dang nhap ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/assignments/{}", fx.assignment_activity_a),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // --- Assignment page (teacher cookie) ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/assignments/{}", fx.assignment_activity_a),
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Bài tập"));
    assert!(
        reply
            .body
            .contains(&format!("name=\"_csrf\" value=\"{admin_csrf}\"")),
        "form phai co CSRF token cua phien"
    );
    assert!(reply.body.contains("action=\"/assessment/assignments/grade\""));

    // --- Student: draft + submit voi CSRF ---
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/assignments/{}/submit",
                    fx.assignment_activity_a
                ),
                cookie: Some(student_cookie),
                form: Some("text_content=Thieu+csrf"),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert_html(&reply);

    let form = format!("_csrf={student_csrf}&text_content=Bai+lam+dau+tien");
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/assignments/{}/draft",
                    fx.assignment_activity_a
                ),
                cookie: Some(student_cookie),
                form: Some(&form),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=drafted"), "{}", reply.location);

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/assignments/{}/submit",
                    fx.assignment_activity_a
                ),
                cookie: Some(student_cookie),
                form: Some(&form),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=submitted"), "{}", reply.location);
    let submission_id: i64 = sqlx::query_scalar(
        "select id from roodle_submission where assignment_id = $1 and user_id = $2 \
         order by id desc limit 1",
    )
    .bind(fx.assignment_activity_a)
    .bind(fx.student_a.get())
    .fetch_one(&pool)
    .await
    .expect("submission id");
    assert!(submission_id > 0);

    // Teacher cham bai qua form SSR
    let grade_form = format!(
        "_csrf={admin_csrf}&submission_id={submission_id}&activity_id={}&grade=9&feedback=Tot",
        fx.assignment_activity_a
    );
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/assessment/assignments/grade",
                cookie: Some(admin_cookie),
                form: Some(&grade_form),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=graded"), "{}", reply.location);

    // --- Gradebook page teacher/student ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/courses/{}/gradebook", fx.course_a),
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Sổ điểm"));
    assert!(reply.body.contains("Bai tap 1"));
    assert!(reply.body.contains("action=\"/assessment/gradebook/grades?course_id="));

    // Student chi thay dong cua minh
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/courses/{}/gradebook", fx.course_a),
                cookie: Some(student_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains(&format!("Học viên #{}", fx.student_a.get())));
    assert!(
        !reply
            .body
            .contains(&format!("Học viên #{}", fx.student_b.get())),
        "student khong duoc thay hoc vien khac"
    );

    // Teacher luu diem qua form (CSRF sai -> 403)
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/gradebook/grades?course_id={}",
                    fx.course_a
                ),
                cookie: Some(admin_cookie),
                form: Some(&format!(
                    "_csrf=sai&grade_item_id={}&user_id={}&score=8",
                    item.id,
                    fx.student_a.get()
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/gradebook/grades?course_id={}",
                    fx.course_a
                ),
                cookie: Some(admin_cookie),
                form: Some(&format!(
                    "_csrf={admin_csrf}&grade_item_id={}&user_id={}&score=8&reason=Nhap+diem",
                    item.id,
                    fx.student_a.get()
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=saved"), "{}", reply.location);

    // Student khong co grade.manage -> 403 KHI goi service set_grade
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/gradebook/grades?course_id={}",
                    fx.course_a
                ),
                cookie: Some(student_cookie),
                form: Some(&format!(
                    "_csrf={student_csrf}&grade_item_id={}&user_id={}&score=9",
                    item.id,
                    fx.student_a.get()
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    // --- Attendance pages ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/courses/{}/attendance", fx.course_a),
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Điểm danh"));

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/courses/{}/attendance/sessions",
                    fx.course_a
                ),
                cookie: Some(admin_cookie),
                form: Some(&format!(
                    "_csrf={admin_csrf}&title=Buoi+1&starts_at=2026-01-05T01%3A00%3A00Z&ends_at=2026-01-05T02%3A30%3A00Z"
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=created"), "{}", reply.location);
    let session_id: i64 = sqlx::query_scalar(
        "select id from roodle_attendance_session where course_id = $1 order by id desc limit 1",
    )
    .bind(fx.course_a)
    .fetch_one(&pool)
    .await
    .expect("session id");

    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/attendance/sessions/{session_id}"),
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Buoi 1"));
    assert!(reply.body.contains(&format!("value=\"{}\"", fx.student_a.get())));

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/assessment/attendance/sessions/{session_id}/records"),
                cookie: Some(admin_cookie),
                form: Some(&format!(
                    "_csrf={admin_csrf}&user_id={}&status=present&note=Co+mat",
                    fx.student_a.get()
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=marked"), "{}", reply.location);

    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/attendance/sessions/{session_id}"),
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Có mặt"));

    // Student xem buoi: khong co form diem danh
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/attendance/sessions/{session_id}"),
                cookie: Some(student_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Có mặt"));
    assert!(!reply.body.contains("action=\"/assessment/attendance/sessions/"));

    // --- Quiz pages ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/quizzes/{}", fx.quiz_activity_a),
                cookie: Some(student_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Chon dap an dung"), "{}", reply.body);
    assert!(reply.body.contains(&format!(
        "action=\"/assessment/quizzes/{}/attempts\"",
        fx.quiz_activity_a
    )));

    // Bat dau attempt: thieu CSRF -> 403, du -> 303
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/assessment/quizzes/{}/attempts", fx.quiz_activity_a),
                cookie: Some(student_cookie),
                form: Some("x=1"),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/assessment/quizzes/{}/attempts", fx.quiz_activity_a),
                cookie: Some(student_cookie),
                form: Some(&format!("_csrf={student_csrf}")),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let location = reply.location.clone();
    assert!(
        location.starts_with("/assessment/quizzes/attempts/"),
        "{location}"
    );
    let attempt_id: i64 = location
        .trim_start_matches("/assessment/quizzes/attempts/")
        .split('?')
        .next()
        .and_then(|raw| raw.parse().ok())
        .expect("attempt id");

    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/quizzes/attempts/{attempt_id}"),
                cookie: Some(student_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_html(&reply);
    assert!(reply.body.contains("Câu 1"));
    assert!(reply.body.contains("Chon dap an dung"));
    assert!(reply.body.contains(&format!(
        "action=\"/assessment/quizzes/attempts/{attempt_id}/questions/1\""
    )));
    assert!(reply.body.contains(&format!(
        "action=\"/assessment/quizzes/attempts/{attempt_id}/submit\""
    )));

    // Luu cau tra loi
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!(
                    "/assessment/quizzes/attempts/{attempt_id}/questions/1"
                ),
                cookie: Some(student_cookie),
                form: Some(&format!(
                    "_csrf={student_csrf}&response=%7B%22selected%22%3A%5B%22a%22%5D%7D"
                )),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=saved"), "{}", reply.location);

    // Nop bai
    let reply = read(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/assessment/quizzes/attempts/{attempt_id}/submit"),
                cookie: Some(student_cookie),
                form: Some(&format!("_csrf={student_csrf}")),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.ends_with("?ok=submitted"), "{}", reply.location);

    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/quizzes/attempts/{attempt_id}"),
                cookie: Some(student_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Đã nộp"));
    assert!(!reply.body.contains("Nộp bài</button>"));

    // --- Org khac -> 404 HTML; khong ton tai -> 404 HTML ---
    let reply = read(
        call(
            &app,
            CallOptions {
                uri: &format!("/assessment/assignments/{}", fx.assignment_activity_a),
                bearer: Some(other_org),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_html(&reply);

    let reply = read(
        call(
            &app,
            CallOptions {
                uri: "/assessment/assignments/999999",
                cookie: Some(admin_cookie),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_html(&reply);
}
