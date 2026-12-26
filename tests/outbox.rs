// Test tich hop outbox event typed + webhook (roadmap `outbox-events`,
// P5 order 43, deliverable `tests/outbox.rs`).
//
// File nay la nguon chinh; crate `roodle-jobs` nhung qua
// `crates/roodle-jobs/tests/outbox.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-jobs --test outbox \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// 1. Envelope JSON co id/type/version/org_id/occurred_at/aggregate_id/data,
//    roundtrip typed event, tu choi version/type/payload sai.
// 2. Chu ky HMAC-SHA256: ky/xac minh, tamper body, sai secret, het han, header loi.
// 3. Outbox ghi cung transaction: rollback -> mat ca business row + outbox;
//    commit -> ca hai cung con; unique event_id.
// 4. Dispatcher retry/backoff: loi mang + HTTP 5xx -> failed, hen lai theo backoff,
//    lan sau 2xx -> delivered, delivery log dung attempts/status/delivered_at.
// 5. Webhook public: header chu ky hop le, X-Roodle-Event-Id = id trong body,
//    ben nhan idempotent theo id (gui lap -> chi xu ly 1 lan).
// 6. Worker chet giua chung: claim xong khong xu ly -> event van con, worker moi
//    claim lai va gui thanh cong (khong mat event); gui lap truoc khi danh dau
//    processed -> ben nhan dedupe theo id.
// 7. Loc endpoint theo org/pattern/active, nhieu endpoint skip da delivered,
//    dead-letter khi het luot thu.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use roodle_core::OrgId;
use roodle_jobs::{
    backoff_seconds, enqueue, insert_webhook_endpoint, list_deliveries_for_event,
    parse_signature_header, signature_header, sign_payload, verify_signature, AssignmentGradedData,
    AssignmentSubmittedData, CourseCreatedData, DispatchReport, DispatcherConfig, DomainEvent,
    EnrollmentData, EventEnvelope, IdempotencyTracker, JobsError, NewOutboxEvent,
    NewWebhookEndpoint, OutboxDispatcher, SignatureError, WebhookRequest, WebhookResponse,
    WebhookTransport, EVENT_ID_HEADER, SIGNATURE_HEADER,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Secret HMAC chi dung cho test (khong phai credential that).
const TEST_SECRET: &str = "test-hmac-key-0123456789abcdef";

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "outbox: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("outbox: using database={db_name}");
    Some(pool)
}

fn db_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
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

async fn seed_org(pool: &PgPool, slug: &str) -> OrgId {
    let id: i64 = sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
        .bind(slug)
        .bind(format!("Org {slug}"))
        .fetch_one(pool)
        .await
        .expect("insert org");
    OrgId::new(id)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 26, 3, 0, 0).unwrap()
}

fn course_created(org: OrgId, course_id: i64, event_id: Uuid) -> NewOutboxEvent {
    NewOutboxEvent::with_id(
        event_id,
        org,
        course_id,
        fixed_now(),
        DomainEvent::CourseCreated(CourseCreatedData {
            course_id,
            code: format!("CS{course_id}"),
            title: "Nhập môn lập trình".to_string(),
        }),
    )
}

/// Ghi mot event outbox da commit (transaction rieng) va dat next_attempt_at qua khu.
async fn insert_due_event(pool: &PgPool, event: &NewOutboxEvent) {
    let mut tx = pool.begin().await.expect("begin");
    enqueue(&mut tx, event).await.expect("enqueue");
    tx.commit().await.expect("commit");
    sqlx::query(
        "update roodle_outbox set next_attempt_at = now() - interval '1 second' where event_id = $1",
    )
    .bind(event.event_id)
    .execute(pool)
    .await
    .expect("dat next_attempt_at qua khu");
}

async fn insert_endpoint(
    pool: &PgPool,
    org: OrgId,
    name: &str,
    url: &str,
    secret: &str,
    patterns: &[&str],
) -> i64 {
    let endpoint = NewWebhookEndpoint {
        name: name.to_string(),
        url: url.to_string(),
        secret: secret.to_string(),
        event_patterns: patterns.iter().map(|p| p.to_string()).collect(),
    };
    let mut conn = pool.acquire().await.expect("acquire");
    insert_webhook_endpoint(&mut conn, org, &endpoint)
        .await
        .expect("insert endpoint")
}

#[derive(Debug, Clone)]
struct OutboxRow {
    attempts: i32,
    event_version: i16,
    processed_at: Option<DateTime<Utc>>,
    dead_at: Option<DateTime<Utc>>,
    error: Option<String>,
}

async fn fetch_outbox_row(pool: &PgPool, event_id: Uuid) -> OutboxRow {
    let row = sqlx::query(
        "select attempts, event_version, processed_at, dead_at, error \
         from roodle_outbox where event_id = $1",
    )
    .bind(event_id)
    .fetch_one(pool)
    .await
    .expect("fetch outbox row");
    OutboxRow {
        attempts: row.get("attempts"),
        event_version: row.get("event_version"),
        processed_at: row.get("processed_at"),
        dead_at: row.get("dead_at"),
        error: row.get("error"),
    }
}

