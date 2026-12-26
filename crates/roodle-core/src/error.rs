//! Phân loại lỗi và ánh xạ sang `application/problem+json` (RFC 9457).
//!
//! - `DomainError`: vi phạm quy tắc nghiệp vụ, thuần, không biết hạ tầng.
//! - `InfraError`: lỗi kỹ thuật (DB, I/O, timeout, dịch vụ ngoài).
//! - `AppError`: lỗi ở biên ứng dụng/HTTP, gói cả hai loại trên và map ra
//!   `ProblemDetails` để `roodle-http-common` trả về nguyên vẹn.
//!
//! Không dùng `anyhow` trong domain/app library; `anyhow` chỉ dùng ở binary.

use serde::{Deserialize, Serialize};

use crate::i18n::{error_title, tr, tr_fmt, translate_message, Lang};
use crate::money::Currency;

/// Content type chuẩn cho lỗi REST.
pub const PROBLEM_JSON_CONTENT_TYPE: &str = "application/problem+json";

/// Kết quả trả lỗi ứng dụng.
pub type AppResult<T> = Result<T, AppError>;

/// Lỗi nghiệp vụ (domain). Không chứa chi tiết hạ tầng, không leak SQL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DomainError {
    /// Giá trị không hợp lệ cho một trường/cặp enum.
    #[error("invalid value for {field}: {value}")]
    InvalidValue { field: &'static str, value: String },

    /// Không tìm thấy thực thể.
    #[error("{resource} {id} not found")]
    NotFound { resource: &'static str, id: String },

    /// Xung đột dữ liệu (trùng unique, phiên bản lệch, ...).
    #[error("conflict on {resource}: {detail}")]
    Conflict {
        resource: &'static str,
        detail: String,
    },

    /// Người dùng không có quyền thực hiện.
    #[error("not allowed: {0}")]
    Forbidden(String),

    /// Chưa xác thực hoặc phiên hết hạn.
    #[error("unauthenticated or session expired")]
    Unauthenticated,

    /// Vi phạm quy tắc nghiệp vụ (ví dụ trạng thái không cho phép thao tác).
    #[error("rule violation {rule}: {message}")]
    RuleViolation { rule: &'static str, message: String },

    /// Chuyển trạng thái không hợp lệ.
    #[error("cannot transition {entity} from {from} to {to}")]
    InvalidTransition {
        entity: &'static str,
        from: String,
        to: String,
    },

    /// Cộng/trừ hai số tiền khác tiền tệ.
    #[error("currency mismatch: {left} and {right}")]
    CurrencyMismatch { left: Currency, right: Currency },

    /// Tràn số khi tính toán tiền.
    #[error("money calculation overflow")]
    MoneyOverflow,
}

impl DomainError {
    /// Tạo lỗi giá trị không hợp lệ (tiện dụng cho `parse`).
    pub fn invalid_value(field: &'static str, value: impl Into<String>) -> Self {
        Self::InvalidValue {
            field,
            value: value.into(),
        }
    }

    /// Tạo lỗi không tìm thấy.
    pub fn not_found(resource: &'static str, id: impl std::fmt::Display) -> Self {
        Self::NotFound {
            resource,
            id: id.to_string(),
        }
    }

    /// Tạo lỗi xung đột.
    pub fn conflict(resource: &'static str, detail: impl Into<String>) -> Self {
        Self::Conflict {
            resource,
            detail: detail.into(),
        }
    }

    /// Tạo lỗi quyền.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    /// Tạo lỗi vi phạm quy tắc.
    pub fn rule_violation(rule: &'static str, message: impl Into<String>) -> Self {
        Self::RuleViolation {
            rule,
            message: message.into(),
        }
    }

    /// Tạo lỗi chuyển trạng thái.
    pub fn invalid_transition(
        entity: &'static str,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Self {
        Self::InvalidTransition {
            entity,
            from: from.into(),
            to: to.into(),
        }
    }

    /// Mã lỗi ổn định dùng cho `code` trong problem+json và i18n client.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidValue { .. } => "invalid_value",
            Self::NotFound { .. } => "not_found",
            Self::Conflict { .. } => "conflict",
            Self::Forbidden(_) => "forbidden",
            Self::Unauthenticated => "unauthenticated",
            Self::RuleViolation { .. } => "rule_violation",
            Self::InvalidTransition { .. } => "invalid_transition",
            Self::CurrencyMismatch { .. } => "currency_mismatch",
            Self::MoneyOverflow => "money_overflow",
        }
    }

    /// HTTP status tương ứng.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidValue { .. }
            | Self::RuleViolation { .. }
            | Self::CurrencyMismatch { .. } => 422,
            Self::NotFound { .. } => 404,
            Self::Conflict { .. } | Self::InvalidTransition { .. } => 409,
            Self::Forbidden(_) => 403,
            Self::Unauthenticated => 401,
            Self::MoneyOverflow => 422,
        }
    }

    /// Tiêu đề ngắn cho problem+json.
    pub fn title(&self) -> &'static str {
        match self {
            Self::InvalidValue { .. } => "Invalid value",
            Self::NotFound { .. } => "Not found",
            Self::Conflict { .. } => "Data conflict",
            Self::Forbidden(_) => "Forbidden",
            Self::Unauthenticated => "Unauthenticated",
            Self::RuleViolation { .. } => "Business rule violation",
            Self::InvalidTransition { .. } => "Invalid state transition",
            Self::CurrencyMismatch { .. } => "Currency mismatch",
            Self::MoneyOverflow => "Money overflow",
        }
    }

    /// Khóa locale cho tiêu đề lỗi.
    fn title_key(&self) -> &'static str {
        match self {
            Self::InvalidValue { .. } => "error.invalid_value",
            Self::NotFound { .. } => "error.not_found",
            Self::Conflict { .. } => "error.data_conflict",
            Self::Forbidden(_) => "error.forbidden",
            Self::Unauthenticated => "error.unauthenticated",
            Self::RuleViolation { .. } => "error.business_rule_violation",
            Self::InvalidTransition { .. } => "error.invalid_state_transition",
            Self::CurrencyMismatch { .. } => "error.currency_mismatch",
            Self::MoneyOverflow => "error.money_overflow",
        }
    }

    /// Tiêu đề lỗi theo ngôn ngữ (mặc định tiếng Anh).
    pub fn title_lang(&self, lang: Lang) -> String {
        tr(lang, self.title_key())
    }

    /// Chi tiết an toàn theo ngôn ngữ cho problem+json.
    pub fn public_detail_lang(&self, lang: Lang) -> Option<String> {
        Some(match self {
            Self::InvalidValue { field, value } => tr_fmt(
                lang,
                "error.detail.invalid_value",
                &[("field", (*field).to_string()), ("value", value.clone())],
            ),
            Self::NotFound { resource, id } => tr_fmt(
                lang,
                "error.detail.not_found",
                &[("resource", (*resource).to_string()), ("id", id.clone())],
            ),
            Self::Conflict { resource, detail } => tr_fmt(
                lang,
                "error.detail.conflict",
                &[
                    ("resource", (*resource).to_string()),
                    ("detail", translate_message(lang, detail)),
                ],
            ),
            Self::Forbidden(detail) => tr_fmt(
                lang,
                "error.detail.forbidden",
                &[("detail", translate_message(lang, detail))],
            ),
            Self::Unauthenticated => tr(lang, "error.detail.session_expired"),
            Self::RuleViolation { rule, message } => tr_fmt(
                lang,
                "error.detail.rule_violation",
                &[
                    ("rule", (*rule).to_string()),
                    ("message", translate_message(lang, message)),
                ],
            ),
            Self::InvalidTransition { entity, from, to } => tr_fmt(
                lang,
                "error.detail.invalid_transition",
                &[
                    ("entity", (*entity).to_string()),
                    ("from", from.clone()),
                    ("to", to.clone()),
                ],
            ),
            Self::CurrencyMismatch { left, right } => tr_fmt(
                lang,
                "error.detail.currency_mismatch",
                &[("left", left.to_string()), ("right", right.to_string())],
            ),
            Self::MoneyOverflow => tr(lang, "error.detail.money_overflow"),
        })
    }

    /// Danh sách lỗi theo trường theo ngôn ngữ.
    fn field_errors_lang(&self, lang: Lang) -> Vec<FieldError> {
        match self {
            Self::InvalidValue { field, value } => vec![FieldError {
                field: (*field).to_string(),
                message: tr_fmt(
                    lang,
                    "error.detail.field_invalid_value",
                    &[("value", value.clone())],
                ),
                code: Some("invalid_value".to_string()),
            }],
            Self::RuleViolation { rule, message } => vec![FieldError {
                field: (*rule).to_string(),
                message: translate_message(lang, message),
                code: Some("rule_violation".to_string()),
            }],
            Self::Conflict { resource, detail } => vec![FieldError {
                field: (*resource).to_string(),
                message: translate_message(lang, detail),
                code: Some("conflict".to_string()),
            }],
            _ => Vec::new(),
        }
    }
}

