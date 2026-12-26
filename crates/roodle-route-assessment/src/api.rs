//! Router REST `/api/v1` cho miền đánh giá: assignments, gradebook, attendance,
//! quizzes.
//!
//! - Handler **không gọi SQL**: mọi thao tác đi qua service của
//!   `roodle-assessment` (authorize + validate + transaction + optimistic lock
//!   ở service).
//! - Xác thực qua port [`AssessmentAuthProvider`]; CSRF guard cho mutation dùng
//!   cookie session nằm ở extractor [`crate::ApiContext`].
//! - Lỗi trả `application/problem+json` (RFC 9457).

#![allow(clippy::result_large_err)]

use std::str::FromStr;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use roodle_assessment::{
    AssignmentService, AttendanceService, CreateAssignmentInput, CreateGradeCategoryInput,
    CreateGradeItemInput, CreateQuizInput, CreateSessionInput, GradeInput, GradebookService,
    ListSessionsInput, MarkAttendanceInput, QuestionBankService, QuizQuestionInput, QuizService,
    SetGradeInput, SubmitInput, UpdateAttendanceInput, UpdateGradeItemInput,
};
use roodle_core::{ActivityId, AppError, CourseId, DomainError, FileId, SubmissionId, UserId};

use crate::auth::{problem_response, ApiContext, AssessmentAuthProvider};
use crate::dto::{
    parse_aggregation, parse_attendance_status, parse_decimal, parse_grade_type,
    parse_grading_method, parse_optional_datetime, parse_required_datetime, parse_session_status,
    parse_submission_types, AssignmentResponse, AttemptEventResponse, AttemptQuestionResponse,
    AttemptResponse, AttendanceRecordResponse, AttendanceReportResponse, AttendanceSessionResponse,
    CategoryResponse, CreateAssignmentRequest, CreateGradeCategoryRequest, CreateGradeItemRequest,
    CreateQuizRequest, CreateSessionRequest, GradeHistoryResponse, GradeItemResponse,
    GradeResponse, GradeSubmissionRequest, GradebookResponse, MarkAttendanceRequest,
    ProblemDetails, QuizQuestionInputRequest, QuizQuestionResponse, QuizResponse,
    SaveResponseRequest, SessionAttendanceResponse, SessionListQuery, SetGradeRequest,
    SetQuizQuestionsRequest, SubmissionContentRequest, SubmissionResponse, UpdateAttendanceRequest,
    UpdateGradeItemRequest,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// State của router `/api/v1` assessment: provider xác thực + service miền.
#[derive(Clone)]
pub struct AssessmentApiState<A: AssessmentAuthProvider> {
    /// Port xác thực (composition root cài `AuthService`).
    pub auth: A,
    /// Service assignment/submission.
    pub assignments: AssignmentService,
    /// Service gradebook.
    pub gradebook: GradebookService,
    /// Service điểm danh.
    pub attendance: AttendanceService,
    /// Service quiz/attempt.
    pub quizzes: QuizService,
    /// Service ngân hàng câu hỏi (đọc câu hỏi cho view).
    pub qbank: QuestionBankService,
}

impl<A: AssessmentAuthProvider> AssessmentApiState<A> {
    /// Dựng state từ provider xác thực và service assignment; các service khác
    /// dùng chung pool của `assignments` (không cần import driver DB ở đây).
    pub fn new(auth: A, assignments: AssignmentService) -> Self {
        let pool = assignments.pool().clone();
        Self {
            auth,
            assignments,
            gradebook: GradebookService::new(pool.clone()),
            attendance: AttendanceService::new(pool.clone()),
            quizzes: QuizService::new(pool.clone()),
            qbank: QuestionBankService::new(pool),
        }
    }
}

impl<A: AssessmentAuthProvider> AssessmentAuthProvider for AssessmentApiState<A> {
    fn authenticate<'a>(
        &'a self,
        headers: &'a axum::http::HeaderMap,
        method: &'a axum::http::Method,
    ) -> crate::auth::AuthFuture<'a> {
        self.auth.authenticate(headers, method)
    }
}

/// Router REST `/api/v1` cho assignment, gradebook, attendance, quiz.
///
/// Có fallback `api_not_found` trả problem+json; dùng
/// [`api_router_without_fallback`] khi merge vào router đã có fallback chung.
pub fn api_router<A: AssessmentAuthProvider>(state: AssessmentApiState<A>) -> Router {
    api_router_without_fallback(state).fallback(api_not_found)
}

