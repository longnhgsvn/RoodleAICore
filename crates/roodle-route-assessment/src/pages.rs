//! Router SSR Askama (reference UI) cho miền đánh giá.
//!
//! Bước roadmap `assessment-api-views` (P4, order 41). Quy tắc:
//! - Handler **không gọi SQL** và **không dựng HTML thủ công**: gọi service
//!   (`AssignmentService`, `GradebookService`, `AttendanceService`,
//!   `QuizService`, `QuestionBankService`) lấy record, map sang view-model của
//!   `roodle-views-assessment` rồi render Askama.
//! - Trang: assignment (student nộp bài, teacher chấm bài), gradebook
//!   (teacher/student), điểm danh (khóa học + buổi), quiz (xem + làm bài).
//! - Form POST luôn có trường ẩn `_csrf`; handler đối chiếu token của cookie
//!   session (API token Bearer miễn CSRF vì không dựa cookie trình duyệt).
//! - Lỗi service (`AppError`) được render thành trang lỗi HTML đúng mã HTTP;
//!   lỗi xác thực trả `application/problem+json` từ extractor `PageContext`.

#![allow(clippy::result_large_err)]

use std::str::FromStr;

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use roodle_assessment::{
    AttemptStatus, AttendanceAudience, AttendanceSessionStatus, AttendanceStatus,
    CreateSessionInput, GradeInput, GradebookAudience, ListSessionsInput, MarkAttendanceInput,
    SetGradeInput, SubmissionType, SubmitInput, UpdateAttendanceInput,
};
use roodle_core::{
    ActivityId, AppError, CourseId, DomainError, RequestContext, SubmissionId, SubmissionStatus,
    UserId,
};
use roodle_views_assessment::{
    AssignmentPage, AttendancePage, AttendanceRowView, AttendanceSessionPage,
    AttendanceSessionRowView, AttendanceSummaryView, ErrorPage, GradeCellView, GradeItemColumnView,
    GradebookPage, GradebookRowView, QuizAttemptPage, QuizPage, QuizQuestionRowView, UiText,
};

use crate::api::AssessmentApiState;
use crate::auth::{AssessmentAuthProvider, AuthContext, PageContext};
use crate::dto::parse_required_datetime;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Tên hiển thị của reference UI.
const APP_NAME: &str = "Roodle LMS";

/// State router SSR assessment: provider xác thực + service miền.
pub type AssessmentPagesState<A> = AssessmentApiState<A>;

/// Dựng state pages từ provider xác thực + service assignment (dùng chung
/// pool cho các service khác).
pub fn pages_state<A: AssessmentAuthProvider>(
    auth: A,
    assignments: roodle_assessment::AssignmentService,
) -> AssessmentPagesState<A> {
    AssessmentApiState::new(auth, assignments)
}

/// Router SSR reference UI cho đánh giá.
pub fn pages_router<A: AssessmentAuthProvider>(state: AssessmentPagesState<A>) -> Router {
    Router::new()
        .route(
            "/assessment/assignments/{activity_id}",
            get(assignment_page),
        )
        .route(
            "/assessment/assignments/{activity_id}/draft",
            post(save_draft_page),
        )
        .route(
            "/assessment/assignments/{activity_id}/submit",
            post(submit_assignment_page),
        )
        .route("/assessment/assignments/grade", post(grade_submission_page))
        .route(
            "/assessment/courses/{course_id}/gradebook",
            get(gradebook_page),
        )
        .route("/assessment/gradebook/grades", post(set_grade_page))
        .route(
            "/assessment/courses/{course_id}/attendance",
            get(attendance_page),
        )
        .route(
            "/assessment/courses/{course_id}/attendance/sessions",
            post(create_session_page),
        )
        .route(
            "/assessment/attendance/sessions/{session_id}",
            get(attendance_session_page),
        )
        .route(
            "/assessment/attendance/sessions/{session_id}/records",
            post(mark_attendance_page),
        )
        .route("/assessment/quizzes/{activity_id}", get(quiz_page))
        .route(
            "/assessment/quizzes/{activity_id}/attempts",
            post(start_attempt_page),
        )
        .route(
            "/assessment/quizzes/attempts/{attempt_id}",
            get(quiz_attempt_page),
        )
        .route(
            "/assessment/quizzes/attempts/{attempt_id}/questions/{slot}",
            post(save_response_page),
        )
        .route(
            "/assessment/quizzes/attempts/{attempt_id}/submit",
            post(submit_attempt_page),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Query / form
// ---------------------------------------------------------------------------

/// Query thông báo `?ok=...`.
#[derive(Debug, Deserialize, Default)]
pub struct PageQuery {
    /// Mã thông báo.
    #[serde(default)]
    pub ok: String,
}

/// Query `?course_id=...` cho form điểm gradebook.
#[derive(Debug, Deserialize, Default)]
pub struct CourseQuery {
    /// Khóa học để quay lại sau khi lưu.
    #[serde(default)]
    pub course_id: Option<i64>,
}

/// Form nộp/lưu nháp assignment.
#[derive(Debug, Deserialize, Default)]
pub struct SubmissionForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Nội dung văn bản.
    #[serde(default)]
    pub text_content: String,
}

/// Form chấm bài assignment (teacher).
#[derive(Debug, Deserialize, Default)]
pub struct GradeSubmissionForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Submission id.
    #[serde(default)]
    pub submission_id: Option<i64>,
    /// Activity id để quay lại trang assignment.
    #[serde(default)]
    pub activity_id: Option<i64>,
    /// Điểm.
    #[serde(default)]
    pub grade: String,
    /// Nhận xét.
    #[serde(default)]
    pub feedback: String,
}

