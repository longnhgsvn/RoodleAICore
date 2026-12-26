//! Router SSR Askama (reference UI) cho miền khóa học/nội dung.
//!
//! Bước roadmap `content-views` (P3, order 32). Quy tắc:
//! - Handler **không gọi SQL** và **không dựng HTML thủ công**: gọi
//!   `CourseService`/`ActivityService` lấy record, map sang view-model của
//!   `roodle-views-course` rồi render Askama.
//! - Trang: `GET /courses`, `GET /course/{course_id}`,
//!   `GET /course/{course_id}/content/{activity_id}`.
//! - Form CSRF: `POST /course/{course_id}/content` (thêm nội dung page/url/
//!   folder) và `POST /course/{course_id}/content/{activity_id}` (sửa trang)
//!   luôn có trường ẩn `_csrf`; handler đối chiếu token của cookie session.
//! - Lỗi service (`AppError`) được render thành trang lỗi HTML đúng mã HTTP;
//!   lỗi xác thực trả `application/problem+json` từ extractor `PageContext`.
//! - Nội dung HTML của `page` được sanitize bằng `ammonia` trước khi đưa vào
//!   view; văn bản thuần được escape và bọc `<pre>`.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{
    ActivityId, ActivityStatus, AppError, CategoryId, CourseId, CourseStatus, RequestContext,
};
use roodle_course::{
    ActivityContent, ActivityContentInput, ActivityDetail, ActivityKind, ActivityListFilter,
    ActivityService, CompletionMode, CourseListFilter, CourseService, CreateActivityInput,
    DisplayMode, FolderContentInput, PageContentInput, PageFormat, SectionRecord,
    UpdateActivityInput, UrlContentInput,
};
use roodle_views_course::{
    ActivityItemView, ChapterView, ContentDetailView, ContentPage, CourseCardView,
    CourseDetailPage, CourseDetailView, CourseListPage, ErrorPage, SectionView, SelectOption,
    UiText,
};

use crate::auth::{AuthContext, AuthFuture, CourseAuthProvider, PageContext};

/// Tên hiển thị của reference UI.
const APP_NAME: &str = "Roodle LMS";

/// State router SSR course/content: provider xác thực + service miền.
#[derive(Clone)]
pub struct CoursePagesState<A: CourseAuthProvider> {
    /// Port xác thực (composition root cài `AuthService`).
    pub auth: A,
    /// Service khóa học/section.
    pub courses: CourseService,
    /// Service activity/nội dung (cùng pool với `courses`).
    pub activities: ActivityService,
}

impl<A: CourseAuthProvider> CoursePagesState<A> {
    /// Dựng state từ provider xác thực và service khóa học.
    pub fn new(auth: A, courses: CourseService) -> Self {
        let activities = ActivityService::new(courses.pool().clone());
        Self {
            auth,
            courses,
            activities,
        }
    }
}

impl<A: CourseAuthProvider> CourseAuthProvider for CoursePagesState<A> {
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, method: &'a Method) -> AuthFuture<'a> {
        self.auth.authenticate(headers, method)
    }
}

