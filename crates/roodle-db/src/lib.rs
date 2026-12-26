//! `roodle-db` — hạ tầng DB dùng chung cho core LMS Roodle (MIT, schema `roodle_*`).
//!
//! Phạm vi hiện tại: runner migration `sqlx` cho thư mục `migrations_core/` ở gốc
//! workspace. Crate chỉ kéo `sqlx` (không axum/askama/tower-http), phù hợp tầng
//! hạ tầng theo `docs/adr/0001-core-layers.md` (R5).
//!
//! Quy tắc migration:
//! - Thư mục cố định `migrations_core/` (không đổi theo cwd hay biến môi trường).
//! - Migration đã phát hành **không được sửa**; `sqlx` lưu checksum SHA-384 trong
//!   `_sqlx_migrations` và sẽ báo lỗi `MigrateError::VersionMismatch` nếu file cũ
//!   bị thay đổi. Thay đổi schema phải là file mới `000N_<mo_ta>.sql` (additive),
//!   kèm test fresh DB (`tests/migrations.rs`).
//! - Bảng `_sqlx_migrations` là bảng metadata của runner (sqlx tự tạo), không
//!   phải bảng nghiệp vụ; mọi bảng nghiệp vụ đều có tiền tố `roodle_`.

pub mod migrations;
