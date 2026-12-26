//! Outbox event typed, dispatcher retry/backoff và webhook public có delivery log.
//!
//! Bước roadmap `outbox-events` (P5, order 43).
//!
//! ## Luồng chuẩn
//!
//! ```text
//! service: pool.begin()
//!   -> mutation nghiệp vụ (vd insert roodle_course)
//!   -> outbox::enqueue(&mut *tx, &NewOutboxEvent::new(org_id, aggregate_id, event))
//!   -> tx.commit()        // event + mutation cùng commit/rollback
//!
//! worker: OutboxDispatcher::dispatch_once()
//!   -> claim_batch: UPDATE ... FOR UPDATE SKIP LOCKED (tăng attempts, đặt lease)
//!   -> với mỗi endpoint khớp org + event_patterns:
//!        upsert roodle_webhook_delivery (unique endpoint_id+event_id)
//!        POST body = envelope JSON, ký HMAC-SHA256 (webhook::signature_header)
//!        cập nhật delivery log (delivered / failed + next_attempt_at / dead)
//!   -> tất cả endpoint xong: processed_at = now()
//!      còn endpoint lỗi: hẹn retry next_attempt_at = now() + backoff(attempts)
//!      hết lượt: dead_at = now() (giữ dòng, không xoá event)
//! ```
//!
//! ## Không mất event khi worker chết giữa chừng
//!
//! - `claim_batch` chỉ tăng `attempts` và dời `next_attempt_at` (lease) trong một
//!   transaction ngắn, KHÔNG đánh dấu `processed_at`.
//! - Worker chết sau khi claim mà chưa gửi/chưa đánh dấu xong: dòng vẫn còn
//!   (`processed_at IS NULL`), hết lease sẽ được claim lại.
//! - Gửi webhook xong nhưng chết trước khi commit delivery log: lần sau gửi lại,
//!   bên nhận idempotent theo `id` (xem `webhook::IdempotencyTracker`) nên xử lý
//!   đúng một lần (at-least-once + dedupe).
//!
//! ## Bảo mật
//!
//! - Secret HMAC nằm ở cột `roodle_webhook_endpoint.secret`; struct
//!   [`WebhookEndpointTarget`] in `Debug` đã che secret, không log secret.
//! - URL webhook phải là `http://` hoặc `https://` (CHECK ở DB + validate ở
//!   [`insert_webhook_endpoint`]); transport production không follow redirect.

use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::OrgId;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::webhook::{
    signature_header, WebhookRequest, WebhookResponse, WebhookTransport, DELIVERY_ID_HEADER,
    EVENT_ID_HEADER, SIGNATURE_HEADER, TIMESTAMP_HEADER,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Phiên bản schema envelope hiện hành (ghi vào `roodle_outbox.event_version`).
pub const OUTBOX_EVENT_VERSION: u16 = 1;

/// Số ký tự tối đa của `last_error`/`error` ghi vào DB.
const MAX_ERROR_LEN: usize = 500;

// ===========================================================================
// Lỗi
// ===========================================================================

/// Lỗi của crate `roodle-jobs`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobsError {
    #[error("database error during {operation}: {detail}")]
    Database { operation: String, detail: String },
    #[error("serialization error for {context}: {detail}")]
    Serialization {
        context: &'static str,
        detail: String,
    },
    #[error("invalid event: {0}")]
    InvalidEvent(String),
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("transport webhook: {0}")]
    Transport(String),
}

impl JobsError {
    fn db(operation: impl Into<String>, error: sqlx::Error) -> Self {
        Self::Database {
            operation: operation.into(),
            detail: error.to_string(),
        }
    }

    fn serialization(context: &'static str, error: impl fmt::Display) -> Self {
        Self::Serialization {
            context,
            detail: error.to_string(),
        }
    }
}

/// Kết quả của crate `roodle-jobs`.
pub type JobsResult<T> = Result<T, JobsError>;

// ===========================================================================
// DomainEvent typed
// ===========================================================================

/// Payload `course.created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CourseCreatedData {
    pub course_id: i64,
    pub code: String,
    pub title: String,
}

/// Payload `enrollment.confirmed` / `enrollment.withdrawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentData {
    pub enrollment_id: i64,
    pub course_id: i64,
    pub user_id: i64,
}

/// Payload `assignment.submitted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentSubmittedData {
    pub assignment_id: i64,
    pub submission_id: i64,
    pub user_id: i64,
    pub attempt_no: i32,
}

/// Payload `assignment.graded`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignmentGradedData {
    pub assignment_id: i64,
    pub submission_id: i64,
    pub user_id: i64,
    pub grade_item_id: i64,
    pub score: Option<f64>,
}

/// Enum event miền nội bộ của core LMS.
///
/// Mỗi biến thể có `type` ổn định (`<aggregate>.<action>`), `version` schema
/// payload, `aggregate_type` và payload typed. Event mới = thêm biến thể + test
/// roundtrip; KHÔNG đổi `type`/ý nghĩa payload của biến thể đã phát hành (tăng
/// `version` nếu cần đổi schema payload).
#[derive(Debug, Clone, PartialEq)]
pub enum DomainEvent {
    CourseCreated(CourseCreatedData),
    EnrollmentConfirmed(EnrollmentData),
    EnrollmentWithdrawn(EnrollmentData),
    AssignmentSubmitted(AssignmentSubmittedData),
    AssignmentGraded(AssignmentGradedData),
}