/// Lỗi hạ tầng. Chi tiết kỹ thuật chỉ dùng cho log, KHÔNG trả ra client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InfraError {
    /// Lỗi cơ sở dữ liệu; `detail` chỉ để log.
    #[error("database error during {operation}: {detail}")]
    Database {
        operation: &'static str,
        detail: String,
    },

    /// Lỗi đọc/ghi tệp hoặc thiết bị.
    #[error("I/O error during {context}: {detail}")]
    Io {
        context: &'static str,
        detail: String,
    },

    /// Quá hạn chờ.
    #[error("timeout during {operation}")]
    Timeout { operation: &'static str },

    /// Lỗi mã hoá/giải mã dữ liệu.
    #[error("serialization error during {context}: {detail}")]
    Serialization {
        context: &'static str,
        detail: String,
    },

    /// Dịch vụ ngoài trả lỗi.
    #[error("service error {service}: {detail}")]
    External {
        service: &'static str,
        detail: String,
    },

    /// Thành phần chưa sẵn sàng (DB down, hết kết nối, ...).
    #[error("component {service} is temporarily unavailable")]
    Unavailable { service: &'static str },

    /// Cấu hình sai.
    #[error("invalid configuration: {message}")]
    Config { message: String },

    /// Loại khác.
    #[error("infrastructure error: {message}")]
    Other { message: String },
}

impl InfraError {
    /// Tạo lỗi DB.
    pub fn database(operation: &'static str, detail: impl Into<String>) -> Self {
        Self::Database {
            operation,
            detail: detail.into(),
        }
    }

    /// Tạo lỗi I/O.
    pub fn io(context: &'static str, detail: impl Into<String>) -> Self {
        Self::Io {
            context,
            detail: detail.into(),
        }
    }

    /// Mã lỗi ổn định.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Database { .. } => "infra_database",
            Self::Io { .. } => "infra_io",
            Self::Timeout { .. } => "infra_timeout",
            Self::Serialization { .. } => "infra_serialization",
            Self::External { .. } => "infra_external",
            Self::Unavailable { .. } => "infra_unavailable",
            Self::Config { .. } => "infra_config",
            Self::Other { .. } => "infra_other",
        }
    }

    /// HTTP status tương ứng.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Timeout { .. } | Self::Unavailable { .. } => 503,
            _ => 500,
        }
    }

    /// Chi tiết kỹ thuật để ghi log nội bộ.
    pub fn log_detail(&self) -> String {
        self.to_string()
    }
}

