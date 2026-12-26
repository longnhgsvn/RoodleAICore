//! Router REST `/api/v1/admin/*` — admin tối thiểu (P5 order 49).
//!
//! - Handler **không gọi SQL**: mọi thao tác đi qua service domain; riêng
//!   setting đi qua `SettingService` (audit trong cùng transaction), còn các
//!   mutation khác ghi audit qua `AuditRecorder`.
//! - Phân quyền do service RBAC quyết định: thiếu capability → 403, chưa
//!   xác thực → 401, sai dữ liệu → 422, trùng → 409.
//! - Mọi lỗi trả `application/problem+json`.
//! - Mọi route nằm trong ngân sách [`crate::ADMIN_ROUTE_BUDGET`].

#![allow(clippy::result_large_err)]

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use roodle_core::{CategoryId, CourseId, DomainError};
use roodle_course::{CourseListFilter, CreateCategoryInput, CreateCourseInput};
use roodle_identity::{
    CreateRoleInput, CreateUserInput, RoleArchetype, UpdateOrgInput, UpdateRoleInput,
    UpdateUserInput, UserStatus,
};
use serde_json::{json, Value};

use crate::auth::{problem_response, AdminAuthProvider, ApiContext};
use crate::dto::{
    parse_optional_datetime, parse_positive_id, CategoryResponse, CourseResponse,
    CreateCategoryRequest, CreateCourseRequest, CreateRoleRequest, CreateUserRequest, CursorQuery,
    OrgResponse, PageQuery, PublishRequest, RoleResponse, SettingListQuery, SettingResponse,
    UpdateOrgRequest, UpdateRoleRequest, UpdateUserRequest, UpsertSettingRequest, UserResponse,
};
use crate::AdminState;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Router REST `/api/v1/admin` (có fallback problem+json).
pub fn api_router<A: AdminAuthProvider>(state: AdminState<A>) -> Router {
    api_router_without_fallback(state).fallback(api_not_found)
}

/// Như [`api_router`] nhưng không gắn fallback (dùng khi merge vào router đã
/// có fallback chung như `roodle-server`).
pub fn api_router_without_fallback<A: AdminAuthProvider>(state: AdminState<A>) -> Router {
    Router::new()
        .route("/api/v1/admin/org", get(get_org).patch(update_org))
        .route("/api/v1/admin/users", get(list_users).post(create_user))
        .route(
            "/api/v1/admin/users/{user_id}",
            get(get_user).patch(update_user),
        )
        .route("/api/v1/admin/users/{user_id}/disable", post(disable_user))
        .route("/api/v1/admin/roles", get(list_roles).post(create_role))
        .route(
            "/api/v1/admin/roles/{role_id}",
            get(get_role).patch(update_role).delete(delete_role),
        )
        .route(
            "/api/v1/admin/categories",
            get(list_categories).post(create_category),
        )
        .route(
            "/api/v1/admin/courses",
            get(list_courses).post(create_course),
        )
        .route(
            "/api/v1/admin/courses/{course_id}/publish",
            post(publish_course),
        )
        .route("/api/v1/admin/settings", get(list_settings))
        .route(
            "/api/v1/admin/settings/{scope}/{key}",
            get(get_setting).put(upsert_setting).delete(delete_setting),
        )
        .with_state(state)
}

async fn api_not_found(req: Request) -> Response {
    let path = req.uri().path().to_string();
    problem_response(&roodle_core::AppError::NotFound, Some(&path))
}

// ---------------------------------------------------------------------------
// Helpers biên
// ---------------------------------------------------------------------------

fn parse_json<T>(payload: Result<Json<T>, JsonRejection>, instance: &str) -> Result<T, Response> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => Err(problem_response(
            &roodle_core::AppError::bad_request(tr_fmt(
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
            &roodle_core::AppError::bad_request(tr_fmt(
                Lang::En,
                "common.invalid_query_arg0",
                &[("arg0", (rejection.body_text()).to_string())],
            )),
            Some(instance),
        )),
    }
}

