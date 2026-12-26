//! `roodle-views-course` — struct Askama reference UI cho miền course/content.
//!
//! Bước roadmap `content-views` (P3, order 32). Quy tắc:
//! - Chỉ chứa view-model (struct dữ liệu thuần) + template Askama tối thiểu
//!   cần dùng; không SQL, không phụ thuộc driver DB, framework HTTP, route hay
//!   server.
//! - Route (`roodle-route-course::pages`) calls services, maps records to
//!   view-models here, and renders templates from this crate.
//! - Form POST luôn kèm trường ẩn `_csrf` (partial `partials/csrf_field.html`).

pub mod ui;

pub mod content;
pub mod course;

pub use content::{ChapterView, ContentDetailView, ContentPage, ErrorPage};
pub use course::{
    ActivityItemView, CourseCardView, CourseDetailPage, CourseDetailView, CourseListPage,
    SectionView, SelectOption,
};
pub use ui::UiText;
