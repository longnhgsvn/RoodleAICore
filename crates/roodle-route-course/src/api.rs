//! Router REST `/api/v1` cho miền khóa học: categories, courses, sections.
//!
//! - Handler **không gọi SQL**: mọi thao tác đi qua `roodle_course::CourseService`
//!   (authorize + validate + transaction + optimistic lock ở service).
//! - Xác thực qua port [`CourseAuthProvider`]; CSRF guard cho mutation dùng
//!   cookie session nằm ở extractor [`crate::ApiContext`].
//! - Danh sách dùng cursor pagination (keyset `id`): `?cursor=<id>&limit=<n>`
//!   trả `{ items, next_cursor, limit }`.
//! - Lỗi trả `application/problem+json` (RFC 9457).

#![allow(clippy::result_large_err)]

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use roodle_core::{AppError, CategoryId, CourseId, DomainError, EnrollmentStatus, UserId};
use roodle_course::{
    CourseListFilter, CourseService, CreateCategoryInput, CreateCourseInput, CreateSectionInput,
    EnrollInput, EnrollmentId, EnrollmentListFilter, EnrollmentService, EnrollmentSource,
    SectionId, UpdateCategoryInput, UpdateCourseInput, UpdateSectionInput,
};

use crate::auth::{problem_response, ApiContext, CourseAuthProvider};
use crate::dto::{
    map_cursor_page, parse_course_status, parse_enrollment_source, parse_enrollment_status,
    parse_optional_datetime, CategoryPage, CategoryResponse, CourseListQuery, CoursePage,
    CourseResponse, CreateCategoryRequest, CreateCourseRequest, CreateSectionRequest, CursorQuery,
    EnrollRequest, EnrollmentListQuery, EnrollmentPage, EnrollmentResponse, ProblemDetails,
    SectionList, SectionResponse, UpdateCategoryRequest, UpdateCourseRequest, UpdateSectionRequest,
    VersionRequest,
};
use roodle_core::i18n::{tr_fmt, Lang};

/// State của router `/api/v1` course: provider xác thực + service miền khóa học.
#[derive(Clone)]
pub struct CourseApiState<A: CourseAuthProvider> {
    /// Port xác thực (composition root cài `AuthService`).
    pub auth: A,
    /// Service miền khóa học.
    pub courses: CourseService,
    /// Service ghi danh (state machine + unique + outbox).
    pub enrollments: EnrollmentService,
}

impl<A: CourseAuthProvider> CourseApiState<A> {
    /// Dựng state từ provider xác thực và service course; service ghi danh
    /// dùng chung pool của `courses`.
    pub fn new(auth: A, courses: CourseService) -> Self {
        let enrollments = EnrollmentService::new(courses.pool().clone());
        Self {
            auth,
            courses,
            enrollments,
        }
    }
}

impl<A: CourseAuthProvider> CourseAuthProvider for CourseApiState<A> {
    fn authenticate<'a>(
        &'a self,
        headers: &'a axum::http::HeaderMap,
        method: &'a axum::http::Method,
    ) -> crate::auth::AuthFuture<'a> {
        self.auth.authenticate(headers, method)
    }
}

/// Router REST `/api/v1` cho category/course/section.
///
/// Có fallback `api_not_found` trả problem+json; dùng
/// [`api_router_without_fallback`] khi merge vào router đã có fallback chung.
pub fn api_router<A: CourseAuthProvider>(state: CourseApiState<A>) -> Router {
    api_router_without_fallback(state).fallback(api_not_found)
}

