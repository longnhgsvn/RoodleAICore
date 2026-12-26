// Test render a11y cơ bản của `roodle-views-engagement` (order 53).
//
// Chạy:
//   ./scripts/cargo.sh test -p roodle-views-engagement

use askama::Template;
use roodle_core::i18n::Lang;
use roodle_views_engagement::{
    CalendarPage, ErrorPage, NotificationRowView, NotificationsPage, UiText,
};

fn notifications_page() -> NotificationsPage {
    NotificationsPage {
        active: "notifications",
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Thông báo".to_string(),
        user_label: "Người dùng #1".to_string(),
        notice: String::new(),
        error: String::new(),
        unread_count: 1,
        items: vec![NotificationRowView {
            id: 3,
            kind: "course.updated".to_string(),
            payload_summary: "Khóa học đã cập nhật".to_string(),
            created_label: "05/01/2026 01:00 UTC".to_string(),
            read_label: String::new(),
            is_read: false,
            action_read: "/notifications/3/read".to_string(),
        }],
        action_read_all: "/notifications/read-all".to_string(),
        csrf_token: "csrf-abc".to_string(),
    }
}

#[test]
fn engagement_layout_has_a11y_basics() {
    let html = notifications_page().render().expect("render thông báo");
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("<main id=\"main\" class=\"page\">"));
    assert!(html.contains(":focus-visible"));
    assert!(html.contains("aria-label=\"Engagement\""));
    assert!(html.contains("aria-current=\"page\""));
}

#[test]
fn engagement_calendar_and_error_render() {
    let calendar = CalendarPage {
        active: "calendar",
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Lịch".to_string(),
        user_label: "Người dùng #1".to_string(),
        events: vec![],
        csrf_token: "csrf-abc".to_string(),
    };
    let html = calendar.render().expect("render lịch");
    assert!(html.contains("skip-link"));
    assert!(html.contains("<main id=\"main\" class=\"page\">"));

    let error = ErrorPage {
        active: "",
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Lỗi".to_string(),
        user_label: "Người dùng #1".to_string(),
        status_code: 404,
        heading: "Không tìm thấy".to_string(),
        message: "Nội dung không tồn tại.".to_string(),
        back_url: "/notifications".to_string(),
        back_label: "Về trang thông báo".to_string(),
    };
    let html = error.render().expect("render lỗi");
    assert!(html.contains("skip-link"));
    assert!(html.contains("aria-label=\"Engagement\""));
}

#[test]
fn engagement_vietnamese_labels_from_locale() {
    let mut page = notifications_page();
    page.ui = UiText::new(Lang::Vi);
    let html = page.render().expect("render thông báo tiếng Việt");
    assert!(html.contains("Thông báo của tôi"));
    assert!(html.contains("Đánh dấu đã đọc"));
    assert!(html.contains("aria-label=\"Tương tác\""));
    assert!(html.contains("lang=\"vi\""));
    assert!(!html.contains("My notifications"));
}