async fn count_outbox(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_outbox")
        .fetch_one(pool)
        .await
        .expect("count outbox")
}

// ===========================================================================
// Fake webhook transport: xac minh chu ky + idempotent theo id nhu ben nhan that
// ===========================================================================

#[derive(Debug, Clone)]
struct RecordedCall {
    url: String,
    signature_ok: bool,
    event_id_header_ok: bool,
    envelope_id: Option<Uuid>,
    first_time_seen: bool,
}

struct FakeTransport {
    secret: String,
    responses: Mutex<VecDeque<Result<u16, String>>>,
    fallback: Result<u16, String>,
    calls: Mutex<Vec<RecordedCall>>,
    tracker: Mutex<IdempotencyTracker>,
    accepted: Mutex<Vec<Uuid>>,
}

impl FakeTransport {
    fn new(secret: &str) -> Self {
        Self {
            secret: secret.to_string(),
            responses: Mutex::new(VecDeque::new()),
            fallback: Ok(200),
            calls: Mutex::new(Vec::new()),
            tracker: Mutex::new(IdempotencyTracker::new()),
            accepted: Mutex::new(Vec::new()),
        }
    }

    fn with_responses(self, responses: Vec<Result<u16, String>>) -> Self {
        *self.responses.lock().unwrap() = responses.into();
        self
    }