/// Như [`api_router`] nhưng không gắn fallback riêng.
pub fn api_router_without_fallback<A: CourseAuthProvider>(state: CourseApiState<A>) -> Router {
    Router::new()
        .route(
            "/api/v1/categories",
            get(list_categories).post(create_category),
        )
        .route(
            "/api/v1/categories/{category_id}",
            get(get_category).patch(update_category),
        )
        .route("/api/v1/courses", get(list_courses).post(create_course))
        .route(
            "/api/v1/courses/{course_id}",
            get(get_course).patch(update_course),
        )
        .route("/api/v1/courses/{course_id}/publish", post(publish_course))
        .route("/api/v1/courses/{course_id}/archive", post(archive_course))
        .route(
            "/api/v1/courses/{course_id}/sections",
            get(list_sections).post(create_section),
        )
        .route(
            "/api/v1/courses/{course_id}/sections/{section_id}",
            patch(update_section),
        )
        .route(
            "/api/v1/courses/{course_id}/enrollments",
            get(list_enrollments).post(enroll),
        )
        .route(
            "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/suspend",
            post(suspend_enrollment),
        )
        .route(
            "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/resume",
            post(resume_enrollment),
        )
        .route(
            "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/complete",
            post(complete_enrollment),
        )
        .route(
            "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/withdraw",
            post(withdraw_enrollment),
        )
        .with_state(state)
}

async fn api_not_found(req: Request) -> Response {
    let path = req.uri().path().to_string();
    problem_response(&AppError::NotFound, Some(&path))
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
    T: std::str::FromStr<Err = DomainError>,
{
    T::from_str(raw).map_err(|_| {
        problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        )
    })
}

fn parse_category_id(
    raw: i64,
    field: &'static str,
    instance: &str,
) -> Result<CategoryId, Response> {
    if raw > 0 {
        Ok(CategoryId::new(raw))
    } else {
        Err(problem_response(
            &AppError::from(DomainError::invalid_value(field, raw.to_string())),
            Some(instance),
        ))
    }
}

fn parse_optional_body_datetime(
    raw: Option<Option<String>>,
    field: &'static str,
    instance: &str,
) -> Result<Option<Option<chrono::DateTime<chrono::Utc>>>, Response> {
    match raw {
        None => Ok(None),
        Some(inner) => parse_optional_datetime(inner, field)
            .map(Some)
            .map_err(|err| problem_response(&AppError::from(err), Some(instance))),
    }
}

