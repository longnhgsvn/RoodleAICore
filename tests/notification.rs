// Test tich hop notification in-app, calendar event, mail port (roadmap
// `notification-calendar`, P5 order 45, deliverable `tests/notification.rs`).
//
// File nay la nguon chinh; crate `roodle-route-engagement` nhung qua
// `crates/roodle-route-engagement/tests/notification.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-route-engagement --test notification \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// 1. Notification: tao/doc/danh dau da doc (idempotent), loc unread, dem unread,
//    validate kind/payload, chan doc/danh dau thong bao nguoi khac hoac org khac.
// 2. Mail port: LogMailer ghi ban tom tat da luoc secret; redact_sensitive che
//    password/token/secret/bearer/userinfo URL; sanitize_error khong lo secret.
// 3. Mail queue + log: enqueue idempotent, worker port gui mail, roodle_mail_log
//    chi luu domain + subject da luoc, khong body/secret; loi -> retry backoff
//    -> dead-letter, last_error da lam sach.
// 4. Calendar: loc quyen theo visibility (private/course/org), ghi danh active,
//    manager org.manage thay het, chan org khac, chan tao su kien thieu quyen.
// 5. API REST /api/v1/notifications + /api/v1/calendar/events: 200/201/401/403/
//    404 problem+json, CSRF header cookie session, OpenAPI co du path.
// 6. SSR Askama /notifications + /calendar: trang 200 HTML, form co `_csrf`,
//    POST thieu/dung CSRF -> 303, danh dau doc dung quyen.

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use roodle_core::{AppError, Capability, OrgId, RequestContext, UserId};
use roodle_engagement::calendar::{
    CalendarService, CalendarVisibility, CreateCalendarEventInput, ListEventsInput,
};
use roodle_engagement::mail::{
    deliver_mail_by_id, enqueue_mail, list_mail_log, process_queue_batch, redact_email,
    redact_sensitive, sanitize_error, LogMailer, MailDelivery, MailError, MailReceipt, Mailer,
    NewMail, OutboundMail,
};
use roodle_engagement::notification::{
    NotificationFilter, NotificationService, NewNotification,
};
use roodle_identity::{AuthConfig, AuthService, CreateApiTokenInput, LoginInput};
use roodle_route_engagement::{
    api_router, openapi, pages_router, EngagementApiState, EngagementAuthProvider, AuthContext,
    AuthFuture,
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
                "notification: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("notification: using database={db_name}");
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

// ===========================================================================
// Fixture dung chung cho test DB
// ===========================================================================

#[derive(Clone)]
struct TestAuthProvider {
    auth: AuthService,
}

impl EngagementAuthProvider for TestAuthProvider {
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
            let ctx = RequestContext::new(request_id, session.org_id, Some(session.user_id), now);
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

fn base_auth_service(pool: &PgPool) -> AuthService {
    let config = AuthConfig::new([93u8; 32]).with_cookie_secure(false);
    AuthService::new(pool.clone(), config)
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    teacher_a: UserId,
    student_a: UserId,
    student_b: UserId,
    admin_b: UserId,
    course_a1: i64,
    course_a2: i64,
    admin_a_token: String,
    teacher_a_token: String,
    student_a_token: String,
    student_b_token: String,
    admin_b_token: String,
    admin_a_cookie: String,
    admin_a_csrf: String,
    student_a_cookie: String,
    student_a_csrf: String,
}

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
        user_agent: Some("notification-test/1.0"),
    })
    .await
    .expect("create token")
    .raw_token
}