impl DomainEvent {
    /// Danh sách `type` được hỗ trợ ở version envelope hiện hành.
    pub const SUPPORTED_TYPES: [&'static str; 5] = [
        "course.created",
        "enrollment.confirmed",
        "enrollment.withdrawn",
        "assignment.submitted",
        "assignment.graded",
    ];

    /// `type` toàn cục của event (khớp CHECK `roodle_outbox_event_type_check`).
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::CourseCreated(_) => "course.created",
            Self::EnrollmentConfirmed(_) => "enrollment.confirmed",
            Self::EnrollmentWithdrawn(_) => "enrollment.withdrawn",
            Self::AssignmentSubmitted(_) => "assignment.submitted",
            Self::AssignmentGraded(_) => "assignment.graded",
        }
    }

    /// Phiên bản schema payload của event.
    pub fn version(&self) -> u16 {
        OUTBOX_EVENT_VERSION
    }

    /// Loại aggregate (khớp CHECK `roodle_outbox_aggregate_type_check`).
    pub fn aggregate_type(&self) -> &'static str {
        match self {
            Self::CourseCreated(_) => "course",
            Self::EnrollmentConfirmed(_) | Self::EnrollmentWithdrawn(_) => "enrollment",
            Self::AssignmentSubmitted(_) | Self::AssignmentGraded(_) => "assignment",
        }
    }

    /// Payload JSON (luôn là object) để ghi `roodle_outbox.payload` / `data`.
    pub fn data_json(&self) -> JobsResult<serde_json::Value> {
        let value = match self {
            Self::CourseCreated(data) => to_json_value(data)?,
            Self::EnrollmentConfirmed(data) | Self::EnrollmentWithdrawn(data) => {
                to_json_value(data)?
            }
            Self::AssignmentSubmitted(data) => to_json_value(data)?,
            Self::AssignmentGraded(data) => to_json_value(data)?,
        };
        if !value.is_object() {
            return Err(JobsError::InvalidEvent(tr_fmt(
                Lang::En,
                "jobs.payload_arg0_must_be_a_json_object",
                &[("arg0", (self.event_type()).to_string())],
            )));
        }
        Ok(value)
    }

    /// Dựng lại event typed từ `type` + `data` (dùng khi đọc outbox/parse webhook).
    pub fn from_type_and_data(event_type: &str, data: serde_json::Value) -> JobsResult<Self> {
        if !data.is_object() {
            return Err(JobsError::InvalidEvent(tr_fmt(
                Lang::En,
                "jobs.data_of_event_type_must_be_a_json_object",
                &[("event_type", (event_type).to_string())],
            )));
        }
        fn parse<T: serde::de::DeserializeOwned>(
            event_type: &str,
            value: serde_json::Value,
        ) -> JobsResult<T> {
            serde_json::from_value(value)
                .map_err(|error| JobsError::InvalidEvent(format!("{event_type}: {error}")))
        }
        match event_type {
            "course.created" => Ok(Self::CourseCreated(parse(event_type, data)?)),
            "enrollment.confirmed" => Ok(Self::EnrollmentConfirmed(parse(event_type, data)?)),
            "enrollment.withdrawn" => Ok(Self::EnrollmentWithdrawn(parse(event_type, data)?)),
            "assignment.submitted" => Ok(Self::AssignmentSubmitted(parse(event_type, data)?)),
            "assignment.graded" => Ok(Self::AssignmentGraded(parse(event_type, data)?)),
            other => Err(JobsError::InvalidEvent(tr_fmt(
                Lang::En,
                "jobs.unsupported_event_type_other",
                &[("other", (other).to_string())],
            ))),
        }
    }
}

fn to_json_value<T: Serialize>(value: &T) -> JobsResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| JobsError::serialization("payload event", error))
}

// ===========================================================================
// Envelope
// ===========================================================================

/// Envelope chuẩn của một domain event (nội dung gửi webhook công khai).
///
/// Trường bắt buộc theo roadmap: `id`, `type`, `version`, `org_id`,
/// `occurred_at`, `aggregate_id`, `data`. Có thêm `aggregate_type` để bên nhận
/// lọc/định tuyến mà không phải đoán từ `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Định danh event (UUID), cũng là id để bên nhận idempotent.
    pub id: Uuid,
    /// `type`: `<aggregate>.<action>`, vd `course.created`.
    #[serde(rename = "type")]
    pub event_type: String,
    /// Phiên bản schema payload (`OUTBOX_EVENT_VERSION`).
    pub version: u16,
    /// Tổ chức sở hữu event.
    pub org_id: i64,
    /// Thời điểm event phát sinh (UTC, ISO-8601 khi serialize).
    pub occurred_at: DateTime<Utc>,
    /// Loại aggregate (`course`, `enrollment`, `assignment`).
    pub aggregate_type: String,
    /// Id aggregate trong schema (vd `roodle_course.id`).
    pub aggregate_id: i64,
    /// Payload typed đã serialize (JSON object).
    pub data: serde_json::Value,
}