/// Form nhập/sửa điểm trên gradebook.
#[derive(Debug, Deserialize, Default)]
pub struct SetGradeForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Hạng mục điểm.
    #[serde(default)]
    pub grade_item_id: Option<i64>,
    /// Học viên.
    #[serde(default)]
    pub user_id: Option<i64>,
    /// Version hiện tại (nếu sửa).
    #[serde(default)]
    pub expected_version: Option<i32>,
    /// Điểm (chuỗi thập phân).
    #[serde(default)]
    pub score: String,
    /// Lý do sửa.
    #[serde(default)]
    pub reason: String,
}

/// Form tạo buổi điểm danh.
#[derive(Debug, Deserialize, Default)]
pub struct CreateSessionForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Tiêu đề.
    #[serde(default)]
    pub title: String,
    /// Bắt đầu (RFC3339).
    #[serde(default)]
    pub starts_at: String,
    /// Kết thúc (RFC3339).
    #[serde(default)]
    pub ends_at: String,
}

/// Form điểm danh một học viên.
#[derive(Debug, Deserialize, Default)]
pub struct MarkAttendanceForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Học viên.
    #[serde(default)]
    pub user_id: Option<i64>,
    /// Trạng thái.
    #[serde(default)]
    pub status: String,
    /// Ghi chú.
    #[serde(default)]
    pub note: String,
}

/// Form lưu câu trả lời quiz (JSON).
#[derive(Debug, Deserialize, Default)]
pub struct SaveResponseForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Response JSON.
    #[serde(default)]
    pub response: String,
}

/// Form không có trường dữ liệu (bắt đầu attempt, nộp bài).
#[derive(Debug, Deserialize, Default)]
pub struct CsrfOnlyForm {
    /// CSRF token.
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
}

// ---------------------------------------------------------------------------
// Assignment pages
// ---------------------------------------------------------------------------