fn parse_id(raw: &str, field: &'static str, instance: &str) -> Result<i64, Response> {
    parse_positive_id(raw, field)
        .map_err(|err| problem_response(&roodle_core::AppError::from(err), Some(instance)))
}

fn parse_user_status(raw: Option<String>, instance: &str) -> Result<Option<UserStatus>, Response> {
    match raw.as_deref() {
        Some(value) if !value.trim().is_empty() => UserStatus::parse(value)
            .map(Some)
            .map_err(|err| problem_response(&roodle_core::AppError::from(err), Some(instance))),
        _ => Ok(None),
    }
}

fn parse_archetype(raw: Option<String>, instance: &str) -> Result<Option<RoleArchetype>, Response> {
    match raw.as_deref() {
        Some(value) if !value.trim().is_empty() => RoleArchetype::parse(value)
            .map(Some)
            .map_err(|err| problem_response(&roodle_core::AppError::from(err), Some(instance))),
        _ => Ok(None),
    }
}

fn user_payload(record: &roodle_identity::UserRecord) -> Value {
    crate::dto::user_audit_json(record)
}

fn role_payload(record: &roodle_identity::RoleRecord) -> Value {
    json!({
        "shortname": record.shortname,
        "name": record.name,
        "archetype": record.archetype.as_str(),
        "capabilities": record.capabilities,
    })
}

fn org_payload(record: &roodle_identity::OrgRecord) -> Value {
    json!({
        "slug": record.slug,
        "name": record.name,
        "settings": record.settings,
    })
}

fn category_payload(record: &roodle_course::CategoryRecord) -> Value {
    json!({
        "name": record.name,
        "slug": record.slug,
        "position": record.position,
        "visible": record.visible,
    })
}

fn course_payload(record: &roodle_course::CourseRecord) -> Value {
    json!({
        "category_id": record.category_id.get(),
        "code": record.code,
        "title": record.title,
        "status": record.status.as_str(),
        "version": record.version,
    })
}

// ---------------------------------------------------------------------------
// Org
// ---------------------------------------------------------------------------

