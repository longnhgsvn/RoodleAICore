// Test render Askama của crate `roodle-views-assessment` (không DB, không router).
//
// Chạy:
//   ./scripts/cargo.sh test -p roodle-views-assessment --test render
//
// Kiểm chứng:
// - Template Askama compile và render thành HTML đúng nội dung.
// - Tự escape HTML mặc định (tiêu đề có <script> không chèn thô).
// - Form có trường ẩn `_csrf` lấy từ view-model.

use askama::Template;
use roodle_core::i18n::Lang;
use roodle_views_assessment::{
    AssignmentPage, AttendancePage, AttendanceRowView, AttendanceSessionPage,
    AttendanceSessionRowView, AttendanceSummaryView, ErrorPage, GradeCellView, GradeItemColumnView,
    GradebookPage, GradebookRowView, QuizAttemptPage, QuizPage, QuizQuestionRowView, UiText,
};

#[test]
fn render_assignment_page_teacher_and_student_forms() {
    let page = AssignmentPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Bài tập 1".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        activity_id: 9,
        title: "Bài tập 1".to_string(),
        due_label: "05/01/2026 01:00 UTC".to_string(),
        cutoff_label: "—".to_string(),
        max_attempts: 3,
        submission_types_label: "Văn bản trực tuyến".to_string(),
        can_manage: true,
        can_submit: true,
        action_draft: "/assessment/assignments/9/draft".to_string(),
        action_submit: "/assessment/assignments/9/submit".to_string(),
        text_input: "Bài làm".to_string(),
        grade_action: "/assessment/assignments/grade".to_string(),
        notice: "Đã nộp bài.".to_string(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = page.render().expect("render assignment");
    assert!(html.contains("Bài tập 1"));
    assert!(html.contains("Due: 05/01/2026 01:00 UTC"));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
    assert!(html.contains("action=\"/assessment/assignments/9/submit\""));
    assert!(html.contains("action=\"/assessment/assignments/9/draft\""));
    assert!(html.contains("action=\"/assessment/assignments/grade\""));
    assert!(html.contains("Đã nộp bài."));
    // A11y (order 53): skip link, main#main, focus-visible.
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("<main id=\"main\" class=\"page\">"));
    assert!(html.contains(":focus-visible"));
}

#[test]
fn render_assignment_escapes_user_data() {
    let page = AssignmentPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "x".to_string(),
        user_label: "u".to_string(),
        course_id: 1,
        course_title: "C".to_string(),
        course_url: "/course/1".to_string(),
        activity_id: 1,
        title: "<script>alert(1)</script>".to_string(),
        due_label: "—".to_string(),
        cutoff_label: "—".to_string(),
        max_attempts: 0,
        submission_types_label: "Văn bản".to_string(),
        can_manage: false,
        can_submit: false,
        action_draft: String::new(),
        action_submit: String::new(),
        text_input: String::new(),
        grade_action: String::new(),
        notice: String::new(),
        error: String::new(),
        csrf_token: String::new(),
    };
    let html = page.render().expect("render escape");
    assert!(!html.contains("<script>alert(1)</script>"), "{html}");
}

#[test]
fn render_gradebook_page_with_csrf_and_versions() {
    let page = GradebookPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Sổ điểm".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        audience_label: "Giáo viên".to_string(),
        items: vec![GradeItemColumnView {
            id: 11,
            name: "Giữa kỳ".to_string(),
            max_points: "10".to_string(),
            hidden: false,
        }],
        rows: vec![GradebookRowView {
            user_id: 5,
            user_label: "Học viên #5".to_string(),
            cells: vec![GradeCellView {
                item_id: 11,
                display: "8".to_string(),
                score_input: "8".to_string(),
                version: 2,
                has_grade: true,
            }],
            final_score: "80".to_string(),
            graded_items: 1,
            missing_items: 0,
        }],
        can_manage: true,
        grade_action: "/assessment/gradebook/grades".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = page.render().expect("render gradebook");
    assert!(html.contains("Giữa kỳ"));
    assert!(html.contains("Học viên #5"));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
    assert!(html.contains("name=\"grade_item_id\" value=\"11\""));
    assert!(html.contains("name=\"expected_version\" value=\"2\""));
    assert!(html.contains("action=\"/assessment/gradebook/grades\""));
    // A11y (order 53): th có scope, bảng nằm trong panel cuộn ngang.
    assert!(html.contains("scope=\"col\""));
    assert!(html.contains("<section class=\"panel\">"));
}

#[test]
fn render_attendance_pages() {
    let page = AttendancePage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Điểm danh".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        sessions: vec![AttendanceSessionRowView {
            id: 3,
            title: "Buổi 1".to_string(),
            starts_label: "05/01/2026 01:00 UTC".to_string(),
            ends_label: "05/01/2026 02:30 UTC".to_string(),
            status_label: "Đã lên lịch".to_string(),
            open_url: "/assessment/attendance/sessions/3".to_string(),
        }],
        sessions_count: 1,
        recorded: 1,
        attended: 1,
        report_rate: "100.0000".to_string(),
        summaries: vec![AttendanceSummaryView {
            user_id: 5,
            user_label: "Học viên #5".to_string(),
            present: 1,
            absent: 0,
            late: 0,
            excused: 0,
            recorded: 1,
            attended: 1,
            total_sessions: 1,
            rate: "100.0000".to_string(),
        }],
        can_manage: true,
        create_action: "/assessment/courses/7/attendance/sessions".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = page.render().expect("render attendance");
    assert!(html.contains("Buổi 1"));
    assert!(html.contains("href=\"/assessment/attendance/sessions/3\""));
    assert!(html.contains("100.0000"));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
    assert!(html.contains("scope=\"col\""));

    let session = AttendanceSessionPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Buổi 1".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/assessment/courses/7/attendance".to_string(),
        session_id: 3,
        session_title: "Buổi 1".to_string(),
        starts_label: "05/01/2026 01:00 UTC".to_string(),
        ends_label: "05/01/2026 02:30 UTC".to_string(),
        status_label: "Đã lên lịch".to_string(),
        rows: vec![AttendanceRowView {
            user_id: 5,
            user_label: "Học viên #5".to_string(),
            status: String::new(),
            status_label: "Chưa điểm danh".to_string(),
            note: String::new(),
            has_record: false,
        }],
        can_manage: true,
        action_url: "/assessment/attendance/sessions/3/records".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = session.render().expect("render session");
    assert!(html.contains("Buổi 1"));
    assert!(html.contains("Học viên #5"));
    assert!(html.contains("action=\"/assessment/attendance/sessions/3/records\""));
    assert!(html.contains("name=\"user_id\" value=\"5\""));
}

