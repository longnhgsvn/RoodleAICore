//! Router SSR Askama `/manage/*` — admin tối thiểu (reference UI, P5 order 49).
//!
//! - Trang: `/manage` (trang chủ + số liệu ngắn), `/manage/org`,
//!   `/manage/users`, `/manage/roles`, `/manage/courses`, `/manage/settings`.
//! - Handler gọi cùng service với REST `/api/v1/admin`; không dựng HTML thủ
//!   công, render Askama từ struct view.
//! - Form POST có trường ẩn `_csrf`; với cookie session phải khớp token
//!   (`verify_form_csrf`), API token được miễn.
//! - Thiếu quyền/không phải admin: service trả `AppError::Forbidden` → trang
//!   lỗi 403 (hoặc problem+json 401/403 từ extractor xác thực).

#![allow(clippy::result_large_err)]

use askama::Template;
use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use roodle_core::i18n::{tr, Lang};
use roodle_core::AppError;
use roodle_course::{CreateCategoryInput, CreateCourseInput};
use roodle_identity::{CreateRoleInput, CreateUserInput, UpdateOrgInput};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{verify_form_csrf, AdminAuthProvider, AuthContext, PageContext};
use crate::AdminState;

/// Router SSR admin tối thiểu.
pub fn pages_router<A: AdminAuthProvider>(state: AdminState<A>) -> Router {
    Router::new()
        .route("/manage", get(home))
        .route("/manage/org", get(org_page).post(org_submit))
        .route("/manage/users", get(users_page).post(users_submit))
        .route("/manage/roles", get(roles_page).post(roles_submit))
        .route("/manage/courses", get(courses_page).post(courses_submit))
        .route("/manage/settings", get(settings_page).post(settings_submit))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

/// Cầu nối i18n cho template Askama của admin tối thiểu.
#[derive(Debug, Clone, Copy, Default)]
struct Ui {
    lang: Lang,
}

impl Ui {
    fn new(lang: Lang) -> Self {
        Self { lang }
    }

    fn t(&self, key: &str) -> String {
        tr(self.lang, key)
    }

    fn lang_code(&self) -> &'static str {
        self.lang.code()
    }

    fn is_vi(&self) -> bool {
        self.lang == Lang::Vi
    }

    fn is_en(&self) -> bool {
        self.lang == Lang::En
    }
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    status: u16,
    title: String,
    message: String,
    ui: Ui,
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomeTemplate {
    active: &'static str,
    ui: Ui,
    org_name: String,
    org_slug: String,
    user_count: usize,
    role_count: usize,
    course_count: usize,
    setting_count: usize,
}

#[derive(Template)]
#[template(path = "org.html")]
struct OrgTemplate {
    active: &'static str,
    ui: Ui,
    csrf: String,
    slug: String,
    name: String,
    settings: String,
}

#[derive(Clone)]
struct UserRow {
    id: i64,
    username: String,
    email: String,
    display_name: String,
    status: String,
}

#[derive(Template)]
#[template(path = "users.html")]
struct UsersTemplate {
    active: &'static str,
    ui: Ui,
    csrf: String,
    users: Vec<UserRow>,
}

#[derive(Clone)]
struct RoleRow {
    id: i64,
    shortname: String,
    name: String,
    archetype: String,
    capabilities: String,
}

#[derive(Template)]
#[template(path = "roles.html")]
struct RolesTemplate {
    active: &'static str,
    ui: Ui,
    csrf: String,
    roles: Vec<RoleRow>,
}

#[derive(Clone)]
struct CategoryRow {
    id: i64,
    name: String,
    slug: String,
}

#[derive(Clone)]
struct CourseRow {
    id: i64,
    code: String,
    title: String,
    status: String,
    version: i32,
}

#[derive(Template)]
#[template(path = "courses.html")]
struct CoursesTemplate {
    active: &'static str,
    ui: Ui,
    csrf: String,
    categories: Vec<CategoryRow>,
    courses: Vec<CourseRow>,
}

#[derive(Clone)]
struct SettingRow {
    scope: String,
    key: String,
    value: String,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsTemplate {
    active: &'static str,
    ui: Ui,
    csrf: String,
    settings: Vec<SettingRow>,
}

// ---------------------------------------------------------------------------
// Query / Form / helper
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct OkQuery {
    /// Mã thông báo sau redirect (`created`, `saved`); hiển thị ở template
    /// là việc mở rộng sau, hiện chỉ nhận để URL hợp lệ.
    #[allow(dead_code)]
    #[serde(default)]
    ok: Option<String>,
}

fn csrf_of(auth: &AuthContext) -> String {
    auth.csrf_token.clone().unwrap_or_default()
}

fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(
                error = %roodle_core::redact_text(&error.to_string()),
                "failed to render admin template"
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "UI render error").into_response()
        }
    }
}