/// Lỗi ứng dụng ở biên HTTP/service. Map thẳng sang problem+json.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AppError {
    /// Lỗi nghiệp vụ.
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// Lỗi hạ tầng.
    #[error(transparent)]
    Infra(#[from] InfraError),

    /// Request sai cú pháp/thiếu trường (400).
    #[error("invalid request: {detail}")]
    BadRequest { detail: String },

    /// Chưa xác thực (401).
    #[error("unauthenticated")]
    Unauthorized,

    /// Không đủ quyền (403).
    #[error("forbidden: {detail}")]
    Forbidden { detail: String },

    /// Không tìm thấy (404).
    #[error("not found")]
    NotFound,

    /// Xung đột (409).
    #[error("conflict: {detail}")]
    Conflict { detail: String },

    /// Dữ liệu không xử lý được (422).
    #[error("unprocessable: {detail}")]
    Unprocessable { detail: String },

    /// Body quá lớn (413).
    #[error("payload too large")]
    PayloadTooLarge,

    /// Content-Type không hỗ trợ (415).
    #[error("unsupported media type")]
    UnsupportedMediaType,

    /// Quá nhiều yêu cầu (429).
    #[error("too many requests")]
    TooManyRequests,

    /// Lỗi nội bộ không lường trước (500).
    #[error("internal error: {message}")]
    Internal { message: String },
}

