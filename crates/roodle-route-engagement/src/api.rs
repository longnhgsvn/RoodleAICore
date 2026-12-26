//! Router REST `/api/v1` cho miền tương tác: thông báo in-app và lịch.
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! - Handler **không gọi SQL**: mọi thao tác đi qua service của
//!   `roodle-engagement` (`NotificationService`, `CalendarService`).
//! - Xác thực qua port [`EngagementAuthProvider`]; CSRF guard cho mutation bằng
//!   cookie session nằm ở extractor `ApiContext`.
//! - Lỗi trả `application/problem+json` (RFC 9457).

#![allow(clippy::result_large_err)]

use std::str::FromStr;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use roodle_core::{AppError, DomainError, RequestContext};
use roodle_engagement::calendar::{
    CalendarEvent, CalendarService, CalendarVisibility, CreateCalendarEventInput, ListEventsInput,
};
use roodle_engagement::notification::{
    NewNotification, Notification, NotificationFilter, NotificationService,
};
use serde::{Deserialize, Serialize};
use utoipa::{OpenApi, ToSchema};

use crate::auth::{problem_response, ApiContext, EngagementAuthProvider};
use roodle_core::i18n::{tr_fmt, Lang};

/// Số thông báo mặc định khi không truyền `limit`.
const DEFAULT_LIST_LIMIT: i64 = 50;

/// State router tương tác: provider xác thực + service miền.
#[derive(Clone)]
pub struct EngagementApiState<A: EngagementAuthProvider> {
    /// Port xác thực (composition root cài `AuthService`).
    pub auth: A,
    /// Service thông báo.
    pub notifications: NotificationService,
    /// Service lịch.
    pub calendar: CalendarService,
}

impl<A: EngagementAuthProvider> EngagementApiState<A> {
    /// Dựng state từ provider xác thực + service thông báo (lấy pool chung).
    pub fn new(auth: A, notifications: NotificationService) -> Self {
        let pool = notifications.pool().clone();
        Self {
            auth,
            notifications,
            calendar: CalendarService::new(pool),
        }
    }
}

impl<A: EngagementAuthProvider> EngagementAuthProvider for EngagementApiState<A> {
    fn authenticate<'a>(
        &'a self,
        headers: &'a axum::http::HeaderMap,
        method: &'a axum::http::Method,
    ) -> crate::auth::AuthFuture<'a> {
        self.auth.authenticate(headers, method)
    }
}

/// Router REST `/api/v1` engagement có fallback `problem+json`.
pub fn api_router<A: EngagementAuthProvider>(state: EngagementApiState<A>) -> Router {
    api_router_without_fallback(state).fallback(api_not_found)
}

/// Router REST `/api/v1` engagement không kèm fallback (để merge vào server).
pub fn api_router_without_fallback<A: EngagementAuthProvider>(
    state: EngagementApiState<A>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/notifications",
            get(list_notifications).post(create_notification),
        )
        .route("/api/v1/notifications/unread-count", get(unread_count))
        .route("/api/v1/notifications/read-all", post(mark_all_read))
        .route(
            "/api/v1/notifications/{notification_id}/read",
            post(mark_read),
        )
        .route(
            "/api/v1/calendar/events",
            get(list_calendar_events).post(create_calendar_event),
        )
        .with_state(state)
}

async fn api_not_found(req: Request) -> Response {
    let path = req.uri().path().to_string();
    problem_response(&AppError::NotFound, Some(&path))
}

// ---------------------------------------------------------------------------
// DTO
// ---------------------------------------------------------------------------

/// Response một thông báo in-app.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NotificationResponse {
    pub id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub read_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl From<Notification> for NotificationResponse {
    fn from(value: Notification) -> Self {
        Self {
            id: value.id,
            kind: value.kind,
            payload: value.payload,
            read_at: value.read_at,
            created_at: value.created_at,
        }
    }
}

/// Response danh sách thông báo.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NotificationListResponse {
    pub items: Vec<NotificationResponse>,
    pub unread_count: i64,
}

/// Response số chưa đọc.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnreadCountResponse {
    pub unread_count: i64,
}

/// Response đánh dấu tất cả.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarkAllReadResponse {
    pub updated: u64,
}

/// Query liệt kê thông báo.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NotificationListQuery {
    pub unread_only: Option<bool>,
    pub limit: Option<i64>,
}

/// Request tạo thông báo (dùng nội bộ/lab; người nhận phải thuộc org).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateNotificationRequest {
    pub user_id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
}

