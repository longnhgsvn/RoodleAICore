//! Lỗi tầng lưu trữ blob.
//!
//! Lỗi blob là lỗi hạ tầng (không lộ chi tiết ra client). Service ánh xạ sang
//! `AppError` phù hợp: `InvalidKey` → 422/400 ở biên service, `TooLarge` →
//! 413, `NotFound` → 404, còn lại → `InfraError::Io`.

use roodle_core::i18n::{tr_fmt, Lang};
use roodle_core::{AppError, InfraError};

/// Lỗi thao tác blob (trait [`crate::BlobStore`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// Khóa blob không hợp lệ (rỗng, tuyệt đối, chứa `..`, ký tự lạ...).
    #[error("invalid blob key: {0}")]
    InvalidKey(String),

    /// Không tìm thấy blob theo khóa.
    #[error("blob not found: {0}")]
    NotFound(String),

    /// Dữ liệu vượt giới hạn kích thước cho phép.
    #[error("data exceeds the {limit} byte limit")]
    TooLarge { limit: u64 },

    /// Lỗi đọc/ghi tệp.
    #[error("storage error: {0}")]
    Io(String),
}

impl StorageError {
    /// Ánh xạ sang `AppError`. Lỗi không lường trước thành `InfraError::Io`
    /// (chi tiết chỉ dùng cho log, không trả client).
    pub fn into_app_error(self) -> AppError {
        match self {
            Self::InvalidKey(key) => AppError::Unprocessable {
                detail: tr_fmt(
                    Lang::En,
                    "storage.invalid_storage_key_key",
                    &[("key", (key).to_string())],
                ),
            },
            Self::NotFound(key) => {
                let _ = key;
                AppError::NotFound
            }
            Self::TooLarge { .. } => AppError::PayloadTooLarge,
            Self::Io(detail) => AppError::Infra(InfraError::io("blob", detail)),
        }
    }
}

impl From<StorageError> for AppError {
    fn from(error: StorageError) -> Self {
        error.into_app_error()
    }
}

impl From<StorageError> for InfraError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::InvalidKey(key) => InfraError::io("blob.key", key),
            StorageError::NotFound(key) => InfraError::io("blob.not_found", key),
            StorageError::TooLarge { limit } => {
                InfraError::io("blob.too_large", format!("limit={limit}"))
            }
            StorageError::Io(detail) => InfraError::io("blob", detail),
        }
    }
}
