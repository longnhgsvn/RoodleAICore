//! View-model trang gradebook của reference UI (Askama).

use askama::Template;

use crate::ui::UiText;

/// Một cột hạng mục điểm trong bảng gradebook.
#[derive(Debug, Clone)]
pub struct GradeItemColumnView {
    /// `roodle_grade_item.id`.
    pub id: i64,
    /// Tên hạng mục.
    pub name: String,
    /// Điểm tối đa (chuỗi số thập phân).
    pub max_points: String,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
}

/// Một ô điểm (học viên x hạng mục).
#[derive(Debug, Clone)]
pub struct GradeCellView {
    /// Hạng mục điểm của ô.
    pub item_id: i64,
    /// Điểm hiển thị (rỗng nếu chưa có).
    pub display: String,
    /// Giá trị điền sẵn cho form sửa điểm.
    pub score_input: String,
    /// Version optimistic lock hiện tại (0 = chưa có điểm).
    pub version: i32,
    /// Ô đã có điểm hay chưa.
    pub has_grade: bool,
}

/// Một dòng học viên trong bảng gradebook.
#[derive(Debug, Clone)]
pub struct GradebookRowView {
    /// Học viên.
    pub user_id: i64,
    /// Nhãn học viên.
    pub user_label: String,
    /// Các ô điểm cùng thứ tự với cột.
    pub cells: Vec<GradeCellView>,
    /// Điểm cuối khóa học (phần trăm, chuỗi số thập phân).
    pub final_score: String,
    /// Số hạng mục có điểm.
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm.
    pub missing_items: usize,
}

/// Trang gradebook `GET /assessment/courses/{course_id}/gradebook`.
#[derive(Debug, Clone, Template)]
#[template(path = "gradebook_page.html")]
pub struct GradebookPage {
    /// Tên ứng dụng.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Khóa học.
    pub course_id: i64,
    /// Tiêu đề khóa học.
    pub course_title: String,
    /// Liên kết quay lại khóa học.
    pub course_url: String,
    /// Nhãn đối tượng xem (teacher/student).
    pub audience_label: String,
    /// Các cột hạng mục.
    pub items: Vec<GradeItemColumnView>,
    /// Các dòng học viên.
    pub rows: Vec<GradebookRowView>,
    /// Người xem có `grade.manage` (thấy form nhập điểm).
    pub can_manage: bool,
    /// URL POST nhập/sửa điểm.
    pub grade_action: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}