impl AppError {
    /// Tạo lỗi 400.
    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::BadRequest {
            detail: detail.into(),
        }
    }

    /// Tạo lỗi 403.
    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::Forbidden {
            detail: detail.into(),
        }
    }

    /// Tạo lỗi 409.
    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::Conflict {
            detail: detail.into(),
        }
    }

    /// Tạo lỗi 422.
    pub fn unprocessable(detail: impl Into<String>) -> Self {
        Self::Unprocessable {
            detail: detail.into(),
        }
    }

    /// Tạo lỗi 500.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }

    /// HTTP status.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Domain(error) => error.http_status(),
            Self::Infra(error) => error.http_status(),
            Self::BadRequest { .. } => 400,
            Self::Unauthorized => 401,
            Self::Forbidden { .. } => 403,
            Self::NotFound => 404,
            Self::Conflict { .. } => 409,
            Self::PayloadTooLarge => 413,
            Self::UnsupportedMediaType => 415,
            Self::Unprocessable { .. } => 422,
            Self::TooManyRequests => 429,
            Self::Internal { .. } => 500,
        }
    }

    /// Mã lỗi ổn định.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Domain(error) => error.code(),
            Self::Infra(error) => error.code(),
            Self::BadRequest { .. } => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden { .. } => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict { .. } => "conflict",
            Self::Unprocessable { .. } => "unprocessable",
            Self::PayloadTooLarge => "payload_too_large",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::TooManyRequests => "too_many_requests",
            Self::Internal { .. } => "internal_error",
        }
    }

    /// Có nên log ở mức error kèm chi tiết hay không (lỗi 5xx).
    pub fn is_server_error(&self) -> bool {
        self.http_status() >= 500
    }

    /// Chi tiết nội bộ để ghi log (không đưa ra client).
    pub fn log_detail(&self) -> String {
        match self {
            Self::Domain(error) => error.to_string(),
            Self::Infra(error) => error.log_detail(),
            Self::Internal { message } => message.clone(),
            other => other.to_string(),
        }
    }

    /// Tiêu đề ngắn cho problem+json.
    pub fn title(&self) -> &'static str {
        match self {
            Self::Domain(error) => error.title(),
            Self::Infra(_) | Self::Internal { .. } => "System error",
            Self::BadRequest { .. } => "Invalid request",
            Self::Unauthorized => "Unauthenticated",
            Self::Forbidden { .. } => "Forbidden",
            Self::NotFound => "Not found",
            Self::Conflict { .. } => "Data conflict",
            Self::Unprocessable { .. } => "Invalid data",
            Self::PayloadTooLarge => "Payload too large",
            Self::UnsupportedMediaType => "Unsupported media type",
            Self::TooManyRequests => "Too many requests",
        }
    }

    /// Tiêu đề lỗi theo ngôn ngữ (mặc định tiếng Anh).
    pub fn title_lang(&self, lang: Lang) -> String {
        match self {
            Self::Domain(error) => error.title_lang(lang),
            Self::Infra(_) | Self::Internal { .. } => tr(lang, "error.system"),
            Self::BadRequest { .. } => tr(lang, "error.invalid_request"),
            Self::Unauthorized => tr(lang, "error.unauthenticated"),
            Self::Forbidden { .. } => tr(lang, "error.forbidden"),
            Self::NotFound => tr(lang, "error.not_found"),
            Self::Conflict { .. } => tr(lang, "error.data_conflict"),
            Self::Unprocessable { .. } => tr(lang, "error.invalid_data"),
            Self::PayloadTooLarge => tr(lang, "error.payload_too_large"),
            Self::UnsupportedMediaType => tr(lang, "error.unsupported_media_type"),
            Self::TooManyRequests => tr(lang, "error.too_many_requests"),
        }
    }

    /// Chi tiết an toàn để trả client. Lỗi 5xx không lộ chi tiết kỹ thuật.
    pub fn public_detail(&self) -> Option<String> {
        match self {
            Self::Domain(error) => Some(error.to_string()),
            Self::Infra(_) => None,
            Self::Internal { .. } => None,
            Self::BadRequest { detail }
            | Self::Forbidden { detail }
            | Self::Conflict { detail }
            | Self::Unprocessable { detail } => Some(detail.clone()),
            Self::Unauthorized | Self::NotFound => None,
            Self::PayloadTooLarge => Some("payload exceeds the allowed limit".to_string()),
            Self::UnsupportedMediaType => Some("request media type is not supported".to_string()),
            Self::TooManyRequests => Some("please try again later".to_string()),
        }
    }

    /// Chi tiết an toàn theo ngôn ngữ. Lỗi 5xx luôn trả `None`.
    pub fn public_detail_lang(&self, lang: Lang) -> Option<String> {
        match self {
            Self::Domain(error) => error.public_detail_lang(lang),
            Self::Infra(_) | Self::Internal { .. } => None,
            Self::BadRequest { detail }
            | Self::Forbidden { detail }
            | Self::Conflict { detail }
            | Self::Unprocessable { detail } => {
                if detail.trim().is_empty() {
                    let key = match self {
                        Self::BadRequest { .. } => "error.invalid_request",
                        Self::Forbidden { .. } => "error.detail.forbidden_default",
                        Self::Conflict { .. } => "error.detail.conflict_default",
                        _ => "error.detail.unprocessable_default",
                    };
                    Some(tr(lang, key))
                } else {
                    Some(translate_message(lang, detail))
                }
            }
            Self::Unauthorized => Some(tr(lang, "error.detail.unauthenticated")),
            Self::NotFound => Some(tr(lang, "error.detail.not_found_default")),
            Self::PayloadTooLarge => Some(tr(lang, "error.detail.payload_too_large")),
            Self::UnsupportedMediaType => Some(tr(lang, "error.detail.unsupported_media_type")),
            Self::TooManyRequests => Some(tr(lang, "error.detail.too_many_requests")),
        }
    }

    /// Chuyển sang `ProblemDetails`. `instance` là đường dẫn request (nếu có).
    pub fn to_problem(&self, instance: Option<&str>) -> ProblemDetails {
        self.to_problem_lang(Lang::En, instance)
    }

    /// Chuyển sang `ProblemDetails` theo ngôn ngữ của request.
    pub fn to_problem_lang(&self, lang: Lang, instance: Option<&str>) -> ProblemDetails {
        let errors = match self {
            Self::Domain(error) => error.field_errors_lang(lang),
            _ => Vec::new(),
        };
        ProblemDetails {
            type_uri: problem_type(self.code()),
            title: self.title_lang(lang),
            status: self.http_status(),
            detail: self.public_detail_lang(lang),
            instance: instance.map(|value| value.to_string()),
            code: Some(self.code().to_string()),
            errors,
        }
    }

    /// Chuỗi JSON `problem+json` (không kèm header; header lấy từ
    /// [`PROBLEM_JSON_CONTENT_TYPE`]).
    pub fn problem_json(&self, instance: Option<&str>) -> String {
        self.problem_json_lang(Lang::En, instance)
    }

    /// Chuỗi JSON `problem+json` theo ngôn ngữ của request.
    pub fn problem_json_lang(&self, lang: Lang, instance: Option<&str>) -> String {
        let problem = self.to_problem_lang(lang, instance);
        serde_json::to_string(&problem).unwrap_or_else(|_| {
            format!(
                r#"{{"title":"{}","status":500}}"#,
                error_title(lang, "internal_error")
            )
        })
    }
}