impl EventEnvelope {
    /// Dựng envelope từ event typed (sinh `id` mới, `occurred_at = now`).
    pub fn new(org_id: OrgId, aggregate_id: i64, event: &DomainEvent) -> JobsResult<Self> {
        Self::with_id(Uuid::new_v4(), org_id, aggregate_id, Utc::now(), event)
    }

    /// Dựng envelope với `id`/`occurred_at` chỉ định (test/backfill).
    pub fn with_id(
        id: Uuid,
        org_id: OrgId,
        aggregate_id: i64,
        occurred_at: DateTime<Utc>,
        event: &DomainEvent,
    ) -> JobsResult<Self> {
        Ok(Self {
            id,
            event_type: event.event_type().to_string(),
            version: event.version(),
            org_id: org_id.get(),
            occurred_at,
            aggregate_type: event.aggregate_type().to_string(),
            aggregate_id,
            data: event.data_json()?,
        })
    }

    /// Serialize envelope thành JSON (thứ tự trường cố định theo struct).
    pub fn to_json_string(&self) -> JobsResult<String> {
        serde_json::to_string(self).map_err(|error| JobsError::serialization("envelope", error))
    }

    /// Parse + validate envelope từ JSON (webhook body).
    pub fn from_json_str(body: &str) -> JobsResult<Self> {
        let envelope: Self = serde_json::from_str(body)
            .map_err(|error| JobsError::InvalidEvent(format!("envelope JSON: {error}")))?;
        envelope.validate()?;
        Ok(envelope)
    }

    /// Kiểm tra version/type/tenant/aggregate của envelope.
    pub fn validate(&self) -> JobsResult<()> {
        if self.version != OUTBOX_EVENT_VERSION {
            return Err(JobsError::InvalidEvent(tr_fmt(
                Lang::En,
                "jobs.unsupported_envelope_version_arg0_supported_arg1",
                &[
                    ("arg0", (self.version).to_string()),
                    ("arg1", (OUTBOX_EVENT_VERSION).to_string()),
                ],
            )));
        }
        if !DomainEvent::SUPPORTED_TYPES.contains(&self.event_type.as_str()) {
            return Err(JobsError::InvalidEvent(tr_fmt(
                Lang::En,
                "jobs.unsupported_event_type_arg0",
                &[("arg0", (self.event_type).to_string())],
            )));
        }
        if self.org_id <= 0 {
            return Err(JobsError::InvalidEvent(
                tr(Lang::En, "jobs.org_id_must_be_0").to_string(),
            ));
        }
        if self.aggregate_id <= 0 {
            return Err(JobsError::InvalidEvent(
                tr(Lang::En, "jobs.aggregate_id_must_be_0").to_string(),
            ));
        }
        if self.aggregate_type.trim().is_empty() {
            return Err(JobsError::InvalidEvent(
                tr(Lang::En, "jobs.aggregate_type_must_not_be_empty").to_string(),
            ));
        }
        if !self.data.is_object() {
            return Err(JobsError::InvalidEvent(
                tr(Lang::En, "jobs.data_must_be_a_json_object").to_string(),
            ));
        }
        // Đảm bảo payload khớp schema typed của type tương ứng.
        DomainEvent::from_type_and_data(&self.event_type, self.data.clone())?;
        Ok(())
    }

    /// Event typed tương ứng (validate payload).
    pub fn domain_event(&self) -> JobsResult<DomainEvent> {
        DomainEvent::from_type_and_data(&self.event_type, self.data.clone())
    }
}

// ===========================================================================
// Ghi outbox cùng transaction
// ===========================================================================

/// Một event mới cần ghi vào `roodle_outbox`.
#[derive(Debug, Clone, PartialEq)]
pub struct NewOutboxEvent {
    pub event_id: Uuid,
    pub org_id: OrgId,
    pub aggregate_id: i64,
    pub occurred_at: DateTime<Utc>,
    pub event: DomainEvent,
}

impl NewOutboxEvent {
    /// Tạo event mới với `id = Uuid::new_v4()` và `occurred_at = now`.
    pub fn new(org_id: OrgId, aggregate_id: i64, event: DomainEvent) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            org_id,
            aggregate_id,
            occurred_at: Utc::now(),
            event,
        }
    }

    /// Tạo event với `id`/`occurred_at` chỉ định (test).
    pub fn with_id(
        event_id: Uuid,
        org_id: OrgId,
        aggregate_id: i64,
        occurred_at: DateTime<Utc>,
        event: DomainEvent,
    ) -> Self {
        Self {
            event_id,
            org_id,
            aggregate_id,
            occurred_at,
            event,
        }
    }

    /// Envelope tương ứng của event này.
    pub fn envelope(&self) -> JobsResult<EventEnvelope> {
        EventEnvelope::with_id(
            self.event_id,
            self.org_id,
            self.aggregate_id,
            self.occurred_at,
            &self.event,
        )
    }
}