async fn session_for(auth: &AuthService, org: OrgId, identifier: &str, password: &str) -> (String, String) {
    let login = auth
        .login(LoginInput {
            org_id: org,
            identifier,
            password,
            ip: None,
            user_agent: Some("notification-test/1.0"),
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

async fn seed_fixture(pool: &PgPool, auth: &AuthService) -> Fixture {
    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;

    let admin_caps = [
        "org.manage",
        "org.read",
        "user.manage",
        "user.read",
        "course.read",
        "course.create",
        "course.update",
        "enrollment.manage",
    ];
    let teacher_caps = ["course.read", "course.create", "course.update"];
    let student_caps = ["course.read"];

    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let teacher_role_a = make_role(pool, org_a, "teacher", &teacher_caps).await;
    let student_role_a = make_role(pool, org_a, "student", &student_caps).await;

    let admin_a = make_user(pool, org_a, "admin_a", Some("matkhau-lab-1"), admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", None, admin_role_b).await;
    let teacher_a = make_user(pool, org_a, "teacher_a", None, teacher_role_a).await;
    let student_a = make_user(pool, org_a, "student_a", Some("matkhau-lab-2"), student_role_a).await;
    let student_b = make_user(pool, org_a, "student_b", None, student_role_a).await;

    let admin_a_token = token_for(auth, org_a, admin_a, "admin-a").await;
    let teacher_a_token = token_for(auth, org_a, teacher_a, "teacher-a").await;
    let student_a_token = token_for(auth, org_a, student_a, "student-a").await;
    let student_b_token = token_for(auth, org_a, student_b, "student-b").await;
    let admin_b_token = token_for(auth, org_b, admin_b, "admin-b").await;
    let (admin_a_cookie, admin_a_csrf) = session_for(auth, org_a, "admin_a", "matkhau-lab-1").await;
    let (student_a_cookie, student_a_csrf) =
        session_for(auth, org_a, "student_a", "matkhau-lab-2").await;

    let course_a1 = make_course(pool, org_a, "cntt", "CS101", "Nhap mon CNTT").await;
    let course_a2 = make_course(pool, org_a, "toan", "MATH101", "Toan co ban").await;
    enroll(pool, org_a, course_a1, student_a).await;
    enroll(pool, org_a, course_a1, student_b).await;
    enroll(pool, org_a, course_a2, student_b).await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        teacher_a,
        student_a,
        student_b,
        admin_b,
        course_a1,
        course_a2,
        admin_a_token,
        teacher_a_token,
        student_a_token,
        student_b_token,
        admin_b_token,
        admin_a_cookie,
        admin_a_csrf,
        student_a_cookie,
        student_a_csrf,
    }
}

// ===========================================================================
// Helpers HTTP
// ===========================================================================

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

// ===========================================================================
// 1. Notification service: tao/doc/danh dau da doc
// ===========================================================================

#[tokio::test]
async fn notification_create_list_read_and_validate() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;
    let service = NotificationService::new(pool.clone());

    let n1 = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "course.announcement".to_string(),
                payload: json!({"course_id": fx.course_a1, "text": "Chao mung"}),
            },
        )
        .await
        .expect("tao notification 1");
    assert_eq!(n1.kind, "course.announcement");
    assert!(n1.read_at.is_none());
    assert!(!n1.is_read());
    assert_eq!(n1.payload["course_id"], fx.course_a1);

    let n2 = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "assignment.graded".to_string(),
                payload: json!({"activity_id": 99, "grade": 8.5}),
            },
        )
        .await
        .expect("tao notification 2");
    assert!(n2.id > n1.id);

    // Validate kind/payload.
    assert!(matches!(
        service
            .create(
                fx.org_a,
                NewNotification {
                    user_id: fx.student_a,
                    kind: "Bad Kind!".to_string(),
                    payload: json!({}),
                },
            )
            .await,
        Err(AppError::Domain(_))
    ));
    assert!(matches!(
        service
            .create(
                fx.org_a,
                NewNotification {
                    user_id: fx.student_a,
                    kind: "".to_string(),
                    payload: json!({}),
                },
            )
            .await,
        Err(AppError::Domain(_))
    ));
    assert!(matches!(
        service
            .create(
                fx.org_a,
                NewNotification {
                    user_id: fx.student_a,
                    kind: "course.announcement".to_string(),
                    payload: json!(["not", "object"]),
                },
            )
            .await,
        Err(AppError::Domain(_))
    ));
    // User khong thuoc org -> 404.
    assert!(matches!(
        service
            .create(
                fx.org_a,
                NewNotification {
                    user_id: fx.admin_b,
                    kind: "course.announcement".to_string(),
                    payload: json!({}),
                },
            )
            .await,
        Err(AppError::NotFound)
    ));

    // List: moi nhat truoc.
    let all = service
        .list_for_user(fx.org_a, fx.student_a, NotificationFilter::default())
        .await
        .expect("list");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, n2.id);
    assert_eq!(all[1].id, n1.id);
    assert_eq!(all[0].kind, "assignment.graded");

    assert_eq!(service.unread_count(fx.org_a, fx.student_a).await.expect("count"), 2);

    // Danh dau da doc (idempotent).
    let read1 = service
        .mark_read(fx.org_a, fx.student_a, n1.id)
        .await
        .expect("mark read");
    assert!(read1.read_at.is_some());
    let read1_again = service
        .mark_read(fx.org_a, fx.student_a, n1.id)
        .await
        .expect("mark read lan 2");
    assert_eq!(read1.read_at, read1_again.read_at);
    assert_eq!(service.unread_count(fx.org_a, fx.student_a).await.expect("count"), 1);

    let unread = service
        .list_for_user(
            fx.org_a,
            fx.student_a,
            NotificationFilter {
                unread_only: true,
                limit: 10,
            },
        )
        .await
        .expect("list unread");
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].id, n2.id);

    // Limit duoc clamp.
    let limited = service
        .list_for_user(
            fx.org_a,
            fx.student_a,
            NotificationFilter {
                unread_only: false,
                limit: 0,
            },
        )
        .await
        .expect("list limit 0");
    assert_eq!(limited.len(), 2);

    let updated = service
        .mark_all_read(fx.org_a, fx.student_a)
        .await
        .expect("mark all read");
    assert_eq!(updated, 1);
    assert_eq!(service.unread_count(fx.org_a, fx.student_a).await.expect("count"), 0);
    let updated_again = service
        .mark_all_read(fx.org_a, fx.student_a)
        .await
        .expect("mark all read lan 2");
    assert_eq!(updated_again, 0);

    println!("notification_create_list_read_and_validate: OK");
}