/// `GET /assessment/assignments/{activity_id}` — xem assignment.
async fn assignment_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let back = "/courses";
    let Some(activity_id) = activity_from_path(&raw) else {
        return render_error(&auth, AppError::NotFound, back, "Back to course catalog");
    };
    let record = match state
        .assignments
        .get_assignment(&auth.context, activity_id)
        .await
    {
        Ok(record) => record,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let lang = auth.context.lang;
    let types_label = record
        .submission_types
        .iter()
        .map(|kind| submission_type_label(lang, kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let page = AssignmentPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr_fmt(
            lang,
            "ui.assessment.assignment_title",
            &[("id", activity_id.get().to_string())],
        ),
        user_label: user_label(&auth.context),
        course_id: record.course_id.get(),
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", record.course_id.get().to_string())],
        ),
        course_url: format!("/course/{}", record.course_id.get()),
        activity_id: activity_id.get(),
        title: tr_fmt(
            lang,
            "ui.assessment.assignment_title",
            &[("id", activity_id.get().to_string())],
        ),
        due_label: optional_date_label(record.due_at),
        cutoff_label: optional_date_label(record.cutoff_at),
        max_attempts: record.max_attempts,
        submission_types_label: types_label,
        can_manage: auth.context.is_authenticated(),
        can_submit: auth.context.is_authenticated(),
        action_draft: format!("/assessment/assignments/{}/draft", activity_id.get()),
        action_submit: format!("/assessment/assignments/{}/submit", activity_id.get()),
        text_input: String::new(),
        grade_action: "/assessment/assignments/grade".to_string(),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/assignments/{activity_id}/draft` — lưu nháp (CSRF).
async fn save_draft_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<SubmissionForm>,
) -> Response {
    let back = format!("/assessment/assignments/{raw}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to assignment");
    }
    let Some(activity_id) = activity_from_path(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let input = submission_input(&form.text_content);
    match state
        .assignments
        .save_draft(&auth.context, activity_id, input)
        .await
    {
        Ok(_) => Redirect::to(&format!(
            "/assessment/assignments/{}?ok=drafted",
            activity_id.get()
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to assignment"),
    }
}

/// `POST /assessment/assignments/{activity_id}/submit` — nộp bài (CSRF).
async fn submit_assignment_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<SubmissionForm>,
) -> Response {
    let back = format!("/assessment/assignments/{raw}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to assignment");
    }
    let Some(activity_id) = activity_from_path(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let input = submission_input(&form.text_content);
    match state
        .assignments
        .submit(&auth.context, activity_id, input)
        .await
    {
        Ok(_) => Redirect::to(&format!(
            "/assessment/assignments/{}?ok=submitted",
            activity_id.get()
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to assignment"),
    }
}

/// `POST /assessment/assignments/grade` — chấm bài (teacher, CSRF).
async fn grade_submission_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Form(form): Form<GradeSubmissionForm>,
) -> Response {
    let back = match form.activity_id {
        Some(id) if id > 0 => format!("/assessment/assignments/{id}"),
        _ => "/courses".to_string(),
    };
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to previous page");
    }
    let Some(raw_sid) = form.submission_id else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value("submission_id", "missing")),
            &back,
            "Back to previous page",
        );
    };
    let Some(submission_id) = SubmissionId::try_new(raw_sid).ok() else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value(
                "submission_id",
                raw_sid.to_string(),
            )),
            &back,
            "Back to previous page",
        );
    };
    let grade = match form.grade.trim().parse::<f64>() {
        Ok(value) => value,
        Err(_) => {
            return render_error(
                &auth,
                AppError::from(DomainError::invalid_value("grade", &form.grade)),
                &back,
                "Back to previous page",
            )
        }
    };
    let feedback = if form.feedback.trim().is_empty() {
        None
    } else {
        Some(form.feedback.trim().to_string())
    };
    match state
        .assignments
        .grade_submission(&auth.context, submission_id, GradeInput { grade, feedback })
        .await
    {
        Ok(_) => Redirect::to(&format!("{back}?ok=graded")).into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to previous page"),
    }
}

// ---------------------------------------------------------------------------
// Gradebook pages
// ---------------------------------------------------------------------------

/// `GET /assessment/courses/{course_id}/gradebook` — bảng điểm teacher/student.
async fn gradebook_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let back = "/courses";
    let Some(course_id) = course_from_path(&raw) else {
        return render_error(&auth, AppError::NotFound, back, "Back to course catalog");
    };
    let view = match state
        .gradebook
        .view_gradebook(&auth.context, course_id)
        .await
    {
        Ok(view) => view,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let lang = auth.context.lang;
    let items: Vec<GradeItemColumnView> = view
        .items
        .iter()
        .map(|item| GradeItemColumnView {
            id: item.id,
            name: item.name.clone(),
            max_points: item.max_points.to_string(),
            hidden: item.hidden,
        })
        .collect();
    let rows: Vec<GradebookRowView> = view
        .rows
        .iter()
        .map(|row| {
            let cells = row
                .grades
                .iter()
                .zip(view.items.iter())
                .map(|(grade, item)| match grade {
                    Some(grade) => GradeCellView {
                        item_id: item.id,
                        display: grade
                            .final_score
                            .or(grade.raw_score)
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".to_string()),
                        score_input: grade
                            .raw_score
                            .map(|value| value.to_string())
                            .unwrap_or_default(),
                        version: grade.version,
                        has_grade: true,
                    },
                    None => GradeCellView {
                        item_id: item.id,
                        display: String::new(),
                        score_input: String::new(),
                        version: 0,
                        has_grade: false,
                    },
                })
                .collect();
            GradebookRowView {
                user_id: row.user_id.get(),
                user_label: tr_fmt(
                    lang,
                    "ui.assessment.student_label",
                    &[("id", row.user_id.get().to_string())],
                ),
                cells,
                final_score: row.final_score.to_string(),
                graded_items: row.graded_items,
                missing_items: row.missing_items,
            }
        })
        .collect();
    let audience_label = match view.audience {
        GradebookAudience::Teacher => tr(lang, "ui.gradebook.teacher"),
        GradebookAudience::Student => tr(lang, "ui.gradebook.student"),
    };
    let page = GradebookPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr_fmt(
            lang,
            "ui.assessment.gradebook_title",
            &[("id", course_id.get().to_string())],
        ),
        user_label: user_label(&auth.context),
        course_id: course_id.get(),
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", course_id.get().to_string())],
        ),
        course_url: format!("/course/{}", course_id.get()),
        audience_label,
        items,
        rows,
        can_manage: auth.context.is_authenticated(),
        grade_action: format!("/assessment/gradebook/grades?course_id={}", course_id.get()),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/gradebook/grades?course_id=...` — nhập/sửa điểm (CSRF).
async fn set_grade_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Query(query): Query<CourseQuery>,
    Form(form): Form<SetGradeForm>,
) -> Response {
    let back = match query.course_id {
        Some(id) if id > 0 => format!("/assessment/courses/{id}/gradebook"),
        _ => "/courses".to_string(),
    };
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to gradebook");
    }
    let Some(course_id) = query.course_id.filter(|id| *id > 0) else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value("course_id", "missing")),
            &back,
            "Back to gradebook",
        );
    };
    let Some(grade_item_id) = form.grade_item_id.filter(|id| *id > 0) else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value("grade_item_id", "missing")),
            &back,
            "Back to gradebook",
        );
    };
    let Some(user_id) = form.user_id.and_then(|id| UserId::try_new(id).ok()) else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value("user_id", "missing")),
            &back,
            "Back to gradebook",
        );
    };
    let score = match form.score.trim().parse::<rust_decimal::Decimal>() {
        Ok(value) => value,
        Err(_) => {
            return render_error(
                &auth,
                AppError::from(DomainError::invalid_value("score", &form.score)),
                &back,
                "Back to gradebook",
            )
        }
    };
    let reason = if form.reason.trim().is_empty() {
        None
    } else {
        Some(form.reason.trim().to_string())
    };
    let input = SetGradeInput {
        grade_item_id,
        user_id,
        expected_version: form.expected_version.filter(|value| *value > 0),
        score,
        feedback: None,
        reason,
    };
    match state.gradebook.set_grade(&auth.context, input).await {
        Ok(_) => Redirect::to(&format!(
            "/assessment/courses/{course_id}/gradebook?ok=saved"
        ))
        .into_response(),
        Err(err) => render_error(
            &auth,
            err,
            &format!("/assessment/courses/{course_id}/gradebook"),
            "Back to gradebook",
        ),
    }
}