/// Ghi event vào `roodle_outbox` trong transaction hiện tại (`&mut *tx`).
///
/// Service gọi hàm này cùng transaction với mutation nghiệp vụ để event và dữ
/// liệu cùng commit hoặc cùng rollback. Không tự mở transaction.
pub async fn enqueue(conn: &mut PgConnection, event: &NewOutboxEvent) -> JobsResult<()> {
    if event.org_id.get() <= 0 {
        return Err(JobsError::InvalidEvent(
            tr(Lang::En, "jobs.org_id_must_be_0").to_string(),
        ));
    }
    if event.aggregate_id <= 0 {
        return Err(JobsError::InvalidEvent(
            tr(Lang::En, "jobs.aggregate_id_must_be_0").to_string(),
        ));
    }
    let payload = event.event.data_json()?;
    sqlx::query(
        "insert into roodle_outbox \
         (org_id, event_id, event_type, event_version, aggregate_type, aggregate_id, payload, occurred_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(event.org_id.get())
    .bind(event.event_id)
    .bind(event.event.event_type())
    .bind(event.event.version() as i16)
    .bind(event.event.aggregate_type())
    .bind(event.aggregate_id)
    .bind(payload)
    .bind(event.occurred_at)
    .execute(conn)
    .await
    .map_err(|error| JobsError::db("insert roodle_outbox", error))?;
    Ok(())
}

/// Đăng ký webhook endpoint mới cho org (admin gọi; secret HMAC >= 16 ký tự).
#[derive(Clone, PartialEq, Eq)]
pub struct NewWebhookEndpoint {
    pub name: String,
    pub url: String,
    pub secret: String,
    /// Mẫu `type` kiểu glob: `*` (mọi event), `course.*`, `assignment.graded`.
    pub event_patterns: Vec<String>,
}

impl fmt::Debug for NewWebhookEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewWebhookEndpoint")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("secret", &"***")
            .field("event_patterns", &self.event_patterns)
            .finish()
    }
}

impl NewWebhookEndpoint {
    /// Validate thuần (không chạm DB) các ràng buộc của endpoint.
    pub fn validate(&self) -> JobsResult<()> {
        if self.name.trim().is_empty() || self.name.chars().count() > 100 {
            return Err(JobsError::Config(
                tr(
                    Lang::En,
                    "jobs.webhook_endpoint_name_must_be_1_100_characters",
                )
                .to_string(),
            ));
        }
        if !(self.url.starts_with("http://") || self.url.starts_with("https://"))
            || self.url.chars().any(char::is_whitespace)
            || self.url.len() > 2048
        {
            return Err(JobsError::Config(
                "url webhook phải là http(s)://... không khoảng trắng, <= 2048 ký tự".to_string(),
            ));
        }
        if self.secret.chars().count() < 16 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.webhook_hmac_secret_must_be_16_characters").to_string(),
            ));
        }
        if self.event_patterns.is_empty() {
            return Err(JobsError::Config(
                tr(
                    Lang::En,
                    "jobs.event_patterns_must_contain_at_least_1_pattern",
                )
                .to_string(),
            ));
        }
        for pattern in &self.event_patterns {
            let valid = !pattern.is_empty()
                && pattern.len() <= 100
                && pattern
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-*".contains(c));
            if !valid {
                return Err(JobsError::Config(tr_fmt(
                    Lang::En,
                    "jobs.invalid_event_pattern_pattern",
                    &[("pattern", format!("{:?}", pattern))],
                )));
            }
        }
        Ok(())
    }
}

/// Ghi endpoint webhook vào `roodle_webhook_endpoint` (trả id mới).
pub async fn insert_webhook_endpoint(
    conn: &mut PgConnection,
    org_id: OrgId,
    endpoint: &NewWebhookEndpoint,
) -> JobsResult<i64> {
    endpoint.validate()?;
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_webhook_endpoint (org_id, name, url, secret, event_patterns) \
         values ($1, $2, $3, $4, $5) returning id",
    )
    .bind(org_id.get())
    .bind(&endpoint.name)
    .bind(&endpoint.url)
    .bind(&endpoint.secret)
    .bind(&endpoint.event_patterns)
    .fetch_one(conn)
    .await
    .map_err(|error| JobsError::db("insert roodle_webhook_endpoint", error))?;
    Ok(id)
}

// ===========================================================================
// Claim + dispatcher
// ===========================================================================

/// Event đã được claim khỏi outbox (attempts đã tăng, lease đã đặt).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedOutboxEvent {
    pub outbox_id: i64,
    pub org_id: OrgId,
    pub event_id: Uuid,
    pub event_type: String,
    pub event_version: i16,
    pub aggregate_type: String,
    pub aggregate_id: i64,
    pub payload: serde_json::Value,
    pub occurred_at: DateTime<Utc>,
    /// Số lượt đã thử (đã tính lượt claim này).
    pub attempts: i32,
}

