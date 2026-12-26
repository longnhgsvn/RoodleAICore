//! View-model trang quiz của reference UI (Askama).

use askama::Template;

use crate::ui::UiText;

/// Một câu hỏi/slot hiển thị trong trang quiz hoặc trang làm bài.
#[derive(Debug, Clone)]
pub struct QuizQuestionRowView {
    /// Slot trong attempt (0 ở trang quiz chưa có attempt).
    pub slot: i32,
    /// Id câu hỏi trong ngân hàng.
    pub question_id: i64,
    /// Nhãn loại câu hỏi.
    pub qtype_label: String,
    /// Đề bài.
    pub prompt: String,
    /// Câu trả lời hiện tại (JSON đã định dạng, rỗng nếu chưa trả lời).
    pub response_text: String,
    /// Điểm hiển thị (rỗng nếu chưa chấm).
    pub score_label: String,
}

/// Trang quiz `GET /assessment/quizzes/{activity_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "quiz_page.html")]
pub struct QuizPage {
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
    /// Activity id của quiz.
    pub activity_id: i64,
    /// Tiêu đề quiz.
    pub title: String,
    /// Nhãn giới hạn thời gian.
    pub time_limit_label: String,
    /// Số lần làm tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Nhãn phương thức tổng hợp điểm.
    pub grading_method_label: String,
    /// Danh sách câu hỏi của quiz.
    pub questions: Vec<QuizQuestionRowView>,
    /// Người xem đã ghi danh active (có thể bắt đầu làm bài).
    pub can_attempt: bool,
    /// URL POST bắt đầu attempt.
    pub action_start: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}

/// Trang làm bài `GET /assessment/quizzes/attempts/{attempt_id}`.
#[derive(Debug, Clone, Template)]
#[template(path = "quiz_attempt_page.html")]
pub struct QuizAttemptPage {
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
    /// Liên kết quay lại trang quiz.
    pub course_url: String,
    /// Activity id của quiz.
    pub activity_id: i64,
    /// Tiêu đề quiz.
    pub title: String,
    /// Attempt đang làm.
    pub attempt_id: i64,
    /// Lần làm thứ mấy.
    pub attempt_no: i32,
    /// Trạng thái attempt (nhãn tiếng Việt).
    pub status_label: String,
    /// Nhãn bắt đầu.
    pub started_label: String,
    /// Nhãn nộp bài.
    pub submitted_label: String,
    /// Nhãn tổng điểm.
    pub total_score_label: String,
    /// Các câu hỏi/slot.
    pub questions: Vec<QuizQuestionRowView>,
    /// Attempt còn `in_progress` và người xem được sửa (chủ bài).
    pub can_edit: bool,
    /// URL gốc lưu câu trả lời: `POST {save_base}/{slot}`.
    pub save_base: String,
    /// URL POST nộp bài.
    pub submit_action: String,
    /// Thông báo thành công.
    pub notice: String,
    /// Thông báo lỗi.
    pub error: String,
    /// CSRF token của phiên.
    pub csrf_token: String,
}