// ---------------------------------------------------------------------------
// Attendance pages
// ---------------------------------------------------------------------------

/// `GET /assessment/courses/{course_id}/attendance` — điểm danh khóa học.
async fn attendance_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let back = "/courses";
    let Some(course_id) = course_from_path(&raw) else {
        return render_error(&auth, AppError::NotFound, back, "Back to course catalog");
    };
    let sessions = match state
        .attendance
        .list_sessions(
            &auth.context,
            ListSessionsInput {
                course_id,
                from: None,
                to: None,
                status: None,
                limit: Some(50),
            },
        )
        .await
    {
        Ok(sessions) => sessions,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let report = match state
        .attendance
        .attendance_report(&auth.context, course_id)
        .await
    {
        Ok(report) => report,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let lang = auth.context.lang;
    let session_rows: Vec<AttendanceSessionRowView> = sessions
        .iter()
        .map(|session| AttendanceSessionRowView {
            id: session.id,
            title: session.title.clone(),
            starts_label: date_label(session.starts_at),
            ends_label: date_label(session.ends_at),
            status_label: session_status_label(lang, session.status),
            open_url: format!("/assessment/attendance/sessions/{}", session.id),
        })
        .collect();
    let summaries: Vec<AttendanceSummaryView> = report
        .per_student
        .iter()
        .map(|summary| AttendanceSummaryView {
            user_id: summary.user_id.get(),
            user_label: tr_fmt(
                lang,
                "ui.assessment.student_label",
                &[("id", summary.user_id.get().to_string())],
            ),
            present: summary.present,
            absent: summary.absent,
            late: summary.late,
            excused: summary.excused,
            recorded: summary.recorded,
            attended: summary.attended,
            total_sessions: summary.total_sessions,
            rate: summary.attendance_rate.to_string(),
        })
        .collect();
    let page = AttendancePage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr_fmt(
            lang,
            "ui.assessment.attendance_title",
            &[("id", course_id.get().to_string())],
        ),
        user_label: user_label(&auth.context),
        course_id: course_id.get(),
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", course_id.get().to_string())],
        ),
        course_url: format!("/course/{}", course_id.get()),
        sessions: session_rows,
        sessions_count: report.sessions_count,
        recorded: report.recorded,
        attended: report.attended,
        report_rate: report.attendance_rate.to_string(),
        summaries,
        can_manage: auth.context.is_authenticated(),
        create_action: format!(
            "/assessment/courses/{}/attendance/sessions",
            course_id.get()
        ),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/courses/{course_id}/attendance/sessions` — tạo buổi (CSRF).
async fn create_session_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<CreateSessionForm>,
) -> Response {
    let back = format!("/assessment/courses/{raw}/attendance");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to attendance");
    }
    let Some(course_id) = course_from_path(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let starts_at = match parse_required_datetime(&form.starts_at, "starts_at") {
        Ok(value) => value,
        Err(err) => return render_error(&auth, err, &back, "Back to attendance"),
    };
    let ends_at = match parse_required_datetime(&form.ends_at, "ends_at") {
        Ok(value) => value,
        Err(err) => return render_error(&auth, err, &back, "Back to attendance"),
    };
    let input = CreateSessionInput {
        course_id,
        section_id: None,
        title: form.title,
        starts_at,
        ends_at,
    };
    match state.attendance.create_session(&auth.context, input).await {
        Ok(_) => Redirect::to(&format!(
            "/assessment/courses/{}/attendance?ok=created",
            course_id.get()
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to attendance"),
    }
}

/// `GET /assessment/attendance/sessions/{session_id}` — điểm danh một buổi.
async fn attendance_session_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let Some(session_id) = parse_positive_i64(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let view = match state
        .attendance
        .session_records(&auth.context, session_id)
        .await
    {
        Ok(view) => view,
        Err(err) => return render_error(&auth, err, "/courses", "Back to course catalog"),
    };
    let lang = auth.context.lang;
    let course_id = view.session.course_id.get();
    let back = format!("/assessment/courses/{course_id}/attendance");
    let rows: Vec<AttendanceRowView> = view
        .records
        .iter()
        .map(|record| AttendanceRowView {
            user_id: record.user_id.get(),
            user_label: tr_fmt(
                lang,
                "ui.assessment.student_label",
                &[("id", record.user_id.get().to_string())],
            ),
            status: record
                .status
                .map(|status| status.as_str().to_string())
                .unwrap_or_default(),
            status_label: match record.status {
                Some(status) => attendance_status_label(lang, status),
                None => tr(lang, "ui.attendance.not_recorded").to_string(),
            },
            note: record.note.clone().unwrap_or_default(),
            has_record: record.status.is_some(),
        })
        .collect();
    let can_manage = view.audience == AttendanceAudience::Teacher;
    let page = AttendanceSessionPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: view.session.title.clone(),
        user_label: user_label(&auth.context),
        course_id,
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", course_id.to_string())],
        ),
        course_url: back.clone(),
        session_id,
        session_title: view.session.title.clone(),
        starts_label: date_label(view.session.starts_at),
        ends_label: date_label(view.session.ends_at),
        status_label: session_status_label(lang, view.session.status),
        rows,
        can_manage,
        action_url: format!("/assessment/attendance/sessions/{session_id}/records"),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/attendance/sessions/{session_id}/records` — điểm danh (CSRF).
async fn mark_attendance_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<MarkAttendanceForm>,
) -> Response {
    let back = format!("/assessment/attendance/sessions/{raw}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to attendance session");
    }
    let Some(session_id) = parse_positive_i64(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let Some(user_id) = form.user_id.and_then(|id| UserId::try_new(id).ok()) else {
        return render_error(
            &auth,
            AppError::from(DomainError::invalid_value("user_id", "missing")),
            &back,
            "Back to attendance session",
        );
    };
    let status = match AttendanceStatus::parse(&form.status) {
        Ok(value) => value,
        Err(err) => {
            return render_error(
                &auth,
                AppError::from(err),
                &back,
                "Back to attendance session",
            )
        }
    };
    let note = if form.note.trim().is_empty() {
        None
    } else {
        Some(form.note.trim().to_string())
    };
    let mark = MarkAttendanceInput {
        session_id,
        user_id,
        status,
        note: note.clone(),
    };
    let result = match state.attendance.mark_attendance(&auth.context, mark).await {
        Ok(_) => Ok(()),
        Err(AppError::Conflict { .. }) => {
            let update = UpdateAttendanceInput {
                session_id,
                user_id,
                status,
                note,
            };
            state
                .attendance
                .update_attendance(&auth.context, update)
                .await
                .map(|_| ())
        }
        Err(err) => Err(err),
    };
    match result {
        Ok(()) => Redirect::to(&format!("{back}?ok=marked")).into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to attendance session"),
    }
}