impl ClaimedOutboxEvent {
    /// Envelope của event đã claim (dùng làm webhook body).
    pub fn envelope(&self) -> EventEnvelope {
        EventEnvelope {
            id: self.event_id,
            event_type: self.event_type.clone(),
            version: self.event_version.max(0) as u16,
            org_id: self.org_id.get(),
            occurred_at: self.occurred_at,
            aggregate_type: self.aggregate_type.clone(),
            aggregate_id: self.aggregate_id,
            data: self.payload.clone(),
        }
    }
}

/// Cấu hình dispatcher (số event/lần, lease, retry/backoff, dead-letter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatcherConfig {
    /// Số event claim tối đa mỗi lần.
    pub batch_size: i64,
    /// Lease (giây): sau khi claim, event không được claim lại cho tới khi hết
    /// lease. Worker chết giữa chừng -> hết lease sẽ claim lại (không mất event).
    pub lease_seconds: i64,
    /// Số lượt thử tối đa cho cả event và từng delivery; hết lượt -> dead.
    pub max_attempts: i32,
    /// Backoff cơ sở (giây) cho lần thử đầu; nhân đôi mỗi lượt, chặn ở `backoff_max_seconds`.
    pub backoff_base_seconds: i64,
    /// Backoff tối đa (giây).
    pub backoff_max_seconds: i64,
    /// Tolerance timestamp chữ ký phía nhận (giây), dùng khi test/verify.
    pub signature_tolerance_seconds: i64,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            batch_size: 20,
            lease_seconds: 120,
            max_attempts: 8,
            backoff_base_seconds: 30,
            backoff_max_seconds: 3600,
            signature_tolerance_seconds: 300,
        }
    }
}

impl DispatcherConfig {
    /// Validate cấu hình.
    pub fn validate(&self) -> JobsResult<()> {
        if self.batch_size <= 0 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.batch_size_must_be_0").to_string(),
            ));
        }
        if self.lease_seconds < 0 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.lease_seconds_must_be_0").to_string(),
            ));
        }
        if self.max_attempts < 1 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.max_attempts_must_be_1").to_string(),
            ));
        }
        if self.backoff_base_seconds < 0 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.backoff_base_seconds_must_be_0").to_string(),
            ));
        }
        if self.backoff_max_seconds < self.backoff_base_seconds {
            return Err(JobsError::Config(
                tr(
                    Lang::En,
                    "jobs.backoff_max_seconds_must_be_backoff_base_seconds",
                )
                .to_string(),
            ));
        }
        if self.signature_tolerance_seconds < 0 {
            return Err(JobsError::Config(
                tr(Lang::En, "jobs.signature_tolerance_seconds_must_be_0").to_string(),
            ));
        }
        Ok(())
    }

    /// Backoff (giây) cho lượt thử thứ `attempts` (1-based).
    pub fn backoff_seconds(&self, attempts: i32) -> i64 {
        backoff_seconds(
            self.backoff_base_seconds,
            self.backoff_max_seconds,
            attempts,
        )
    }
}

/// Backoff exponential: `base * 2^(attempts-1)`, chặn ở `max_seconds`.
pub fn backoff_seconds(base_seconds: i64, max_seconds: i64, attempts: i32) -> i64 {
    let max_seconds = max_seconds.max(0);
    if base_seconds <= 0 {
        return 0;
    }
    let mut delay = base_seconds.min(max_seconds.max(base_seconds));
    for _ in 1..attempts.max(1) {
        if delay >= max_seconds {
            break;
        }
        delay = delay.saturating_mul(2);
    }
    delay.min(max_seconds)
}

/// Kết quả xử lý một event đã claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventOutcome {
    /// Tất cả endpoint khớp đã nhận (hoặc đã dead) / không có endpoint nào.
    Processed,
    /// Còn endpoint lỗi; event sẽ được claim lại sau `retry_in_seconds`.
    RetryScheduled { retry_in_seconds: i64 },
    /// Hết `max_attempts`; event đánh dấu `dead_at` (giữ dòng, không xoá).
    DeadLettered,
}

/// Báo cáo một lượt `dispatch_once`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub claimed: usize,
    pub processed: usize,
    pub retried: usize,
    pub dead_lettered: usize,
    pub deliveries_succeeded: usize,
    pub deliveries_failed: usize,
    pub deliveries_dead: usize,
}

/// Endpoint webhook đích (secret được che trong `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookEndpointTarget {
    pub id: i64,
    pub url: String,
    pub secret: String,
}

impl fmt::Debug for WebhookEndpointTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookEndpointTarget")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("secret", &"***")
            .finish()
    }
}

/// Bản ghi delivery log (`roodle_webhook_delivery`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDeliveryRecord {
    pub id: i64,
    pub org_id: OrgId,
    pub endpoint_id: i64,
    pub outbox_id: i64,
    pub event_id: Uuid,
    pub status: String,
    pub attempts: i32,
    pub last_status_code: Option<i32>,
    pub last_error: Option<String>,
    pub next_attempt_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
}