/// Render `AppError` thành trang HTML đúng mã HTTP; lỗi 5xx không lộ chi tiết.
fn render_error(err: &AppError, lang: Lang) -> Response {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let title = err.title_lang(lang);
    let message = if status.is_server_error() {
        tr(lang, "ui.error.generic").to_string()
    } else {
        err.public_detail_lang(lang)
            .unwrap_or_else(|| tr(lang, "ui.error.generic").to_string())
    };
    let page = ErrorTemplate {
        status: status.as_u16(),
        title,
        message,
        ui: Ui::new(lang),
    };
    match page.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(_) => (status, "Error").into_response(),
    }
}

fn map_err(err: AppError, lang: Lang) -> Response {
    render_error(&err, lang)
}

// ---------------------------------------------------------------------------
// Home
// ---------------------------------------------------------------------------

async fn home<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
) -> Response {
    let ctx = &auth.0.context;
    let org = match state.orgs.get_org(ctx, ctx.org_id).await {
        Ok(record) => record,
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let users = match state.users.list_users(ctx, Default::default()).await {
        Ok(items) => items.len(),
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let roles = match state.roles.list_roles(ctx, Default::default()).await {
        Ok(items) => items.len(),
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let courses = match state
        .courses
        .list_courses(
            ctx,
            roodle_course::CourseListFilter {
                category_id: None,
                status: None,
                cursor: None,
                limit: None,
            },
        )
        .await
    {
        Ok(page) => page.items.len(),
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let settings = match state.settings.list_settings(ctx, None).await {
        Ok(items) => items.len(),
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    render(HomeTemplate {
        active: "home",
        ui: Ui::new(auth.0.context.lang),
        org_name: org.name,
        org_slug: org.slug,
        user_count: users,
        role_count: roles,
        course_count: courses,
        setting_count: settings,
    })
}

// ---------------------------------------------------------------------------
// Org
// ---------------------------------------------------------------------------

async fn org_page<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Query(_ok): Query<OkQuery>,
) -> Response {
    let ctx = &auth.0.context;
    match state.orgs.get_org(ctx, ctx.org_id).await {
        Ok(org) => render(OrgTemplate {
            active: "org",
            ui: Ui::new(auth.0.context.lang),
            csrf: csrf_of(&auth.0),
            slug: org.slug,
            name: org.name,
            settings: serde_json::to_string_pretty(&org.settings)
                .unwrap_or_else(|_| "{}".to_string()),
        }),
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

#[derive(Debug, Deserialize)]
struct OrgForm {
    #[serde(default)]
    _csrf: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    settings: Option<String>,
}

async fn org_submit<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Form(form): Form<OrgForm>,
) -> Response {
    if let Err(err) = verify_form_csrf(&auth.0, form._csrf.as_deref()) {
        return map_err(err, auth.0.context.lang);
    }
    let ctx = &auth.0.context;
    let before = match state.orgs.get_org(ctx, ctx.org_id).await {
        Ok(record) => record,
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let settings = match form
        .settings
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => Some(value),
            Err(_) => {
                return map_err(
                    AppError::bad_request("settings must be a valid JSON object"),
                    auth.0.context.lang,
                )
            }
        },
        None => None,
    };
    let input = UpdateOrgInput {
        slug: form.slug.filter(|value| !value.trim().is_empty()),
        name: form.name.filter(|value| !value.trim().is_empty()),
        settings,
    };
    match state.orgs.update_org(ctx, ctx.org_id, input).await {
        Ok(record) => {
            state
                .audit_action(
                    ctx,
                    "admin.org.update",
                    "org",
                    Some(record.id.get()),
                    Some(json!({"slug": before.slug, "name": before.name, "settings": before.settings})),
                    Some(json!({"slug": record.slug, "name": record.name, "settings": record.settings})),
                )
                .await;
            Redirect::to("/manage/org?ok=saved").into_response()
        }
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

async fn users_page<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Query(_ok): Query<OkQuery>,
) -> Response {
    let ctx = &auth.0.context;
    match state.users.list_users(ctx, Default::default()).await {
        Ok(records) => render(UsersTemplate {
            active: "users",
            ui: Ui::new(auth.0.context.lang),
            csrf: csrf_of(&auth.0),
            users: records
                .into_iter()
                .map(|record| UserRow {
                    id: record.id.get(),
                    username: record.username,
                    email: record.email,
                    display_name: record.display_name,
                    status: record.status.as_str().to_string(),
                })
                .collect(),
        }),
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

#[derive(Debug, Deserialize)]
struct UserForm {
    #[serde(default)]
    _csrf: Option<String>,
    username: String,
    email: String,
    #[serde(default)]
    password: Option<String>,
    display_name: String,
    #[serde(default)]
    locale: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
}

async fn users_submit<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Form(form): Form<UserForm>,
) -> Response {
    if let Err(err) = verify_form_csrf(&auth.0, form._csrf.as_deref()) {
        return map_err(err, auth.0.context.lang);
    }
    let ctx = &auth.0.context;
    let input = CreateUserInput {
        username: form.username,
        email: form.email,
        password: form.password.filter(|value| !value.is_empty()),
        display_name: form.display_name,
        locale: form.locale.filter(|value| !value.trim().is_empty()),
        timezone: form.timezone.filter(|value| !value.trim().is_empty()),
        status: None,
    };
    match state.users.create_user(ctx, input).await {
        Ok(record) => {
            state
                .audit_action(
                    ctx,
                    "admin.user.create",
                    "user",
                    Some(record.id.get()),
                    None,
                    Some(crate::dto::user_audit_json(&record)),
                )
                .await;
            Redirect::to("/manage/users?ok=created").into_response()
        }
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

async fn roles_page<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Query(_ok): Query<OkQuery>,
) -> Response {
    let ctx = &auth.0.context;
    match state.roles.list_roles(ctx, Default::default()).await {
        Ok(records) => render(RolesTemplate {
            active: "roles",
            ui: Ui::new(auth.0.context.lang),
            csrf: csrf_of(&auth.0),
            roles: records
                .into_iter()
                .map(|record| RoleRow {
                    id: record.id,
                    shortname: record.shortname,
                    name: record.name,
                    archetype: record.archetype.as_str().to_string(),
                    capabilities: record.capabilities.join(", "),
                })
                .collect(),
        }),
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

#[derive(Debug, Deserialize)]
struct RoleForm {
    #[serde(default)]
    _csrf: Option<String>,
    shortname: String,
    name: String,
    #[serde(default)]
    capabilities: Option<String>,
}

async fn roles_submit<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Form(form): Form<RoleForm>,
) -> Response {
    if let Err(err) = verify_form_csrf(&auth.0, form._csrf.as_deref()) {
        return map_err(err, auth.0.context.lang);
    }
    let ctx = &auth.0.context;
    let capabilities = form
        .capabilities
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    let input = CreateRoleInput {
        shortname: form.shortname,
        name: form.name,
        archetype: None,
        capabilities,
    };
    match state.roles.create_role(ctx, input).await {
        Ok(record) => {
            state
                .audit_action(
                    ctx,
                    "admin.role.create",
                    "role",
                    Some(record.id),
                    None,
                    Some(json!({
                        "shortname": record.shortname,
                        "name": record.name,
                        "archetype": record.archetype.as_str(),
                        "capabilities": record.capabilities,
                    })),
                )
                .await;
            Redirect::to("/manage/roles?ok=created").into_response()
        }
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

// ---------------------------------------------------------------------------
// Courses
// ---------------------------------------------------------------------------

async fn courses_page<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Query(_ok): Query<OkQuery>,
) -> Response {
    let ctx = &auth.0.context;
    let categories = match state.courses.list_categories(ctx, None, None).await {
        Ok(page) => page.items,
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    let courses = match state
        .courses
        .list_courses(
            ctx,
            roodle_course::CourseListFilter {
                category_id: None,
                status: None,
                cursor: None,
                limit: None,
            },
        )
        .await
    {
        Ok(page) => page.items,
        Err(err) => return map_err(err, auth.0.context.lang),
    };
    render(CoursesTemplate {
        active: "courses",
        ui: Ui::new(auth.0.context.lang),
        csrf: csrf_of(&auth.0),
        categories: categories
            .into_iter()
            .map(|record| CategoryRow {
                id: record.id.get(),
                name: record.name,
                slug: record.slug,
            })
            .collect(),
        courses: courses
            .into_iter()
            .map(|record| CourseRow {
                id: record.id.get(),
                code: record.code,
                title: record.title,
                status: record.status.as_str().to_string(),
                version: record.version,
            })
            .collect(),
    })
}

#[derive(Debug, Deserialize)]
struct CourseForm {
    #[serde(default)]
    _csrf: Option<String>,
    #[serde(default)]
    category_id: Option<i64>,
    #[serde(default)]
    new_category_name: Option<String>,
    #[serde(default)]
    new_category_slug: Option<String>,
    #[serde(default)]
    code: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: Option<String>,
}

async fn courses_submit<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Form(form): Form<CourseForm>,
) -> Response {
    if let Err(err) = verify_form_csrf(&auth.0, form._csrf.as_deref()) {
        return map_err(err, auth.0.context.lang);
    }
    let ctx = &auth.0.context;

    // Cho phép tạo nhanh danh mục nếu form điền tên + slug danh mục mới.
    let category_id = match (
        form.new_category_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        form.new_category_slug
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    ) {
        (Some(name), Some(slug)) => {
            let input = CreateCategoryInput {
                parent_id: None,
                name: name.to_string(),
                slug: slug.to_string(),
                position: None,
                visible: None,
            };
            match state.courses.create_category(ctx, input).await {
                Ok(record) => {
                    state
                        .audit_action(
                            ctx,
                            "admin.category.create",
                            "category",
                            Some(record.id.get()),
                            None,
                            Some(json!({"name": record.name, "slug": record.slug})),
                        )
                        .await;
                    record.id
                }
                Err(err) => return map_err(err, auth.0.context.lang),
            }
        }
        _ => match form.category_id {
            Some(id) if id > 0 => roodle_core::CategoryId::new(id),
            _ => {
                return map_err(
                    AppError::bad_request(
                        "select a category or enter a new category name and slug",
                    ),
                    auth.0.context.lang,
                )
            }
        },
    };

    let input = CreateCourseInput {
        category_id,
        code: form.code,
        title: form.title,
        summary: form.summary.filter(|value| !value.trim().is_empty()),
        start_at: None,
        end_at: None,
    };
    match state.courses.create_course(ctx, input).await {
        Ok(record) => {
            state
                .audit_action(
                    ctx,
                    "admin.course.create",
                    "course",
                    Some(record.id.get()),
                    None,
                    Some(json!({
                        "category_id": record.category_id.get(),
                        "code": record.code,
                        "title": record.title,
                        "status": record.status.as_str(),
                        "version": record.version,
                    })),
                )
                .await;
            Redirect::to("/manage/courses?ok=created").into_response()
        }
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

async fn settings_page<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Query(_ok): Query<OkQuery>,
) -> Response {
    let ctx = &auth.0.context;
    match state.settings.list_settings(ctx, None).await {
        Ok(records) => render(SettingsTemplate {
            active: "settings",
            ui: Ui::new(auth.0.context.lang),
            csrf: csrf_of(&auth.0),
            settings: records
                .into_iter()
                .map(|record| SettingRow {
                    scope: record.scope,
                    key: record.key,
                    value: serde_json::to_string_pretty(&record.value)
                        .unwrap_or_else(|_| "{}".to_string()),
                })
                .collect(),
        }),
        Err(err) => map_err(err, auth.0.context.lang),
    }
}

#[derive(Debug, Deserialize)]
struct SettingForm {
    #[serde(default)]
    _csrf: Option<String>,
    scope: String,
    key: String,
    value: String,
}

async fn settings_submit<A: AdminAuthProvider>(
    State(state): State<AdminState<A>>,
    auth: PageContext,
    Form(form): Form<SettingForm>,
) -> Response {
    if let Err(err) = verify_form_csrf(&auth.0, form._csrf.as_deref()) {
        return map_err(err, auth.0.context.lang);
    }
    let ctx = &auth.0.context;
    let value = match serde_json::from_str::<serde_json::Value>(form.value.trim()) {
        Ok(value) => value,
        Err(_) => {
            return map_err(
                AppError::bad_request("value must be a valid JSON object"),
                auth.0.context.lang,
            )
        }
    };
    // SettingService tự ghi audit cùng transaction.
    match state
        .settings
        .upsert_setting(ctx, &form.scope, &form.key, value)
        .await
    {
        Ok(_record) => Redirect::to("/manage/settings?ok=saved").into_response(),
        Err(err) => map_err(err, auth.0.context.lang),
    }
}
