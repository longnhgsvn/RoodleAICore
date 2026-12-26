//! Router REST `/api/v1` cho miền identity: users, roles, orgs, cohorts.
//!
//! - Handler **không gọi SQL**: mọi thao tác đi qua service trong
//!   `roodle-identity` (authorize + validate + transaction ở đó).
//! - Mọi lỗi (extractor auth, JSON/query/path sai, lỗi nghiệp vụ, không tìm
//!   thấy route) trả `application/problem+json` (RFC 9457) qua
//!   [`crate::extract::problem_response`].
//! - Mutation dùng cookie session phải có `X-CSRF-Token` (middleware
//!   [`crate::csrf::csrf_guard`]); client dùng `Authorization: Bearer` (API
//!   token) được miễn CSRF.
//! - Danh sách trả `Page<T>` của core (`items`, `pagination`) với `limit`/`offset`
//!   kẹp biên 1..=100.

// Helper biên trả `Result<_, Response>` (axum Response khá lớn); clippy gợi ý
// boxing nhưng ở đây chỉ dùng nội bộ trong handler nên giữ nguyên cho dễ đọc.
#![allow(clippy::result_large_err)]

use std::str::FromStr;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use roodle_core::{AppError, DomainError, OrgId, Pagination, UserId};
use roodle_identity::{
    AuthService, AuthenticatedPrincipal, CohortId, CohortService, CreateCohortInput,
    CreateOrgInput, CreateRoleInput, CreateUserInput, LoginInput, OrgService, RoleArchetype,
    RoleService, SessionCookie, UpdateCohortInput, UpdateOrgInput, UpdateRoleInput,
    UpdateUserInput, UserService, UserStatus,
};

use crate::csrf::csrf_guard;
use crate::dto::{
    page, AddCohortMemberRequest, CohortPage, CohortResponse, CreateCohortRequest,
    CreateOrgRequest, CreateRoleRequest, CreateUserRequest, LoginRequest, LoginResponse, OrgPage,
    OrgResponse, PageMeta, PageQuery, ProblemDetails, RolePage, RoleResponse, UpdateCohortRequest,
    UpdateOrgRequest, UpdateRoleRequest, UpdateUserRequest, UserPage, UserResponse,
};
use crate::extract::{
    problem_response, session_cookie_value, AuthUser, HasAuthService, RequestContext,
};
use roodle_core::i18n::{tr_fmt, Lang};

/// State của router `/api/v1` identity: `AuthService` cho extractor và các
/// service miền identity.
#[derive(Clone)]
pub struct IdentityApiState {
    /// Service auth (session/API token).
    pub auth: AuthService,
    /// Service người dùng.
    pub users: UserService,
    /// Service tổ chức.
    pub orgs: OrgService,
    /// Service vai trò.
    pub roles: RoleService,
    /// Service cohort.
    pub cohorts: CohortService,
}

impl IdentityApiState {
    /// Tạo state từ các service đã dựng sẵn (composition root).
    pub fn new(
        auth: AuthService,
        users: UserService,
        orgs: OrgService,
        roles: RoleService,
        cohorts: CohortService,
    ) -> Self {
        Self {
            auth,
            users,
            orgs,
            roles,
            cohorts,
        }
    }
}

impl HasAuthService for IdentityApiState {
    fn auth_service(&self) -> AuthService {
        self.auth.clone()
    }
}

/// Router REST `/api/v1` cho identity (users/roles/orgs/cohorts + auth).
///
/// Có fallback `api_not_found` trả `application/problem+json`; composition
/// root nào đã có fallback chung thì dùng [`api_router_without_fallback`] để
/// tránh xung đột fallback khi merge router (axum không cho merge hai router
/// cùng có fallback tùy biến).
pub fn api_router(state: IdentityApiState) -> Router {
    api_router_without_fallback(state).fallback(api_not_found)
}

