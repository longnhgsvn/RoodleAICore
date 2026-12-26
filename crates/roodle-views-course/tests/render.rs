// Test render Askama của crate `roodle-views-course` (không DB, không router).
//
// Chạy:
//   ./scripts/cargo.sh test -p roodle-views-course --test render
//
// Kiểm chứng:
// - Template Askama compile và render thành HTML đúng nội dung.
// - Tự escape HTML mặc định (tiêu đề có <script> không chèn thô).
// - View-model nhận HTML đã sanitize (`|safe`) hiển thị đúng.
// - Form có trường ẩn `_csrf` lấy từ view-model.

use askama::Template;
use roodle_core::i18n::Lang;
use roodle_views_course::{
    ActivityItemView, ChapterView, ContentDetailView, ContentPage, CourseCardView,
    CourseDetailPage, CourseDetailView, CourseListPage, ErrorPage, SectionView, SelectOption,
    UiText,
};

fn course_list_page() -> CourseListPage {
    CourseListPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Danh sách khóa học".to_string(),
        user_label: "Người dùng #1".to_string(),
        courses: vec![CourseCardView {
            id: 7,
            code: "CS101".to_string(),
            title: "Nhập môn CNTT".to_string(),
            summary: "Khóa học mẫu".to_string(),
            status: "published".to_string(),
            status_label: "Đang mở".to_string(),
            start_label: "01/01/2026".to_string(),
            end_label: "01/06/2026".to_string(),
            detail_url: "/course/7".to_string(),
        }],
        total: 1,
        next_cursor: "7".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    }
}

#[test]
fn render_course_list_page() {
    let html = course_list_page().render().expect("render danh sách");
    assert!(html.contains("Danh sách khóa học"));
    assert!(html.contains("Nhập môn CNTT"));
    assert!(html.contains("href=\"/course/7\""));
    assert!(html.contains("badge-published"));
    assert!(html.contains("cursor=7"));
    assert!(html.contains("Roodle LMS"));
    // A11y (order 53): skip link, main#main, focus-visible.
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("<main id=\"main\" class=\"page\">"));
    assert!(html.contains(":focus-visible"));
}

#[test]
fn render_course_list_escapes_user_data() {
    let mut page = course_list_page();
    page.courses[0].title = "<script>alert(1)</script>".to_string();
    let html = page.render().expect("render escape");
    assert!(!html.contains("<script>alert(1)</script>"), "{html}");
    assert!(
        html.contains("&#60;script&#62;alert(1)&#60;/script&#62;"),
        "{html}"
    );
}

#[test]
fn render_course_detail_with_csrf_form() {
    let page = CourseDetailPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Nhập môn CNTT".to_string(),
        user_label: "Người dùng #1".to_string(),
        course: CourseDetailView {
            id: 7,
            code: "CS101".to_string(),
            title: "Nhập môn CNTT".to_string(),
            summary: "Tóm tắt".to_string(),
            status: "draft".to_string(),
            status_label: "Bản nháp".to_string(),
            category_name: "Khoa CNTT".to_string(),
            start_label: "—".to_string(),
            end_label: "—".to_string(),
            created_label: "26/12/2026 01:00 UTC".to_string(),
        },
        sections: vec![SectionView {
            id: 3,
            title: "Chương 1".to_string(),
            position: 1,
            visible: true,
            activities: vec![ActivityItemView {
                id: 9,
                kind: "page".to_string(),
                kind_label: "Trang".to_string(),
                title: "Bài đọc".to_string(),
                visible: true,
                position: 1,
                open_url: "/course/7/content/9".to_string(),
            }],
        }],
        ungrouped: Vec::new(),
        activity_count: 1,
        can_manage: true,
        create_action: "/course/7/content".to_string(),
        kind_options: vec![SelectOption {
            value: "page".to_string(),
            label: "Trang nội dung".to_string(),
        }],
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = page.render().expect("render chi tiết");
    assert!(html.contains("Nhập môn CNTT"));
    assert!(html.contains("Chương 1"));
    assert!(html.contains("href=\"/course/7/content/9\""));
    assert!(html.contains("action=\"/course/7/content\""));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
}

#[test]
fn render_content_page_with_safe_html_and_csrf() {
    let page = ContentPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Bài đọc".to_string(),
        user_label: "Người dùng #1".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        activity: ContentDetailView {
            id: 9,
            kind: "page".to_string(),
            kind_label: "Trang".to_string(),
            title: "Bài đọc".to_string(),
            visible: true,
            status_label: "Đang mở".to_string(),
            updated_label: "26/12/2026 01:00 UTC".to_string(),
            body_html: "<p>Nội dung <strong>đã sanitize</strong></p>".to_string(),
            link_url: String::new(),
            intro: String::new(),
            chapters: vec![ChapterView {
                position: 1,
                title: "Chương mở đầu".to_string(),
                body_html: "<p>Chương 1</p>".to_string(),
            }],
        },
        can_manage: true,
        form_action: "/course/7/content/9".to_string(),
        version: 3,
        title_input: "Bài đọc".to_string(),
        body_input: "<p>Nội dung</p>".to_string(),
        notice: "Đã lưu nội dung.".to_string(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = page.render().expect("render nội dung");
    assert!(html.contains("<p>Nội dung <strong>đã sanitize</strong></p>"));
    assert!(html.contains("Chương mở đầu"));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
    assert!(html.contains("name=\"version\" value=\"3\""));
    assert!(html.contains("Đã lưu nội dung."));
    // body_input phải được escape trong textarea (Askama 0.14 dùng mã số).
    assert!(html.contains("&#60;p&#62;Nội dung&#60;/p&#62;"), "{html}");
}

#[test]
fn render_error_page() {
    let page = ErrorPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Không tìm thấy".to_string(),
        user_label: "Người dùng #1".to_string(),
        status_code: 404,
        heading: "Không tìm thấy".to_string(),
        message: "Không tìm thấy khóa học.".to_string(),
        back_url: "/courses".to_string(),
        back_label: "Về danh sách khóa học".to_string(),
        csrf_token: String::new(),
    };
    let html = page.render().expect("render lỗi");
    assert!(html.contains("Error 404"));
    assert!(html.contains("Không tìm thấy khóa học."));
    assert!(html.contains("href=\"/courses\""));
}

#[test]
fn render_vietnamese_labels_from_locale() {
    let mut page = course_list_page();
    page.ui = UiText::new(Lang::Vi);
    let html = page.render().expect("render tiếng Việt");
    assert!(html.contains("Danh mục khóa học"));
    assert!(html.contains("Khóa học"));
    assert!(html.contains("lang=\"vi\""));
    assert!(html.contains("Bỏ qua để tới nội dung chính"));
    assert!(!html.contains("Course catalog"));

    let error = ErrorPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::Vi),
        page_title: "Không tìm thấy".to_string(),
        user_label: "Khách".to_string(),
        status_code: 404,
        heading: "Không tìm thấy".to_string(),
        message: "Không tìm thấy khóa học.".to_string(),
        back_url: "/courses".to_string(),
        back_label: "Về danh sách khóa học".to_string(),
        csrf_token: String::new(),
    };
    let html = error.render().expect("render lỗi tiếng Việt");
    assert!(html.contains("Lỗi 404"));
}

#[test]
fn render_english_labels_default() {
    let html = course_list_page().render().expect("render tiếng Anh");
    assert!(html.contains("Course catalog"));
    assert!(html.contains("Skip to main content"));
    assert!(html.contains("lang=\"en\""));
    assert!(!html.contains("Danh mục"));
}
