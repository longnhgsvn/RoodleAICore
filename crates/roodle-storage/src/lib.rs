//! `roodle-storage` — hạ tầng lưu trữ file riêng tư của core LMS (MIT).
//!
//! Bước roadmap `content-files` (P3, order 31). Phạm vi:
//! - [`blob`]: port object-safe [`BlobStore`] + [`LocalBlobStore`] đọc/ghi dưới
//!   `storage_dir`, stage tệp tạm + sha256 + chặn size + validate khóa chống
//!   path traversal.
//! - [`config`]: [`UploadConfig`] (giới hạn size/MIME), [`ScanStatus`],
//!   [`VirusScanner`] hook và helper MIME/tên tệp.
//! - [`service`]: [`FileService`] upload stream → `roodle_file`, download kiểm
//!   quyền course/file rồi stream; không dùng `ServeDir` public.
//!
//! Chỉ phụ thuộc nội bộ `roodle-core` (ADR 0001 R5).

pub mod blob;
pub mod config;
pub mod error;
pub mod service;

pub use blob::{
    bytes_stream, read_stream, validate_key, BlobMeta, BlobStore, BlobStream, LocalBlobStore,
    StagedBlob, SNIFF_LEN,
};
pub use config::{normalize_mime, sanitize_original_name, sniff_mime, ScanStatus, UploadConfig};
pub use error::StorageError;
pub use service::{
    DownloadFile, FileRecord, FileService, ScanRequest, UploadFileInput, VirusScanner,
};