/// Như [`api_router`] nhưng không gắn fallback riêng.
pub fn api_router_without_fallback(state: IdentityApiState) -> Router {
    Router::new()
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/users", get(list_users).post(create_user))
        .route("/api/v1/users/{user_id}", get(get_user).patch(update_user))
        .route("/api/v1/users/{user_id}/disable", post(disable_user))
        .route("/api/v1/roles", get(list_roles).post(create_role))
        .route(
            "/api/v1/roles/{role_id}",
            get(get_role).patch(update_role).delete(delete_role),
        )
        .route("/api/v1/orgs", get(list_orgs).post(create_org))
        .route("/api/v1/orgs/{org_id}", get(get_org).patch(update_org))
        .route("/api/v1/cohorts", get(list_cohorts).post(create_cohort))
        .route(
            "/api/v1/cohorts/{cohort_id}",
            get(get_cohort).patch(update_cohort).delete(delete_cohort),
        )
        .route(
            "/api/v1/cohorts/{cohort_id}/members",
            get(list_cohort_members).post(add_cohort_member),
        )
        .route(
            "/api/v1/cohorts/{cohort_id}/members/{user_id}",
            axum::routing::delete(remove_cohort_member),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            csrf_guard::<IdentityApiState>,
        ))
        .with_state(state)
}

async fn api_not_found(req: Request) -> Response {
    let path = req.uri().path().to_string();
    problem_response(&AppError::NotFound, Some(&path))
}

// ---------------------------------------------------------------------------
// Helpers biên (map lỗi extractor sang problem+json)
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

