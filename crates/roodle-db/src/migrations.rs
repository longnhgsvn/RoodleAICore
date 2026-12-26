//! Runner migration cho schema core `roodle_*` (thư mục `migrations_core/`).
//!
//! - Path cố định, nhúng compile-time bằng [`sqlx::migrate!`] (`../../migrations_core`
//!   tính từ `CARGO_MANIFEST_DIR` của crate này), KHÔNG phụ thuộc cwd lúc chạy.
//! - Migration đã phát hành KHÔNG được sửa: sqlx lưu checksum SHA-384 trong bảng
//!   `_sqlx_migrations` và trả `MigrateError::VersionMismatch` nếu nội dung file đã
//!   chạy bị đổi. Thay đổi schema = thêm file `000N_<mo_ta>.sql` additive.
//! - Mỗi migration được sqlx bọc transaction riêng (file SQL không chứa
//!   `BEGIN`/`COMMIT`), phù hợp quy ước ở `docs/13-core-schema.md`.

use sqlx::migrate::{MigrateError, Migration, Migrator};
use sqlx::PgPool;

/// Đường dẫn tương đối (từ crate `roodle-db`) tới thư mục migration core.
pub const MIGRATIONS_DIR_REL: &str = "../../migrations_core";

/// Tên thư mục migration core ở gốc workspace (cố định, không đổi).
pub const MIGRATIONS_DIR: &str = "migrations_core";

/// Migrator nhúng compile-time từ `migrations_core/`.
///
/// `migrations` là danh sách migration đã resolve (version, description, checksum).
pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations_core");

/// Chạy toàn bộ migration còn thiếu trên pool đã cấu hình.
///
/// Idempotent: gọi nhiều lần không chạy lại migration đã apply; sqlx dùng khoá
/// advisory (`_sqlx_migrations`) để tránh hai instance chạy chồng.
pub async fn run(pool: &PgPool) -> Result<(), MigrateError> {
    MIGRATOR.run(pool).await
}

/// Danh sách migration đã nhúng compile-time (đúng thứ tự version tăng dần).
pub fn embedded_migrations() -> &'static [Migration] {
    &MIGRATOR.migrations
}

/// Danh sách version đã nhúng (dùng cho test/kiểm tra nhanh, không cần DB).
pub fn embedded_versions() -> Vec<(i64, &'static str)> {
    embedded_migrations()
        .iter()
        .map(|m| (m.version, m.description.as_ref()))
        .collect()
}