/// Response một sự kiện lịch.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CalendarEventResponse {
    pub id: i64,
    pub course_id: Option<i64>,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub all_day: bool,
    pub kind: String,
    pub visibility: String,
    pub created_by: Option<i64>,
}

impl From<CalendarEvent> for CalendarEventResponse {
    fn from(value: CalendarEvent) -> Self {
        Self {
            id: value.id,
            course_id: value.course_id,
            title: value.title,
            description: value.description,
            starts_at: value.starts_at,
            ends_at: value.ends_at,
            all_day: value.all_day,
            kind: value.kind,
            visibility: value.visibility,
            created_by: value.created_by,
        }
    }
}

/// Request tạo sự kiện lịch.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateCalendarEventRequest {
    pub course_id: Option<i64>,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: String,
    pub ends_at: String,
    pub all_day: Option<bool>,
    pub kind: Option<String>,
    pub visibility: Option<String>,
}

/// Query liệt kê sự kiện lịch.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CalendarListQuery {
    pub since: Option<String>,
    pub until: Option<String>,
    pub course_id: Option<i64>,
    pub limit: Option<i64>,
}

/// Problem details (schema cho OpenAPI).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ProblemDetails {
    pub title: String,
    pub status: u16,
    pub detail: Option<String>,
    pub code: Option<String>,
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

fn parse_optional_datetime(
    raw: Option<&str>,
    field: &'static str,
) -> Result<Option<DateTime<Utc>>, AppError> {
    match raw {
        None => Ok(None),
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => DateTime::parse_from_rfc3339(value.trim())
            .map(|dt| Some(dt.with_timezone(&Utc)))
            .map_err(|_| AppError::from(DomainError::invalid_value(field, value))),
    }
}

fn parse_required_datetime(raw: &str, field: &'static str) -> Result<DateTime<Utc>, AppError> {
    DateTime::parse_from_rfc3339(raw.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| AppError::from(DomainError::invalid_value(field, raw)))
}

fn parse_path_id(raw: &str, field: &'static str, instance: &str) -> Result<i64, Response> {
    let parsed = i64::from_str(raw.trim()).map_err(|_| {
        problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        )
    })?;
    if parsed <= 0 {
        return Err(problem_response(
            &AppError::from(DomainError::invalid_value(field, raw)),
            Some(instance),
        ));
    }
    Ok(parsed)
}