#[tokio::test]
async fn notification_isolation_by_user_and_org() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;
    let service = NotificationService::new(pool.clone());

    let n = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "rieng cua student_a"}),
            },
        )
        .await
        .expect("tao notification");

    // student_b khong doc duoc.
    let other_list = service
        .list_for_user(fx.org_a, fx.student_b, NotificationFilter::default())
        .await
        .expect("list student_b");
    assert!(other_list.is_empty());
    assert_eq!(
        service.get_for_user(fx.org_a, fx.student_b, n.id).await.unwrap_err(),
        AppError::NotFound
    );
    assert_eq!(
        service.mark_read(fx.org_a, fx.student_b, n.id).await.unwrap_err(),
        AppError::NotFound
    );
    assert_eq!(
        service.mark_read(fx.org_b, fx.student_a, n.id).await.unwrap_err(),
        AppError::NotFound
    );
    // Org khac cung khong thay/khong danh dau duoc.
    assert_eq!(
        service.mark_read(fx.org_b, fx.admin_b, n.id).await.unwrap_err(),
        AppError::NotFound
    );
    // Thong bao cua student_a van chua doc.
    let still = service.get_for_user(fx.org_a, fx.student_a, n.id).await.expect("read own");
    assert!(still.read_at.is_none());

    println!("notification_isolation_by_user_and_org: OK");
}

// ===========================================================================
// 2. Mail port: LogMailer + redaction (khong can DB)
// ===========================================================================

fn assert_no_secret(text: &str, secret: &str) {
    assert!(
        !text.contains(secret),
        "log/DB khong duoc chua secret '{secret}': {text}"
    );
}

#[tokio::test]
async fn mail_port_log_redacts_secret() {
    let mailer = LogMailer::new();
    let contact_secret = "contact-local-9x7";
    let subject_secret = "tok_live_SECRET_ABC123";
    let body_secret = "smtp-password-SUPERSECRET";
    let outbound = OutboundMail {
        org_id: 1,
        to_email: format!("{contact_secret}@example.edu"),
        subject: format!("Cap lai mat khau token={subject_secret}"),
        body: format!("Body co mat khau password={body_secret} khong duoc log"),
        kind: "password.reset".to_string(),
    };
    let receipt = mailer.send(&outbound).await.expect("log mailer send");
    assert_eq!(receipt.provider, "log");
    assert_eq!(mailer.sent_count(), 1);
    let sent = mailer.sent();
    assert_eq!(sent[0].to_domain, "example.edu");
    assert_eq!(sent[0].kind, "password.reset");
    assert_eq!(sent[0].body_bytes, outbound.body.len());
    let serialized = serde_json::to_string(&sent).expect("serialize log");
    assert_no_secret(&serialized, contact_secret);
    assert_no_secret(&serialized, subject_secret);
    assert_no_secret(&serialized, body_secret);
    assert!(sent[0].subject.contains("***"), "subject phai duoc luoc: {}", sent[0].subject);
    assert_no_secret(&sent[0].subject, subject_secret);
    // Ban tom tat khong co body (kind 'password.reset' la hop le, nhung khong
    // duoc co gia tri mat khau/body).
    assert!(!serialized.contains("Body co mat khau"));
    assert!(!serialized.to_ascii_lowercase().contains("password="));

    // redact_email: chi giu domain.
    assert_eq!(redact_email("alice@Example.EDU"), "example.edu");
    assert_eq!(redact_email("not-an-email"), "invalid");

    // redact_sensitive: password=/token=/secret=/bearer/userinfo URL.
    let cases = [
        ("password=hunter2 user=bob", "hunter2"),
        ("token=abc123XYZ", "abc123XYZ"),
        ("secret=topsecret", "topsecret"),
        ("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig", "eyJhbGciOiJIUzI1NiJ9"),
        ("smtp://mailer:MySmtpPass@mail.example.edu:587/send", "MySmtpPass"),
        ("smtp://mailer:MySmtpPass@mail.example.edu:587/send", "mailer:MySmtpPass"),
    ];
    for (input, secret) in cases {
        let redacted = redact_sensitive(input);
        assert_no_secret(&redacted, secret);
        assert!(redacted.contains("***"), "phai co dau luoc: {redacted}");
    }
    let redacted_url = redact_sensitive("smtp://mailer:MySmtpPass@mail.example.edu:587/send");
    assert!(
        redacted_url.contains("mail.example.edu:587"),
        "van giu host: {redacted_url}"
    );
    assert_eq!(
        redact_sensitive("khong co secret nao"),
        "khong co secret nao"
    );

    // sanitize_error: luoc secret + cat ngan.
    let long_error = format!("password={body_secret} {}", "x".repeat(400));
    let sanitized = sanitize_error(&long_error);
    assert_no_secret(&sanitized, body_secret);
    assert!(sanitized.chars().count() <= 300);
    assert_eq!(sanitize_error("   "), "unknown error");

    println!("mail_port_log_redacts_secret: OK");
}

struct FailingMailer {
    message: String,
}

#[async_trait]
impl Mailer for FailingMailer {
    fn provider(&self) -> &'static str {
        "failing-test"
    }

    async fn send(&self, _mail: &OutboundMail) -> Result<MailReceipt, MailError> {
        Err(MailError::Provider(self.message.clone()))
    }
}

// ===========================================================================
// 3. Mail queue + worker port + mail log khong secret
// ===========================================================================

