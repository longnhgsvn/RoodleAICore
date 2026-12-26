//! `roodle-views-engagement` — struct Askama reference UI cho miền tương tác.
//!
//! Bước roadmap `notification-calendar` (P5, order 45). Quy tắc:
//! - Chỉ chứa view-model thuần + template Askama tối thiểu; không SQL, không
//!   axum, không route/server.
//! - Route (`roodle-route-engagement::pages`) map record từ service sang
//!   view-model ở đây rồi render.
//! - Form POST luôn kèm `_csrf` (partial `partials/csrf_field.html`).

use askama::Template;

pub mod ui;

pub use ui::UiText;

/// Trang thông báo in-app `GET /notifications`.
#[derive(Debug, Clone, Template)]
#[template(path = "notifications_page.html")]
pub struct NotificationsPage {
    /// Mục nav đang hoạt động (`notifications`).
    pub active: &'static str,
    /// Tên ứng dụng trên thanh tiêu đề.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// Số thông báo chưa đọc.
    pub unread_count: i64,
    /// Danh sách thông báo (mới nhất trước).
    pub items: Vec<NotificationRowView>,
    /// URL POST đánh dấu tất cả đã đọc.
    pub action_read_all: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Một dòng thông báo trên trang.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationRowView {
    /// Khoá thông báo.
    pub id: i64,
    /// Mã loại.
    pub kind: String,
    /// Tóm tắt payload (đã cắt ngắn).
    pub payload_summary: String,
    /// Nhãn thời điểm tạo.
    pub created_label: String,
    /// Nhãn thời điểm đã đọc (rỗng nếu chưa đọc).
    pub read_label: String,
    /// Đã đọc chưa.
    pub is_read: bool,
    /// URL POST đánh dấu đã đọc.
    pub action_read: String,
}

/// Trang lịch `GET /calendar`.
#[derive(Debug, Clone, Template)]
#[template(path = "calendar_page.html")]
pub struct CalendarPage {
    /// Mục nav đang hoạt động (`calendar`).
    pub active: &'static str,
    /// Tên ứng dụng.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Danh sách sự kiện đã lọc quyền.
    pub events: Vec<CalendarEventRowView>,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Một dòng sự kiện lịch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEventRowView {
    /// Khoá sự kiện.
    pub id: i64,
    /// Tiêu đề.
    pub title: String,
    /// Mức hiển thị.
    pub visibility: String,
    /// Loại sự kiện.
    pub kind: String,
    /// Nhãn thời gian bắt đầu - kết thúc.
    pub time_label: String,
    /// Mô tả (có thể rỗng).
    pub description: String,
}

/// Trang lỗi HTML của reference UI engagement.
#[derive(Debug, Clone, Template)]
#[template(path = "error_page.html")]
pub struct ErrorPage {
    /// Mục nav đang hoạt động (rỗng với trang lỗi).
    pub active: &'static str,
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
}
