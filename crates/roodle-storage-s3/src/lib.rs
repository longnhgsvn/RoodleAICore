//! `roodle-storage-s3` — adapter S3 (SigV4) cho port [`roodle_storage::BlobStore`].
//!
//! Bước roadmap `storage-s3` (P5, order 46). Phạm vi:
//! - [`config`]: [`S3Config`] đọc từ env `ROODLE_STORAGE_S3_*`, validate endpoint/
//!   bucket/region/prefix; `Debug` che credential.
//! - [`sign`]: ký AWS SigV4 (HMAC-SHA256) path-style + virtual-hosted, test với
//!   vector chuẩn của AWS.
//! - [`store`]: [`S3BlobStore`] triển khai `stage/commit/abort/put/get/delete/exists`.
//!
//! Crate này **tùy chọn**: `roodle-core`, `roodle-storage` và `roodle-server`
//! không phụ thuộc nó; local storage vẫn là mặc định dev. Production chọn S3 ở
//! composition root bằng [`S3BlobStore::from_env`].
//!
//! Bảo mật: credential chỉ đọc từ env, không hard-code, không in trong `Debug`
//! hay thông báo lỗi (xem test `khong_lo_secret_trong_debug_va_loi`).

pub mod config;
pub mod sign;
pub mod store;

pub use config::S3Config;
pub use sign::{sha256_hex, sign_request, S3Credentials, SignInput, SignedHeaders};
pub use store::S3BlobStore;