/// URI loại lỗi ổn định cho `type` của problem+json.
pub fn problem_type(code: &str) -> String {
    format!("urn:roodle:problem:{code}")
}

/// Chi tiết lỗi gắn với một trường (dùng cho form/DTO validation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldError {
    /// Tên trường hoặc tên quy tắc.
    pub field: String,
    /// Thông điệp cho người dùng.
    pub message: String,
    /// Mã lỗi ổn định (tuỳ chọn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// Thân lỗi RFC 9457 (`application/problem+json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemDetails {
    /// URI loại lỗi, ví dụ `urn:roodle:problem:not_found`.
    #[serde(rename = "type")]
    pub type_uri: String,
    /// Tiêu đề ngắn, ổn định theo loại lỗi.
    pub title: String,
    /// HTTP status code.
    pub status: u16,
    /// Thông điệp an toàn cho người dùng.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Đường dẫn request gây lỗi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Mã lỗi ứng dụng ổn định.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Lỗi theo từng trường (rỗng thì không serialize).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldError>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_error_status_and_code() {
        let error = DomainError::not_found("course", 42);
        assert_eq!(error.code(), "not_found");
        assert_eq!(error.http_status(), 404);
        assert_eq!(error.to_string(), "course 42 not found");

        assert_eq!(
            DomainError::invalid_value("status", "nope").http_status(),
            422
        );
        assert_eq!(DomainError::Unauthenticated.http_status(), 401);
        assert_eq!(DomainError::forbidden("x").http_status(), 403);
        assert_eq!(DomainError::conflict("course", "dup").http_status(), 409);
        assert_eq!(
            DomainError::invalid_transition("course", "archived", "draft").http_status(),
            409
        );
    }

    #[test]
    fn infra_error_never_leaks_detail() {
        let infra = InfraError::database("SELECT user", "password=secret host=10.0.0.1");
        let app: AppError = infra.into();
        assert_eq!(app.http_status(), 500);
        assert!(app.public_detail().is_none());
        let json = app.problem_json(Some("/api/v1/users"));
        assert!(!json.contains("secret"), "problem json leak: {json}");
        assert!(!json.contains("password"), "problem json leak: {json}");
        assert!(json.contains("\"status\":500"));
        assert!(json.contains("urn:roodle:problem:infra_database"));
        assert!(app.log_detail().contains("SELECT user"));
    }

    #[test]
    fn unavailable_is_503() {
        let app = AppError::from(InfraError::Unavailable {
            service: "database",
        });
        assert_eq!(app.http_status(), 503);
        assert!(app.is_server_error());
    }
}
