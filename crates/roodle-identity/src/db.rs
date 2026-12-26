//! Helper lỗi DB dùng chung cho các service identity.

use roodle_core::i18n::{tr_fmt, Lang};
use roodle_core::{AppError, InfraError};

/// Lỗi hạ tầng DB kèm tên thao tác (chi tiết chỉ để log, không trả client).
pub(crate) fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

/// Ánh xạ lỗi sqlx: vi phạm unique → `409 Conflict`, FK/CHECK → `422`.
pub(crate) fn map_db_error(operation: &'static str, error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &error {
        match db.code().as_deref() {
            Some("23505") => {
                return AppError::Conflict {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_unique_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23503") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_invalid_reference",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23514") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_data_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23502") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "identity.operation_missing_required_field",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            _ => {}
        }
    }
    db_err(operation, error)
}
