//! `roodle-core` — kernel for Roodle Core LMS (MIT, clean `roodle_*` schema).
//!
//! Crate này chỉ chứa kiểu dữ liệu và khái niệm nền, không phụ thuộc crate nội
//! bộ nào và không kéo web/db/view stack (`axum`, `sqlx`, `askama`, `tokio`,
//! `tower-http`). Xem `docs/adr/0001-core-layers.md` mục 3 và 5:
//!
//! - `id`: newtype ID (`OrgId`, `UserId`, `CourseId`, `ActivityId`,
//!   `SubmissionId`, `QuestionId`, `AttemptId`).
//! - `money`: `Currency` (ISO 4217) và `Money` lưu số nguyên đơn vị nhỏ.
//! - `error`: `DomainError`, `InfraError`, `AppError` và ánh xạ `problem+json`.
//! - `context`: `RequestContext`, port `Clock`.
//! - `pagination`: `Pagination` và `Page<T>`.
//! - `capability`: `Capability`, `Scope`, `Permission`.
//! - `status`: enum trạng thái nghiệp vụ dùng chung (parse/serialize ổn định).

pub mod capability;
pub mod clock;
pub mod context;
pub mod error;
pub mod id;
pub mod i18n;
pub mod money;
pub mod pagination;
pub mod redact;
pub mod status;

pub use capability::{Capability, Permission, Scope};
pub use clock::{Clock, FixedClock, SystemClock};
pub use context::RequestContext;
pub use error::{
    AppError, AppResult, DomainError, FieldError, InfraError, ProblemDetails,
    PROBLEM_JSON_CONTENT_TYPE,
};
pub use id::{
    ActivityId, AttemptId, CategoryId, CourseId, FileId, OrgId, QuestionId, SubmissionId, UserId,
};
pub use i18n::Lang;
pub use money::{Currency, Money};
pub use pagination::{Page, Pagination, DEFAULT_LIMIT, MAX_LIMIT};
pub use redact::{redact_json, redact_query, redact_text, redact_uri, REDACTED};
pub use status::{ActivityStatus, AttemptStatus, CourseStatus, EnrollmentStatus, SubmissionStatus};

/// Phiên bản schema/semantic của kernel, dùng cho audit và `/api/v1` về sau.
pub const KERNEL_VERSION: &str = "0.1.0";