fn map_delivery_row(row: &PgRow) -> WebhookDeliveryRecord {
    WebhookDeliveryRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        endpoint_id: row.get("endpoint_id"),
        outbox_id: row.get("outbox_id"),
        event_id: row.get("event_id"),
        status: row.get("status"),
        attempts: row.get("attempts"),
        last_status_code: row.get("last_status_code"),
        last_error: row.get("last_error"),
        next_attempt_at: row.get("next_attempt_at"),
        delivered_at: row.get("delivered_at"),
    }
}

/// Đọc delivery log của một event (theo org).
pub async fn list_deliveries_for_event(
    pool: &PgPool,
    org_id: OrgId,
    event_id: Uuid,
) -> JobsResult<Vec<WebhookDeliveryRecord>> {
    let rows = sqlx::query(
        "select id, org_id, endpoint_id, outbox_id, event_id, status, attempts, \
                last_status_code, last_error, next_attempt_at, delivered_at \
         from roodle_webhook_delivery \
         where org_id = $1 and event_id = $2 \
         order by id",
    )
    .bind(org_id.get())
    .bind(event_id)
    .fetch_all(pool)
    .await
    .map_err(|error| JobsError::db("list roodle_webhook_delivery", error))?;
    Ok(rows.iter().map(map_delivery_row).collect())
}

/// Claim một batch event đến hạn: tăng `attempts`, đặt lease `next_attempt_at`,
/// dùng `FOR UPDATE SKIP LOCKED` để nhiều worker không claim trùng.
///
/// Trước khi claim, event đã hết `max_attempts` nhưng chưa xử lý sẽ được đánh
/// dấu `dead_at` (dead-letter, vẫn giữ dòng).
pub async fn claim_batch(
    pool: &PgPool,
    config: &DispatcherConfig,
) -> JobsResult<Vec<ClaimedOutboxEvent>> {
    config.validate()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| JobsError::db("begin claim outbox", error))?;

    sqlx::query(
        "update roodle_outbox \
         set dead_at = now(), \
             error = coalesce(error, 'het luot thu (max_attempts)') \
         where processed_at is null and dead_at is null \
           and attempts >= $1 and next_attempt_at <= now()",
    )
    .bind(config.max_attempts)
    .execute(&mut *tx)
    .await
    .map_err(|error| JobsError::db("dead-letter roodle_outbox", error))?;

    let rows = sqlx::query(
        "with candidate as ( \
             select id from roodle_outbox \
             where processed_at is null and dead_at is null \
               and next_attempt_at <= now() \
               and attempts < $2 \
             order by next_attempt_at, id \
             limit $1 \
             for update skip locked \
         ) \
         update roodle_outbox o \
         set attempts = o.attempts + 1, \
             next_attempt_at = now() + make_interval(secs => $3) \
         from candidate c \
         where o.id = c.id \
         returning o.id, o.org_id, o.event_id, o.event_type, o.event_version, \
                   o.aggregate_type, o.aggregate_id, o.payload, o.occurred_at, o.attempts",
    )
    .bind(config.batch_size)
    .bind(config.max_attempts)
    .bind(config.lease_seconds as f64)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| JobsError::db("claim roodle_outbox", error))?;

    tx.commit()
        .await
        .map_err(|error| JobsError::db("commit claim outbox", error))?;

    Ok(rows
        .iter()
        .map(|row| ClaimedOutboxEvent {
            outbox_id: row.get("id"),
            org_id: OrgId::new(row.get("org_id")),
            event_id: row.get("event_id"),
            event_type: row.get("event_type"),
            event_version: row.get("event_version"),
            aggregate_type: row.get("aggregate_type"),
            aggregate_id: row.get("aggregate_id"),
            payload: row.get("payload"),
            occurred_at: row.get("occurred_at"),
            attempts: row.get("attempts"),
        })
        .collect())
}

/// Dispatcher outbox -> webhook. Một instance chạy trong `roodle-worker`
/// (bước `job-worker-binary`); gọi [`OutboxDispatcher::dispatch_once`] theo nhịp.
pub struct OutboxDispatcher {
    pool: PgPool,
    transport: Arc<dyn WebhookTransport>,
    config: DispatcherConfig,
}

impl OutboxDispatcher {
    /// Tạo dispatcher; validate cấu hình ngay.
    pub fn new(
        pool: PgPool,
        transport: Arc<dyn WebhookTransport>,
        config: DispatcherConfig,
    ) -> JobsResult<Self> {
        config.validate()?;
        Ok(Self {
            pool,
            transport,
            config,
        })
    }

    pub fn config(&self) -> &DispatcherConfig {
        &self.config
    }

    /// Claim một batch (đã tăng attempts + lease). Tách riêng để test mô phỏng
    /// worker chết ngay sau khi claim (event có thể bị claim lại, không mất).
    pub async fn claim_batch(&self) -> JobsResult<Vec<ClaimedOutboxEvent>> {
        claim_batch(&self.pool, &self.config).await
    }