    fn with_fallback(self, fallback: Result<u16, String>) -> Self {
        Self {
            fallback,
            ..self
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    fn accepted_events(&self) -> Vec<Uuid> {
        self.accepted.lock().unwrap().clone()
    }
}

fn header_value<'a>(request: &'a WebhookRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[async_trait]
impl WebhookTransport for FakeTransport {
    async fn send(&self, request: WebhookRequest) -> Result<WebhookResponse, String> {
        let signature = header_value(&request, SIGNATURE_HEADER).unwrap_or_default();
        let signature_ok = verify_signature(
            &self.secret,
            signature,
            &request.body,
            Utc::now().timestamp(),
            300,
        )
        .is_ok();
        let envelope = EventEnvelope::from_json_str(&request.body).ok();
        let event_id_header = header_value(&request, EVENT_ID_HEADER);
        let envelope_id = envelope.as_ref().map(|env| env.id);
        let event_id_header_ok = match (event_id_header, envelope_id) {
            (Some(header), Some(id)) => header == id.to_string(),
            _ => false,
        };
        let first_time_seen = match envelope_id {
            Some(id) => {
                let first = self.tracker.lock().unwrap().accept_id(id);
                if first {
                    self.accepted.lock().unwrap().push(id);
                }
                first
            }
            None => false,
        };
        self.calls.lock().unwrap().push(RecordedCall {
            url: request.url.clone(),
            signature_ok,
            event_id_header_ok,
            envelope_id,
            first_time_seen,
        });
        let next = self.responses.lock().unwrap().pop_front();
        match next.unwrap_or_else(|| self.fallback.clone()) {
            Ok(status) => Ok(WebhookResponse { status }),
            Err(error) => Err(error),
        }
    }
}

fn test_config() -> DispatcherConfig {
    DispatcherConfig {
        batch_size: 20,
        lease_seconds: 60,
        max_attempts: 5,
        backoff_base_seconds: 0,
        backoff_max_seconds: 0,
        signature_tolerance_seconds: 300,
    }
}

fn make_dispatcher(
    pool: &PgPool,
    transport: Arc<FakeTransport>,
    config: DispatcherConfig,
) -> OutboxDispatcher {
    OutboxDispatcher::new(pool.clone(), transport, config).expect("dispatcher")
}

// ===========================================================================
// 1. Unit: envelope + DomainEvent typed
// ===========================================================================

#[test]
fn envelope_has_required_fields_and_roundtrips_all_events() {
    let org = OrgId::new(7);
    let event_id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
    let event = DomainEvent::CourseCreated(CourseCreatedData {
        course_id: 42,
        code: "CS101".to_string(),
        title: "Nhập môn".to_string(),
    });
    let envelope =
        EventEnvelope::with_id(event_id, org, 42, fixed_now(), &event).expect("envelope");
    let json = envelope.to_json_string().expect("json");
    let value: serde_json::Value = serde_json::from_str(&json).expect("parse value");

    for field in [
        "id",
        "type",
        "version",
        "org_id",
        "occurred_at",
        "aggregate_type",
        "aggregate_id",
        "data",
    ] {
        assert!(value.get(field).is_some(), "envelope thieu truong {field}: {json}");
    }
    assert_eq!(value["id"], event_id.to_string());
    assert_eq!(value["type"], "course.created");
    assert_eq!(value["version"], 1);
    assert_eq!(value["org_id"], 7);
    assert_eq!(value["aggregate_id"], 42);
    assert_eq!(value["aggregate_type"], "course");
    assert_eq!(value["data"]["course_id"], 42);
    assert_eq!(value["data"]["code"], "CS101");
    assert_eq!(value["occurred_at"], "2026-12-26T03:00:00Z");

    let parsed = EventEnvelope::from_json_str(&json).expect("parse envelope");
    assert_eq!(parsed, envelope);
    assert_eq!(parsed.domain_event().expect("domain event"), event);

    // Tat ca bien the DomainEvent roundtrip qua envelope.
    let events = vec![
        event.clone(),
        DomainEvent::EnrollmentConfirmed(EnrollmentData {
            enrollment_id: 1,
            course_id: 2,
            user_id: 3,
        }),
        DomainEvent::EnrollmentWithdrawn(EnrollmentData {
            enrollment_id: 4,
            course_id: 5,
            user_id: 6,
        }),
        DomainEvent::AssignmentSubmitted(AssignmentSubmittedData {
            assignment_id: 7,
            submission_id: 8,
            user_id: 9,
            attempt_no: 2,
        }),
        DomainEvent::AssignmentGraded(AssignmentGradedData {
            assignment_id: 7,
            submission_id: 8,
            user_id: 9,
            grade_item_id: 10,
            score: Some(8.5),
        }),
    ];
    for event in &events {
        let envelope =
            EventEnvelope::with_id(Uuid::new_v4(), org, 99, fixed_now(), event).expect("env");
        let json = envelope.to_json_string().expect("json");
        let parsed = EventEnvelope::from_json_str(&json).expect("parse");
        assert_eq!(&parsed.domain_event().expect("typed"), event);
    }

    // Version khong ho tro bi tu choi.
    let mut wrong_version = value.clone();
    wrong_version["version"] = serde_json::json!(2);
    let error = EventEnvelope::from_json_str(&wrong_version.to_string())
        .expect_err("version 2 phai bi tu choi");
    assert!(matches!(error, JobsError::InvalidEvent(_)), "{error:?}");

    // Type la bi tu choi.
    let mut wrong_type = value.clone();
    wrong_type["type"] = serde_json::json!("course.deleted");
    assert!(EventEnvelope::from_json_str(&wrong_type.to_string()).is_err());

    // data khong phai object bi tu choi.
    let mut bad_data = value.clone();
    bad_data["data"] = serde_json::json!("not-an-object");
    assert!(EventEnvelope::from_json_str(&bad_data.to_string()).is_err());

    // Payload thieu truong bat buoc bi tu choi.
    let mut bad_payload = value.clone();
    bad_payload["data"] = serde_json::json!({ "course_id": 42 });
    assert!(EventEnvelope::from_json_str(&bad_payload.to_string()).is_err());

    // aggregate_id <= 0 bi tu choi.
    let mut bad_aggregate = value;
    bad_aggregate["aggregate_id"] = serde_json::json!(0);
    assert!(EventEnvelope::from_json_str(&bad_aggregate.to_string()).is_err());
}

// ===========================================================================
// 2. Unit: HMAC signature + idempotent tracker + endpoint validation
// ===========================================================================

#[test]
fn hmac_signature_sign_verify_and_reject_tamper() {
    let body = r#"{"id":"11111111-2222-3333-4444-555555555555","type":"course.created","version":1,"org_id":1,"occurred_at":"2026-12-26T03:00:00Z","aggregate_id":42,"data":{"course_id":42}}"#;
    let timestamp = 1_796_000_000i64;
    let header = signature_header(TEST_SECRET, timestamp, body);
    assert!(header.starts_with(&format!("t={timestamp},v1=")));
    let (parsed_ts, parsed_sig) = parse_signature_header(&header).expect("parse header");
    assert_eq!(parsed_ts, timestamp);
    assert_eq!(parsed_sig, sign_payload(TEST_SECRET, timestamp, body));

    // Hop le trong tolerance.
    assert_eq!(
        verify_signature(TEST_SECRET, &header, body, timestamp + 12, 300),
        Ok(())
    );
    // Tamper body -> mismatch.
    let tampered = body.replace("42", "43");
    assert_eq!(
        verify_signature(TEST_SECRET, &header, &tampered, timestamp, 300),
        Err(SignatureError::Mismatch)
    );
    // Sai secret -> mismatch.
    assert_eq!(
        verify_signature("other-secret-0123456789", &header, body, timestamp, 300),
        Err(SignatureError::Mismatch)
    );
    // Het han -> timestamp out of range.
    assert_eq!(
        verify_signature(TEST_SECRET, &header, body, timestamp + 1000, 300),
        Err(SignatureError::TimestampOutOfRange)
    );
    // Header sai dinh dang.
    assert_eq!(
        verify_signature(TEST_SECRET, "khong-phai-header", body, timestamp, 300),
        Err(SignatureError::MalformedHeader)
    );
    // Hex loi.
    assert_eq!(
        verify_signature(TEST_SECRET, &format!("t={timestamp},v1=zzzz"), body, timestamp, 300),
        Err(SignatureError::MalformedHeader)
    );
    // Thieu v1.
    assert_eq!(
        verify_signature(TEST_SECRET, &format!("t={timestamp}"), body, timestamp, 300),
        Err(SignatureError::MalformedHeader)
    );
}

#[test]
fn receiver_is_idempotent_by_event_id() {
    let mut tracker = IdempotencyTracker::new();
    let id = Uuid::new_v4();
    assert!(tracker.accept_id(id), "lan dau phai xu ly");
    assert!(!tracker.accept_id(id), "lan lap phai bo qua");
    assert!(!tracker.accept_id(id));
    assert!(tracker.accept_id(Uuid::new_v4()));
    assert_eq!(tracker.len(), 2);
}

#[test]
fn backoff_is_exponential_and_capped() {
    assert_eq!(backoff_seconds(30, 3600, 1), 30);
    assert_eq!(backoff_seconds(30, 3600, 2), 60);
    assert_eq!(backoff_seconds(30, 3600, 3), 120);
    assert_eq!(backoff_seconds(30, 3600, 4), 240);
    assert_eq!(backoff_seconds(30, 100, 3), 100);
    assert_eq!(backoff_seconds(30, 3600, 50), 3600);
    assert_eq!(backoff_seconds(0, 3600, 5), 0);
    assert_eq!(backoff_seconds(30, 0, 5), 0);
    let config = DispatcherConfig {
        backoff_base_seconds: 10,
        backoff_max_seconds: 25,
        ..DispatcherConfig::default()
    };
    assert_eq!(config.backoff_seconds(1), 10);
    assert_eq!(config.backoff_seconds(2), 20);
    assert_eq!(config.backoff_seconds(3), 25);
}

#[test]
fn endpoint_validation_and_secret_redaction() {
    let valid = NewWebhookEndpoint {
        name: "ERP".to_string(),
        url: "https://erp.example.test/hook".to_string(),
        secret: TEST_SECRET.to_string(),
        event_patterns: vec!["course.*".to_string(), "assignment.graded".to_string()],
    };
    valid.validate().expect("endpoint hop le");
    assert!(!format!("{valid:?}").contains(TEST_SECRET), "Debug khong duoc lo secret");

    let bad_url = NewWebhookEndpoint {
        url: "ftp://erp.example.test/hook".to_string(),
        ..valid.clone()
    };
    assert!(bad_url.validate().is_err());
    let short_secret = NewWebhookEndpoint {
        secret: "short".to_string(),
        ..valid.clone()
    };
    assert!(short_secret.validate().is_err());
    let no_pattern = NewWebhookEndpoint {
        event_patterns: vec![],
        ..valid.clone()
    };
    assert!(no_pattern.validate().is_err());
    let bad_pattern = NewWebhookEndpoint {
        event_patterns: vec!["Course Created!".to_string()],
        ..valid
    };
    assert!(bad_pattern.validate().is_err());
}

// ===========================================================================
// 3. DB: outbox ghi cung transaction (rollback / commit)
// ===========================================================================

#[tokio::test]
async fn outbox_rollback_and_commit_share_transaction_with_business_row() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org = seed_org(&pool, "outbox-tx").await;

    // --- Rollback: business row + outbox deu mat --------------------------
    let rollback_event = course_created(org, 101, Uuid::new_v4());
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("insert into roodle_cohort (org_id, name) values ($1, $2)")
        .bind(org.get())
        .bind("Cohort rollback")
        .execute(&mut *tx)
        .await
        .expect("insert cohort");
    enqueue(&mut tx, &rollback_event).await.expect("enqueue");
    tx.rollback().await.expect("rollback");

    let cohorts: i64 = sqlx::query_scalar("select count(*) from roodle_cohort")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cohorts, 0, "rollback phai xoa business row");
    assert_eq!(count_outbox(&pool).await, 0, "rollback phai xoa outbox");
    let row_missing = sqlx::query_scalar::<_, i64>(
        "select count(*) from roodle_outbox where event_id = $1",
    )
    .bind(rollback_event.event_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row_missing, 0);

