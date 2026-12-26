//! `roodle-jobs` — nền tảng vận hành của core LMS (MIT, schema `roodle_*`).
//!
//! Bước roadmap `outbox-events` (P5, order 43):
//! - [`outbox`]: enum `DomainEvent` nội bộ, envelope có `id`, `type`, `version`,
//!   `org_id`, `occurred_at`, `aggregate_id`, `data`; ghi outbox cùng transaction
//!   với mutation nghiệp vụ; dispatcher claim bằng `FOR UPDATE SKIP LOCKED`,
//!   retry/backoff, dead-letter và delivery log.
//! - [`webhook`]: ký HMAC-SHA256 payload webhook public, xác minh chữ ký phía
//!   nhận, header chuẩn và bộ đếm idempotent theo `event id` phía bên nhận.
//!
//! Quy tắc ADR 0001 (R5): crate hạ tầng chỉ phụ thuộc nội bộ `roodle-core`,
//! không kéo axum/askama/tower-http.

pub mod outbox;
pub mod webhook;

pub use outbox::{
    backoff_seconds, claim_batch, enqueue, insert_webhook_endpoint, list_deliveries_for_event,
    AssignmentGradedData, AssignmentSubmittedData, ClaimedOutboxEvent, CourseCreatedData,
    DispatchReport, DispatcherConfig, DomainEvent, EnrollmentData, EventEnvelope, EventOutcome,
    JobsError, JobsResult, NewOutboxEvent, NewWebhookEndpoint, OutboxDispatcher,
    WebhookDeliveryRecord, WebhookEndpointTarget, OUTBOX_EVENT_VERSION,
};
pub use webhook::{
    parse_signature_header, sign_payload, signature_header, verify_signature, IdempotencyTracker,
    ReqwestTransport, SignatureError, WebhookRequest, WebhookResponse, WebhookTransport,
    DELIVERY_ID_HEADER, EVENT_ID_HEADER, SIGNATURE_HEADER, TIMESTAMP_HEADER,
};