/// Như [`api_router`] nhưng không gắn fallback riêng.
pub fn api_router_without_fallback<A: AssessmentAuthProvider>(
    state: AssessmentApiState<A>,
) -> Router {
    Router::new()
        // --- Assignments ---
        .route(
            "/api/v1/assignments",
            get(list_assignments_unsupported).post(create_assignment),
        )
        .route("/api/v1/assignments/{activity_id}", get(get_assignment))
        .route("/api/v1/assignments/{activity_id}/draft", post(save_draft))
        .route(
            "/api/v1/assignments/{activity_id}/submit",
            post(submit_assignment),
        )
        .route(
            "/api/v1/assignments/submissions/{submission_id}",
            get(get_submission),
        )
        .route(
            "/api/v1/assignments/submissions/{submission_id}/grade",
            post(grade_submission),
        )
        .route(
            "/api/v1/assignments/submissions/{submission_id}/return",
            post(return_submission),
        )
        // --- Gradebook ---
        .route("/api/v1/gradebook/courses/{course_id}", get(view_gradebook))
        .route(
            "/api/v1/gradebook/courses/{course_id}/categories",
            post(create_grade_category),
        )
        .route(
            "/api/v1/gradebook/courses/{course_id}/items",
            post(create_grade_item),
        )
        .route(
            "/api/v1/gradebook/items/{item_id}",
            patch(update_grade_item),
        )
        .route("/api/v1/gradebook/items/{item_id}/grades", post(set_grade))
        .route(
            "/api/v1/gradebook/grades/{grade_id}/history",
            get(grade_history),
        )
        // --- Attendance ---
        .route(
            "/api/v1/attendance/courses/{course_id}/sessions",
            get(list_sessions).post(create_session),
        )
        .route(
            "/api/v1/attendance/courses/{course_id}/report",
            get(attendance_report),
        )
        .route(
            "/api/v1/attendance/sessions/{session_id}",
            get(session_records),
        )
        .route(
            "/api/v1/attendance/sessions/{session_id}/records",
            post(mark_attendance),
        )
        .route(
            "/api/v1/attendance/sessions/{session_id}/records/{user_id}",
            put(update_attendance),
        )
        // --- Quizzes ---
        .route("/api/v1/quizzes", post(create_quiz))
        .route("/api/v1/quizzes/{activity_id}", get(get_quiz))
        .route(
            "/api/v1/quizzes/{activity_id}/questions",
            get(list_quiz_questions).put(set_quiz_questions),
        )
        .route(
            "/api/v1/quizzes/{activity_id}/attempts",
            post(start_attempt),
        )
        .route("/api/v1/quizzes/attempts/{attempt_id}", get(get_attempt))
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/questions",
            get(list_attempt_questions),
        )
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/questions/{slot}",
            put(save_response),
        )
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/submit",
            post(submit_attempt),
        )
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/grade",
            post(grade_attempt),
        )
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/abandon",
            post(abandon_attempt),
        )
        .route(
            "/api/v1/quizzes/attempts/{attempt_id}/events",
            get(list_attempt_events),
        )
        .with_state(state)
}

async fn api_not_found(req: Request) -> Response {
    let path = req.uri().path().to_string();
    problem_response(&AppError::NotFound, Some(&path))
}

/// `GET /api/v1/assignments` chưa có liệt kê theo khóa học trong service miền.
async fn list_assignments_unsupported() -> Response {
    problem_response(
        &AppError::bad_request(
            tr(Lang::En, "route_assessment.get_api_v1_assignments_requires_course_id_use_get_api_v1_assignments_a"),
        ),
        Some("/api/v1/assignments"),
    )
}

// ---------------------------------------------------------------------------
// Helpers biên
// ---------------------------------------------------------------------------

fn parse_json<T>(payload: Result<Json<T>, JsonRejection>, instance: &str) -> Result<T, Response> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => Err(problem_response(
            &AppError::bad_request(tr_fmt(
                Lang::En,
                "common.invalid_json_arg0",
                &[("arg0", (rejection.body_text()).to_string())],
            )),
            Some(instance),
        )),
    }
}