#[tokio::test]
async fn mail_queue_delivery_log_and_failure_retry_dead() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;

    // Enqueue idempotent theo (org_id, idempotency_key).
    let mut new_mail = NewMail::new(
        fx.org_a,
        "recipient-local@lab.test",
        "Thong bao token=MYSECRETSUBJECT",
        "Body mat khau password=BODYSECRET khong duoc ghi log",
    );
    new_mail.kind = "notification.email".to_string();
    new_mail.user_id = Some(fx.student_a);
    new_mail.idempotency_key = Some("welcome-student-a".to_string());
    let first = enqueue_mail(&pool, &new_mail).await.expect("enqueue 1");
    let second = enqueue_mail(&pool, &new_mail).await.expect("enqueue 2");
    assert_eq!(first.id, second.id, "idempotency_key phai khong tao trung");
    assert_eq!(first.status, "queued");

    // Validate email/kind sai bi tu choi.
    let mut bad = NewMail::new(fx.org_a, "khong-co-at", "Tieu de", "Noi dung");
    bad.kind = "BAD KIND".to_string();
    assert!(enqueue_mail(&pool, &bad).await.is_err());

    // Worker gui qua port LogMailer.
    let mailer = LogMailer::new();
    let report = process_queue_batch(&pool, &mailer, "worker-test-1", 10)
        .await
        .expect("process queue");
    assert_eq!(report.sent, 1);
    assert_eq!(report.retry, 0);
    assert_eq!(report.dead, 0);
    assert_eq!(mailer.sent_count(), 1);
    assert_eq!(mailer.sent()[0].to_domain, "lab.test");

    let (status, attempts, sent_at, last_error): (String, i32, Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as(
            "select status, attempts, sent_at, last_error from roodle_mail_message where id = $1",
        )
        .bind(first.id)
        .fetch_one(&pool)
        .await
        .expect("doc mail message");
    assert_eq!(status, "sent");
    assert_eq!(attempts, 1);
    assert!(sent_at.is_some());
    assert!(last_error.is_none());

    // Log DB: khong secret/body, chi domain.
    let logs = list_mail_log(&pool, fx.org_a, 10).await.expect("list log");
    assert_eq!(logs.len(), 1);
    let log = &logs[0];
    assert_eq!(log.outcome, "sent");
    assert_eq!(log.provider, "log");
    assert_eq!(log.kind, "notification.email");
    assert_eq!(log.to_domain, "lab.test");
    assert_eq!(log.mail_id, Some(first.id));
    assert!(log.error.is_none());
    let log_json = serde_json::to_string(log).expect("serialize log");
    assert_no_secret(&log_json, "recipient-local");
    assert_no_secret(&log_json, "MYSECRETSUBJECT");
    assert_no_secret(&log_json, "BODYSECRET");
    assert_no_secret(&log_json, "password=");
    assert!(!log_json.contains("Body mat khau"));
    assert!(log.subject.contains("***"));
    let raw_row = sqlx::query_scalar::<_, String>(
        "select row_to_json(l)::text from roodle_mail_log l where id = $1",
    )
    .bind(log.id)
    .fetch_one(&pool)
    .await
    .expect("row_to_json mail_log");
    assert_no_secret(&raw_row, "BODYSECRET");
    assert_no_secret(&raw_row, "recipient-local");

    // Gui lai mail da sent -> Skipped, khong ghi log moi.
    let skipped = deliver_mail_by_id(&pool, &mailer, first.id, "worker-test-1")
        .await
        .expect("deliver da sent");
    assert!(matches!(skipped, MailDelivery::Skipped));
    assert_eq!(list_mail_log(&pool, fx.org_a, 10).await.expect("log").len(), 1);

    // Loi provider chua secret -> retry backoff -> dead-letter, last_error sach.
    let failing = FailingMailer {
        message: "SMTP auth failed password=SMTPPASS_TOKEN_999 token=LEAKME".to_string(),
    };
    let mut fail_mail = NewMail::new(fx.org_a, "fail@lab.test", "Gui loi", "Noi dung thu");
    fail_mail.max_attempts = 2;
    let queued = enqueue_mail(&pool, &fail_mail).await.expect("enqueue fail");

    let report = process_queue_batch(&pool, &failing, "worker-test-1", 5)
        .await
        .expect("process fail 1");
    assert_eq!(report.retry, 1);
    let (status, attempts, next_attempt_at, last_error): (
        String,
        i32,
        DateTime<Utc>,
        Option<String>,
    ) = sqlx::query_as(
        "select status, attempts, next_attempt_at, last_error \
         from roodle_mail_message where id = $1",
    )
    .bind(queued.id)
    .fetch_one(&pool)
    .await
    .expect("doc mail fail");
    assert_eq!(status, "failed");
    assert_eq!(attempts, 1);
    assert!(next_attempt_at > Utc::now(), "phai hen lai theo backoff");
    let last_error = last_error.expect("phai co last_error");
    assert_no_secret(&last_error, "SMTPPASS_TOKEN_999");
    assert_no_secret(&last_error, "LEAKME");
    assert!(last_error.contains("***"));

    // Cho phep chay lai ngay va dead-letter sau max_attempts=2.
    sqlx::query("update roodle_mail_message set next_attempt_at = now() - interval '1 second' where id = $1")
        .bind(queued.id)
        .execute(&pool)
        .await
        .expect("dat lai next_attempt_at");
    let report = process_queue_batch(&pool, &failing, "worker-test-1", 5)
        .await
        .expect("process fail 2");
    assert_eq!(report.dead, 1);
    let (status, attempts, last_error): (String, i32, Option<String>) = sqlx::query_as(
        "select status, attempts, last_error from roodle_mail_message where id = $1",
    )
    .bind(queued.id)
    .fetch_one(&pool)
    .await
    .expect("doc mail dead");
    assert_eq!(status, "dead");
    assert_eq!(attempts, 2);
    let last_error = last_error.expect("last_error dead");
    assert_no_secret(&last_error, "SMTPPASS_TOKEN_999");

    let logs = list_mail_log(&pool, fx.org_a, 10).await.expect("log");
    assert_eq!(logs.len(), 3, "1 sent + 2 failed");
    let failed_logs: Vec<_> = logs.iter().filter(|l| l.outcome == "failed").collect();
    assert_eq!(failed_logs.len(), 2);
    for entry in &failed_logs {
        let json = serde_json::to_string(entry).expect("json");
        assert_no_secret(&json, "SMTPPASS_TOKEN_999");
        assert_no_secret(&json, "LEAKME");
        assert_eq!(entry.to_domain, "lab.test");
    }

    // Deliver theo mail_id (duong job mail.send) gui mail moi.
    let one = enqueue_mail(
        &pool,
        &NewMail::new(fx.org_a, "one@lab.test", "Mot mail", "Noi dung"),
    )
    .await
    .expect("enqueue one");
    let delivery = deliver_mail_by_id(&pool, &mailer, one.id, "worker-test-1")
        .await
        .expect("deliver by id");
    match delivery {
        MailDelivery::Sent(row) => {
            assert_eq!(row.status, "sent");
            assert_eq!(row.id, one.id);
        }
        other => panic!("mong doi Sent, nhan {other:?}"),
    }

    println!("mail_queue_delivery_log_and_failure_retry_dead: OK");
}