// ---------------------------------------------------------------------------
// Categories
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/categories", tag = "course",
    params(
        ("cursor" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.last_record_id_of_previous_page")),
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_list_cursor_pagination"), body = CategoryPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_categories<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    query: Result<Query<CursorQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/categories";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .courses
        .list_categories(&ctx, query.cursor, query.limit)
        .await
    {
        Ok(page) => Json(map_cursor_page(page, CategoryResponse::from)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/categories", tag = "course",
    request_body = CreateCategoryRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_created"), body = CategoryResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.parent_category_not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_slug"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_category<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateCategoryRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/categories";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let parent_id = match req.parent_id {
        Some(raw) => match parse_category_id(raw, "parent_id", INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let input = CreateCategoryInput {
        parent_id,
        name: req.name,
        slug: req.slug,
        position: req.position,
        visible: req.visible,
    };
    match state.courses.create_category(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(CategoryResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/categories/{category_id}", tag = "course",
    params(("category_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category"), body = CategoryResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_category<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/categories/{category_id}";
    let id: CategoryId = match parse_path_id(&raw_id, "category_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.get_category(&ctx, id).await {
        Ok(record) => Json(CategoryResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/categories/{category_id}", tag = "course",
    params(("category_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_id"))),
    request_body = UpdateCategoryRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_after_update"), body = CategoryResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_slug"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_category<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateCategoryRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/categories/{category_id}";
    let id: CategoryId = match parse_path_id(&raw_id, "category_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = UpdateCategoryInput {
        name: req.name,
        slug: req.slug,
        position: req.position,
        visible: req.visible,
    };
    match state.courses.update_category(&ctx, id, input).await {
        Ok(record) => Json(CategoryResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Courses
// ---------------------------------------------------------------------------

/// Chuyển query list course sang bộ lọc service (parse chuỗi status ở biên).
fn build_course_filter(
    query: &CourseListQuery,
    instance: &str,
) -> Result<CourseListFilter, Response> {
    let category_id = match query.category_id {
        Some(raw) => Some(parse_category_id(raw, "category_id", instance)?),
        None => None,
    };
    let status = match query.status.as_deref() {
        Some(raw) => {
            Some(parse_course_status(raw).map_err(|err| problem_response(&err, Some(instance)))?)
        }
        None => None,
    };
    Ok(CourseListFilter {
        category_id,
        status,
        cursor: query.cursor,
        limit: query.limit,
    })
}

#[utoipa::path(
    get, path = "/api/v1/courses", tag = "course",
    params(
        ("cursor" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.last_record_id_of_previous_page")),
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("category_id" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_by_category")),
        ("status" = Option<String>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_by_status_draft_published_archived"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_list_cursor_pagination"), body = CoursePage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_courses<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    query: Result<Query<CourseListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let filter = match build_course_filter(&query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.list_courses(&ctx, filter).await {
        Ok(page) => Json(map_cursor_page(page, CourseResponse::from)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/courses", tag = "course",
    request_body = CreateCourseRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_created"), body = CourseResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.category_not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_course_code"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_date"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_course<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateCourseRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let category_id = match parse_category_id(req.category_id, "category_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let start_at = match parse_optional_datetime(req.start_at, "start_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let end_at = match parse_optional_datetime(req.end_at, "end_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let input = CreateCourseInput {
        category_id,
        code: req.code,
        title: req.title,
        summary: req.summary,
        start_at,
        end_at,
    };
    match state.courses.create_course(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(CourseResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/courses/{course_id}", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course"), body = CourseResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_course<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}";
    let id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.get_course(&ctx, id).await {
        Ok(record) => Json(CourseResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/courses/{course_id}", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = UpdateCourseRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_after_update"), body = CourseResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.version_conflict_or_duplicate_code"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_date"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_course<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateCourseRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}";
    let id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let category_id = match req.category_id {
        Some(raw) => match parse_category_id(raw, "category_id", INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let summary = match req.summary {
        None => None,
        Some(inner) => {
            let cleaned = inner
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            Some(cleaned)
        }
    };
    let start_at = match parse_optional_body_datetime(req.start_at, "start_at", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let end_at = match parse_optional_body_datetime(req.end_at, "end_at", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = UpdateCourseInput {
        category_id,
        title: req.title,
        summary,
        start_at,
        end_at,
    };
    match state
        .courses
        .update_course(&ctx, id, req.version, input)
        .await
    {
        Ok(record) => Json(CourseResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/courses/{course_id}/publish", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = VersionRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_published"), body = CourseResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.version_conflict_or_transition_not_allowed"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn publish_course<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<VersionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/publish";
    let id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.publish_course(&ctx, id, req.version).await {
        Ok(record) => Json(CourseResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/courses/{course_id}/archive", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = VersionRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_archived"), body = CourseResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.version_conflict_or_transition_not_allowed"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn archive_course<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<VersionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/archive";
    let id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.archive_course(&ctx, id, req.version).await {
        Ok(record) => Json(CourseResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/courses/{course_id}/sections", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.section_list"), body = SectionList),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_sections<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/sections";
    let course_id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.courses.list_sections(&ctx, course_id).await {
        Ok(items) => {
            let items: Vec<SectionResponse> =
                items.into_iter().map(SectionResponse::from).collect();
            Json(serde_json::json!({ "items": items })).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/courses/{course_id}/sections", tag = "course",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = CreateSectionRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.section_created"), body = SectionResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_date"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_section<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<CreateSectionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/sections";
    let course_id: CourseId = match parse_path_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let start_at = match parse_optional_datetime(req.start_at, "start_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let end_at = match parse_optional_datetime(req.end_at, "end_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let input = CreateSectionInput {
        title: req.title,
        position: req.position,
        visible: req.visible,
        start_at,
        end_at,
    };
    match state.courses.create_section(&ctx, course_id, input).await {
        Ok(record) => (StatusCode::CREATED, Json(SectionResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/courses/{course_id}/sections/{section_id}", tag = "course",
    params(
        ("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id")),
        ("section_id" = i64, Path, description = "ID section")
    ),
    request_body = UpdateSectionRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.section_after_update"), body = SectionResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data_date"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_section<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path((raw_course, raw_section)): Path<(String, String)>,
    payload: Result<Json<UpdateSectionRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/sections/{section_id}";
    let course_id: CourseId = match parse_path_id(&raw_course, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let section_id: SectionId = match parse_path_id(&raw_section, "section_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let start_at = match parse_optional_body_datetime(req.start_at, "start_at", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let end_at = match parse_optional_body_datetime(req.end_at, "end_at", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = UpdateSectionInput {
        title: req.title,
        position: req.position,
        visible: req.visible,
        start_at,
        end_at,
    };
    match state
        .courses
        .update_section(&ctx, course_id, section_id, input)
        .await
    {
        Ok(record) => Json(SectionResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Enrollments
// ---------------------------------------------------------------------------

fn parse_user_id(raw: i64, field: &'static str, instance: &str) -> Result<UserId, Response> {
    if raw > 0 {
        Ok(UserId::new(raw))
    } else {
        Err(problem_response(
            &AppError::from(DomainError::invalid_value(field, raw.to_string())),
            Some(instance),
        ))
    }
}

#[utoipa::path(
    get, path = "/api/v1/courses/{course_id}/enrollments", tag = "enrollment",
    params(
        ("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id")),
        ("cursor" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.last_record_id_of_previous_page")),
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("user_id" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_by_student")),
        ("status" = Option<String>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_by_enrollment_status"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.enrollment_list_cursor_pagination"), body = EnrollmentPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_enrollments<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_course): Path<String>,
    query: Result<Query<EnrollmentListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/enrollments";
    let course_id: CourseId = match parse_path_id(&raw_course, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = match query.user_id {
        Some(raw) => match parse_user_id(raw, "user_id", INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let status = match query.status.as_deref() {
        Some(raw) => match parse_enrollment_status(raw) {
            Ok(value) => Some(value),
            Err(err) => return problem_response(&err, Some(INSTANCE)),
        },
        None => None,
    };
    let filter = EnrollmentListFilter {
        course_id,
        user_id,
        status,
        cursor: query.cursor,
        limit: query.limit,
    };
    match state.enrollments.list(&ctx, filter).await {
        Ok(page) => Json(map_cursor_page(page, EnrollmentResponse::from)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/courses/{course_id}/enrollments", tag = "enrollment",
    params(("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id"))),
    request_body = EnrollRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.enrolled"), body = EnrollmentResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_student_not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.enrollment_already_exists"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn enroll<A: CourseAuthProvider>(
    State(state): State<CourseApiState<A>>,
    ctx: ApiContext,
    Path(raw_course): Path<String>,
    payload: Result<Json<EnrollRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/courses/{course_id}/enrollments";
    let course_id: CourseId = match parse_path_id(&raw_course, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = match parse_user_id(req.user_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let source = match req.source.as_deref() {
        Some(raw) => match parse_enrollment_source(raw) {
            Ok(value) => value,
            Err(err) => return problem_response(&err, Some(INSTANCE)),
        },
        None => EnrollmentSource::Manual,
    };
    let start_at = match parse_optional_datetime(req.start_at, "start_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let end_at = match parse_optional_datetime(req.end_at, "end_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let input = EnrollInput {
        user_id,
        source,
        start_at,
        end_at,
    };
    match state.enrollments.enroll(&ctx, course_id, input).await {
        Ok(record) => (StatusCode::CREATED, Json(EnrollmentResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

fn parse_enrollment_path(
    raw_course: &str,
    raw_enrollment: &str,
    instance: &str,
) -> Result<(CourseId, EnrollmentId), Response> {
    let course_id: CourseId = parse_path_id(raw_course, "course_id", instance)?;
    let enrollment_id: EnrollmentId = parse_path_id(raw_enrollment, "enrollment_id", instance)?;
    Ok((course_id, enrollment_id))
}

macro_rules! enrollment_action_handler {
    ($fn_name:ident, $method:ident, $action:literal, $path:literal) => {
        #[utoipa::path(
            post, path = $path, tag = "enrollment",
            params(
                ("course_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_id")),
                ("enrollment_id" = i64, Path, description = "ID ghi danh")
            ),
            responses(
                (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.enrollment_after_action"), body = EnrollmentResponse),
                (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
                (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
                (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
                (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.transition_not_allowed_in_this_state"), body = ProblemDetails),
                (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
            ),
            security(("bearerAuth" = []))
        )]
        async fn $fn_name<A: CourseAuthProvider>(
            State(state): State<CourseApiState<A>>,
            ctx: ApiContext,
            Path((raw_course, raw_enrollment)): Path<(String, String)>,
        ) -> Response {
            let instance = concat!(
                "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/",
                $action
            );
            let (course_id, enrollment_id) =
                match parse_enrollment_path(&raw_course, &raw_enrollment, instance) {
                    Ok(value) => value,
                    Err(resp) => return resp,
                };
            match state
                .enrollments
                .$method(&ctx, course_id, enrollment_id)
                .await
            {
                Ok(record) => Json(EnrollmentResponse::from(record)).into_response(),
                Err(err) => problem_response(&err, Some(instance)),
            }
        }
    };
}

enrollment_action_handler!(
    suspend_enrollment,
    suspend,
    "suspend",
    "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/suspend"
);
enrollment_action_handler!(
    resume_enrollment,
    resume,
    "resume",
    "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/resume"
);
enrollment_action_handler!(
    complete_enrollment,
    complete,
    "complete",
    "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/complete"
);
enrollment_action_handler!(
    withdraw_enrollment,
    withdraw,
    "withdraw",
    "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/withdraw"
);

// ---------------------------------------------------------------------------
// Tài liệu OpenAPI sinh từ handler/DTO (utoipa)
// ---------------------------------------------------------------------------

/// Tài liệu OpenAPI của miền khóa học + ghi danh.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_categories,
        create_category,
        get_category,
        update_category,
        list_courses,
        create_course,
        get_course,
        update_course,
        publish_course,
        archive_course,
        list_sections,
        create_section,
        update_section,
        list_enrollments,
        enroll,
        suspend_enrollment,
        resume_enrollment,
        complete_enrollment,
        withdraw_enrollment
    ),
    components(schemas(
        CreateCategoryRequest,
        UpdateCategoryRequest,
        CategoryResponse,
        CategoryPage,
        CreateCourseRequest,
        UpdateCourseRequest,
        VersionRequest,
        CourseResponse,
        CoursePage,
        CreateSectionRequest,
        UpdateSectionRequest,
        SectionResponse,
        SectionList,
        EnrollRequest,
        EnrollmentResponse,
        EnrollmentPage,
        ProblemDetails
    ))
)]
pub struct CourseOpenApi;

/// Dựng tài liệu OpenAPI của miền khóa học + ghi danh.
pub fn openapi() -> utoipa::openapi::OpenApi {
    <CourseOpenApi as utoipa::OpenApi>::openapi()
}

// Giữ UserId import dùng cho tài liệu DTO (không cảnh báo).
#[allow(dead_code)]
fn _user_id_type_used(_: UserId) {}

// Giữ EnrollmentStatus import dùng cho tài liệu DTO (không cảnh báo).
#[allow(dead_code)]
fn _enrollment_status_type_used(_: EnrollmentStatus) {}