fn actor_of(ctx: &RequestContext, instance: &str) -> Result<roodle_core::UserId, Response> {
    ctx.require_actor()
        .map_err(|err| problem_response(&AppError::from(err), Some(instance)))
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/notifications", tag = "engagement",
    params(
        ("unread_only" = Option<bool>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.only_unread")),
        ("limit" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.limit_1_100"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_notification_list"), body = NotificationListResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_notifications<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
    query: Result<Query<NotificationListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/notifications";
    let query = match parse_query(query, INSTANCE) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let user_id = match actor_of(&ctx, INSTANCE) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let filter = NotificationFilter {
        unread_only: query.unread_only.unwrap_or(false),
        limit: query.limit.unwrap_or(DEFAULT_LIST_LIMIT),
    };
    let items = match state
        .notifications
        .list_for_user(ctx.org_id, user_id, filter)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let unread_count = match state.notifications.unread_count(ctx.org_id, user_id).await {
        Ok(count) => count,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let body = NotificationListResponse {
        items: items.into_iter().map(NotificationResponse::from).collect(),
        unread_count,
    };
    (StatusCode::OK, Json(body)).into_response()
}

#[utoipa::path(
    post, path = "/api/v1/notifications", tag = "engagement",
    request_body = CreateNotificationRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.notification_created"), body = NotificationResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.recipient_not_in_organization"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_notification<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateNotificationRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/notifications";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = match roodle_core::UserId::try_new(req.user_id) {
        Ok(id) => id,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let created = match state
        .notifications
        .create(
            ctx.org_id,
            NewNotification {
                user_id,
                kind: req.kind,
                payload: req.payload,
            },
        )
        .await
    {
        Ok(row) => row,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    (
        StatusCode::CREATED,
        Json(NotificationResponse::from(created)),
    )
        .into_response()
}

#[utoipa::path(
    get, path = "/api/v1/notifications/unread-count", tag = "engagement",
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unread_notification_count"), body = UnreadCountResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn unread_count<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
) -> Response {
    const INSTANCE: &str = "/api/v1/notifications/unread-count";
    let user_id = match actor_of(&ctx, INSTANCE) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.notifications.unread_count(ctx.org_id, user_id).await {
        Ok(count) => (
            StatusCode::OK,
            Json(UnreadCountResponse {
                unread_count: count,
            }),
        )
            .into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/notifications/{notification_id}/read", tag = "engagement",
    params(("notification_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.notification_lock"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.marked_as_read"), body = NotificationResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.missing_csrf"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found_not_owned_by_user"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn mark_read<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/notifications/{notification_id}/read";
    let notification_id = match parse_path_id(&raw_id, "notification_id", INSTANCE) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let user_id = match actor_of(&ctx, INSTANCE) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state
        .notifications
        .mark_read(ctx.org_id, user_id, notification_id)
        .await
    {
        Ok(row) => (StatusCode::OK, Json(NotificationResponse::from(row))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/notifications/read-all", tag = "engagement",
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.all_marked_as_read"), body = MarkAllReadResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.missing_csrf"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn mark_all_read<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
) -> Response {
    const INSTANCE: &str = "/api/v1/notifications/read-all";
    let user_id = match actor_of(&ctx, INSTANCE) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.notifications.mark_all_read(ctx.org_id, user_id).await {
        Ok(updated) => (StatusCode::OK, Json(MarkAllReadResponse { updated })).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Calendar
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/calendar/events", tag = "engagement",
    params(
        ("since" = Option<String>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_ends_after_rfc3339")),
        ("until" = Option<String>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_starts_before_rfc3339")),
        ("course_id" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.filter_by_course")),
        ("limit" = Option<i64>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.limit_1_200"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.events_visible_to_the_user")),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_parameter"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_calendar_events<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
    query: Result<Query<CalendarListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/calendar/events";
    let query = match parse_query(query, INSTANCE) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let since = match parse_optional_datetime(query.since.as_deref(), "since") {
        Ok(v) => v,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let until = match parse_optional_datetime(query.until.as_deref(), "until") {
        Ok(v) => v,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let filter = ListEventsInput {
        since,
        until,
        course_id: query.course_id,
        limit: query.limit.unwrap_or(100),
    };
    match state.calendar.list_visible_events(&ctx, filter).await {
        Ok(events) => {
            let items: Vec<CalendarEventResponse> = events
                .into_iter()
                .map(CalendarEventResponse::from)
                .collect();
            (StatusCode::OK, Json(items)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/calendar/events", tag = "engagement",
    request_body = CreateCalendarEventRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.event_created"), body = CalendarEventResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.no_permission_to_create_events"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.course_not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_calendar_event<A: EngagementAuthProvider>(
    State(state): State<EngagementApiState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateCalendarEventRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/calendar/events";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let starts_at = match parse_required_datetime(&req.starts_at, "starts_at") {
        Ok(v) => v,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let ends_at = match parse_required_datetime(&req.ends_at, "ends_at") {
        Ok(v) => v,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let visibility = match req.visibility.as_deref() {
        None => CalendarVisibility::Course,
        Some(raw) => match CalendarVisibility::parse(raw) {
            Some(v) => v,
            None => {
                return problem_response(
                    &AppError::from(DomainError::invalid_value("visibility", raw)),
                    Some(INSTANCE),
                )
            }
        },
    };
    let input = CreateCalendarEventInput {
        course_id: req.course_id,
        title: req.title,
        description: req.description,
        starts_at,
        ends_at,
        all_day: req.all_day.unwrap_or(false),
        kind: req.kind.unwrap_or_else(|| "event".to_string()),
        visibility,
    };
    match state.calendar.create_event(&ctx, input).await {
        Ok(event) => (
            StatusCode::CREATED,
            Json(CalendarEventResponse::from(event)),
        )
            .into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

/// Tài liệu OpenAPI của miền tương tác.
#[derive(OpenApi)]
#[openapi(
    paths(
        list_notifications,
        create_notification,
        unread_count,
        mark_read,
        mark_all_read,
        list_calendar_events,
        create_calendar_event
    ),
    components(schemas(
        NotificationResponse,
        NotificationListResponse,
        UnreadCountResponse,
        MarkAllReadResponse,
        CreateNotificationRequest,
        CalendarEventResponse,
        CreateCalendarEventRequest,
        ProblemDetails
    ))
)]
pub struct EngagementOpenApi;

/// Dựng tài liệu OpenAPI của miền tương tác.
pub fn openapi() -> utoipa::openapi::OpenApi {
    <EngagementOpenApi as utoipa::OpenApi>::openapi()
}