    // --- Commit: business row + outbox cung con ---------------------------
    let commit_event = course_created(org, 202, Uuid::new_v4());
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("insert into roodle_cohort (org_id, name) values ($1, $2)")
        .bind(org.get())
        .bind("Cohort commit")
        .execute(&mut *tx)
        .await
        .expect("insert cohort");
    enqueue(&mut tx, &commit_event).await.expect("enqueue");
    tx.commit().await.expect("commit");

    let cohorts: i64 = sqlx::query_scalar("select count(*) from roodle_cohort")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cohorts, 1, "commit phai giu business row");
    assert_eq!(count_outbox(&pool).await, 1, "commit phai giu outbox");

    let row = fetch_outbox_row(&pool, commit_event.event_id).await;
    assert_eq!(row.event_version, 1);
    assert_eq!(row.attempts, 0);
    assert!(row.processed_at.is_none());
    assert!(row.dead_at.is_none());
    assert!(row.error.is_none());

    let (event_type, aggregate_type, aggregate_id, payload): (
        String,
        String,
        i64,
        serde_json::Value,
    ) = sqlx::query_as(
        "select event_type, aggregate_type, aggregate_id, payload \
         from roodle_outbox where event_id = $1",
    )
    .bind(commit_event.event_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(event_type, "course.created");
    assert_eq!(aggregate_type, "course");
    assert_eq!(aggregate_id, 202);
    assert_eq!(payload["course_id"], 202);
    assert_eq!(payload["title"], "Nhập môn lập trình");

    // --- Unique event_id: chen trung phai loi -----------------------------
    let mut tx = pool.begin().await.expect("begin");
    let duplicate = enqueue(&mut tx, &commit_event).await;
    assert!(duplicate.is_err(), "event_id trung phai bi unique chan");
    tx.rollback().await.expect("rollback");
    assert_eq!(count_outbox(&pool).await, 1);

    println!("outbox: rollback/commit cung transaction PASS");
    pool.close().await;
}