    /// Chạy một lượt: claim batch rồi xử lý từng event.
    pub async fn dispatch_once(&self) -> JobsResult<DispatchReport> {
        let claimed = self.claim_batch().await?;
        let mut report = DispatchReport {
            claimed: claimed.len(),
            ..DispatchReport::default()
        };
        for event in &claimed {
            let outcome = self.dispatch_event(event).await?;
            match outcome {
                EventOutcome::Processed => report.processed += 1,
                EventOutcome::RetryScheduled { .. } => report.retried += 1,
                EventOutcome::DeadLettered => report.dead_lettered += 1,
            }
            let deliveries =
                list_deliveries_for_event(&self.pool, event.org_id, event.event_id).await?;
            report.deliveries_succeeded += deliveries
                .iter()
                .filter(|d| d.status == "delivered")
                .count();
            report.deliveries_failed += deliveries.iter().filter(|d| d.status == "failed").count();
            report.deliveries_dead += deliveries.iter().filter(|d| d.status == "dead").count();
        }
        Ok(report)
    }

    /// Xử lý một event đã claim: gửi webhook tới endpoint khớp, ghi delivery
    /// log, rồi cập nhật trạng thái outbox (`processed_at` / retry / dead_at).
    pub async fn dispatch_event(&self, claimed: &ClaimedOutboxEvent) -> JobsResult<EventOutcome> {
        let envelope = claimed.envelope();
        // Event lỗi schema: không retry vô hạn, đánh dấu dead ngay.
        let body = match envelope.to_json_string() {
            Ok(body) => body,
            Err(error) => {
                self.dead_letter_outbox(
                    claimed.outbox_id,
                    &tr_fmt(
                        Lang::En,
                        "jobs.envelope_error_error",
                        &[("error", (error).to_string())],
                    ),
                )
                .await?;
                return Ok(EventOutcome::DeadLettered);
            }
        };

        let endpoints = self.matching_endpoints(claimed).await?;
        let mut retry_needed = false;
        let mut dead_endpoints = 0usize;
        let mut last_error: Option<String> = None;

        for endpoint in &endpoints {
            let (delivery_id, delivery_attempts) =
                self.upsert_delivery(claimed, endpoint.id).await?;
            let timestamp = Utc::now().timestamp();
            let signature = signature_header(&endpoint.secret, timestamp, &body);
            let request = WebhookRequest {
                url: endpoint.url.clone(),
                headers: vec![
                    ("content-type".to_string(), "application/json".to_string()),
                    (SIGNATURE_HEADER.to_string(), signature),
                    (EVENT_ID_HEADER.to_string(), claimed.event_id.to_string()),
                    (DELIVERY_ID_HEADER.to_string(), delivery_id.to_string()),
                    (TIMESTAMP_HEADER.to_string(), timestamp.to_string()),
                ],
                body: body.clone(),
            };

            match self.transport.send(request).await {
                Ok(WebhookResponse { status }) if (200..300).contains(&status) => {
                    self.mark_delivery_delivered(delivery_id, status as i32)
                        .await?;
                }
                Ok(WebhookResponse { status }) => {
                    let error = format!("HTTP {status}");
                    let outcome = self
                        .mark_delivery_failed(
                            delivery_id,
                            delivery_attempts,
                            Some(status as i32),
                            &error,
                        )
                        .await?;
                    match outcome {
                        DeliveryFinal::Dead => dead_endpoints += 1,
                        DeliveryFinal::Retry => retry_needed = true,
                    }
                    last_error = Some(format!("endpoint {}: {error}", endpoint.id));
                }
                Err(error) => {
                    let outcome = self
                        .mark_delivery_failed(delivery_id, delivery_attempts, None, &error)
                        .await?;
                    match outcome {
                        DeliveryFinal::Dead => dead_endpoints += 1,
                        DeliveryFinal::Retry => retry_needed = true,
                    }
                    last_error = Some(format!("endpoint {}: {error}", endpoint.id));
                }
            }
        }

        if retry_needed {
            if claimed.attempts >= self.config.max_attempts {
                let message = last_error.unwrap_or_else(|| "webhook delivery failed".to_string());
                self.dead_letter_outbox(claimed.outbox_id, &message).await?;
                return Ok(EventOutcome::DeadLettered);
            }
            let delay = self.config.backoff_seconds(claimed.attempts);
            let message = last_error.unwrap_or_else(|| "webhook delivery failed".to_string());
            sqlx::query(
                "update roodle_outbox \
                 set next_attempt_at = now() + make_interval(secs => $2), error = $3 \
                 where id = $1",
            )
            .bind(claimed.outbox_id)
            .bind(delay as f64)
            .bind(truncate_error(&message))
            .execute(&self.pool)
            .await
            .map_err(|error| JobsError::db("schedule retry roodle_outbox", error))?;
            return Ok(EventOutcome::RetryScheduled {
                retry_in_seconds: delay,
            });
        }

        // Tất cả endpoint đã delivered hoặc dead (iv) / không có endpoint.
        let note = if dead_endpoints > 0 {
            Some(format!(
                "{dead_endpoints} endpoint webhook dead-lettered: {}",
                last_error.unwrap_or_default()
            ))
        } else {
            None
        };
        sqlx::query("update roodle_outbox set processed_at = now(), error = $2 where id = $1")
            .bind(claimed.outbox_id)
            .bind(note.map(|value| truncate_error(&value)))
            .execute(&self.pool)
            .await
            .map_err(|error| JobsError::db("mark processed roodle_outbox", error))?;
        Ok(EventOutcome::Processed)
    }