fn parse_pagination(
    query: Result<Query<PageQuery>, QueryRejection>,
    instance: &str,
) -> Result<Pagination, Response> {
    match query {
        Ok(Query(query)) => Ok(query.pagination()),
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

fn parse_role_id(raw: &str, instance: &str) -> Result<i64, Response> {
    let parsed: i64 = raw.trim().parse().unwrap_or(0);
    if parsed > 0 {
        Ok(parsed)
    } else {
        Err(problem_response(
            &AppError::from(DomainError::invalid_value("role_id", raw)),
            Some(instance),
        ))
    }
}

fn parse_user_status(raw: &str, instance: &str) -> Result<UserStatus, Response> {
    UserStatus::parse(raw).map_err(|err| problem_response(&AppError::from(err), Some(instance)))
}

fn parse_archetype(raw: &str, instance: &str) -> Result<RoleArchetype, Response> {
    RoleArchetype::parse(raw).map_err(|err| problem_response(&AppError::from(err), Some(instance)))
}

fn respond_status(result: Result<StatusCode, AppError>, instance: &str) -> Response {
    match result {
        Ok(status) => status.into_response(),
        Err(err) => problem_response(&err, Some(instance)),
    }
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/users", tag = "identity",
    params(
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("offset" = Option<u32>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.start_offset_0_based"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_list"), body = UserPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_users(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/users";
    let pagination = match parse_pagination(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.users.list_users(&ctx, pagination).await {
        Ok(items) => {
            let items: Vec<UserResponse> = items.into_iter().map(UserResponse::from).collect();
            Json(page(items, pagination)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/users", tag = "identity",
    request_body = CreateUserRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_created"), body = UserResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_username_email"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_user(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    payload: Result<Json<CreateUserRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/users";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let status = match req.status.as_deref() {
        Some(raw) => match parse_user_status(raw, INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let input = CreateUserInput {
        username: req.username,
        email: req.email,
        password: req.password,
        display_name: req.display_name,
        locale: req.locale,
        timezone: req.timezone,
        status,
    };
    match state.users.create_user(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(UserResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/users/{user_id}", tag = "identity",
    params(("user_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user"), body = UserResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_user(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/users/{user_id}";
    let user_id: UserId = match parse_path_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.users.get_user(&ctx, user_id).await {
        Ok(record) => Json(UserResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/users/{user_id}", tag = "identity",
    params(("user_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_id"))),
    request_body = UpdateUserRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_after_update"), body = UserResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_email"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_user(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateUserRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/users/{user_id}";
    let user_id: UserId = match parse_path_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let status = match req.status.as_deref() {
        Some(raw) => match parse_user_status(raw, INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let input = UpdateUserInput {
        email: req.email,
        display_name: req.display_name,
        locale: req.locale,
        timezone: req.timezone,
        status,
        new_password: req.new_password,
    };
    match state.users.update_user(&ctx, user_id, input).await {
        Ok(record) => Json(UserResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/users/{user_id}/disable", tag = "identity",
    params(("user_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_locked"), body = UserResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn disable_user(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/users/{user_id}/disable";
    let user_id: UserId = match parse_path_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.users.disable_user(&ctx, user_id).await {
        Ok(record) => Json(UserResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/roles", tag = "identity",
    params(
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("offset" = Option<u32>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.start_offset_0_based"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_list"), body = RolePage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_roles(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/roles";
    let pagination = match parse_pagination(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.roles.list_roles(&ctx, pagination).await {
        Ok(items) => {
            let items: Vec<RoleResponse> = items.into_iter().map(RoleResponse::from).collect();
            Json(page(items, pagination)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/roles", tag = "identity",
    request_body = CreateRoleRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_created"), body = RoleResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_shortname"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_role(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    payload: Result<Json<CreateRoleRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/roles";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let archetype = match req.archetype.as_deref() {
        Some(raw) => match parse_archetype(raw, INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let input = CreateRoleInput {
        shortname: req.shortname,
        name: req.name,
        archetype,
        capabilities: req.capabilities,
    };
    match state.roles.create_role(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(RoleResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/roles/{role_id}", tag = "identity",
    params(("role_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role"), body = RoleResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_role(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/roles/{role_id}";
    let role_id = match parse_role_id(&raw_id, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.roles.get_role(&ctx, role_id).await {
        Ok(record) => Json(RoleResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/roles/{role_id}", tag = "identity",
    params(("role_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_id"))),
    request_body = UpdateRoleRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_after_update"), body = RoleResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_role(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateRoleRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/roles/{role_id}";
    let role_id = match parse_role_id(&raw_id, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let archetype = match req.archetype.as_deref() {
        Some(raw) => match parse_archetype(raw, INSTANCE) {
            Ok(value) => Some(value),
            Err(resp) => return resp,
        },
        None => None,
    };
    let input = UpdateRoleInput {
        name: req.name,
        archetype,
        capabilities: req.capabilities,
    };
    match state.roles.update_role(&ctx, role_id, input).await {
        Ok(record) => Json(RoleResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    delete, path = "/api/v1/roles/{role_id}", tag = "identity",
    params(("role_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_id"))),
    responses(
        (status = 204, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_deleted")),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.role_still_assigned"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.built_in_role_cannot_be_deleted"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn delete_role(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/roles/{role_id}";
    let role_id = match parse_role_id(&raw_id, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.roles.delete_role(&ctx, role_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Orgs
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/orgs", tag = "identity",
    params(
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("offset" = Option<u32>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.start_offset_0_based"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization_list"), body = OrgPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_orgs(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/orgs";
    let pagination = match parse_pagination(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.orgs.list_orgs(&ctx, pagination).await {
        Ok(items) => {
            let items: Vec<OrgResponse> = items.into_iter().map(OrgResponse::from).collect();
            Json(page(items, pagination)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/orgs", tag = "identity",
    request_body = CreateOrgRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization_created"), body = OrgResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_slug"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_org(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    payload: Result<Json<CreateOrgRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/orgs";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = CreateOrgInput {
        slug: req.slug,
        name: req.name,
        settings: req.settings,
    };
    match state.orgs.create_org(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(OrgResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/orgs/{org_id}", tag = "identity",
    params(("org_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization_id"))),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization"), body = OrgResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_org(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/orgs/{org_id}";
    let org_id: OrgId = match parse_path_id(&raw_id, "org_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.orgs.get_org(&ctx, org_id).await {
        Ok(record) => Json(OrgResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/orgs/{org_id}", tag = "identity",
    params(("org_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization_id"))),
    request_body = UpdateOrgRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.organization_after_update"), body = OrgResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_org(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateOrgRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/orgs/{org_id}";
    let org_id: OrgId = match parse_path_id(&raw_id, "org_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = UpdateOrgInput {
        slug: req.slug,
        name: req.name,
        settings: req.settings,
    };
    match state.orgs.update_org(&ctx, org_id, input).await {
        Ok(record) => Json(OrgResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Cohorts
// ---------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/api/v1/cohorts", tag = "identity",
    params(
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("offset" = Option<u32>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.start_offset_0_based"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_list"), body = CohortPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_cohorts(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts";
    let pagination = match parse_pagination(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.cohorts.list_cohorts(&ctx, pagination).await {
        Ok(items) => {
            let items: Vec<CohortResponse> = items.into_iter().map(CohortResponse::from).collect();
            Json(page(items, pagination)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/cohorts", tag = "identity",
    request_body = CreateCohortRequest,
    responses(
        (status = 201, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_created"), body = CohortResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.duplicate_name_code"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn create_cohort(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    payload: Result<Json<CreateCohortRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = CreateCohortInput {
        name: req.name,
        code: req.code,
        description: req.description,
        visible: req.visible,
    };
    match state.cohorts.create_cohort(&ctx, input).await {
        Ok(record) => (StatusCode::CREATED, Json(CohortResponse::from(record))).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/cohorts/{cohort_id}", tag = "identity",
    params(("cohort_id" = i64, Path, description = "ID cohort")),
    responses(
        (status = 200, description = "Cohort", body = CohortResponse),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn get_cohort(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}";
    let cohort_id: CohortId = match parse_path_id(&raw_id, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.cohorts.get_cohort(&ctx, cohort_id).await {
        Ok(record) => Json(CohortResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    patch, path = "/api/v1/cohorts/{cohort_id}", tag = "identity",
    params(("cohort_id" = i64, Path, description = "ID cohort")),
    request_body = UpdateCohortRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_after_update"), body = CohortResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails),
        (status = 422, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_data"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn update_cohort(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateCohortRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}";
    let cohort_id: CohortId = match parse_path_id(&raw_id, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = UpdateCohortInput {
        name: req.name,
        code: req.code.map(Some),
        description: req.description.map(Some),
        visible: req.visible,
    };
    match state.cohorts.update_cohort(&ctx, cohort_id, input).await {
        Ok(record) => Json(CohortResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    delete, path = "/api/v1/cohorts/{cohort_id}", tag = "identity",
    params(("cohort_id" = i64, Path, description = "ID cohort")),
    responses(
        (status = 204, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_deleted")),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn delete_cohort(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}";
    let cohort_id: CohortId = match parse_path_id(&raw_id, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.cohorts.delete_cohort(&ctx, cohort_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    get, path = "/api/v1/cohorts/{cohort_id}/members", tag = "identity",
    params(
        ("cohort_id" = i64, Path, description = "ID cohort"),
        ("limit" = Option<u32>, Query, maximum = 100, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.page_size_1_100_default_20")),
        ("offset" = Option<u32>, Query, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.start_offset_0_based"))
    ),
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_member_list"), body = UserPage),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_query"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn list_cohort_members(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}/members";
    let cohort_id: CohortId = match parse_path_id(&raw_id, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let pagination = match parse_pagination(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .cohorts
        .list_members(&ctx, cohort_id, pagination)
        .await
    {
        Ok(items) => {
            let items: Vec<UserResponse> = items.into_iter().map(UserResponse::from).collect();
            Json(page(items, pagination)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

#[utoipa::path(
    post, path = "/api/v1/cohorts/{cohort_id}/members", tag = "identity",
    params(("cohort_id" = i64, Path, description = "ID cohort")),
    request_body = AddCohortMemberRequest,
    responses(
        (status = 204, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.member_added")),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.cohort_user_not_found"), body = ProblemDetails),
        (status = 409, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.already_a_member"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn add_cohort_member(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<AddCohortMemberRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}/members";
    let cohort_id: CohortId = match parse_path_id(&raw_id, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id: UserId = match UserId::try_new(req.user_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    respond_status(
        state
            .cohorts
            .add_member(&ctx, cohort_id, user_id)
            .await
            .map(|_| StatusCode::NO_CONTENT),
        INSTANCE,
    )
}

#[utoipa::path(
    delete, path = "/api/v1/cohorts/{cohort_id}/members/{user_id}", tag = "identity",
    params(
        ("cohort_id" = i64, Path, description = "ID cohort"),
        ("user_id" = i64, Path, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.user_id"))
    ),
    responses(
        (status = 204, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.member_removed")),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.permission_denied"), body = ProblemDetails),
        (status = 404, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.not_found"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn remove_cohort_member(
    State(state): State<IdentityApiState>,
    ctx: RequestContext,
    Path((raw_cohort, raw_user)): Path<(String, String)>,
) -> Response {
    const INSTANCE: &str = "/api/v1/cohorts/{cohort_id}/members/{user_id}";
    let cohort_id: CohortId = match parse_path_id(&raw_cohort, "cohort_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id: UserId = match parse_path_id(&raw_user, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.cohorts.remove_member(&ctx, cohort_id, user_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => problem_response(&AppError::NotFound, Some(INSTANCE)),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Auth: đăng nhập / đăng xuất
// ---------------------------------------------------------------------------

/// `POST /api/v1/auth/login` — xác thực username/email + mật khẩu, tạo
/// session cookie `roodle_session`, trả CSRF token + thông tin người dùng.
#[utoipa::path(
    post, path = "/api/v1/auth/login", tag = "identity",
    request_body = LoginRequest,
    responses(
        (status = 200, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.signed_in_set_cookie_session"), body = LoginResponse),
        (status = 400, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_json"), body = ProblemDetails),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.invalid_credentials"), body = ProblemDetails),
        (status = 429, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.login_attempt_limit_exceeded"), body = ProblemDetails)
    )
)]
async fn login(
    State(state): State<IdentityApiState>,
    headers: HeaderMap,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/auth/login";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let org_id = match OrgId::try_new(req.org_id) {
        Ok(value) => value,
        Err(err) => return problem_response(&AppError::from(err), Some(INSTANCE)),
    };
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok());
    let result = match state
        .auth
        .login(LoginInput {
            org_id,
            identifier: &req.identifier,
            password: &req.password,
            ip: None,
            user_agent,
        })
        .await
    {
        Ok(value) => value,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let body = LoginResponse {
        user_id: result.session.user_id.get(),
        org_id: result.session.org_id.get(),
        username: result.session.username.clone(),
        display_name: result.session.display_name.clone(),
        csrf_token: result.session.csrf_token.clone(),
        expires_at: result.session.expires_at,
    };
    let cookie = result.cookie.to_set_cookie_header();
    let cookie_value =
        HeaderValue::from_str(&cookie).unwrap_or_else(|_| HeaderValue::from_static(""));
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie_value)],
        Json(body),
    )
        .into_response()
}

/// `POST /api/v1/auth/logout` — hủy session hiện tại (cookie + CSRF) hoặc thu
/// hồi API token đang dùng, xóa cookie.
#[utoipa::path(
    post, path = "/api/v1/auth/logout", tag = "identity",
    responses(
        (status = 204, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.signed_out")),
        (status = 401, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.unauthenticated"), body = ProblemDetails),
        (status = 403, description = roodle_core::i18n::tr(roodle_core::i18n::Lang::En, "openapi.missing_or_invalid_csrf_token"), body = ProblemDetails)
    ),
    security(("bearerAuth" = []))
)]
async fn logout(
    State(state): State<IdentityApiState>,
    user: AuthUser,
    headers: HeaderMap,
) -> Response {
    const INSTANCE: &str = "/api/v1/auth/logout";
    let cookie_name = state.auth.config().cookie_name.clone();
    let cleared =
        SessionCookie::clear_set_cookie_header(&cookie_name, state.auth.config().cookie_secure);
    let cleared = HeaderValue::from_str(&cleared).unwrap_or_else(|_| HeaderValue::from_static(""));
    match &user.principal {
        AuthenticatedPrincipal::Session(_) => {
            if let Some(raw) = session_cookie_value(&headers, &cookie_name) {
                if let Err(err) = state.auth.logout(&raw).await {
                    return problem_response(&err, Some(INSTANCE));
                }
            }
        }
        AuthenticatedPrincipal::ApiToken(api) => {
            if let Err(err) = state.auth.revoke_api_token(api.org_id, api.token_id).await {
                return problem_response(&err, Some(INSTANCE));
            }
        }
    }
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cleared)]).into_response()
}

// ---------------------------------------------------------------------------
// Tài liệu OpenAPI sinh từ handler/DTO (utoipa)
// ---------------------------------------------------------------------------

/// Tài liệu OpenAPI của miền identity (merge vào tài liệu chung ở server).
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        login,
        logout,
        list_users,
        create_user,
        get_user,
        update_user,
        disable_user,
        list_roles,
        create_role,
        get_role,
        update_role,
        delete_role,
        list_orgs,
        create_org,
        get_org,
        update_org,
        list_cohorts,
        create_cohort,
        get_cohort,
        update_cohort,
        delete_cohort,
        list_cohort_members,
        add_cohort_member,
        remove_cohort_member
    ),
    components(schemas(
        LoginRequest,
        LoginResponse,
        CreateUserRequest,
        UpdateUserRequest,
        UserResponse,
        UserPage,
        CreateOrgRequest,
        UpdateOrgRequest,
        OrgResponse,
        OrgPage,
        CreateRoleRequest,
        UpdateRoleRequest,
        RoleResponse,
        RolePage,
        CreateCohortRequest,
        UpdateCohortRequest,
        AddCohortMemberRequest,
        CohortResponse,
        CohortPage,
        PageMeta,
        ProblemDetails
    ))
)]
pub struct IdentityOpenApi;

/// Dựng tài liệu OpenAPI của miền identity.
pub fn openapi() -> utoipa::openapi::OpenApi {
    <IdentityOpenApi as utoipa::OpenApi>::openapi()
}