/// Router SSR reference UI cho course/content.
///
/// Mount vào `roodle-server` ở bước composition root; test dựng thẳng router
/// này để smoke `/courses`, `/course/{id}` (200) và form CSRF.
pub fn pages_router<A: CourseAuthProvider>(state: CoursePagesState<A>) -> Router {
    Router::new()
        .route("/courses", get(course_list))
        .route("/course/{course_id}", get(course_detail))
        .route("/course/{course_id}/content", post(create_content))
        .route(
            "/course/{course_id}/content/{activity_id}",
            get(content_page).post(update_content),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Query / form
// ---------------------------------------------------------------------------

/// Query của `GET /courses`.
#[derive(Debug, Deserialize, Default)]
pub struct CourseListQuery {
    /// Cursor keyset `id > cursor`.
    #[serde(default)]
    pub cursor: Option<i64>,
    /// Số khóa học mỗi trang.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Lọc theo danh mục.
    #[serde(default)]
    pub category: Option<i64>,
    /// Mã thông báo sau khi redirect (`created`, `saved`...).
    #[serde(default)]
    pub ok: String,
}

/// Query của `GET /course/{course_id}` và trang nội dung.
#[derive(Debug, Deserialize, Default)]
pub struct PageQuery {
    /// Mã thông báo thành công sau redirect.
    #[serde(default)]
    pub ok: String,
}

/// Form thêm nội dung cơ bản (`POST /course/{course_id}/content`).
#[derive(Debug, Deserialize, Default)]
pub struct CreateContentForm {
    /// CSRF token của phiên (trường ẩn `_csrf`).
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Tiêu đề activity.
    #[serde(default)]
    pub title: String,
    /// Loại nội dung: `page` (mặc định), `url`, `folder`.
    #[serde(default)]
    pub kind: String,
    /// Nội dung trang / mô tả thư mục.
    #[serde(default)]
    pub content: String,
    /// URL khi kind = `url`.
    #[serde(default)]
    pub url: String,
}

/// Form sửa nội dung trang (`POST /course/{course_id}/content/{activity_id}`).
#[derive(Debug, Deserialize, Default)]
pub struct UpdateContentForm {
    /// CSRF token của phiên (trường ẩn `_csrf`).
    #[serde(default, rename = "_csrf")]
    pub csrf: String,
    /// Tiêu đề mới.
    #[serde(default)]
    pub title: String,
    /// Nội dung mới của trang.
    #[serde(default)]
    pub content: String,
    /// Version optimistic lock hiện tại của activity.
    #[serde(default)]
    pub version: i32,
}

// ---------------------------------------------------------------------------
// GET /courses
// ---------------------------------------------------------------------------

/// `GET /courses` — danh sách khóa học của org hiện tại.
async fn course_list<A: CourseAuthProvider>(
    State(state): State<CoursePagesState<A>>,
    PageContext(auth): PageContext,
    Query(query): Query<CourseListQuery>,
) -> Response {
    let ctx = &auth.context;
    let filter = CourseListFilter {
        category_id: query.category.filter(|id| *id > 0).map(CategoryId::new),
        status: None,
        cursor: query.cursor,
        limit: query.limit,
    };
    match state.courses.list_courses(ctx, filter).await {
        Ok(page) => {
            let next_cursor = page
                .next_cursor
                .map(|cursor| cursor.to_string())
                .unwrap_or_default();
            let lang = ctx.lang;
            let cards: Vec<CourseCardView> = page
                .items
                .iter()
                .map(|record| course_card_view(record, lang))
                .collect();
            let total = cards.len();
            let view = CourseListPage {
                app_name: APP_NAME.to_string(),
                ui: UiText::new(lang),
                page_title: tr(lang, "ui.course.catalog").to_string(),
                user_label: user_label(ctx),
                courses: cards,
                total,
                next_cursor,
                notice: notice_for(lang, &query.ok),
                error: String::new(),
                csrf_token: csrf_token_of(&auth),
            };
            render_template(view)
        }
        Err(err) => render_error(&auth, err, "/courses", "Back to course catalog"),
    }
}

fn course_card_view(record: &roodle_course::CourseRecord, lang: Lang) -> CourseCardView {
    CourseCardView {
        id: record.id.get(),
        code: record.code.clone(),
        title: record.title.clone(),
        summary: record.summary.clone().unwrap_or_default(),
        status: record.status.as_str().to_string(),
        status_label: course_status_label(lang, record.status),
        start_label: optional_date_label(record.start_at),
        end_label: optional_date_label(record.end_at),
        detail_url: format!("/course/{}", record.id.get()),
    }
}

// ---------------------------------------------------------------------------
// GET /course/{course_id}
// ---------------------------------------------------------------------------

/// `GET /course/{course_id}` — chi tiết khóa học + cây section/activity.
async fn course_detail<A: CourseAuthProvider>(
    State(state): State<CoursePagesState<A>>,
    PageContext(auth): PageContext,
    Path(course_id): Path<i64>,
    Query(query): Query<PageQuery>,
) -> Response {
    let ctx = &auth.context;
    let Some(course) = course_id_from_path(course_id) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };

    let record = match state.courses.get_course(ctx, course).await {
        Ok(record) => record,
        Err(err) => return render_error(&auth, err, "/courses", "Back to course catalog"),
    };
    let sections = match state.courses.list_sections(ctx, course).await {
        Ok(sections) => sections,
        Err(err) => {
            return render_error(
                &auth,
                err,
                &format!("/course/{}", course.get()),
                "Back to course",
            )
        }
    };
    let activities = match state
        .activities
        .list_activities(
            ctx,
            course,
            ActivityListFilter {
                limit: Some(100),
                ..ActivityListFilter::default()
            },
        )
        .await
    {
        Ok(page) => page.items,
        Err(err) => {
            return render_error(
                &auth,
                err,
                &format!("/course/{}", course.get()),
                "Back to course",
            )
        }
    };

    let lang = ctx.lang;
    let mut by_section: HashMap<i64, Vec<ActivityItemView>> = HashMap::new();
    let mut ungrouped: Vec<ActivityItemView> = Vec::new();
    let mut activity_count = 0usize;
    for activity in &activities {
        activity_count += 1;
        let item = activity_item_view(course.get(), activity, lang);
        match activity.section_id {
            Some(section) => by_section.entry(section.get()).or_default().push(item),
            None => ungrouped.push(item),
        }
    }
    let section_views: Vec<SectionView> = sections
        .iter()
        .map(|section| {
            section_view(
                section,
                by_section.remove(&section.id.get()).unwrap_or_default(),
            )
        })
        .collect();

    let category_name = match state.courses.get_category(ctx, record.category_id).await {
        Ok(category) => category.name,
        Err(_) => String::new(),
    };

    let course_view = CourseDetailView {
        id: record.id.get(),
        code: record.code.clone(),
        title: record.title.clone(),
        summary: record.summary.clone().unwrap_or_default(),
        status: record.status.as_str().to_string(),
        status_label: course_status_label(lang, record.status),
        category_name,
        start_label: optional_date_label(record.start_at),
        end_label: optional_date_label(record.end_at),
        created_label: date_label(record.created_at),
    };

    let view = CourseDetailPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: record.title.clone(),
        user_label: user_label(ctx),
        course: course_view,
        sections: section_views,
        ungrouped,
        activity_count,
        can_manage: ctx.is_authenticated(),
        create_action: format!("/course/{}/content", record.id.get()),
        kind_options: vec![
            SelectOption {
                value: "page".to_string(),
                label: tr(lang, "ui.kind_option.page").to_string(),
            },
            SelectOption {
                value: "url".to_string(),
                label: tr(lang, "ui.kind_option.url").to_string(),
            },
            SelectOption {
                value: "folder".to_string(),
                label: tr(lang, "ui.kind_option.folder").to_string(),
            },
        ],
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(view)
}

fn section_view(section: &SectionRecord, activities: Vec<ActivityItemView>) -> SectionView {
    SectionView {
        id: section.id.get(),
        title: section.title.clone(),
        position: section.position,
        visible: section.visible,
        activities,
    }
}

fn activity_item_view(
    course_id: i64,
    activity: &roodle_course::ActivityRecord,
    lang: Lang,
) -> ActivityItemView {
    ActivityItemView {
        id: activity.id.get(),
        kind: activity.kind.as_str().to_string(),
        kind_label: kind_label(lang, activity.kind.as_str()),
        title: activity.title.clone(),
        visible: activity.visible,
        position: activity.position,
        open_url: format!("/course/{course_id}/content/{}", activity.id.get()),
    }
}

// ---------------------------------------------------------------------------
// POST /course/{course_id}/content
// ---------------------------------------------------------------------------

/// `POST /course/{course_id}/content` — thêm activity page/url/folder (CSRF).
async fn create_content<A: CourseAuthProvider>(
    State(state): State<CoursePagesState<A>>,
    PageContext(auth): PageContext,
    Path(course_id): Path<i64>,
    Form(form): Form<CreateContentForm>,
) -> Response {
    let back = format!("/course/{course_id}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to course");
    }
    let Some(course) = course_id_from_path(course_id) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };
    let title = form.title.trim().to_string();
    if title.is_empty() {
        return render_error(
            &auth,
            AppError::from(roodle_core::DomainError::invalid_value(
                "title",
                "must not be empty",
            )),
            &back,
            "Back to course",
        );
    }
    let kind_value = if form.kind.trim().is_empty() {
        "page"
    } else {
        form.kind.trim()
    };
    let (kind, content) = match kind_value {
        "page" => {
            let page_text = form.content.trim().to_string();
            (
                ActivityKind::page(),
                ActivityContentInput::Page(PageContentInput {
                    content: page_text,
                    format: PageFormat::Html,
                    display: DisplayMode::Open,
                }),
            )
        }
        "url" => (
            ActivityKind::url(),
            ActivityContentInput::Url(UrlContentInput {
                url: form.url.trim().to_string(),
                display: DisplayMode::Open,
            }),
        ),
        "folder" => {
            let intro = form.content.trim();
            (
                ActivityKind::folder(),
                ActivityContentInput::Folder(FolderContentInput {
                    intro: if intro.is_empty() {
                        None
                    } else {
                        Some(intro.to_string())
                    },
                    show_expanded: false,
                }),
            )
        }
        other => {
            return render_error(
                &auth,
                AppError::from(roodle_core::DomainError::invalid_value("kind", other)),
                &back,
                "Back to course",
            )
        }
    };

    let input = CreateActivityInput {
        section_id: None,
        kind,
        title,
        visible: Some(true),
        position: None,
        completion_mode: CompletionMode::None,
        availability: serde_json::json!({}),
        content,
    };
    match state
        .activities
        .create_activity(&auth.context, course, input)
        .await
    {
        Ok(detail) => Redirect::to(&format!(
            "/course/{}/content/{}?ok=created",
            course.get(),
            detail.activity.id.get()
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to course"),
    }
}

// ---------------------------------------------------------------------------
// GET /course/{course_id}/content/{activity_id}
// ---------------------------------------------------------------------------

/// `GET /course/{course_id}/content/{activity_id}` — nội dung cơ bản.
async fn content_page<A: CourseAuthProvider>(
    State(state): State<CoursePagesState<A>>,
    PageContext(auth): PageContext,
    Path((course_id, activity_id)): Path<(i64, i64)>,
    Query(query): Query<PageQuery>,
) -> Response {
    let ctx = &auth.context;
    let back = format!("/course/{course_id}");
    let (Some(course), Some(activity)) = (
        course_id_from_path(course_id),
        activity_id_from_path(activity_id),
    ) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };

    let detail = match state.activities.get_activity(ctx, activity).await {
        Ok(detail) => detail,
        Err(err) => return render_error(&auth, err, &back, "Back to course"),
    };
    if detail.activity.course_id.get() != course.get() {
        return render_error(&auth, AppError::NotFound, &back, "Back to course");
    }
    let course_record = match state.courses.get_course(ctx, course).await {
        Ok(record) => record,
        Err(err) => return render_error(&auth, err, &back, "Back to course"),
    };

    let lang = ctx.lang;
    let activity_view = content_detail_view(&detail, lang);
    let (title_input, body_input) = edit_inputs(&detail);
    let view = ContentPage {
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: detail.activity.title.clone(),
        user_label: user_label(ctx),
        course_id: course.get(),
        course_title: course_record.title,
        course_url: back.clone(),
        activity: activity_view,
        can_manage: ctx.is_authenticated(),
        form_action: format!("/course/{}/content/{}", course.get(), activity.get()),
        version: detail.activity.version,
        title_input,
        body_input,
        notice: notice_for(lang, &query.ok),
        error: String::new(),
        csrf_token: csrf_token_of(&auth),
    };
    render_template(view)
}