    async fn dead_letter_outbox(&self, outbox_id: i64, error: &str) -> JobsResult<()> {
        sqlx::query("update roodle_outbox set dead_at = now(), error = $2 where id = $1")
            .bind(outbox_id)
            .bind(truncate_error(error))
            .execute(&self.pool)
            .await
            .map_err(|error| JobsError::db("dead-letter roodle_outbox", error))?;
        Ok(())
    }

    /// Endpoint active của org khớp `event_patterns`, bỏ endpoint đã delivered/dead.
    async fn matching_endpoints(
        &self,
        claimed: &ClaimedOutboxEvent,
    ) -> JobsResult<Vec<WebhookEndpointTarget>> {
        let rows = sqlx::query(
            "select e.id, e.url, e.secret \
             from roodle_webhook_endpoint e \
             where e.org_id = $1 and e.active \
               and exists ( \
                   select 1 from unnest(e.event_patterns) as pattern \
                   where $2 like replace(pattern, '*', '%') \
               ) \
               and not exists ( \
                   select 1 from roodle_webhook_delivery d \
                   where d.endpoint_id = e.id and d.event_id = $3 \
                     and d.status in ('delivered', 'dead') \
               ) \
             order by e.id",
        )
        .bind(claimed.org_id.get())
        .bind(&claimed.event_type)
        .bind(claimed.event_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| JobsError::db("select roodle_webhook_endpoint", error))?;

        Ok(rows
            .iter()
            .map(|row| WebhookEndpointTarget {
                id: row.get("id"),
                url: row.get("url"),
                secret: row.get("secret"),
            })
            .collect())
    }

    /// Tạo/cập nhật dòng delivery log cho (endpoint, event), trả `(id, attempts)`.
    async fn upsert_delivery(
        &self,
        claimed: &ClaimedOutboxEvent,
        endpoint_id: i64,
    ) -> JobsResult<(i64, i32)> {
        let row = sqlx::query(
            "insert into roodle_webhook_delivery \
             (org_id, endpoint_id, outbox_id, event_id, status, attempts, next_attempt_at) \
             values ($1, $2, $3, $4, 'pending', 1, now()) \
             on conflict (endpoint_id, event_id) do update \
             set attempts = roodle_webhook_delivery.attempts + 1, \
                 status = 'pending', \
                 updated_at = now() \
             returning id, attempts",
        )
        .bind(claimed.org_id.get())
        .bind(endpoint_id)
        .bind(claimed.outbox_id)
        .bind(claimed.event_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| JobsError::db("upsert roodle_webhook_delivery", error))?;
        Ok((row.get("id"), row.get("attempts")))
    }

    async fn mark_delivery_delivered(&self, delivery_id: i64, status: i32) -> JobsResult<()> {
        sqlx::query(
            "update roodle_webhook_delivery \
             set status = 'delivered', last_status_code = $2, last_error = null, \
                 delivered_at = now(), updated_at = now() \
             where id = $1",
        )
        .bind(delivery_id)
        .bind(status)
        .execute(&self.pool)
        .await
        .map_err(|error| JobsError::db("mark delivery delivered", error))?;
        Ok(())
    }

    async fn mark_delivery_failed(
        &self,
        delivery_id: i64,
        delivery_attempts: i32,
        status_code: Option<i32>,
        error: &str,
    ) -> JobsResult<DeliveryFinal> {
        if delivery_attempts >= self.config.max_attempts {
            sqlx::query(
                "update roodle_webhook_delivery \
                 set status = 'dead', last_status_code = $2, last_error = $3, \
                     updated_at = now() \
                 where id = $1",
            )
            .bind(delivery_id)
            .bind(status_code)
            .bind(truncate_error(error))
            .execute(&self.pool)
            .await
            .map_err(|error| JobsError::db("dead-letter roodle_webhook_delivery", error))?;
            return Ok(DeliveryFinal::Dead);
        }
        let delay = self.config.backoff_seconds(delivery_attempts);
        sqlx::query(
            "update roodle_webhook_delivery \
             set status = 'failed', last_status_code = $2, last_error = $3, \
                 next_attempt_at = now() + make_interval(secs => $4), updated_at = now() \
             where id = $1",
        )
        .bind(delivery_id)
        .bind(status_code)
        .bind(truncate_error(error))
        .bind(delay as f64)
        .execute(&self.pool)
        .await
        .map_err(|error| JobsError::db("mark delivery failed", error))?;
        Ok(DeliveryFinal::Retry)
    }
}

enum DeliveryFinal {
    Retry,
    Dead,
}

fn truncate_error(error: &str) -> String {
    if error.chars().count() <= MAX_ERROR_LEN {
        error.to_string()
    } else {
        error.chars().take(MAX_ERROR_LEN).collect()
    }
}
