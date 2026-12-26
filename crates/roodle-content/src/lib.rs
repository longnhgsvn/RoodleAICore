//! `roodle-content` — miền nội dung core LMS (schema `roodle_*`).
//!
//! Bước roadmap `activity-registry` (P3, order 30). Phạm vi:
//! - [`model`]: domain thuần page/url/folder/book (validate, record), không DB.
//! - [`repo`]: hàm nhận `&mut PgConnection` ghi/đọc bảng con `roodle_page`,
//!   `roodle_url`, `roodle_folder`, `roodle_book` (+ `roodle_book_chapter`).
//! - [`service`]: [`ContentService`] đọc/cập nhật nội dung chi tiết có RBAC
//!   `content.read`/`content.manage` và optimistic lock version.
//!
//! Activity base + registry handler (tạo/sửa/move/xóa activity, tạo dòng con
//! lúc tạo activity) nằm ở `roodle-course::activity`. Hai crate cùng tầng
//! domain nên không phụ thuộc chéo (ADR 0001 R4); mỗi crate chỉ phụ thuộc
//! `roodle-core`.

pub mod model;
pub mod repo;
pub mod service;

pub use model::{
    valid_http_url, validate_book, validate_folder, validate_page, validate_url, BookChapterInput,
    BookChapterRecord, BookInput, BookNumbering, BookRecord, ContentPayload, DisplayMode,
    FolderInput, FolderRecord, PageFormat, PageInput, PageRecord, UpdateContentInput, UrlInput,
    UrlRecord, ValidatedBook, ValidatedBookChapter, ValidatedFolder, ValidatedPage, ValidatedUrl,
};
pub use service::ContentService;
