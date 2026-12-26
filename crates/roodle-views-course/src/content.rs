//! View-model trang nội dung cơ bản + trang lỗi của reference UI (Askama).
//!
//! Route đã render/sanitize HTML nội dung trước khi đưa vào `body_html`
//! (`ammonia` cho page HTML, `<pre>` escape cho text); view chỉ hiển thị.

use askama::Template;

use crate::ui::UiText;

/// Chương sách đã render an toàn.
#[derive(Debug, Clone)]
pub struct ChapterView {
    /// Thứ tự chương.
    pub position: i32,
    /// Tiêu đề chương.
    pub title: String,
    /// HTML nội dung chương đã sanitize.
    pub body_html: String,
}

/// Chi tiết nội dung của một activity (page/url/folder/book...).
#[derive(Debug, Clone)]
pub struct ContentDetailView {
    /// `roodle_activity.id`.
    pub id: i64,
    /// Kind (`page|url|folder|book`...).
    pub kind: String,
    /// Nhãn kind tiếng Việt.
    pub kind_label: String,
    /// Tiêu đề activity.
    pub title: String,
    /// Hiển thị cho học viên.
    pub visible: bool,
    /// Nhãn trạng thái.
    pub status_label: String,
    /// Nhãn thời điểm cập nhật.
    pub updated_label: String,
    /// HTML nội dung đã render/sanitize ở route (rỗng nếu không có).
    pub body_html: String,
    /// Liên kết ngoài (với kind `url`).
    pub link_url: String,
    /// Mô tả ngắn (folder/book).
    pub intro: String,
    /// Danh sách chương (với kind `book`).
    pub chapters: Vec<ChapterView>,
}

/// Trang nội dung cơ bản `GET /course/{course_id}/content/{activity_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "content_page.html")]
pub struct ContentPage {
    /// Tên ứng dụng.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Khóa học chứa activity.
    pub course_id: i64,
    /// Tiêu đề khóa học.
    pub course_title: String,
    /// Liên kết quay lại khóa học.
    pub course_url: String,
    /// Nội dung activity.
    pub activity: ContentDetailView,
    /// Người xem có thể sửa (`content.manage`).
    pub can_manage: bool,
    /// URL POST cập nhật nội dung trang (kèm CSRF).
    pub form_action: String,
    /// Version optimistic lock hiện tại của activity.
    pub version: i32,
    /// Giá trị ban đầu của ô tiêu đề.
    pub title_input: String,
    /// Giá trị ban đầu của ô nội dung.
    pub body_input: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Trang thông báo lỗi/trạng thái tối thiểu dùng chung cho reference UI.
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
    /// Mã HTTP (404, 403, 401...).
    pub status_code: u16,
    /// Tiêu đề thông báo.
    pub heading: String,
    /// Nội dung thông báo.
    pub message: String,
    /// Liên kết quay lại.
    pub back_url: String,
    /// Nhãn liên kết quay lại.
    pub back_label: String,
    /// CSRF token của phiên (rỗng nếu ẩn danh).
    pub csrf_token: String,
}
