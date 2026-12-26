//! Router SSR Askama (reference UI) cho miền tương tác: thông báo + lịch.
//!
//! Bước roadmap `notification-calendar` (P5, order 45). Quy tắc:
//! - Handler **không gọi SQL** và không dựng HTML thủ công: gọi service của
//!   `roodle-engagement`, map sang view-model của `roodle-views-engagement`.
//! - Trang `GET /notifications` liệt kê thông báo của người đang đăng nhập;
//!   nút "Đánh dấu đã đọc" POST form kèm `_csrf`.
//! - Trang `GET /calendar` liệt kê sự kiện đã lọc quyền qua service.
//! - Lỗi xác thực trả `application/problem+json`; lỗi nghiệp vụ render trang
//!   lỗi HTML đúng mã HTTP.

#![allow(clippy::result_large_err)]

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Datelike, Timelike, Utc};
use roodle_core::i18n::{tr, tr_fmt};
use roodle_core::{AppError, RequestContext};
use roodle_engagement::calendar::{CalendarEvent, ListEventsInput};
use roodle_engagement::notification::{Notification, NotificationFilter};
use roodle_views_engagement::{
    CalendarEventRowView, CalendarPage, ErrorPage, NotificationRowView, NotificationsPage, UiText,
};
use serde::Deserialize;

use crate::api::EngagementApiState;
use crate::auth::{check_form_csrf, AuthContext, EngagementAuthProvider, PageContext};

const APP_NAME: &str = "Roodle LMS";

/// State router SSR = state API (provider xác thực + service).
pub type EngagementPagesState<A> = EngagementApiState<A>;

/// Router SSR reference UI cho tương tác.
pub fn pages_router<A: EngagementAuthProvider>(state: EngagementPagesState<A>) -> Router {
    Router::new()
        .route("/notifications", get(notifications_page))
        .route(
            "/notifications/{notification_id}/read",
            post(mark_read_page),
        )
        .route("/notifications/read-all", post(mark_all_read_page))
        .route("/calendar", get(calendar_page))
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct FlashQuery {
    ok: Option<String>,
    err: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CalendarQuery {
    since: Option<String>,
    until: Option<String>,
    course_id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct CsrfForm {
    #[serde(rename = "_csrf")]
    csrf: Option<String>,
}

fn user_label(ctx: &RequestContext) -> String {
    match ctx.actor_id {
        Some(id) => tr_fmt(ctx.lang, "ui.error.user", &[("id", id.get().to_string())]),
        None => tr(ctx.lang, "ui.error.guest").to_string(),
    }
}

fn format_time(value: DateTime<Utc>) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute()
    )
}

fn payload_summary(value: &serde_json::Value) -> String {
    let raw = value.to_string();
    if raw.chars().count() > 160 {
        let truncated: String = raw.chars().take(160).collect();
        format!("{truncated}…")
    } else {
        raw
    }
}

fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%error, "failed to render engagement template");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<h1>Page render error</h1>".to_string()),
            )
                .into_response()
        }
    }
}

fn flash_message(
    lang: roodle_core::i18n::Lang,
    ok: Option<&str>,
    err: Option<&str>,
) -> (String, String) {
    let notice = match ok {
        Some("read") => tr(lang, "ui.notice.notification_read").to_string(),
        Some("read-all") => tr(lang, "ui.notice.notifications_read_all").to_string(),
        _ => String::new(),
    };
    let error = match err {
        Some("notfound") => tr(lang, "ui.notice.notification_not_found").to_string(),
        Some("csrf") => tr(lang, "ui.notice.csrf_expired").to_string(),
        Some(_) => tr(lang, "ui.notice.action_failed").to_string(),
        None => String::new(),
    };
    (notice, error)
}

fn error_page_response(auth: &AuthContext, err: &AppError) -> Response {
    let status_code = err.http_status();
    let lang = auth.context.lang;
    let heading = err.title_lang(lang);
    let message = err
        .public_detail_lang(lang)
        .unwrap_or_else(|| tr(lang, "ui.error.generic"));
    let page = ErrorPage {
        active: "",
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: heading.to_string(),
        user_label: user_label(&auth.context),
        status_code,
        heading: heading.to_string(),
        message,
        back_url: "/notifications".to_string(),
        back_label: tr(lang, "ui.back.notifications").to_string(),
    };
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match page.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(_) => (status, "Page render error".to_string()).into_response(),
    }
}

async fn notifications_page<A: EngagementAuthProvider>(
    State(state): State<EngagementPagesState<A>>,
    PageContext(auth): PageContext,
    Query(query): Query<FlashQuery>,
) -> Response {
    let ctx = &auth.context;
    let Some(actor) = ctx.actor_id else {
        return error_page_response(&auth, &AppError::Unauthorized);
    };
    let items = match state
        .notifications
        .list_for_user(
            ctx.org_id,
            actor,
            NotificationFilter {
                unread_only: false,
                limit: 100,
            },
        )
        .await
    {
        Ok(rows) => rows,
        Err(err) => return error_page_response(&auth, &err),
    };
    let unread_count = match state.notifications.unread_count(ctx.org_id, actor).await {
        Ok(count) => count,
        Err(err) => return error_page_response(&auth, &err),
    };
    let (notice, error) = flash_message(ctx.lang, query.ok.as_deref(), query.err.as_deref());
    let rows = items
        .into_iter()
        .map(|row| notification_row(row, ctx))
        .collect::<Vec<_>>();
    let page = NotificationsPage {
        active: "notifications",
        app_name: APP_NAME.to_string(),
        ui: UiText::new(ctx.lang),
        page_title: tr(ctx.lang, "ui.nav.notifications").to_string(),
        user_label: user_label(ctx),
        notice,
        error,
        unread_count,
        items: rows,
        action_read_all: "/notifications/read-all".to_string(),
        csrf_token: auth.csrf_token.clone().unwrap_or_default(),
    };
    render(page)
}

