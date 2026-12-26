//! View-model trang điểm danh của reference UI (Askama).

use askama::Template;

use crate::ui::UiText;

/// Một buổi điểm danh trong danh sách khóa học.
#[derive(Debug, Clone)]
pub struct AttendanceSessionRowView {
    /// Buổi điểm danh.
    pub id: i64,
    /// Tiêu đề buổi.
    pub title: String,
    /// Nhãn bắt đầu.
    pub starts_label: String,
    /// Nhãn kết thúc.
    pub ends_label: String,
    /// Nhãn trạng thái.
    pub status_label: String,
    /// Liên kết tới trang buổi điểm danh.
    pub open_url: String,
}

/// Tổng hợp điểm danh một học viên.
#[derive(Debug, Clone)]
pub struct AttendanceSummaryView {
    /// Học viên.
    pub user_id: i64,
    /// Nhãn học viên.
    pub user_label: String,
    /// Có mặt.
    pub present: i64,
    /// Vắng.
    pub absent: i64,
    /// Đi muộn.
    pub late: i64,
    /// Vắng có phép.
    pub excused: i64,
    /// Tổng bản ghi.
    pub recorded: i64,
    /// Có mặt hoặc muộn.
    pub attended: i64,
    /// Tổng số buổi không hủy.
    pub total_sessions: i64,
    /// Tỉ lệ tham gia phần trăm (chuỗi số thập phân).
    pub rate: String,
}

/// Trang điểm danh khóa học `GET /assessment/courses/{course_id}/attendance`.
#[derive(Debug, Clone, Template)]
#[template(path = "attendance_page.html")]
pub struct AttendancePage {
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
    /// Các buổi điểm danh.
    pub sessions: Vec<AttendanceSessionRowView>,
    /// Số buổi không hủy.
    pub sessions_count: i64,
    /// Tổng bản ghi điểm danh.
    pub recorded: i64,
    /// Tổng lượt tham gia.
    pub attended: i64,
    /// Tỉ lệ tham gia toàn khóa (chuỗi số thập phân).
    pub report_rate: String,
    /// Tổng hợp theo học viên.
    pub summaries: Vec<AttendanceSummaryView>,
    /// Người xem có `assessment.manage` (thấy form tạo buổi).
    pub can_manage: bool,
    /// URL POST tạo buổi.
    pub create_action: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Một dòng học viên trong trang điểm danh một buổi.
#[derive(Debug, Clone)]
pub struct AttendanceRowView {
    /// Học viên.
    pub user_id: i64,
    /// Nhãn học viên.
    pub user_label: String,
    /// Mã trạng thái (`present|absent|late|excused`, rỗng nếu chưa điểm danh).
    pub status: String,
    /// Nhãn trạng thái.
    pub status_label: String,
    /// Ghi chú.
    pub note: String,
    /// Đã có bản ghi điểm danh hay chưa.
    pub has_record: bool,
}

/// Trang điểm danh một buổi `GET /assessment/attendance/sessions/{session_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "attendance_session_page.html")]
pub struct AttendanceSessionPage {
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
    /// Liên kết quay lại trang điểm danh khóa học.
    pub course_url: String,
    /// Buổi điểm danh.
    pub session_id: i64,
    /// Tiêu đề buổi.
    pub session_title: String,
    /// Nhãn bắt đầu.
    pub starts_label: String,
    /// Nhãn kết thúc.
    pub ends_label: String,
    /// Nhãn trạng thái buổi.
    pub status_label: String,
    /// Các dòng học viên.
    pub rows: Vec<AttendanceRowView>,
    /// Người xem có `assessment.manage` (thấy form điểm danh).
    pub can_manage: bool,
    /// URL POST điểm danh.
    pub action_url: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}