// ---------------------------------------------------------------------------
// Quiz pages
// ---------------------------------------------------------------------------

/// `GET /assessment/quizzes/{activity_id}` — xem quiz.
async fn quiz_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let back = "/courses";
    let Some(activity_id) = activity_from_path(&raw) else {
        return render_error(&auth, AppError::NotFound, back, "Back to course catalog");
    };
    let quiz = match state.quizzes.get_quiz(&auth.context, activity_id).await {
        Ok(quiz) => quiz,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let questions = match state
        .quizzes
        .list_quiz_questions(&auth.context, activity_id)
        .await
    {
        Ok(questions) => questions,
        Err(err) => return render_error(&auth, err, back, "Back to course catalog"),
    };
    let question_ids: Vec<i64> = questions
        .iter()
        .map(|question| question.question_id)
        .collect();
    let question_map = state
        .qbank
        .get_questions(&auth.context, &question_ids)
        .await
        .unwrap_or_default();
    let lang = auth.context.lang;
    let mut rows = Vec::with_capacity(questions.len());
    for question in &questions {
        let (prompt, qtype) = match question_map.get(&question.question_id) {
            Some(record) => (
                prompt_of(&record.payload),
                qtype_label(lang, record.qtype.as_str()),
            ),
            None => (
                String::new(),
                tr(lang, "route_assessment.question").to_string(),
            ),
        };
        rows.push(QuizQuestionRowView {
            slot: question.position + 1,
            question_id: question.question_id,
            qtype_label: qtype,
            prompt: if prompt.is_empty() {
                format!(
                    "{} #{}",
                    tr(lang, "ui.quiz.question_short"),
                    question.question_id
                )
            } else {
                prompt
            },
            response_text: String::new(),
            score_label: format!("{} {}", question.max_marks, tr(lang, "ui.quiz.points")),
        });
    }
    let page = QuizPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr_fmt(
            lang,
            "ui.quiz.quiz_title",
            &[("id", activity_id.get().to_string())],
        ),
        user_label: user_label(&auth.context),
        course_id: quiz.course_id.get(),
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", quiz.course_id.get().to_string())],
        ),
        course_url: format!("/course/{}", quiz.course_id.get()),
        activity_id: activity_id.get(),
        title: tr_fmt(
            lang,
            "ui.quiz.quiz_title",
            &[("id", activity_id.get().to_string())],
        ),
        time_limit_label: match quiz.time_limit_secs {
            Some(secs) => format!("{} {}", secs, tr(lang, "ui.quiz.seconds")),
            None => tr(lang, "ui.common.unlimited"),
        },
        max_attempts: quiz.max_attempts,
        grading_method_label: grading_method_label(lang, quiz.grading_method.as_str()),
        questions: rows,
        can_attempt: auth.context.is_authenticated(),
        action_start: format!("/assessment/quizzes/{}/attempts", activity_id.get()),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/quizzes/{activity_id}/attempts` — bắt đầu attempt (CSRF).
async fn start_attempt_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<CsrfOnlyForm>,
) -> Response {
    let back = format!("/assessment/quizzes/{raw}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to quiz");
    }
    let Some(activity_id) = activity_from_path(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    match state
        .quizzes
        .start_attempt(&auth.context, activity_id)
        .await
    {
        Ok(attempt) => Redirect::to(&format!(
            "/assessment/quizzes/attempts/{}?ok=started",
            attempt.id
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to quiz"),
    }
}

/// `GET /assessment/quizzes/attempts/{attempt_id}` — làm bài.
async fn quiz_attempt_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    let Some(attempt_id) = parse_positive_i64(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let attempt = match state.quizzes.get_attempt(&auth.context, attempt_id).await {
        Ok(attempt) => attempt,
        Err(err) => return render_error(&auth, err, "/courses", "Back to course catalog"),
    };
    let quiz = match state.quizzes.get_quiz(&auth.context, attempt.quiz_id).await {
        Ok(quiz) => quiz,
        Err(err) => return render_error(&auth, err, "/courses", "Back to course catalog"),
    };
    let questions = match state
        .quizzes
        .list_attempt_questions(&auth.context, attempt_id)
        .await
    {
        Ok(questions) => questions,
        Err(err) => return render_error(&auth, err, "/courses", "Back to course catalog"),
    };
    let question_ids: Vec<i64> = questions
        .iter()
        .map(|question| question.question_id)
        .collect();
    let question_map = state
        .qbank
        .get_questions(&auth.context, &question_ids)
        .await
        .unwrap_or_default();
    let lang = auth.context.lang;
    let mut rows = Vec::with_capacity(questions.len());
    for question in &questions {
        let (prompt, qtype) = match question_map.get(&question.question_id) {
            Some(record) => (
                prompt_of(&record.payload),
                qtype_label(lang, record.qtype.as_str()),
            ),
            None => (
                String::new(),
                tr(lang, "route_assessment.question").to_string(),
            ),
        };
        rows.push(QuizQuestionRowView {
            slot: question.slot,
            question_id: question.question_id,
            qtype_label: qtype,
            prompt: if prompt.is_empty() {
                format!(
                    "{} #{}",
                    tr(lang, "ui.quiz.question_short"),
                    question.question_id
                )
            } else {
                prompt
            },
            response_text: question
                .response
                .as_ref()
                .map(|value| serde_json::to_string_pretty(value).unwrap_or_default())
                .unwrap_or_default(),
            score_label: question
                .score
                .map(|value| value.to_string())
                .unwrap_or_default(),
        });
    }
    let is_owner = auth.context.actor_id == Some(attempt.user_id);
    let can_edit = is_owner && attempt.status == AttemptStatus::InProgress;
    let page = QuizAttemptPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr_fmt(
            lang,
            "ui.quiz.quiz_title",
            &[("id", attempt.quiz_id.get().to_string())],
        ),
        user_label: user_label(&auth.context),
        course_id: quiz.course_id.get(),
        course_title: tr_fmt(
            lang,
            "ui.assessment.course_title",
            &[("id", quiz.course_id.get().to_string())],
        ),
        course_url: format!("/assessment/quizzes/{}", attempt.quiz_id.get()),
        activity_id: attempt.quiz_id.get(),
        title: tr_fmt(
            lang,
            "ui.quiz.quiz_title",
            &[("id", attempt.quiz_id.get().to_string())],
        ),
        attempt_id,
        attempt_no: attempt.attempt_no,
        status_label: attempt_status_label(lang, attempt.status),
        started_label: date_label(attempt.started_at),
        submitted_label: optional_date_label(attempt.submitted_at),
        total_score_label: attempt
            .total_score
            .map(|value| value.to_string())
            .unwrap_or_else(|| "—".to_string()),
        questions: rows,
        can_edit,
        save_base: format!("/assessment/quizzes/attempts/{attempt_id}/questions"),
        submit_action: format!("/assessment/quizzes/attempts/{attempt_id}/submit"),
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(page)
}

/// `POST /assessment/quizzes/attempts/{attempt_id}/questions/{slot}` — lưu câu trả lời.
async fn save_response_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path((raw_attempt, raw_slot)): Path<(String, String)>,
    Form(form): Form<SaveResponseForm>,
) -> Response {
    let back = format!("/assessment/quizzes/attempts/{raw_attempt}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to attempt");
    }
    let Some(attempt_id) = parse_positive_i64(&raw_attempt) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let slot: i32 = match raw_slot.trim().parse() {
        Ok(value) if value >= 1 => value,
        _ => {
            return render_error(
                &auth,
                AppError::from(DomainError::invalid_value("slot", &raw_slot)),
                &back,
                "Back to attempt",
            )
        }
    };
    let trimmed = form.response.trim();
    let response = if trimmed.is_empty() {
        None
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => Some(value),
            Err(_) => {
                return render_error(
                    &auth,
                    AppError::from(DomainError::invalid_value("response", trimmed)),
                    &back,
                    "Back to attempt",
                )
            }
        }
    };
    match state
        .quizzes
        .save_response(&auth.context, attempt_id, slot, response)
        .await
    {
        Ok(_) => Redirect::to(&format!("{back}?ok=saved")).into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to attempt"),
    }
}

/// `POST /assessment/quizzes/attempts/{attempt_id}/submit` — nộp bài (CSRF).
async fn submit_attempt_page<A: AssessmentAuthProvider>(
    State(state): State<AssessmentPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw): Path<String>,
    Form(form): Form<CsrfOnlyForm>,
) -> Response {
    let back = format!("/assessment/quizzes/attempts/{raw}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to attempt");
    }
    let Some(attempt_id) = parse_positive_i64(&raw) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    match state
        .quizzes
        .submit_attempt(&auth.context, attempt_id)
        .await
    {
        Ok(_) => Redirect::to(&format!("{back}?ok=submitted")).into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to attempt"),
    }
}

// ---------------------------------------------------------------------------
// Helper render / nhãn / CSRF
// ---------------------------------------------------------------------------

fn submission_input(text: &str) -> SubmitInput {
    let trimmed = text.trim();
    SubmitInput {
        text_content: if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        },
        file_ids: Vec::new(),
    }
}

fn verify_csrf(auth: &AuthContext, form_token: &str) -> Result<(), AppError> {
    if let Some(expected) = auth.csrf_token.as_deref() {
        if form_token.trim() != expected {
            return Err(AppError::forbidden("missing or invalid CSRF token in form"));
        }
    }
    Ok(())
}

fn render_template<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%error, "Askama assessment render failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<h1>UI render error</h1>".to_string()),
            )
                .into_response()
        }
    }
}

fn render_error(auth: &AuthContext, err: AppError, back_url: &str, back_label: &str) -> Response {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let ctx = &auth.context;
    let lang = ctx.lang;
    let detail = err
        .public_detail_lang(lang)
        .unwrap_or_else(|| tr(lang, "ui.error.generic"));
    let page = ErrorPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: err.title_lang(lang),
        user_label: user_label(ctx),
        status_code: err.http_status(),
        heading: err.title_lang(lang),
        message: detail,
        back_url: back_url.to_string(),
        back_label: translate_back_label(lang, back_label),
        csrf_token: csrf_token_of(auth),
    };
    match page.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(_) => (status, Html(format!("Error {}", err.http_status()))).into_response(),
    }
}

fn csrf_token_of(auth: &AuthContext) -> String {
    auth.csrf_token.clone().unwrap_or_default()
}

fn user_label(ctx: &RequestContext) -> String {
    match ctx.actor_id {
        Some(id) => tr_fmt(ctx.lang, "ui.error.user", &[("id", id.get().to_string())]),
        None => tr(ctx.lang, "ui.error.guest"),
    }
}

fn parse_positive_i64(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().filter(|value| *value > 0)
}

fn activity_from_path(raw: &str) -> Option<ActivityId> {
    ActivityId::from_str(raw).ok()
}

fn course_from_path(raw: &str) -> Option<CourseId> {
    CourseId::from_str(raw).ok()
}

fn prompt_of(payload: &Value) -> String {
    payload
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn date_label(value: DateTime<Utc>) -> String {
    value.format("%d/%m/%Y %H:%M UTC").to_string()
}

fn optional_date_label(value: Option<DateTime<Utc>>) -> String {
    match value {
        Some(value) => date_label(value),
        None => "—".to_string(),
    }
}

fn submission_type_label(lang: Lang, code: &str) -> String {
    let key = match code {
        "online_text" => "ui.assessment.submission_type.online_text",
        "online_file" => "ui.assessment.submission_type.online_file",
        "offline" => "ui.assessment.submission_type.offline",
        _ => "ui.assessment.submission_type.other",
    };
    tr(lang, key).to_string()
}

fn qtype_label(lang: Lang, code: &str) -> String {
    let key = match code {
        "multichoice" => "ui.quiz.qtype.multichoice",
        "truefalse" => "ui.quiz.qtype.truefalse",
        "shortanswer" => "ui.quiz.qtype.shortanswer",
        "numerical" => "ui.quiz.qtype.numerical",
        _ => "ui.quiz.qtype.other",
    };
    tr(lang, key).to_string()
}

fn grading_method_label(lang: Lang, code: &str) -> String {
    let key = match code {
        "highest" => "ui.quiz.grading.highest",
        "average" => "ui.quiz.grading.average",
        "first" => "ui.quiz.grading.first",
        "last" => "ui.quiz.grading.last",
        "sum" => "ui.quiz.grading.sum",
        _ => "ui.quiz.grading.other",
    };
    tr(lang, key).to_string()
}

fn attendance_status_label(lang: Lang, status: AttendanceStatus) -> String {
    let key = match status {
        AttendanceStatus::Present => "ui.attendance.present",
        AttendanceStatus::Absent => "ui.attendance.absent",
        AttendanceStatus::Late => "ui.attendance.late",
        AttendanceStatus::Excused => "ui.attendance.excused",
    };
    tr(lang, key).to_string()
}

fn session_status_label(lang: Lang, status: AttendanceSessionStatus) -> String {
    let key = match status {
        AttendanceSessionStatus::Scheduled => "ui.attendance.session_scheduled",
        AttendanceSessionStatus::Open => "ui.attendance.session_open",
        AttendanceSessionStatus::Closed => "ui.attendance.session_closed",
        AttendanceSessionStatus::Cancelled => "ui.attendance.session_cancelled",
    };
    tr(lang, key).to_string()
}

fn attempt_status_label(lang: Lang, status: AttemptStatus) -> String {
    let key = match status {
        AttemptStatus::InProgress => "ui.quiz.attempt_status.in_progress",
        AttemptStatus::Submitted => "ui.quiz.attempt_status.submitted",
        AttemptStatus::Graded => "ui.quiz.attempt_status.graded",
        AttemptStatus::Abandoned => "ui.quiz.attempt_status.abandoned",
        _ => "ui.quiz.attempt_status.other",
    };
    tr(lang, key).to_string()
}

fn translate_back_label(lang: Lang, label: &str) -> String {
    let key = match label {
        "Back to course catalog" => "ui.back.course_catalog",
        "Back to assignment" => "ui.back.assignment",
        "Back to previous page" => "ui.back.previous_page",
        "Back to gradebook" => "ui.back.gradebook",
        "Back to attendance" => "ui.back.attendance",
        "Back to attendance session" => "ui.back.attendance_session",
        "Back to quiz" => "ui.back.quiz",
        "Back to attempt" => "ui.back.attempt",
        _ => return label.to_string(),
    };
    tr(lang, key).to_string()
}

fn notice_for(lang: Lang, code: &str) -> String {
    let key = match code.trim() {
        "drafted" => "ui.notice.attempt_draft_saved",
        "submitted" => "ui.notice.attempt_submitted",
        "graded" => "ui.notice.grade_saved",
        "saved" => "ui.notice.changes_saved",
        "created" => "ui.notice.session_created",
        "marked" => "ui.notice.attendance_recorded",
        "started" => "ui.notice.attempt_started",
        _ => return String::new(),
    };
    tr(lang, key).to_string()
}

// Giữ các kiểu dùng cho nhãn (tránh unused import cảnh báo khi đổi nhãn).
#[allow(dead_code)]
fn _label_types_used(_: SubmissionStatus, _: SubmissionType, _: GradebookAudience) {}