async fn get_org<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/org";
    match state.orgs.get_org(&ctx, ctx.org_id).await {
        Ok(record) => Json(OrgResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn update_org<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    payload: Result<Json<UpdateOrgRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/org";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let before = match state.orgs.get_org(&ctx, ctx.org_id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = UpdateOrgInput {
        slug: req.slug,
        name: req.name,
        settings: req.settings,
    };
    match state.orgs.update_org(&ctx, ctx.org_id, input).await {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.org.update",
                    "org",
                    Some(record.id.get()),
                    Some(org_payload(&before)),
                    Some(org_payload(&record)),
                )
                .await;
            Json(OrgResponse::from(record)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

async fn list_users<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/users";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.users.list_users(&ctx, query.pagination()).await {
        Ok(items) => {
            let items: Vec<UserResponse> = items.into_iter().map(UserResponse::from).collect();
            Json(json!({ "items": items })).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn create_user<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateUserRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/users";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let status = match parse_user_status(req.status, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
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
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.user.create",
                    "user",
                    Some(record.id.get()),
                    None,
                    Some(user_payload(&record)),
                )
                .await;
            (StatusCode::CREATED, Json(UserResponse::from(record))).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn get_user<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/users/{user_id}";
    let id = match parse_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .users
        .get_user(&ctx, roodle_core::UserId::new(id))
        .await
    {
        Ok(record) => Json(UserResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn update_user<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateUserRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/users/{user_id}";
    let id = match parse_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let status = match parse_user_status(req.status, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = roodle_core::UserId::new(id);
    let before = match state.users.get_user(&ctx, user_id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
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
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.user.update",
                    "user",
                    Some(record.id.get()),
                    Some(user_payload(&before)),
                    Some(user_payload(&record)),
                )
                .await;
            Json(UserResponse::from(record)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn disable_user<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/users/{user_id}/disable";
    let id = match parse_id(&raw_id, "user_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let user_id = roodle_core::UserId::new(id);
    let before = match state.users.get_user(&ctx, user_id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    match state.users.disable_user(&ctx, user_id).await {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.user.disable",
                    "user",
                    Some(record.id.get()),
                    Some(user_payload(&before)),
                    Some(user_payload(&record)),
                )
                .await;
            Json(UserResponse::from(record)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

async fn list_roles<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/roles";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.roles.list_roles(&ctx, query.pagination()).await {
        Ok(items) => {
            let items: Vec<RoleResponse> = items.into_iter().map(RoleResponse::from).collect();
            Json(json!({ "items": items })).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn create_role<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateRoleRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/roles";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let archetype = match parse_archetype(req.archetype, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let input = CreateRoleInput {
        shortname: req.shortname,
        name: req.name,
        archetype,
        capabilities: req.capabilities,
    };
    match state.roles.create_role(&ctx, input).await {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.role.create",
                    "role",
                    Some(record.id),
                    None,
                    Some(role_payload(&record)),
                )
                .await;
            (StatusCode::CREATED, Json(RoleResponse::from(record))).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn get_role<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/roles/{role_id}";
    let id = match parse_id(&raw_id, "role_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state.roles.get_role(&ctx, id).await {
        Ok(record) => Json(RoleResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn update_role<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateRoleRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/roles/{role_id}";
    let id = match parse_id(&raw_id, "role_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let archetype = match parse_archetype(req.archetype, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let before = match state.roles.get_role(&ctx, id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    let input = UpdateRoleInput {
        name: req.name,
        archetype,
        capabilities: req.capabilities,
    };
    match state.roles.update_role(&ctx, id, input).await {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.role.update",
                    "role",
                    Some(record.id),
                    Some(role_payload(&before)),
                    Some(role_payload(&record)),
                )
                .await;
            Json(RoleResponse::from(record)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn delete_role<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/roles/{role_id}";
    let id = match parse_id(&raw_id, "role_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let before = match state.roles.get_role(&ctx, id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    match state.roles.delete_role(&ctx, id).await {
        Ok(()) => {
            state
                .audit_action(
                    &ctx,
                    "admin.role.delete",
                    "role",
                    Some(id),
                    Some(role_payload(&before)),
                    None,
                )
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Categories / Courses
// ---------------------------------------------------------------------------

async fn list_categories<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    query: Result<Query<CursorQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/categories";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .courses
        .list_categories(&ctx, query.cursor, query.limit)
        .await
    {
        Ok(page) => {
            let items: Vec<CategoryResponse> =
                page.items.into_iter().map(CategoryResponse::from).collect();
            Json(json!({
                "items": items,
                "next_cursor": page.next_cursor,
                "limit": page.limit,
            }))
            .into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn create_category<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateCategoryRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/categories";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let parent_id = match req.parent_id {
        Some(raw) if raw > 0 => Some(CategoryId::new(raw)),
        Some(_) => {
            return problem_response(
                &roodle_core::AppError::from(DomainError::invalid_value(
                    "parent_id",
                    tr(Lang::En, "common.must_be_0"),
                )),
                Some(INSTANCE),
            )
        }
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
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.category.create",
                    "category",
                    Some(record.id.get()),
                    None,
                    Some(category_payload(&record)),
                )
                .await;
            (StatusCode::CREATED, Json(CategoryResponse::from(record))).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn list_courses<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    query: Result<Query<CursorQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/courses";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let filter = CourseListFilter {
        category_id: None,
        status: None,
        cursor: query.cursor,
        limit: query.limit,
    };
    match state.courses.list_courses(&ctx, filter).await {
        Ok(page) => {
            let items: Vec<CourseResponse> =
                page.items.into_iter().map(CourseResponse::from).collect();
            Json(json!({
                "items": items,
                "next_cursor": page.next_cursor,
                "limit": page.limit,
            }))
            .into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn create_course<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    payload: Result<Json<CreateCourseRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/courses";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    if req.category_id <= 0 {
        return problem_response(
            &roodle_core::AppError::from(DomainError::invalid_value(
                "category_id",
                tr(Lang::En, "common.must_be_0"),
            )),
            Some(INSTANCE),
        );
    }
    let start_at = match parse_optional_datetime(req.start_at, "start_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&roodle_core::AppError::from(err), Some(INSTANCE)),
    };
    let end_at = match parse_optional_datetime(req.end_at, "end_at") {
        Ok(value) => value,
        Err(err) => return problem_response(&roodle_core::AppError::from(err), Some(INSTANCE)),
    };
    let input = CreateCourseInput {
        category_id: CategoryId::new(req.category_id),
        code: req.code,
        title: req.title,
        summary: req.summary,
        start_at,
        end_at,
    };
    match state.courses.create_course(&ctx, input).await {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.course.create",
                    "course",
                    Some(record.id.get()),
                    None,
                    Some(course_payload(&record)),
                )
                .await;
            (StatusCode::CREATED, Json(CourseResponse::from(record))).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn publish_course<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path(raw_id): Path<String>,
    payload: Result<Json<PublishRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/courses/{course_id}/publish";
    let id = match parse_id(&raw_id, "course_id", INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    let course_id = CourseId::new(id);
    let before = match state.courses.get_course(&ctx, course_id).await {
        Ok(record) => record,
        Err(err) => return problem_response(&err, Some(INSTANCE)),
    };
    match state
        .courses
        .publish_course(&ctx, course_id, req.version)
        .await
    {
        Ok(record) => {
            state
                .audit_action(
                    &ctx,
                    "admin.course.publish",
                    "course",
                    Some(record.id.get()),
                    Some(course_payload(&before)),
                    Some(course_payload(&record)),
                )
                .await;
            Json(CourseResponse::from(record)).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

// ---------------------------------------------------------------------------
// Settings (audit nằm trong SettingService, cùng transaction)
// ---------------------------------------------------------------------------

async fn list_settings<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    query: Result<Query<SettingListQuery>, QueryRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/settings";
    let query = match parse_query(query, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .settings
        .list_settings(&ctx, query.scope.as_deref())
        .await
    {
        Ok(items) => {
            let items: Vec<SettingResponse> =
                items.into_iter().map(SettingResponse::from).collect();
            Json(json!({ "items": items })).into_response()
        }
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn get_setting<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path((scope, key)): Path<(String, String)>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/settings/{scope}/{key}";
    match state.settings.get_setting(&ctx, &scope, &key).await {
        Ok(Some(record)) => Json(SettingResponse::from(record)).into_response(),
        Ok(None) => problem_response(&roodle_core::AppError::NotFound, Some(INSTANCE)),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn upsert_setting<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path((scope, key)): Path<(String, String)>,
    payload: Result<Json<UpsertSettingRequest>, JsonRejection>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/settings/{scope}/{key}";
    let req = match parse_json(payload, INSTANCE) {
        Ok(value) => value,
        Err(resp) => return resp,
    };
    match state
        .settings
        .upsert_setting(&ctx, &scope, &key, req.value)
        .await
    {
        Ok(record) => Json(SettingResponse::from(record)).into_response(),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}

async fn delete_setting<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    ctx: ApiContext,
    Path((scope, key)): Path<(String, String)>,
) -> Response {
    const INSTANCE: &str = "/api/v1/admin/settings/{scope}/{key}";
    match state.settings.delete_setting(&ctx, &scope, &key).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => problem_response(&roodle_core::AppError::NotFound, Some(INSTANCE)),
        Err(err) => problem_response(&err, Some(INSTANCE)),
    }
}
