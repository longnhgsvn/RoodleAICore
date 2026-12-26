//! `roodle-views-assessment` — struct Askama reference UI cho miền đánh giá.
//!
//! Bước roadmap `assessment-api-views` (P4, order 41). Quy tắc:
//! - Chỉ chứa view-model (struct dữ liệu thuần) + template Askama tối thiểu
//!   cần dùng; không SQL, không phụ thuộc driver DB, framework HTTP, route hay
//!   server.
//! - Route (`roodle-route-assessment::pages`) gọi service lấy record, map sang
//!   view-model ở đây rồi render.
//! - Form POST luôn kèm trường ẩn `_csrf` (partial `partials/csrf_field.html`).

pub mod assignment;
pub mod attendance;
pub mod gradebook;
pub mod quiz;
pub mod ui;

pub use assignment::{AssignmentPage, ErrorPage};
pub use attendance::{
    AttendancePage, AttendanceRowView, AttendanceSessionPage, AttendanceSessionRowView,
    AttendanceSummaryView,
};
pub use gradebook::{GradeCellView, GradeItemColumnView, GradebookPage, GradebookRowView};
pub use quiz::{QuizAttemptPage, QuizPage, QuizQuestionRowView};
pub use ui::UiText;