// ===========================================================================
// 4. Calendar: hien thi dung quyen
// ===========================================================================

fn event_input(
    title: &str,
    visibility: CalendarVisibility,
    course_id: Option<i64>,
    starts_at: DateTime<Utc>,
) -> CreateCalendarEventInput {
    CreateCalendarEventInput {
        course_id,
        title: title.to_string(),
        description: Some(format!("Mo ta {title}")),
        starts_at,
        ends_at: starts_at + ChronoDuration::hours(1),
        all_day: false,
        kind: "event".to_string(),
        visibility,
    }
}

#[tokio::test]
async fn calendar_visibility_permissions() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;
    let calendar = CalendarService::new(pool.clone());

    let base = Utc::now() + ChronoDuration::days(1);
    let ctx_admin = RequestContext::for_actor(fx.org_a, fx.admin_a);
    let ctx_teacher = RequestContext::for_actor(fx.org_a, fx.teacher_a);
    let ctx_student_a = RequestContext::for_actor(fx.org_a, fx.student_a);
    let ctx_student_b = RequestContext::for_actor(fx.org_a, fx.student_b);
    let ctx_admin_b = RequestContext::for_actor(fx.org_b, fx.admin_b);

    // Tao su kien qua service that (kiem quyen tao trong service).
    let ev_org = calendar
        .create_event(&ctx_admin, event_input("Hop toan truong", CalendarVisibility::Org, None, base))
        .await
        .expect("admin tao su kien org");
    let ev_course_a1 = calendar
        .create_event(
            &ctx_teacher,
            event_input(
                "Kiem tra CS101",
                CalendarVisibility::Course,
                Some(fx.course_a1),
                base + ChronoDuration::hours(1),
            ),
        )
        .await
        .expect("teacher tao su kien course");
    let ev_course_a2 = calendar
        .create_event(
            &ctx_admin,
            event_input(
                "Hoc toan MATH101",
                CalendarVisibility::Course,
                Some(fx.course_a2),
                base + ChronoDuration::hours(2),
            ),
        )
        .await
        .expect("admin tao su kien course 2");
    let ev_private_a = calendar
        .create_event(
            &ctx_student_a,
            event_input("Ghi chu rieng A", CalendarVisibility::Private, None, base + ChronoDuration::hours(3)),
        )
        .await
        .expect("student_a tao private");
    let ev_private_b = calendar
        .create_event(
            &ctx_student_b,
            event_input("Ghi chu rieng B", CalendarVisibility::Private, None, base + ChronoDuration::hours(4)),
        )
        .await
        .expect("student_b tao private");
    let ev_org_b = calendar
        .create_event(
            &ctx_admin_b,
            event_input("Su kien org B", CalendarVisibility::Org, None, base),
        )
        .await
        .expect("admin_b tao su kien org B");

    // Student khong duoc tao su kien course/org.
    assert!(matches!(
        calendar
            .create_event(
                &ctx_student_a,
                event_input("Student tao course", CalendarVisibility::Course, Some(fx.course_a1), base),
            )
            .await,
        Err(AppError::Forbidden { .. })
    ));
    assert!(matches!(
        calendar
            .create_event(
                &ctx_student_a,
                event_input("Student tao org", CalendarVisibility::Org, None, base),
            )
            .await,
        Err(AppError::Forbidden { .. })
    ));
    // Course khong ton tai/khac org -> 404.
    assert!(matches!(
        calendar
            .create_event(
                &ctx_teacher,
                event_input("Course la", CalendarVisibility::Course, Some(999_999), base),
            )
            .await,
        Err(AppError::NotFound)
    ));

    // Validate thuan.
    let mut bad = event_input("Thoi gian sai", CalendarVisibility::Private, None, base);
    bad.ends_at = bad.starts_at - ChronoDuration::minutes(1);
    assert!(matches!(
        calendar.create_event(&ctx_student_a, bad).await,
        Err(AppError::Domain(_))
    ));

    let titles = |events: Vec<roodle_engagement::calendar::CalendarEvent>| -> Vec<String> {
        events.into_iter().map(|e| e.title).collect()
    };

    // student_a (ghi danh course_a1): thay org + course_a1 + private cua minh.
    let seen_a = titles(
        calendar
            .list_visible_events(&ctx_student_a, ListEventsInput::default())
            .await
            .expect("list student_a"),
    );
    assert!(seen_a.contains(&"Hop toan truong".to_string()));
    assert!(seen_a.contains(&"Kiem tra CS101".to_string()));
    assert!(seen_a.contains(&"Ghi chu rieng A".to_string()));
    assert!(!seen_a.contains(&"Hoc toan MATH101".to_string()));
    assert!(!seen_a.contains(&"Ghi chu rieng B".to_string()));
    assert!(!seen_a.contains(&"Su kien org B".to_string()));
    assert_eq!(seen_a.len(), 3);

    // student_b (ghi danh ca course_a1 + course_a2): thay 2 course + org + private B.
    let seen_b = titles(
        calendar
            .list_visible_events(&ctx_student_b, ListEventsInput::default())
            .await
            .expect("list student_b"),
    );
    assert!(seen_b.contains(&"Kiem tra CS101".to_string()));
    assert!(seen_b.contains(&"Hoc toan MATH101".to_string()));
    assert!(seen_b.contains(&"Ghi chu rieng B".to_string()));
    assert!(!seen_b.contains(&"Ghi chu rieng A".to_string()));
    assert!(!seen_b.contains(&"Su kien org B".to_string()));
    assert_eq!(seen_b.len(), 4);

    // admin_a (org.manage site): thay toan bo su kien org_a, khong thay org_b.
    let seen_admin = titles(
        calendar
            .list_visible_events(&ctx_admin, ListEventsInput::default())
            .await
            .expect("list admin"),
    );
    assert_eq!(seen_admin.len(), 5);
    assert!(!seen_admin.contains(&"Su kien org B".to_string()));

    // admin_b chi thay su kien org_b.
    let seen_admin_b = titles(
        calendar
            .list_visible_events(&ctx_admin_b, ListEventsInput::default())
            .await
            .expect("list admin_b"),
    );
    assert_eq!(seen_admin_b, vec!["Su kien org B".to_string()]);

    // Get theo id cung loc quyen.
    assert!(calendar.get_visible_event(&ctx_student_a, ev_private_b.id).await.is_err());
    assert!(calendar.get_visible_event(&ctx_student_a, ev_course_a1.id).await.is_ok());
    assert!(calendar.get_visible_event(&ctx_student_a, ev_org.id).await.is_ok());
    assert!(calendar.get_visible_event(&ctx_student_a, ev_org_b.id).await.is_err());
    assert!(calendar.get_visible_event(&ctx_admin, ev_private_b.id).await.is_ok());

    // Loc theo khoang thoi gian (chi lay su kien cua course_a1).
    let filtered = calendar
        .list_visible_events(
            &ctx_admin,
            ListEventsInput {
                since: Some(base + ChronoDuration::minutes(30)),
                until: Some(base + ChronoDuration::hours(2)),
                course_id: Some(fx.course_a1),
                limit: 10,
            },
        )
        .await
        .expect("list filtered");
    assert_eq!(titles(filtered), vec!["Kiem tra CS101".to_string()]);

    // Du lieu DB khong lech org.
    let cross_org: i64 =
        sqlx::query_scalar("select count(*) from roodle_calendar_event where org_id = $1")
            .bind(fx.org_b.get())
            .fetch_one(&pool)
            .await
            .expect("count org_b");
    assert_eq!(cross_org, 1);

    // Cac id de tham chieu (tranh unused).
    assert!(ev_course_a2.id > 0 && ev_private_a.id > 0 && ev_private_b.id > 0);

    println!("calendar_visibility_permissions: OK");
}