fn content_detail_view(detail: &ActivityDetail, lang: Lang) -> ContentDetailView {
    let activity = &detail.activity;
    let mut view = ContentDetailView {
        id: activity.id.get(),
        kind: activity.kind.as_str().to_string(),
        kind_label: kind_label(lang, activity.kind.as_str()),
        title: activity.title.clone(),
        visible: activity.visible,
        status_label: activity_status_label(lang, activity.status),
        updated_label: date_label(activity.updated_at),
        body_html: String::new(),
        link_url: String::new(),
        intro: String::new(),
        chapters: Vec::new(),
    };
    match &detail.content {
        ActivityContent::Page(page) => {
            view.body_html = render_page_body(&page.content, page.format);
        }
        ActivityContent::Url(url) => {
            view.link_url = url.url.clone();
        }
        ActivityContent::Folder(folder) => {
            view.intro = folder.intro.clone().unwrap_or_default();
        }
        ActivityContent::Book(book) => {
            view.intro = book.intro.clone().unwrap_or_default();
            view.chapters = book
                .chapters
                .iter()
                .map(|chapter| ChapterView {
                    position: chapter.position,
                    title: chapter.title.clone(),
                    body_html: sanitize_html(&chapter.content),
                })
                .collect();
        }
        _ => {}
    }
    view
}

