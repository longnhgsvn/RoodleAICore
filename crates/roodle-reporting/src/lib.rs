//! `roodle-reporting` — miền reporting của core LMS (schema `roodle_*`).
//!
//! Bước roadmap `audit-observability` (P5, order 47):
//! - [`audit`]: ghi `roodle_audit_log` **append-only** (request_id, actor, org,
//!   before/after đã che secret/PII), truy vấn chỉ đọc; không có API sửa/xóa.
//!   Migration 0012 còn chặn UPDATE/DELETE/TRUNCATE bằng trigger ở tầng DB.
//! - [`metrics`]: registry Prometheus trong bộ nhớ (counter/gauge/histogram)
//!   và render định dạng text 0.0.4, không kéo dependency mạng/monitoring.
//! - [`health`]: kiểm tra DB (`select 1`) và worker sống/chết bằng bảng
//!   heartbeat `roodle_worker_heartbeat` cho `/readyz`.
//!
//! Quy tắc ADR 0001 (R4): crate miền chỉ phụ thuộc nội bộ `roodle-core`,
//! không kéo `axum`/`askama`/`tower-http`.

pub mod audit;
pub mod health;
pub mod metrics;

pub use audit::{
    fetch_audit_logs, record_audit, record_audit_pool, AuditEntry, AuditError, AuditQuery,
    AuditRecorder, AuditResult, NewAuditEntry,
};
pub use health::{
    check_database, check_readiness, check_worker, DatabaseHealth, Readiness, WorkerHealth,
    DEFAULT_WORKER_HEARTBEAT_TTL_SECONDS,
};
pub use metrics::{MetricKind, Metrics, Registry, DEFAULT_HISTOGRAM_BUCKETS};
