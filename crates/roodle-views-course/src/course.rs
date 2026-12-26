//! View-model trang khóa học của reference UI (Askama).
//!
//! Không gọi SQL, không biết driver DB hay framework HTTP: mọi trường đã được route map sẵn
//! từ `CourseService`/`ActivityService`.

use askama::Template;

use crate::ui::UiText;

/// Thẻ khóa học trong danh sách `/courses`.
#[derive(Debug, Clone)]
pub struct CourseCardView {
    /// `roodle_course.id`.
    pub id: i64,
    /// Mã khóa học.
    pub code: String,
    /// Tiêu đề.
    pub title: String,
    /// Mô tả ngắn (đã chuẩn hóa, rỗng nếu không có).
    pub summary: String,
    /// Mã trạng thái (`draft|published|archived`).
    pub status: String,
    /// Nhãn trạng thái tiếng Việt.
    pub status_label: String,
    /// Nhãn bắt đầu (rỗng nếu chưa đặt).
    pub start_label: String,
    /// Nhãn kết thúc (rỗng nếu chưa đặt).
    pub end_label: String,
    /// Liên kết chi tiết `/course/{id}`.
    pub detail_url: String,
}

/// Một lựa chọn trong `<select>` của biểu mẫu.
#[derive(Debug, Clone)]
pub struct SelectOption {
    /// Giá trị gửi đi.
    pub value: String,
    /// Nhãn hiển thị.
    pub label: String,
}

/// Trang danh sách khóa học `GET /courses`.
#[derive(Debug, Clone, Template)]
#[template(path = "course_list.html")]
pub struct CourseListPage {
    /// Tên ứng dụng trên thanh tiêu đề.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Danh sách khóa học của trang hiện tại.
    pub courses: Vec<CourseCardView>,
    /// Tổng số khóa học hiển thị.
    pub total: usize,
    /// Cursor trang kế tiếp (rỗng nếu hết).
    pub next_cursor: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên (hiển thị trong partial form nếu có form).
    pub csrf_token: String,
}

/// Activity tóm tắt trong cây nội dung khóa học.
#[derive(Debug, Clone)]
pub struct ActivityItemView {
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
    /// Thứ tự trong khóa học.
    pub position: i32,
    /// Liên kết nội dung `/course/{course_id}/content/{id}`.
    pub open_url: String,
}

/// Một section cùng hoạt động bên trong.
#[derive(Debug, Clone)]
pub struct SectionView {
    /// `roodle_course_section.id`.
    pub id: i64,
    /// Tiêu đề section.
    pub title: String,
    /// Thứ tự.
    pub position: i32,
    /// Hiển thị cho học viên.
    pub visible: bool,
    /// Activity thuộc section này.
    pub activities: Vec<ActivityItemView>,
}

/// Chi tiết khóa học đã map từ `CourseRecord`.
#[derive(Debug, Clone)]
pub struct CourseDetailView {
    /// `roodle_course.id`.
    pub id: i64,
    /// Mã khóa học.
    pub code: String,
    /// Tiêu đề.
    pub title: String,
    /// Mô tả ngắn.
    pub summary: String,
    /// Mã trạng thái.
    pub status: String,
    /// Nhãn trạng thái tiếng Việt.
    pub status_label: String,
    /// Tên danh mục.
    pub category_name: String,
    /// Nhãn bắt đầu.
    pub start_label: String,
    /// Nhãn kết thúc.
    pub end_label: String,
    /// Nhãn thời điểm tạo.
    pub created_label: String,
}

/// Trang chi tiết khóa học `GET /course/{course_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "course_detail.html")]
pub struct CourseDetailPage {
    /// Tên ứng dụng.
    pub app_name: String,
    /// Cầu nối i18n theo ngôn ngữ request.
    pub ui: UiText,
    /// Tiêu đề trang.
    pub page_title: String,
    /// Nhãn người xem.
    pub user_label: String,
    /// Khóa học.
    pub course: CourseDetailView,
    /// Các section theo thứ tự.
    pub sections: Vec<SectionView>,
    /// Activity chưa xếp section.
    pub ungrouped: Vec<ActivityItemView>,
    /// Tổng số activity hiển thị.
    pub activity_count: usize,
    /// Người xem có thể thêm nội dung (`content.manage`).
    pub can_manage: bool,
    /// URL POST tạo nội dung mới (`/course/{id}/content`).
    pub create_action: String,
    /// Lựa chọn loại nội dung cho form tạo.
    pub kind_options: Vec<SelectOption>,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}