// ===========================================================================
// 5. REST /api/v1 notifications + calendar
// ===========================================================================

fn api_app(pool: &PgPool, auth: &AuthService) -> Router {
    let state = EngagementApiState::new(
        TestAuthProvider { auth: auth.clone() },
        NotificationService::new(pool.clone()),
    );
    api_router(state)
}

fn pages_app(pool: &PgPool, auth: &AuthService) -> Router {
    let state = EngagementApiState::new(
        TestAuthProvider { auth: auth.clone() },
        NotificationService::new(pool.clone()),
    );
    pages_router(state)
}

#[tokio::test]
async fn api_notifications_and_calendar() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;
    let service = NotificationService::new(pool.clone());
    let calendar = CalendarService::new(pool.clone());
    let app = api_app(&pool, &auth);

    let n1 = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "Thong bao 1"}),
            },
        )
        .await
        .expect("n1");
    let n2 = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "assignment.graded".to_string(),
                payload: json!({"grade": 9}),
            },
        )
        .await
        .expect("n2");
    let n_other = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_b,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "Cua student_b"}),
            },
        )
        .await
        .expect("n_other");

    // Unauth -> 401 problem+json.
    let reply = read(call(&app, CallOptions { uri: "/api/v1/notifications", ..Default::default() }).await).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // List notifications.
    let (status, ct, body) = read_json(
        call(
            &app,
            CallOptions {
                uri: "/api/v1/notifications",
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.starts_with("application/json"));
    assert_eq!(body["unread_count"], 2);
    assert_eq!(body["items"].as_array().expect("items").len(), 2);
    assert_eq!(body["items"][0]["id"], n2.id);
    assert_eq!(body["items"][0]["kind"], "assignment.graded");
    assert!(body["items"][0]["read_at"].is_null());

    // unread_only + limit.
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                uri: "/api/v1/notifications?unread_only=true&limit=1",
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);

    // Unread count.
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                uri: "/api/v1/notifications/unread-count",
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["unread_count"], 2);

    // Mark read own notification.
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/notifications/{}/read", n1.id),
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], n1.id);
    assert!(!body["read_at"].is_null());

    // student_b danh dau thong bao cua student_a -> 404 problem+json.
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/api/v1/notifications/{}/read", n1.id),
            bearer: Some(&fx.student_b_token),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // student_b danh dau thong bao cua chinh minh -> 200; read-all student_a.
    let (status, _, _) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: &format!("/api/v1/notifications/{}/read", n_other.id),
                bearer: Some(&fx.student_b_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/notifications/read-all",
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["updated"], 1);

    // id khong hop le -> 422.
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/api/v1/notifications/abc/read",
            bearer: Some(&fx.student_a_token),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);

    // CSRF: cookie session mutation thieu X-CSRF-Token -> 403; co header -> 200.
    let n3 = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "csrf"}),
            },
        )
        .await
        .expect("n3");
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/api/v1/notifications/{}/read", n3.id),
            cookie: Some(&fx.student_a_cookie),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/api/v1/notifications/{}/read", n3.id),
            cookie: Some(&fx.student_a_cookie),
            csrf_header: Some(&fx.student_a_csrf),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::OK);

    // Calendar: tao su kien org bang admin (API), student bi 403.
    let base = Utc::now() + ChronoDuration::days(2);
    let create_body = json!({
        "title": "Su kien API org",
        "starts_at": (base).to_rfc3339(),
        "ends_at": (base + ChronoDuration::hours(1)).to_rfc3339(),
        "kind": "event",
        "visibility": "org"
    });
    let (status, _, body) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/calendar/events",
                bearer: Some(&fx.admin_a_token),
                json: Some(&create_body),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["visibility"], "org");
    assert_eq!(body["title"], "Su kien API org");

    let student_create = json!({
        "title": "Student tao org",
        "starts_at": base.to_rfc3339(),
        "ends_at": (base + ChronoDuration::hours(1)).to_rfc3339(),
        "visibility": "org"
    });
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/api/v1/calendar/events",
            bearer: Some(&fx.student_a_token),
            json: Some(&student_create),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // Student tao private su kien cua minh -> 201.
    let private_create = json!({
        "title": "Private API student",
        "starts_at": base.to_rfc3339(),
        "ends_at": (base + ChronoDuration::hours(1)).to_rfc3339(),
        "visibility": "private"
    });
    let (status, _, _) = read_json(
        call(
            &app,
            CallOptions {
                method: "POST",
                uri: "/api/v1/calendar/events",
                bearer: Some(&fx.student_a_token),
                json: Some(&private_create),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Course event do teacher tao qua service, student_a khong ghi danh course_a2.
    let ctx_teacher = RequestContext::for_actor(fx.org_a, fx.teacher_a);
    calendar
        .create_event(
            &ctx_teacher,
            event_input(
                "Course event an voi student_a",
                CalendarVisibility::Course,
                Some(fx.course_a2),
                base,
            ),
        )
        .await
        .expect("course_a2 event");

    let (status, _, events) = read_json(
        call(
            &app,
            CallOptions {
                uri: "/api/v1/calendar/events",
                bearer: Some(&fx.student_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let titles: Vec<String> = events
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["title"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(titles.contains(&"Su kien API org".to_string()));
    assert!(titles.contains(&"Private API student".to_string()));
    assert!(!titles.contains(&"Course event an voi student_a".to_string()));

    // Admin thay ca course_a2 + private.
    let (status, _, events) = read_json(
        call(
            &app,
            CallOptions {
                uri: "/api/v1/calendar/events",
                bearer: Some(&fx.admin_a_token),
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let titles: Vec<String> = events
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["title"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(titles.len(), 3);
    assert!(titles.contains(&"Course event an voi student_a".to_string()));

    // OpenAPI co du path.
    let spec = serde_json::to_string(&openapi()).expect("openapi json");
    assert!(spec.contains("/api/v1/notifications"));
    assert!(spec.contains("/api/v1/notifications/unread-count"));
    assert!(spec.contains("/api/v1/notifications/read-all"));
    assert!(spec.contains("/api/v1/calendar/events"));
    assert!(spec.contains("notification_id"));

    println!("api_notifications_and_calendar: OK");
}

// ===========================================================================
// 6. SSR /notifications + /calendar
// ===========================================================================

#[tokio::test]
async fn ssr_notifications_and_calendar() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let auth = base_auth_service(&pool);
    let fx = seed_fixture(&pool, &auth).await;
    let service = NotificationService::new(pool.clone());
    let calendar = CalendarService::new(pool.clone());
    let app = pages_app(&pool, &auth);

    let n = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_a,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "noi dung hien thi"}),
            },
        )
        .await
        .expect("notification");

    // GET /notifications voi cookie session -> 200 HTML co danh sach + _csrf.
    let reply = read(call(
        &app,
        CallOptions {
            uri: "/notifications",
            cookie: Some(&fx.student_a_cookie),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.content_type.starts_with("text/html"));
    assert!(reply.body.contains("Thông báo của tôi"));
    assert!(reply.body.contains("course.announcement"));
    assert!(reply.body.contains("noi dung hien thi"));
    assert!(reply.body.contains("name=\"_csrf\""));
    assert!(reply.body.contains(&fx.student_a_csrf));

    // GET /calendar -> 200 HTML, chi thay su kien duoc phep.
    let ctx_teacher = RequestContext::for_actor(fx.org_a, fx.teacher_a);
    let base = Utc::now() + ChronoDuration::days(1);
    calendar
        .create_event(
            &ctx_teacher,
            event_input(
                "Su kien hien tren lich",
                CalendarVisibility::Course,
                Some(fx.course_a1),
                base,
            ),
        )
        .await
        .expect("course a1 event");
    calendar
        .create_event(
            &ctx_teacher,
            event_input(
                "Su kien an course a2",
                CalendarVisibility::Course,
                Some(fx.course_a2),
                base,
            ),
        )
        .await
        .expect("course a2 event");
    let reply = read(call(
        &app,
        CallOptions {
            uri: "/calendar",
            cookie: Some(&fx.student_a_cookie),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.content_type.starts_with("text/html"));
    assert!(reply.body.contains("Su kien hien tren lich"));
    assert!(!reply.body.contains("Su kien an course a2"));

    // POST mark read thieu _csrf -> 303 err=csrf, thong bao van chua doc.
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/notifications/{}/read", n.id),
            cookie: Some(&fx.student_a_cookie),
            form: Some("_csrf=wrong"),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location, "/notifications?err=csrf");
    let still = service
        .get_for_user(fx.org_a, fx.student_a, n.id)
        .await
        .expect("doc lai");
    assert!(still.read_at.is_none());

    // POST mark read dung _csrf -> 303 ok=read, da doc.
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/notifications/{}/read", n.id),
            cookie: Some(&fx.student_a_cookie),
            form: Some(&format!("_csrf={}", fx.student_a_csrf)),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location, "/notifications?ok=read");
    let read_row = service
        .get_for_user(fx.org_a, fx.student_a, n.id)
        .await
        .expect("doc lai");
    assert!(read_row.read_at.is_some());

    // POST mark read thong bao cua nguoi khac -> 303 err=notfound.
    let other = service
        .create(
            fx.org_a,
            NewNotification {
                user_id: fx.student_b,
                kind: "course.announcement".to_string(),
                payload: json!({"text": "cua b"}),
            },
        )
        .await
        .expect("other");
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: &format!("/notifications/{}/read", other.id),
            cookie: Some(&fx.student_a_cookie),
            form: Some(&format!("_csrf={}", fx.student_a_csrf)),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location, "/notifications?err=notfound");
    assert!(service
        .get_for_user(fx.org_a, fx.student_b, other.id)
        .await
        .expect("other van chua doc")
        .read_at
        .is_none());

    // POST read-all dung _csrf -> 303 ok=read-all.
    let reply = read(call(
        &app,
        CallOptions {
            method: "POST",
            uri: "/notifications/read-all",
            cookie: Some(&fx.student_a_cookie),
            form: Some(&format!("_csrf={}", fx.student_a_csrf)),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location, "/notifications?ok=read-all");

    // GET /notifications khi chua dang nhap -> 401 problem+json.
    let reply = read(call(&app, CallOptions { uri: "/notifications", ..Default::default() }).await).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // GET /calendar chua dang nhap -> 401 problem+json.
    let reply = read(call(&app, CallOptions { uri: "/calendar", ..Default::default() }).await).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(reply.content_type.starts_with("application/problem+json"));

    // admin_a_cookie/csrf va admin_a_token duoc dung (tranh unused) + admin
    // dang nhap thay du su kien.
    let reply = read(call(
        &app,
        CallOptions {
            uri: "/calendar",
            cookie: Some(&fx.admin_a_cookie),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("Su kien an course a2"));
    assert!(!fx.admin_a_csrf.is_empty());
    assert!(!fx.teacher_a_token.is_empty());
    assert!(!fx.admin_b_token.is_empty());
    // admin_b khong thay su kien org_a.
    let reply = read(call(
        &app,
        CallOptions {
            uri: "/calendar",
            bearer: Some(&fx.admin_b_token),
            ..Default::default()
        },
    )
    .await)
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("Su kien hien tren lich"));

    println!("ssr_notifications_and_calendar: OK");
}