// ===========================================================================
// 4. DB: dispatcher retry + backoff + chu ky webhook + delivery log
// ===========================================================================

#[tokio::test]
async fn dispatcher_retries_with_backoff_and_verifies_webhook_signature() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org = seed_org(&pool, "outbox-retry").await;
    let endpoint_id = insert_endpoint(
        &pool,
        org,
        "crm",
        "https://crm.example.test/hooks/roodle",
        TEST_SECRET,
        &["course.*"],
    )
    .await;
    let event = course_created(org, 303, Uuid::new_v4());
    insert_due_event(&pool, &event).await;

    let fake = Arc::new(FakeTransport::new(TEST_SECRET).with_responses(vec![
        Err("connect timeout".to_string()),
        Ok(503),
        Ok(200),
    ]));
    let config = test_config();
    let dispatcher = make_dispatcher(&pool, fake.clone(), config.clone());

    // Lan 1: loi mang -> failed, hen retry.
    let report1 = dispatcher.dispatch_once().await.expect("dispatch 1");
    assert_eq!(
        report1,
        DispatchReport {
            claimed: 1,
            processed: 0,
            retried: 1,
            dead_lettered: 0,
            deliveries_succeeded: 0,
            deliveries_failed: 1,
            deliveries_dead: 0,
        }
    );
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert_eq!(row.attempts, 1);
    assert!(row.processed_at.is_none());
    assert!(row.dead_at.is_none());
    let error = row.error.clone().expect("phai co error");
    assert!(error.contains("connect timeout"), "{error}");
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .expect("deliveries");
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].endpoint_id, endpoint_id);
    assert_eq!(deliveries[0].status, "failed");
    assert_eq!(deliveries[0].attempts, 1);
    assert!(deliveries[0].last_status_code.is_none());
    assert!(deliveries[0].delivered_at.is_none());

    // Lan 2: HTTP 503 -> failed, delivery log giu status code.
    let report2 = dispatcher.dispatch_once().await.expect("dispatch 2");
    assert_eq!(report2.claimed, 1);
    assert_eq!(report2.retried, 1);
    assert_eq!(report2.deliveries_failed, 1);
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert_eq!(row.attempts, 2);
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1, "unique endpoint+event: van 1 dong delivery log");
    assert_eq!(deliveries[0].status, "failed");
    assert_eq!(deliveries[0].attempts, 2);
    assert_eq!(deliveries[0].last_status_code, Some(503));
    assert_eq!(deliveries[0].last_error.as_deref(), Some("HTTP 503"));

    // Lan 3: 200 -> delivered + event processed.
    let report3 = dispatcher.dispatch_once().await.expect("dispatch 3");
    assert_eq!(
        report3,
        DispatchReport {
            claimed: 1,
            processed: 1,
            retried: 0,
            dead_lettered: 0,
            deliveries_succeeded: 1,
            deliveries_failed: 0,
            deliveries_dead: 0,
        }
    );
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert_eq!(row.attempts, 3);
    assert!(row.processed_at.is_some(), "event phai duoc danh dau processed");
    assert!(row.dead_at.is_none());
    assert!(row.error.is_none(), "thanh cong phai xoa error: {:?}", row.error);
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "delivered");
    assert_eq!(deliveries[0].attempts, 3);
    assert_eq!(deliveries[0].last_status_code, Some(200));
    assert!(deliveries[0].delivered_at.is_some());

    // Lan 4: khong con gi de claim.
    let report4 = dispatcher.dispatch_once().await.expect("dispatch 4");
    assert_eq!(report4, DispatchReport::default());

    // Webhook body/headers: chu ky hop le, event id khop body, ben nhan idempotent.
    let calls = fake.calls();
    assert_eq!(calls.len(), 3, "gui 3 lan (retry 2 + thanh cong 1)");
    for call in &calls {
        assert!(call.signature_ok, "chu ky HMAC phai hop le");
        assert!(call.event_id_header_ok, "X-Roodle-Event-Id phai bang id trong body");
        assert_eq!(call.envelope_id, Some(event.event_id));
        assert_eq!(call.url, "https://crm.example.test/hooks/roodle");
    }
    assert!(calls[0].first_time_seen);
    assert!(!calls[1].first_time_seen, "gui lap: ben nhan bo qua theo id");
    assert!(!calls[2].first_time_seen);
    assert_eq!(
        fake.accepted_events(),
        vec![event.event_id],
        "ben nhan chi xu ly dung 1 lan cho moi event id"
    );

    println!("outbox: dispatcher retry/backoff + chu ky webhook + delivery log PASS");
    pool.close().await;
}