fn parse_query<T>(query: Result<Query<T>, QueryRejection>, instance: &str) -> Result<T, Response> {
    match query {
        Ok(Query(value)) => Ok(value),
        Err(rejection) => Err(problem_response(
            &AppError::bad_request(tr_fmt(
                Lang::En,
                "common.invalid_query_arg0",
                &[("arg0", (rejection.body_text()).to_string())],
            )),
            Some(instance),
        )),
    }
}

fn parse_path_id<T>(raw: &str, field: &'static str, instance: &str) -> Result<T, Response>
where
    T: FromStr<Err = DomainError>,
{
    T::from_str(raw).map_err(|_| {
        problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        )
    })
}

fn parse_path_raw_i64(raw: &str, field: &'static str, instance: &str) -> Result<i64, Response> {
    let trimmed = raw.trim();
    let value: i64 = trimmed.parse().map_err(|_| {
        problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        )
    })?;
    if value <= 0 {
        return Err(problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        ));
    }
    Ok(value)
}

fn or_problem<T>(result: Result<T, AppError>, instance: &str) -> Result<T, Response> {
    result.map_err(|err| problem_response(&err, Some(instance)))
}

// ---------------------------------------------------------------------------
// Assignments
// ---------------------------------------------------------------------------

#[utoipa::path(
    post, path = "/api/v1/assignments", tag = "assessment",
    request_body = CreateAssignmentRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.assignment_configuration_created"), body = AssignmentResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.activity_course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_assignment<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateAssignmentRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let activity_id = match ActivityId::try_new(req.activity_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let due_at = match parse_optional_datetime(req.due_at, "due_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let cutoff_at = match parse_optional_datetime(req.cutoff_at, "cutoff_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let submission_types = match parse_submission_types(&req.submission_types) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = CreateAssignmentInput {
        activity_id,
        due_at,
        cutoff_at,
        max_attempts: req.max_attempts,
        submission_types,
        grade_item_id: req.grade_item_id,
        settings: req.settings,
    };
    match state.assignments.create_assignment(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(AssignmentResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/assignments/{activity_id}", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.assignment_activity_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.assignment_configuration"), body = AssignmentResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_assignment<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/{activity_id}";
    let id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.assignments.get_assignment(&ctx, id).await {
        Ok(record) => Json(AssignmentResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/assignments/{activity_id}/draft", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.assignment_activity_id"))),
    request_body = SubmissionContentRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.draft_saved"), body = SubmissionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn save_draft<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<SubmissionContentRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/{activity_id}/draft";
    let activity_id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = match submission_input(req, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.assignments.save_draft(&ctx, activity_id, input).await {
        Ok(record) => Json(SubmissionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/assignments/{activity_id}/submit", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.assignment_activity_id"))),
    request_body = SubmissionContentRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submitted"), body = SubmissionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied_not_enrolled"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.no_attempts_left_conflict"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_past_deadline"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn submit_assignment<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<SubmissionContentRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/{activity_id}/submit";
    let activity_id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = match submission_input(req, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.assignments.submit(&ctx, activity_id, input).await {
        Ok(record) => (StatusCode::CREATED, Json(SubmissionResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

fn submission_input(
    req: SubmissionContentRequest,
    instance: &str,
) -> Result<SubmitInput, Response> {
    let mut file_ids = Vec::with_capacity(req.file_ids.len());
    for raw in req.file_ids {
        match FileId::try_new(raw) {
            Ok(id) => file_ids.push(id),
            Err(err) => return Err(problem_response(&AppError::from(err), Some(instance))),
        }
    }
    Ok(SubmitInput {
        text_content: req.text_content,
        file_ids,
    })
}

#[utoipa::path(
    get, path = "/api/v1/assignments/submissions/{submission_id}", tag = "assessment",
    params(("submission_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission"), body = SubmissionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_submission<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/submissions/{submission_id}";
    let id: SubmissionId = match parse_path_id(&raw, "submission_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.assignments.get_submission(&ctx, id).await {
        Ok(record) => Json(SubmissionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/assignments/submissions/{submission_id}/grade", tag = "assessment",
    params(("submission_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission_id"))),
    request_body = GradeSubmissionRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission_graded"), body = SubmissionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_state_transition"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_grade"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn grade_submission<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<GradeSubmissionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/submissions/{submission_id}/grade";
    let id: SubmissionId = match parse_path_id(&raw, "submission_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = GradeInput {
        grade: req.grade,
        feedback: req.feedback,
    };
    match state.assignments.grade_submission(&ctx, id, input).await {
        Ok(record) => Json(SubmissionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/assignments/submissions/{submission_id}/return", tag = "assessment",
    params(("submission_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.submission_returned"), body = SubmissionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_state_transition"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn return_submission<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/assignments/submissions/{submission_id}/return";
    let id: SubmissionId = match parse_path_id(&raw, "submission_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.assignments.return_submission(&ctx, id).await {
        Ok(record) => Json(SubmissionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Gradebook
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/gradebook/courses/{course_id}", tag = "assessment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.gradebook_teacher_or_student"), body = GradebookResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn view_gradebook<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/courses/{course_id}";
    let id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.gradebook.view_gradebook(&ctx, id).await {
        Ok(view) => Json(GradebookResponse::from(view)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/gradebook/courses/{course_id}/categories", tag = "assessment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = CreateGradeCategoryRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_created_2"), body = CategoryResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_grade_category<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<CreateGradeCategoryRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/courses/{course_id}/categories";
    let course_id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let weight = match parse_decimal(&req.weight, "weight") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let aggregation = match parse_aggregation(&req.aggregation) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = CreateGradeCategoryInput {
        course_id,
        name: req.name,
        weight,
        aggregation,
        position: req.position.unwrap_or(0),
    };
    match state.gradebook.create_category(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(CategoryResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/gradebook/courses/{course_id}/items", tag = "assessment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = CreateGradeItemRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_item_created"), body = GradeItemResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_grade_item<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<CreateGradeItemRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/courses/{course_id}/items";
    let course_id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let grade_type = match parse_grade_type(&req.grade_type) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let max_points = match parse_decimal(&req.max_points, "max_points") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let weight = match parse_decimal(&req.weight, "weight") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let activity_id = match req.activity_id {
        Some(raw_id) => match ActivityId::try_new(raw_id) {
            Ok(value) => Some(value),
            Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
        },
        None => None,
    };
    let input = CreateGradeItemInput {
        course_id,
        category_id: req.category_id,
        activity_id,
        name: req.name,
        grade_type,
        max_points,
        weight,
        hidden: req.hidden.unwrap_or(false),
        position: req.position.unwrap_or(0),
    };
    match state.gradebook.create_grade_item(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(GradeItemResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/gradebook/items/{item_id}", tag = "assessment",
    params(("item_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_item_id"))),
    request_body = UpdateGradeItemRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_item_after_update"), body = GradeItemResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.version_conflict"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_grade_item<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<UpdateGradeItemRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/items/{item_id}";
    let item_id = match parse_path_raw_i64(&raw, "item_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let grade_type = match parse_grade_type(&req.grade_type) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let max_points = match parse_decimal(&req.max_points, "max_points") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let weight = match parse_decimal(&req.weight, "weight") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = UpdateGradeItemInput {
        grade_item_id: item_id,
        expected_version: req.expected_version,
        category_id: req.category_id,
        name: req.name,
        grade_type,
        max_points,
        weight,
        hidden: req.hidden,
        position: req.position,
    };
    match state.gradebook.update_grade_item(&ctx, input).await {
        Ok(record) => Json(GradeItemResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/gradebook/items/{item_id}/grades", tag = "assessment",
    params(("item_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_item_id"))),
    request_body = SetGradeRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_after_recording"), body = GradeResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.version_conflict"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_grade"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn set_grade<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<SetGradeRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/items/{item_id}/grades";
    let grade_item_id = match parse_path_raw_i64(&raw, "item_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = match UserId::try_new(req.user_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let score = match parse_decimal(&req.score, "score") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = SetGradeInput {
        grade_item_id,
        user_id,
        expected_version: req.expected_version,
        score,
        feedback: req.feedback,
        reason: req.reason,
    };
    match state.gradebook.set_grade(&ctx, input).await {
        Ok(record) => Json(GradeResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/gradebook/grades/{grade_id}/history", tag = "assessment",
    params(("grade_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.grade_history"), body = Vec<GradeHistoryResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn grade_history<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/gradebook/grades/{grade_id}/history";
    let grade_id = match parse_path_raw_i64(&raw, "grade_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.gradebook.grade_history(&ctx, grade_id).await {
        Ok(records) => {
            let body: Vec<GradeHistoryResponse> = records
                .into_iter()
                .map(GradeHistoryResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Attendance
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/attendance/courses/{course_id}/sessions", tag = "assessment",
    params(
        ("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id")),
        ("from" = Option<String>, Query, description = "starts_at >= from (RFC3339)"),
        ("to" = Option<String>, Query, description = "starts_at <= to (RFC3339)"),
        ("status" = Option<String>, Query, description = "scheduled|open|closed|cancelled"),
        ("limit" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.maximum_sessions"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_session_list"), body = Vec<AttendanceSessionResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_sessions<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    query: Result<Query<SessionListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/courses/{course_id}/sessions";
    let course_id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let from = match parse_optional_datetime(query.from.clone(), "from") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let to = match parse_optional_datetime(query.to.clone(), "to") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let status = match query.status.as_deref() {
        Some(raw) => match parse_session_status(raw) {
            Ok(value) => Some(value),
            Err(err) => return problem_response(&err, Some(INSTANCE)),
        },
        None => None,
    };
    let filter = ListSessionsInput {
        course_id,
        from,
        to,
        status,
        limit: query.limit,
    };
    match state.attendance.list_sessions(&ctx, filter).await {
        Ok(records) => {
            let body: Vec<AttendanceSessionResponse> = records
                .into_iter()
                .map(AttendanceSessionResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/attendance/courses/{course_id}/sessions", tag = "assessment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = CreateSessionRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_session_created"), body = AttendanceSessionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_session<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/courses/{course_id}/sessions";
    let course_id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let starts_at = match parse_required_datetime(&req.starts_at, "starts_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let ends_at = match parse_required_datetime(&req.ends_at, "ends_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = CreateSessionInput {
        course_id,
        section_id: req.section_id,
        title: req.title,
        starts_at,
        ends_at,
    };
    match state.attendance.create_session(&ctx, input).await {
        Ok(record) => (
            StatusCode::CREATED,
            Json(AttendanceSessionResponse::from(record)),
        )
            .into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/attendance/courses/{course_id}/report", tag = "assessment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_report"), body = AttendanceReportResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn attendance_report<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/courses/{course_id}/report";
    let course_id: CourseId = match parse_path_id(&raw, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.attendance.attendance_report(&ctx, course_id).await {
        Ok(report) => Json(AttendanceReportResponse::from(report)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/attendance/sessions/{session_id}", tag = "assessment",
    params(("session_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_session_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.mark_attendance_for_one_session"), body = SessionAttendanceResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn session_records<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/sessions/{session_id}";
    let session_id = match parse_path_raw_i64(&raw, "session_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.attendance.session_records(&ctx, session_id).await {
        Ok(view) => Json(SessionAttendanceResponse::from(view)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/attendance/sessions/{session_id}/records", tag = "assessment",
    params(("session_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_session_id"))),
    request_body = MarkAttendanceRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_recorded"), body = AttendanceRecordResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied_not_enrolled"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_record_already_exists"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_session_cancelled"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn mark_attendance<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<MarkAttendanceRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/sessions/{session_id}/records";
    let session_id = match parse_path_raw_i64(&raw, "session_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = match UserId::try_new(req.user_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let status = match parse_attendance_status(&req.status) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = MarkAttendanceInput {
        session_id,
        user_id,
        status,
        note: req.note,
    };
    match state.attendance.mark_attendance(&ctx, input).await {
        Ok(record) => (
            StatusCode::CREATED,
            Json(AttendanceRecordResponse::from(record)),
        )
            .into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    put, path = "/api/v1/attendance/sessions/{session_id}/records/{user_id}", tag = "assessment",
    params(
        ("session_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_session_id")),
        ("user_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.student_id"))
    ),
    request_body = UpdateAttendanceRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attendance_record_after_update"), body = AttendanceRecordResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_attendance<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path((raw_session, raw_user)): Path<(String, String)>,
    payload: Result<Json<UpdateAttendanceRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/attendance/sessions/{session_id}/records/{user_id}";
    let session_id = match parse_path_raw_i64(&raw_session, "session_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id: UserId = match parse_path_id(&raw_user, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let status = match parse_attendance_status(&req.status) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = UpdateAttendanceInput {
        session_id,
        user_id,
        status,
        note: req.note,
    };
    match state.attendance.update_attendance(&ctx, input).await {
        Ok(record) => Json(AttendanceRecordResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Quizzes
// ---------------------------------------------------------------------------

#[utoipa::path(
    post, path = "/api/v1/quizzes", tag = "assessment",
    request_body = CreateQuizRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_configuration_created"), body = QuizResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.activity_course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_quiz<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateQuizRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let activity_id = match ActivityId::try_new(req.activity_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let grading_method = match parse_grading_method(&req.grading_method) {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = CreateQuizInput {
        activity_id,
        time_limit_secs: req.time_limit_secs,
        max_attempts: req.max_attempts,
        grading_method,
        shuffle_answers: req.shuffle_answers.unwrap_or(false),
        shuffle_questions: req.shuffle_questions.unwrap_or(false),
        grade_item_id: req.grade_item_id,
        settings: req.settings,
    };
    match state.quizzes.create_quiz(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(QuizResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/quizzes/{activity_id}", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_activity_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_configuration"), body = QuizResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_quiz<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/{activity_id}";
    let id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.get_quiz(&ctx, id).await {
        Ok(record) => Json(QuizResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/quizzes/{activity_id}/questions", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_activity_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_questions"), body = Vec<QuizQuestionResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_quiz_questions<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/{activity_id}/questions";
    let id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.list_quiz_questions(&ctx, id).await {
        Ok(records) => {
            let body: Vec<QuizQuestionResponse> = records
                .into_iter()
                .map(QuizQuestionResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    put, path = "/api/v1/quizzes/{activity_id}/questions", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_activity_id"))),
    request_body = SetQuizQuestionsRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_questions_after_assignment"), body = Vec<QuizQuestionResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn set_quiz_questions<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
    payload: Result<Json<SetQuizQuestionsRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/{activity_id}/questions";
    let id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let mut questions = Vec::with_capacity(req.questions.len());
    for item in req.questions {
        let input = match question_input(item, INSTANCE) {
            Ok(value) => value,
            Err(resp) => return resp,
        };
        questions.push(input);
    }
    match state.quizzes.set_quiz_questions(&ctx, id, &questions).await {
        Ok(records) => {
            let body: Vec<QuizQuestionResponse> = records
                .into_iter()
                .map(QuizQuestionResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

fn question_input(
    item: QuizQuestionInputRequest,
    instance: &str,
) -> Result<QuizQuestionInput, Response> {
    let max_marks = or_problem(parse_decimal(&item.max_marks, "max_marks"), instance)?;
    Ok(QuizQuestionInput {
        question_id: item.question_id,
        position: item.position,
        max_marks,
    })
}

#[utoipa::path(
    post, path = "/api/v1/quizzes/{activity_id}/attempts", tag = "assessment",
    params(("activity_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.quiz_activity_id"))),
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_started"), body = AttemptResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied_not_enrolled"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_already_in_progress_no_attempts_left"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn start_attempt<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/{activity_id}/attempts";
    let id: ActivityId = match parse_path_id(&raw, "activity_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.start_attempt(&ctx, id).await {
        Ok(record) => (StatusCode::CREATED, Json(AttemptResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/quizzes/attempts/{attempt_id}", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = "Attempt", body = AttemptResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_attempt<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.get_attempt(&ctx, id).await {
        Ok(record) => Json(AttemptResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/quizzes/attempts/{attempt_id}/questions", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_question_slot"), body = Vec<AttemptQuestionResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_attempt_questions<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/questions";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.list_attempt_questions(&ctx, id).await {
        Ok(records) => {
            let body: Vec<AttemptQuestionResponse> = records
                .into_iter()
                .map(AttemptQuestionResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    put, path = "/api/v1/quizzes/attempts/{attempt_id}/questions/{slot}", tag = "assessment",
    params(
        ("attempt_id" = i64, Path, description = "ID attempt"),
        ("slot" = i32, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.question_slot_1"))
    ),
    request_body = SaveResponseRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.answer_saved"), body = AttemptQuestionResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_is_no_longer_in_progress"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_response"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn save_response<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path((raw_attempt, raw_slot)): Path<(String, String)>,
    payload: Result<Json<SaveResponseRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/questions/{slot}";
    let attempt_id = match parse_path_raw_i64(&raw_attempt, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let slot_raw: i32 = match raw_slot.trim().parse() {
        Ok(value) => value,
        Err(_) => {
            return problem_response(
                &AppError::from(DomainError::invalid_value("slot", &raw_slot)),
                Some(INSTANCE),
            )
        }
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .quizzes
        .save_response(&ctx, attempt_id, slot_raw, req.response)
        .await
    {
        Ok(record) => Json(AttemptQuestionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/quizzes/attempts/{attempt_id}/submit", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_submitted"), body = AttemptResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_state_transition"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn submit_attempt<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/submit";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.submit_attempt(&ctx, id).await {
        Ok(record) => Json(AttemptResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/quizzes/attempts/{attempt_id}/grade", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_graded"), body = AttemptResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_state_transition"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn grade_attempt<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/grade";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.grade_attempt(&ctx, id).await {
        Ok(record) => Json(AttemptResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/quizzes/attempts/{attempt_id}/abandon", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_abandoned"), body = AttemptResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_state_transition"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn abandon_attempt<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/abandon";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.abandon_attempt(&ctx, id).await {
        Ok(record) => Json(AttemptResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/quizzes/attempts/{attempt_id}/events", tag = "assessment",
    params(("attempt_id" = i64, Path, description = "ID attempt")),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.attempt_append_only_events"), body = Vec<AttemptEventResponse>),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_attempt_events<A: AssessmentAuthProvider>(
    State(state): State<AssessmentApiState<A>>,
    ctx: ApiContext,
    Path(raw): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/quizzes/attempts/{attempt_id}/events";
    let id = match parse_path_raw_i64(&raw, "attempt_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.quizzes.list_attempt_events(&ctx, id).await {
        Ok(records) => {
            let body: Vec<AttemptEventResponse> = records
                .into_iter()
                .map(AttemptEventResponse::from)
                .collect();
            Json(body).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Tài liệu OpenAPI sinh từ handler/DTO (utoipa)
// ---------------------------------------------------------------------------

/// Tài liệu OpenAPI của miền đánh giá (assignment, gradebook, attendance, quiz).
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        create_assignment,
        get_assignment,
        save_draft,
        submit_assignment,
        get_submission,
        grade_submission,
        return_submission,
        view_gradebook,
        create_grade_category,
        create_grade_item,
        update_grade_item,
        set_grade,
        grade_history,
        list_sessions,
        create_session,
        attendance_report,
        session_records,
        mark_attendance,
        update_attendance,
        create_quiz,
        get_quiz,
        list_quiz_questions,
        set_quiz_questions,
        start_attempt,
        get_attempt,
        list_attempt_questions,
        save_response,
        submit_attempt,
        grade_attempt,
        abandon_attempt,
        list_attempt_events
    ),
    components(schemas(
        CreateAssignmentRequest,
        AssignmentResponse,
        SubmissionContentRequest,
        SubmissionResponse,
        GradeSubmissionRequest,
        CreateGradeCategoryRequest,
        CreateGradeItemRequest,
        UpdateGradeItemRequest,
        SetGradeRequest,
        CategoryResponse,
        GradeItemResponse,
        GradeResponse,
        GradeHistoryResponse,
        GradebookResponse,
        CreateSessionRequest,
        MarkAttendanceRequest,
        UpdateAttendanceRequest,
        AttendanceSessionResponse,
        AttendanceRecordResponse,
        SessionAttendanceResponse,
        AttendanceReportResponse,
        CreateQuizRequest,
        QuizQuestionInputRequest,
        SetQuizQuestionsRequest,
        SaveResponseRequest,
        QuizResponse,
        QuizQuestionResponse,
        AttemptResponse,
        AttemptQuestionResponse,
        AttemptEventResponse,
        ProblemDetails
    ))
)]
pub struct AssessmentOpenApi;

/// Dựng tài liệu OpenAPI của miền đánh giá.
pub fn openapi() -> utoipa::openapi::OpenApi {
    <AssessmentOpenApi as utoipa::OpenApi>::openapi()
}

// Các kiểu chỉ dùng cho trait ToSchema (tránh unused import cảnh báo).
#[allow(dead_code)]
fn _dto_schema_types_used(
    _: ProblemDetails,
    _: GradebookResponse,
    _: AttendanceRecordResponse,
    _: SessionAttendanceResponse,
    _: AttendanceReportResponse,
) {
}