#[test]
fn render_quiz_and_attempt_pages() {
    let quiz = QuizPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Quiz 1".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        activity_id: 12,
        title: "Quiz 1".to_string(),
        time_limit_label: "30 phút".to_string(),
        max_attempts: 2,
        grading_method_label: "Điểm cao nhất".to_string(),
        questions: vec![QuizQuestionRowView {
            slot: 1,
            question_id: 21,
            qtype_label: "Trắc nghiệm".to_string(),
            prompt: "Chọn đáp án đúng".to_string(),
            response_text: String::new(),
            score_label: String::new(),
        }],
        can_attempt: true,
        action_start: "/assessment/quizzes/12/attempts".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = quiz.render().expect("render quiz");
    assert!(html.contains("Quiz 1"));
    assert!(html.contains("Chọn đáp án đúng"));
    assert!(html.contains("action=\"/assessment/quizzes/12/attempts\""));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));

    let attempt = QuizAttemptPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::En),
        page_title: "Quiz 1".to_string(),
        user_label: "Người dùng #5".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/assessment/quizzes/12".to_string(),
        activity_id: 12,
        title: "Quiz 1".to_string(),
        attempt_id: 44,
        attempt_no: 1,
        status_label: "Đang làm".to_string(),
        started_label: "26/12/2026 03:00 UTC".to_string(),
        submitted_label: "—".to_string(),
        total_score_label: "—".to_string(),
        questions: vec![QuizQuestionRowView {
            slot: 1,
            question_id: 21,
            qtype_label: "Trắc nghiệm".to_string(),
            prompt: "Chọn đáp án đúng".to_string(),
            response_text: "{\"selected\":[\"a\"]}".to_string(),
            score_label: String::new(),
        }],
        can_edit: true,
        save_base: "/assessment/quizzes/attempts/44/questions".to_string(),
        submit_action: "/assessment/quizzes/attempts/44/submit".to_string(),
        notice: String::new(),
        error: String::new(),
        csrf_token: "csrf-abc".to_string(),
    };
    let html = attempt.render().expect("render attempt");
    assert!(html.contains("Chọn đáp án đúng"));
    assert!(html.contains("action=\"/assessment/quizzes/attempts/44/questions/1\""));
    assert!(html.contains("action=\"/assessment/quizzes/attempts/44/submit\""));
    assert!(html.contains("name=\"_csrf\" value=\"csrf-abc\""));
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
        message: "Không tìm thấy assignment.".to_string(),
        back_url: "/courses".to_string(),
        back_label: "Về danh sách khóa học".to_string(),
        csrf_token: String::new(),
    };
    let html = page.render().expect("render error");
    assert!(html.contains("Error 404"));
    assert!(html.contains("Không tìm thấy assignment."));
}

#[test]
fn render_vietnamese_labels_from_locale() {
    let page = AssignmentPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::Vi),
        page_title: "Bài tập 1".to_string(),
        user_label: "Người dùng #2".to_string(),
        course_id: 7,
        course_title: "Nhập môn CNTT".to_string(),
        course_url: "/course/7".to_string(),
        activity_id: 9,
        title: "Bài tập 1".to_string(),
        due_label: "05/01/2026 01:00 UTC".to_string(),
        cutoff_label: "—".to_string(),
        max_attempts: 3,
        submission_types_label: "Văn bản trực tuyến".to_string(),
        can_manage: true,
        can_submit: true,
        action_draft: String::new(),
        action_submit: String::new(),
        text_input: String::new(),
        grade_action: String::new(),
        notice: String::new(),
        error: String::new(),
        csrf_token: String::new(),
    };
    let html = page.render().expect("render tiếng Việt");
    assert!(html.contains("Hạn nộp:"), "{html}");
    assert!(html.contains("Nộp bài tập"), "{html}");
    assert!(html.contains("Chấm bài"), "{html}");
    assert!(html.contains("lang=\"vi\""));
    assert!(!html.contains("Submit assignment"));

    let error = ErrorPage {
        app_name: "Roodle LMS".to_string(),
        ui: UiText::new(Lang::Vi),
        page_title: "Không tìm thấy".to_string(),
        user_label: "Khách".to_string(),
        status_code: 404,
        heading: "Không tìm thấy".to_string(),
        message: "Không tìm thấy assignment.".to_string(),
        back_url: "/courses".to_string(),
        back_label: "Về danh sách khóa học".to_string(),
        csrf_token: String::new(),
    };
    let html = error.render().expect("render lỗi tiếng Việt");
    assert!(html.contains("Lỗi 404"));
}