fn notification_row(row: Notification, ctx: &RequestContext) -> NotificationRowView {
    let _ = ctx;
    let is_read = row.is_read();
    NotificationRowView {
        id: row.id,
        kind: row.kind,
        payload_summary: payload_summary(&row.payload),
        created_label: format_time(row.created_at),
        read_label: row.read_at.map(format_time).unwrap_or_default(),
        is_read,
        action_read: format!("/notifications/{}/read", row.id),
    }
}

async fn mark_read_page<A: EngagementAuthProvider>(
    State(state): State<EngagementPagesState<A>>,
    PageContext(auth): PageContext,
    Path(raw_id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Response {
    let Some(actor) = auth.context.actor_id else {
        return error_page_response(&auth, &AppError::Unauthorized);
    };
    if check_form_csrf(&auth, form.csrf.as_deref()).is_err() {
        return Redirect::to("/notifications?err=csrf").into_response();
    }
    let Ok(id) = raw_id.trim().parse::<i64>() else {
        return Redirect::to("/notifications?err=notfound").into_response();
    };
    if id <= 0 {
        return Redirect::to("/notifications?err=notfound").into_response();
    }
    match state
        .notifications
        .mark_read(auth.context.org_id, actor, id)
        .await
    {
        Ok(_) => Redirect::to("/notifications?ok=read").into_response(),
        Err(AppError::NotFound) => Redirect::to("/notifications?err=notfound").into_response(),
        Err(err) => error_page_response(&auth, &err),
    }
}

async fn mark_all_read_page<A: EngagementAuthProvider>(
    State(state): State<EngagementPagesState<A>>,
    PageContext(auth): PageContext,
    Form(form): Form<CsrfForm>,
) -> Response {
    let Some(actor) = auth.context.actor_id else {
        return error_page_response(&auth, &AppError::Unauthorized);
    };
    if check_form_csrf(&auth, form.csrf.as_deref()).is_err() {
        return Redirect::to("/notifications?err=csrf").into_response();
    }
    match state
        .notifications
        .mark_all_read(auth.context.org_id, actor)
        .await
    {
        Ok(_) => Redirect::to("/notifications?ok=read-all").into_response(),
        Err(err) => error_page_response(&auth, &err),
    }
}

async fn calendar_page<A: EngagementAuthProvider>(
    State(state): State<EngagementPagesState<A>>,
    PageContext(auth): PageContext,
    Query(query): Query<CalendarQuery>,
) -> Response {
    let Some(actor) = auth.context.actor_id else {
        return error_page_response(&auth, &AppError::Unauthorized);
    };
    let _ = actor;
    let parse_opt = |raw: Option<&str>,
                     field: &'static str|
     -> Result<Option<DateTime<Utc>>, AppError> {
        match raw {
            None => Ok(None),
            Some(value) if value.trim().is_empty() => Ok(None),
            Some(value) => DateTime::parse_from_rfc3339(value.trim())
                .map(|dt| Some(dt.with_timezone(&Utc)))
                .map_err(|_| AppError::from(roodle_core::DomainError::invalid_value(field, value))),
        }
    };
    let since = match parse_opt(query.since.as_deref(), "since") {
        Ok(value) => value,
        Err(err) => return error_page_response(&auth, &err),
    };
    let until = match parse_opt(query.until.as_deref(), "until") {
        Ok(value) => value,
        Err(err) => return error_page_response(&auth, &err),
    };
    let filter = ListEventsInput {
        since,
        until,
        course_id: query.course_id,
        limit: 100,
    };
    let events = match state
        .calendar
        .list_visible_events(&auth.context, filter)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return error_page_response(&auth, &err),
    };
    let rows = events.into_iter().map(calendar_row).collect::<Vec<_>>();
    let lang = auth.context.lang;
    let page = CalendarPage {
        active: "calendar",
        app_name: APP_NAME.to_string(),
        ui: UiText::new(lang),
        page_title: tr(lang, "ui.nav.calendar").to_string(),
        user_label: user_label(&auth.context),
        events: rows,
        csrf_token: auth.csrf_token.clone().unwrap_or_default(),
    };
    render(page)
}

fn calendar_row(event: CalendarEvent) -> CalendarEventRowView {
    CalendarEventRowView {
        id: event.id,
        title: event.title,
        visibility: event.visibility,
        kind: event.kind,
        time_label: format!(
            "{} → {}",
            format_time(event.starts_at),
            format_time(event.ends_at)
        ),
        description: event.description.unwrap_or_default(),
    }
}