#[tokio::test]
async fn dispatcher_respects_backoff_interval_before_retry() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org = seed_org(&pool, "outbox-backoff").await;
    insert_endpoint(
        &pool,
        org,
        "sink",
        "https://sink.example.test/hook",
        TEST_SECRET,
        &["*"],
    )
    .await;
    let event = course_created(org, 404, Uuid::new_v4());
    insert_due_event(&pool, &event).await;

    let fake = Arc::new(
        FakeTransport::new(TEST_SECRET)
            .with_responses(vec![Err("temporary failure".to_string())])
            .with_fallback(Ok(200)),
    );
    let config = DispatcherConfig {
        backoff_base_seconds: 10,
        backoff_max_seconds: 100,
        ..test_config()
    };
    let dispatcher = make_dispatcher(&pool, fake.clone(), config);

    let report1 = dispatcher.dispatch_once().await.expect("dispatch 1");
    assert_eq!(report1.retried, 1);
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert!(row.processed_at.is_none());
    // next_attempt_at phai o tuong lai ~10s (backoff), khong retry ngay.
    let seconds_until_retry: f64 = sqlx::query_scalar(
        "select extract(epoch from next_attempt_at - now())::float8 \
         from roodle_outbox where event_id = $1",
    )
    .bind(event.event_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        (5.0..=15.0).contains(&seconds_until_retry),
        "backoff phai ~10s, gap {seconds_until_retry}"
    );

    // Goi lai ngay: chua den han -> khong claim.
    let report2 = dispatcher.dispatch_once().await.expect("dispatch 2");
    assert_eq!(report2, DispatchReport::default());
    assert_eq!(fake.calls().len(), 1);

    // Cho han thu (mo phong qua thoi gian): claim lai va thanh cong.
    sqlx::query(
        "update roodle_outbox set next_attempt_at = now() - interval '1 second' where event_id = $1",
    )
    .bind(event.event_id)
    .execute(&pool)
    .await
    .unwrap();
    let report3 = dispatcher.dispatch_once().await.expect("dispatch 3");
    assert_eq!(report3.processed, 1);
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert!(row.processed_at.is_some());
    assert_eq!(row.attempts, 2);
    assert_eq!(fake.calls().len(), 2);

    println!("outbox: backoff truoc khi retry PASS (hen ~10s, khong claim som)");
    pool.close().await;
}

// ===========================================================================
// 5. DB: khong mat event khi worker chet giua chung / worker restart
// ===========================================================================

#[tokio::test]
async fn event_not_lost_when_worker_dies_after_claim_and_restarts() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org = seed_org(&pool, "outbox-crash").await;
    insert_endpoint(
        &pool,
        org,
        "watcher",
        "https://watcher.example.test/hook",
        TEST_SECRET,
        &["*"],
    )
    .await;
    let event = course_created(org, 505, Uuid::new_v4());
    insert_due_event(&pool, &event).await;

    let fake = Arc::new(FakeTransport::new(TEST_SECRET));
    // lease_seconds = 0: mo phong worker chet thi lease het ngay, worker moi claim lai duoc.
    let config = DispatcherConfig {
        lease_seconds: 0,
        ..test_config()
    };

    // Worker A claim event roi "chet" (khong goi dispatch_event, drop dispatcher).
    let dispatcher_a = make_dispatcher(&pool, fake.clone(), config.clone());
    let claimed = dispatcher_a.claim_batch().await.expect("claim A");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].event_id, event.event_id);
    assert_eq!(claimed[0].attempts, 1);
    drop(claimed);
    drop(dispatcher_a);

    // Event van nam trong outbox, chua processed/dead; worker A chua gui webhook nao.
    assert_eq!(count_outbox(&pool).await, 1, "khong mat event");
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert_eq!(row.attempts, 1);
    assert!(row.processed_at.is_none());
    assert!(row.dead_at.is_none());
    assert_eq!(fake.calls().len(), 0, "worker A chet truoc khi gui webhook");

    // Worker B (sau restart) claim lai va gui thanh cong.
    let dispatcher_b = make_dispatcher(&pool, fake.clone(), config);
    let report = dispatcher_b.dispatch_once().await.expect("dispatch B");
    assert_eq!(report.claimed, 1);
    assert_eq!(report.processed, 1);
    assert_eq!(report.deliveries_succeeded, 1);

    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert!(row.processed_at.is_some(), "worker B phai xu ly xong event");
    assert_eq!(row.attempts, 2, "claim lan 2 sau restart");
    assert_eq!(count_outbox(&pool).await, 1, "khong nhan ban event");
    assert_eq!(fake.calls().len(), 1, "chi gui thanh cong 1 lan");
    assert!(fake.calls()[0].signature_ok);
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "delivered");
    assert_eq!(deliveries[0].attempts, 1);

    // --- Worker chet SAU khi gui webhook nhung TRUOC khi danh dau processed:
    // mo phong dua delivery ve failed + outbox chua processed, dispatch lai.
    sqlx::query("update roodle_webhook_delivery set status = 'failed' where event_id = $1")
        .bind(event.event_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "update roodle_outbox set processed_at = null, \
         next_attempt_at = now() - interval '1 second' where event_id = $1",
    )
    .bind(event.event_id)
    .execute(&pool)
    .await
    .unwrap();

    let report_dup = dispatcher_b.dispatch_once().await.expect("dispatch dup");
    assert_eq!(report_dup.claimed, 1);
    assert_eq!(report_dup.processed, 1);
    assert_eq!(fake.calls().len(), 2, "gui lai sau crash (at-least-once)");
    assert!(
        !fake.calls()[1].first_time_seen,
        "ben nhan idempotent theo id: gui lai khong xu ly lan 2"
    );
    assert_eq!(fake.accepted_events(), vec![event.event_id]);
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert!(row.processed_at.is_some());
    assert_eq!(row.attempts, 3);
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "delivered");
    assert_eq!(deliveries[0].attempts, 2);

    println!(
        "outbox: worker chet sau claim / sau gui -> khong mat event, claim lai + dedupe id PASS"
    );
    pool.close().await;
}

