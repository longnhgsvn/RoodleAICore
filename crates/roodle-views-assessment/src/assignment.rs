//! View-model trang assignment của reference UI (Askama).
//!
//! Không gọi SQL, không biết driver DB hay framework HTTP: mọi trường đã được
//! route map sẵn từ `AssignmentService`.

use askama::Template;

use crate::ui::UiText;

/// Trang chi tiết assignment `GET /assessment/assignments/{activity_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "assignment_page.html")]
pub struct AssignmentPage {
    /// Tên ứng dụng trên thanh tiêu đề.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Khóa học của assignment.
    pub course_id: i64,
    /// Tiêu đề khóa học.
    pub course_title: String,
    /// Liên kết quay lại khóa học.
    pub course_url: String,
    /// Activity id của assignment.
    pub activity_id: i64,
    /// Tiêu đề assignment.
    pub title: String,
    /// Nhãn hạn nộp (đã định dạng).
    pub due_label: String,
    /// Nhãn hạn chót (đã định dạng).
    pub cutoff_label: String,
    /// Số lần nộp tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Loại nộp chấp nhận (đã nối chuỗi).
    pub submission_types_label: String,
    /// Người xem có `grade.manage` (thấy form chấm bài).
    pub can_manage: bool,
    /// Người xem có thể nộp bài (đã ghi danh active).
    pub can_submit: bool,
    /// URL POST lưu nháp.
    pub action_draft: String,
    /// URL POST nộp bài.
    pub action_submit: String,
    /// Nội dung văn bản hiện có của bản nháp/người nộp.
    pub text_input: String,
    /// URL POST chấm bài (teacher).
    pub grade_action: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Trang lỗi HTML của reference UI assessment.
#[derive(Debug, Clone, Template)]
#[template(path = "error_page.html")]
pub struct ErrorPage {
    /// Tên ứng dụng.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Mã HTTP.
    pub status_code: u16,
    /// Tiêu đề lỗi.
    pub heading: String,
    /// Thông điệp an toàn cho người dùng.
    pub message: String,
    /// Liên kết quay lại.
    pub back_url: String,
    /// Nhãn liên kết quay lại.
    pub back_label: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}