fn edit_inputs(detail: &ActivityDetail) -> (String, String) {
    let title = detail.activity.title.clone();
    let body = match &detail.content {
        ActivityContent::Page(page) => page.content.clone(),
        _ => String::new(),
    };
    (title, body)
}

/// Render thân trang: HTML được sanitize bằng `ammonia`; các định dạng khác
/// escape và bọc `<pre>` (chưa render markdown ở bước này).
fn render_page_body(content: &str, format: PageFormat) -> String {
    match format {
        PageFormat::Html => sanitize_html(content),
        PageFormat::Markdown | PageFormat::Text => {
            format!("<pre>{}</pre>", escape_html(content))
        }
    }
}

fn sanitize_html(raw: &str) -> String {
    ammonia::clean(raw)
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// POST /course/{course_id}/content/{activity_id}
// ---------------------------------------------------------------------------

/// `POST /course/{course_id}/content/{activity_id}` — sửa tiêu đề + nội dung
/// trang (CSRF + optimistic lock `version`).
async fn update_content<A: CourseAuthProvider>(
    State(state): State<CoursePagesState<A>>,
    PageContext(auth): PageContext,
    Path((course_id, activity_id)): Path<(i64, i64)>,
    Form(form): Form<UpdateContentForm>,
) -> Response {
    let back = format!("/course/{course_id}/content/{activity_id}");
    if let Err(err) = verify_csrf(&auth, &form.csrf) {
        return render_error(&auth, err, &back, "Back to content");
    }
    let (Some(course), Some(activity)) = (
        course_id_from_path(course_id),
        activity_id_from_path(activity_id),
    ) else {
        return render_error(
            &auth,
            AppError::NotFound,
            "/courses",
            "Back to course catalog",
        );
    };

    // Đọc activity hiện tại để biết kind/format (service authorize `content.read`).
    let current = match state.activities.get_activity(&auth.context, activity).await {
        Ok(detail) => detail,
        Err(err) => return render_error(&auth, err, &back, "Back to content"),
    };
    if current.activity.course_id.get() != course.get() {
        return render_error(&auth, AppError::NotFound, &back, "Back to content");
    }
    let format = match &current.content {
        ActivityContent::Page(page) => page.format,
        _ => {
            return render_error(
                &auth,
                AppError::from(roodle_core::DomainError::invalid_value(
                    "kind",
                    "only page content can be edited",
                )),
                &back,
                "Back to content",
            )
        }
    };
    let input = UpdateActivityInput {
        title: Some(form.title.trim().to_string()),
        content: Some(ActivityContentInput::Page(PageContentInput {
            content: form.content.trim().to_string(),
            format,
            display: DisplayMode::Open,
        })),
        ..UpdateActivityInput::default()
    };
    match state
        .activities
        .update_activity(&auth.context, activity, form.version, input)
        .await
    {
        Ok(_) => Redirect::to(&format!(
            "/course/{}/content/{}?ok=saved",
            course.get(),
            activity.get()
        ))
        .into_response(),
        Err(err) => render_error(&auth, err, &back, "Back to content"),
    }
}

// ---------------------------------------------------------------------------
// Helper render / nhãn / CSRF
// ---------------------------------------------------------------------------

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
            tracing::error!(%error, "Askama render failed");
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

/// Nhãn nút quay lại: giữ nhãn đã truyền từ handler nếu không có khóa locale.
fn translate_back_label(lang: Lang, label: &str) -> String {
    let key = match label {
        "Back to course" => "ui.back.course",
        "Back to content" => "ui.back.content",
        "Back to course catalog" => "ui.back.course_catalog",
        "Back to notifications" => "ui.back.notifications",
        _ => return label.to_string(),
    };
    tr(lang, key).to_string()
}

fn course_id_from_path(raw: i64) -> Option<CourseId> {
    CourseId::try_new(raw).ok()
}

fn activity_id_from_path(raw: i64) -> Option<ActivityId> {
    ActivityId::try_new(raw).ok()
}

fn course_status_label(lang: Lang, status: CourseStatus) -> String {
    let key = match status {
        CourseStatus::Draft => "ui.status.draft",
        CourseStatus::Published => "ui.status.published",
        CourseStatus::Archived => "ui.status.archived",
        _ => "ui.status.other",
    };
    tr(lang, key).to_string()
}

fn activity_status_label(lang: Lang, status: ActivityStatus) -> String {
    let key = match status {
        ActivityStatus::Draft => "ui.status.draft",
        ActivityStatus::Published => "ui.status.published",
        ActivityStatus::Hidden => "ui.status.hidden",
        ActivityStatus::Archived => "ui.status.archived",
        _ => "ui.status.other",
    };
    tr(lang, key).to_string()
}

fn kind_label(lang: Lang, kind: &str) -> String {
    let key = match kind {
        "page" => "ui.kind.page",
        "url" => "ui.kind.url",
        "folder" => "ui.kind.folder",
        "book" => "ui.kind.book",
        _ => return kind.to_string(),
    };
    tr(lang, key).to_string()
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

fn notice_for(lang: Lang, code: &str) -> String {
    let key = match code.trim() {
        "created" => "ui.notice.content_created",
        "saved" => "ui.notice.content_saved",
        _ => return String::new(),
    };
    tr(lang, key).to_string()
}