// ===========================================================================
// 6. DB: loc endpoint theo org/pattern/active + nhieu endpoint
// ===========================================================================

#[tokio::test]
async fn endpoint_matching_filters_org_pattern_active_and_skips_delivered() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org_a = seed_org(&pool, "outbox-org-a").await;
    let org_b = seed_org(&pool, "outbox-org-b").await;

    // Endpoint khong duoc nhan course.created cua org_a:
    // - org_b pattern "*" (khac org)
    // - org_a pattern "enrollment.*" (khong khop)
    // - org_a pattern "*" nhung active = false
    insert_endpoint(&pool, org_b, "org-b", "https://b.example.test/h", TEST_SECRET, &["*"]).await;
    insert_endpoint(&pool, org_a, "enrol-only", "https://a.example.test/e", TEST_SECRET, &["enrollment.*"]).await;
    let inactive_id = insert_endpoint(
        &pool,
        org_a,
        "inactive",
        "https://a.example.test/off",
        TEST_SECRET,
        &["*"],
    )
    .await;
    sqlx::query("update roodle_webhook_endpoint set active = false where id = $1")
        .bind(inactive_id)
        .execute(&pool)
        .await
        .unwrap();

    let fake = Arc::new(FakeTransport::new(TEST_SECRET));
    let dispatcher = make_dispatcher(&pool, fake.clone(), test_config());

    let event1 = course_created(org_a, 606, Uuid::new_v4());
    insert_due_event(&pool, &event1).await;
    let report = dispatcher.dispatch_once().await.expect("dispatch no endpoint");
    assert_eq!(report.claimed, 1);
    assert_eq!(report.processed, 1);
    assert_eq!(fake.calls().len(), 0, "khong endpoint nao khop thi khong gui");
    assert!(fetch_outbox_row(&pool, event1.event_id).await.processed_at.is_some());
    assert!(
        list_deliveries_for_event(&pool, org_a, event1.event_id)
            .await
            .unwrap()
            .is_empty()
    );

    // Them 2 endpoint hop le cua org_a: ca hai nhan event thu 2.
    insert_endpoint(&pool, org_a, "ok-1", "https://a.example.test/1", TEST_SECRET, &["course.*"]).await;
    insert_endpoint(&pool, org_a, "ok-2", "https://a.example.test/2", TEST_SECRET, &["*"]).await;
    let event2 = course_created(org_a, 707, Uuid::new_v4());
    insert_due_event(&pool, &event2).await;
    // Endpoint 1 OK, endpoint 2 OK; endpoint org_b khong nhan.
    // Them mot endpoint nhan enrollment (khong khop course.created).
    let report2 = dispatcher.dispatch_once().await.expect("dispatch 2 endpoints");
    assert_eq!(report2.claimed, 1);
    assert_eq!(report2.processed, 1);
    assert_eq!(report2.deliveries_succeeded, 2);
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c.signature_ok));
    assert!(calls.iter().all(|c| c.url.starts_with("https://a.example.test/")));
    let deliveries = list_deliveries_for_event(&pool, org_a, event2.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 2);
    assert!(deliveries.iter().all(|d| d.status == "delivered"));

    // --- Mot endpoint thanh cong, mot endpoint loi: retry chi gui endpoint loi.
    let event3 = course_created(org_a, 808, Uuid::new_v4());
    insert_due_event(&pool, &event3).await;
    // Hang doi phan hoi: endpoint ok-1 (id nho hon) -> 200, ok-2 -> loi; retry ok-2 -> 200.
    *fake.responses.lock().unwrap() = vec![Ok(200), Err("flaky".to_string())].into();
    let report3 = dispatcher.dispatch_once().await.expect("dispatch partial");
    assert_eq!(report3.retried, 1);
    assert_eq!(report3.deliveries_succeeded, 1);
    assert_eq!(report3.deliveries_failed, 1);
    let deliveries = list_deliveries_for_event(&pool, org_a, event3.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].status, "delivered");
    assert_eq!(deliveries[1].status, "failed");
    assert_eq!(deliveries[0].attempts, 1);
    assert_eq!(deliveries[1].attempts, 1);
    let calls_before_retry = fake.calls().len();
    assert_eq!(calls_before_retry, 4);

    let report4 = dispatcher.dispatch_once().await.expect("dispatch partial retry");
    assert_eq!(report4.claimed, 1);
    assert_eq!(report4.processed, 1);
    let calls = fake.calls();
    assert_eq!(calls.len(), 5, "retry chi gui endpoint da loi");
    assert_eq!(calls[4].url, "https://a.example.test/2");
    let deliveries = list_deliveries_for_event(&pool, org_a, event3.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries[0].status, "delivered");
    assert_eq!(deliveries[0].attempts, 1, "endpoint da delivered khong bi gui lai");
    assert_eq!(deliveries[1].status, "delivered");
    assert_eq!(deliveries[1].attempts, 2);

    // Event cua org_b khong bi lan sang org_a.
    let event_b = course_created(org_b, 909, Uuid::new_v4());
    insert_due_event(&pool, &event_b).await;
    let report_b = dispatcher.dispatch_once().await.expect("dispatch org b");
    assert_eq!(report_b.claimed, 1);
    let calls_b = fake.calls();
    assert_eq!(calls_b.last().unwrap().url, "https://b.example.test/h");

    println!("outbox: loc endpoint org/pattern/active + skip delivered PASS");
    pool.close().await;
}

// ===========================================================================
// 7. DB: dead-letter khi het luot thu (delivery va event)
// ===========================================================================

#[tokio::test]
async fn delivery_and_event_dead_letter_when_max_attempts_reached() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let org = seed_org(&pool, "outbox-dead").await;
    insert_endpoint(
        &pool,
        org,
        "down",
        "https://down.example.test/hook",
        TEST_SECRET,
        &["*"],
    )
    .await;

    let fake = Arc::new(
        FakeTransport::new(TEST_SECRET).with_fallback(Err("connection refused".to_string())),
    );
    let config = DispatcherConfig {
        max_attempts: 2,
        ..test_config()
    };
    let dispatcher = make_dispatcher(&pool, fake.clone(), config);

    // --- Delivery het luot thu -> delivery status dead, event van duoc danh
    // dau processed kem ghi chu (khong xoa event).
    let event = course_created(org, 111, Uuid::new_v4());
    insert_due_event(&pool, &event).await;
    let r1 = dispatcher.dispatch_once().await.expect("dispatch 1");
    assert_eq!(r1.retried, 1);
    let r2 = dispatcher.dispatch_once().await.expect("dispatch 2");
    assert_eq!(r2.claimed, 1);
    assert_eq!(r2.processed, 1);
    assert_eq!(r2.deliveries_dead, 1);
    let row = fetch_outbox_row(&pool, event.event_id).await;
    assert!(row.processed_at.is_some());
    assert_eq!(row.attempts, 2);
    let note = row.error.clone().expect("phai co ghi chu dead endpoint");
    assert!(note.contains("dead-lettered"), "{note}");
    let deliveries = list_deliveries_for_event(&pool, org, event.event_id)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "dead");
    assert_eq!(deliveries[0].attempts, 2);
    assert!(deliveries[0].delivered_at.is_none());
    assert_eq!(fake.calls().len(), 2, "dung 2 luot thu, khong retry vo han");

    // --- Event het luot thu ngay luc claim (du lieu cu attempts=max): claim
    // chuyen sang dead_at, van giu dong.
    let exhausted = course_created(org, 222, Uuid::new_v4());
    insert_due_event(&pool, &exhausted).await;
    sqlx::query("update roodle_outbox set attempts = 2 where event_id = $1")
        .bind(exhausted.event_id)
        .execute(&pool)
        .await
        .unwrap();
    let r3 = dispatcher.dispatch_once().await.expect("dispatch exhausted");
    assert_eq!(r3.claimed, 0, "event het luot khong bi claim nua");
    let row = fetch_outbox_row(&pool, exhausted.event_id).await;
    assert!(row.dead_at.is_some(), "event phai duoc danh dau dead_at");
    assert!(row.processed_at.is_none());
    let error = row.error.clone().unwrap_or_default();
    assert!(error.contains("max_attempts"), "{error}");
    assert_eq!(count_outbox(&pool).await, 2, "khong xoa event dead-letter");

    println!("outbox: delivery/event dead-letter khi het max_attempts PASS");
    pool.close().await;
}
