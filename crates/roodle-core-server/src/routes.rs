//! Router for `roodle-core-server` on the clean `roodle_*` schema.
//!
//! Combines REST `/api/v1` (identity, course, assessment, engagement, audit)
//! and the Askama reference UI, plus `/healthz`, `/readyz` (DB + worker
//! heartbeat), `/metrics`, and `/api/v1/openapi.json`.

use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use roodle_assessment::AssignmentService;
use roodle_core::i18n::{
    error_title, lang_from_query_string, resolve_lang, tr, translate_message, Lang, LANG_COOKIE,
};
use roodle_core::{AppError, RequestContext};
use roodle_course::CourseService;
use roodle_engagement::notification::NotificationService;
use roodle_identity::{
    AuthConfig, AuthService, CohortService, OrgService, RoleService, SettingService, UserService,
};
use roodle_reporting::audit::{fetch_audit_logs, AuditQuery};
use roodle_reporting::health::{check_readiness, DEFAULT_WORKER_HEARTBEAT_TTL_SECONDS};
use roodle_reporting::AuditRecorder;
use roodle_route_admin_min::{
    AdminAuthProvider as AdminMinAuthProvider, AdminState as AdminMinState,
};
use roodle_route_assessment::{
    api_router_without_fallback as assessment_api_router, pages_router as assessment_pages_router,
    AssessmentApiState,
};
use roodle_route_course::{
    api_router_without_fallback as course_api_router, pages_router, AuthContext, AuthFuture,
    CourseApiState, CourseAuthProvider, CoursePagesState,
};
use roodle_route_engagement::{
    api_router_without_fallback as engagement_api_router, pages_router as engagement_pages_router,
    EngagementApiState,
};
use roodle_route_identity::{
    api_router_without_fallback as identity_api_router, problem_response, IdentityApiState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// Trạng thái core dùng chung cho các router core.
#[derive(Clone)]
pub struct CoreState {
    /// Core database connection pool.
    pub pool: PgPool,
    /// Service xác thực core (session + API token).
    pub auth: AuthService,
}

impl CoreState {
    /// Dựng state core từ pool và secret (khóa CSRF suy ra từ JWT secret).
    pub fn new(pool: PgPool, jwt_secret: &str, cookie_secure: bool) -> Self {
        let mut csrf_secret = [0u8; 32];
        csrf_secret.copy_from_slice(&Sha256::digest(jwt_secret.as_bytes()));
        let config = AuthConfig::new(csrf_secret).with_cookie_secure(cookie_secure);
        let auth = AuthService::new(pool.clone(), config);
        Self { pool, auth }
    }
}

/// State của `roodle-core-server`.
#[derive(Clone)]
pub struct CoreServerState {
    /// State core (pool + auth).
    pub core: CoreState,
    /// Pool cho `/readyz` (DB + worker heartbeat).
    pub ready_pool: PgPool,
    /// TTL heartbeat worker (giây).
    pub heartbeat_ttl_seconds: i64,
}

impl CoreServerState {
    pub fn new(pool: PgPool, jwt_secret: &str, cookie_secure: bool) -> Self {
        let ttl = std::env::var("ROODLE_WORKER_HEARTBEAT_TTL_SECONDS")
            .ok()
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_WORKER_HEARTBEAT_TTL_SECONDS);
        Self {
            core: CoreState::new(pool.clone(), jwt_secret, cookie_secure),
            ready_pool: pool,
            heartbeat_ttl_seconds: ttl,
        }
    }
}

/// Provider xác thực cho router course: dùng `AuthService` core thật
/// (Bearer API token hoặc cookie session `roodle_session`).
#[derive(Clone)]
struct CoreAuthProvider {
    auth: AuthService,
}

impl roodle_route_assessment::AssessmentAuthProvider for CoreAuthProvider {
    fn authenticate<'a>(
        &'a self,
        headers: &'a HeaderMap,
        method: &'a Method,
    ) -> roodle_route_assessment::AuthFuture<'a> {
        Box::pin(async move {
            let auth = CourseAuthProvider::authenticate(self, headers, method).await?;
            Ok(match auth.csrf_token {
                Some(csrf) => roodle_route_assessment::AuthContext::with_csrf(auth.context, csrf),
                None => roodle_route_assessment::AuthContext::new(auth.context),
            })
        })
    }
}

impl roodle_route_engagement::EngagementAuthProvider for CoreAuthProvider {
    fn authenticate<'a>(
        &'a self,
        headers: &'a HeaderMap,
        method: &'a Method,
    ) -> roodle_route_engagement::AuthFuture<'a> {
        Box::pin(async move {
            let auth = CourseAuthProvider::authenticate(self, headers, method).await?;
            Ok(match auth.csrf_token {
                Some(csrf) => roodle_route_engagement::AuthContext::with_csrf(auth.context, csrf),
                None => roodle_route_engagement::AuthContext::new(auth.context),
            })
        })
    }
}

impl AdminMinAuthProvider for CoreAuthProvider {
    fn authenticate<'a>(
        &'a self,
        headers: &'a HeaderMap,
        method: &'a Method,
    ) -> roodle_route_admin_min::AuthFuture<'a> {
        Box::pin(async move {
            let auth = CourseAuthProvider::authenticate(self, headers, method).await?;
            Ok(match auth.csrf_token {
                Some(csrf) => roodle_route_admin_min::AuthContext::with_csrf(auth.context, csrf),
                None => roodle_route_admin_min::AuthContext::new(auth.context),
            })
        })
    }
}

impl CourseAuthProvider for CoreAuthProvider {
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, _method: &'a Method) -> AuthFuture<'a> {
        Box::pin(async move {
            let now = Utc::now();
            let request_id = headers
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
                .unwrap_or_else(Uuid::new_v4);

            if let Some(raw_auth) = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
            {
                if raw_auth.trim().to_ascii_lowercase().starts_with("bearer") {
                    let token =
                        roodle_identity::parse_bearer(raw_auth).ok_or(AppError::Unauthorized)?;
                    let api = self.auth.authenticate_api_token(token).await?;
                    let lang =
                        resolve_lang(None, cookie_value(headers, LANG_COOKIE).as_deref(), None);
                    let ctx = RequestContext::new(request_id, api.org_id, Some(api.user_id), now)
                        .with_allowed_capabilities(api.scopes.clone())
                        .with_lang(lang);
                    return Ok(AuthContext::new(ctx));
                }
            }

            let cookie_name = self.auth.config().cookie_name.as_str();
            let raw_token = cookie_value(headers, cookie_name)
                .or_else(|| cookie_value(headers, roodle_identity::SESSION_COOKIE_NAME))
                .ok_or(AppError::Unauthorized)?;
            let session = self.auth.authenticate_session(&raw_token).await?;
            let lang = resolve_lang(None, cookie_value(headers, LANG_COOKIE).as_deref(), None);
            let ctx = RequestContext::new(request_id, session.org_id, Some(session.user_id), now)
                .with_lang(lang);
            Ok(AuthContext::with_csrf(ctx, session.csrf_token))
        })
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE).iter() {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let Some((k, v)) = pair.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// Router gốc của `roodle-core-server`.
pub fn router(state: &CoreServerState) -> Router {
    let core = &state.core;
    let pool = core.pool.clone();
    let identity_state = IdentityApiState::new(
        core.auth.clone(),
        UserService::new(pool.clone()),
        OrgService::new(pool.clone()),
        RoleService::new(pool.clone()),
        CohortService::new(pool.clone()),
    );
    let provider = CoreAuthProvider {
        auth: core.auth.clone(),
    };
    let admin_min_state = AdminMinState::new(
        provider.clone(),
        UserService::new(pool.clone()),
        OrgService::new(pool.clone()),
        RoleService::new(pool.clone()),
        SettingService::new(pool.clone()),
        CourseService::new(pool.clone()),
        AuditRecorder::new(pool.clone()),
    );
    let courses = CourseService::new(core.pool.clone());
    let course_api_state = CourseApiState::new(provider.clone(), courses.clone());
    let pages_state = CoursePagesState::new(provider.clone(), courses);
    let assessment_state =
        AssessmentApiState::new(provider.clone(), AssignmentService::new(core.pool.clone()));
    let engagement_state = EngagementApiState::new(
        provider.clone(),
        NotificationService::new(core.pool.clone()),
    );

    let ready_state = ReadyState {
        pool: state.ready_pool.clone(),
        ttl_seconds: state.heartbeat_ttl_seconds,
    };

    Router::new()
        .merge(identity_api_router(identity_state))
        .merge(course_api_router(course_api_state))
        .merge(pages_router(pages_state))
        .merge(assessment_api_router(assessment_state.clone()))
        .merge(assessment_pages_router(assessment_state))
        .merge(engagement_api_router(engagement_state.clone()))
        .merge(engagement_pages_router(engagement_state))
        .merge(roodle_route_admin_min::api_router_without_fallback(
            admin_min_state.clone(),
        ))
        .merge(roodle_route_admin_min::pages_router(admin_min_state))
        .merge(audit_api_router(core.pool.clone(), core.auth.clone()))
        .merge(openapi_router(openapi_document()))
        .route("/", get(root_redirect))
        .route("/login", get(login_page))
        .route("/healthz", get(health))
        .merge(
            Router::new()
                .route("/readyz", get(readyz))
                .route("/metrics", get(metrics_endpoint))
                .with_state(ready_state),
        )
        .fallback(not_found_fallback)
        .layer(middleware::from_fn(i18n_problem_middleware))
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// Fallback 404: `/api/...` trả `application/problem+json` (localized bởi
/// middleware theo `?lang=` / cookie), đường dẫn khác giữ 404 text ngắn.
async fn not_found_fallback(uri: Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return roodle_route_identity::problem_response(&AppError::NotFound, Some(uri.path()));
    }
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

async fn root_redirect() -> Redirect {
    Redirect::to("/login")
}

/// Trang đăng nhập SSR tối thiểu cho core 1.0: gọi `POST /api/v1/auth/login`
/// bằng fetch same-origin để nhận cookie `roodle_session`, sau đó tới `/courses`.
async fn login_page(Query(query): Query<OpenApiQuery>, headers: HeaderMap) -> Html<String> {
    let lang = resolve_lang(
        query.lang.as_deref(),
        cookie_value(&headers, LANG_COOKIE).as_deref(),
        None,
    );
    Html(render_login_page(lang))
}

/// Dựng trang đăng nhập theo ngôn ngữ; thiếu khóa thì fallback khóa locale.
fn render_login_page(lang: Lang) -> String {
    LOGIN_HTML
        .replace("<html lang=\"en\">", &format!("<html lang=\"{}\">", lang.code()))
        .replace(
            "<title>Sign in · Roodle Core 1.0</title>",
            &format!("<title>{}</title>", tr(lang, "ui.login.page_title")),
        )
        .replace(
            "<h1>Roodle Core 1.0</h1>",
            &format!("<h1>{}</h1>", tr(lang, "ui.login.heading")),
        )
        .replace(
            "<p>Sign in with the core demo account (default org_id 1, username admin).</p>",
            &format!("<p>{}</p>", tr(lang, "ui.login.intro")),
        )
        .replace(
            "<label>Org ID<input",
            &format!("<label>{}<input", tr(lang, "ui.login.org_id")),
        )
        .replace(
            "<label>Username or email<input",
            &format!("<label>{}<input", tr(lang, "ui.login.identifier")),
        )
        .replace(
            "<label>Password<input",
            &format!("<label>{}<input", tr(lang, "ui.login.password")),
        )
        .replace(
            "<button type=\"submit\">Sign in</button>",
            &format!(
                "<button type=\"submit\">{}</button>",
                tr(lang, "ui.login.submit")
            ),
        )
        .replace(
            "<a href=\"/courses\">Courses</a> · <a href=\"/manage\">Admin</a> · <a href=\"/api/v1/openapi.json\">OpenAPI</a>",
            &format!(
                "<a href=\"/courses\">{}</a> · <a href=\"/manage\">{}</a> · <a href=\"/api/v1/openapi.json\">{}</a>",
                tr(lang, "ui.login.courses"),
                tr(lang, "ui.login.admin"),
                tr(lang, "ui.login.openapi")
            ),
        )
        .replace(
            "msg.textContent='Signing in...'",
            &format!(
                "msg.textContent={}",
                serde_json::to_string(&tr(lang, "ui.login.signing_in"))
                    .unwrap_or_else(|_| "'...'".to_string())
            ),
        )
        .replace(
            "let t='Sign-in failed ('+r.status+')'",
            &format!(
                "let t={}+' ('+r.status+')'",
                serde_json::to_string(&tr(lang, "ui.login.failed"))
                    .unwrap_or_else(|_| "'Sign-in failed'".to_string())
            ),
        )
        .replace(
            "msg.textContent='Connection error'",
            &format!(
                "msg.textContent={}",
                serde_json::to_string(&tr(lang, "ui.login.connection_error"))
                    .unwrap_or_else(|_| "'Connection error'".to_string())
            ),
        )
        .replace(
            "<nav class=\"lang\" aria-label=\"Language\"><a href=\"?lang=en\">English</a> · <a href=\"?lang=vi\">Vietnamese</a></nav>",
            &format!(
                "<nav class=\"lang\" aria-label=\"{}\"><a href=\"?lang=en\">{}</a> · <a href=\"?lang=vi\">{}</a></nav>",
                tr(lang, "ui.chrome.language"),
                tr(lang, "lang.en"),
                tr(lang, "lang.vi")
            ),
        )
}

/// Ngôn ngữ của request: `?lang=` > cookie `roodle_lang` > mặc định English.
fn request_lang_from_parts(uri: &axum::http::Uri, headers: &HeaderMap) -> Lang {
    let query_lang = uri
        .query()
        .and_then(lang_from_query_string)
        .map(str::to_string);
    let cookie_lang = cookie_value(headers, LANG_COOKIE);
    resolve_lang(query_lang.as_deref(), cookie_lang.as_deref(), None)
}

/// Middleware đổi tiêu đề/chi tiết `problem+json` theo ngôn ngữ request.
///
/// Mã lỗi (`code`) giữ nguyên; `title` lấy từ khóa `error.*`, `detail` và
/// `errors[].message` được dịch nếu khớp mẫu locale tiếng Anh. Lỗi 5xx vẫn
/// không có `detail` vì `AppError::public_detail` trả `None`.
async fn i18n_problem_middleware(request: Request, next: Next) -> Response {
    let lang = request_lang_from_parts(request.uri(), request.headers());
    let response = next.run(request).await;
    if lang == Lang::En {
        return response;
    }
    let is_problem = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/problem+json"));
    if !is_problem {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1024 * 1024).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let body = localize_problem_bytes(lang, &bytes);
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, axum::body::Body::from(body))
}

/// Đổi `title`/`detail`/`errors[].message` trong thân `problem+json` sang
/// ngôn ngữ đích; thân không phải JSON hợp lệ được giữ nguyên.
fn localize_problem_bytes(lang: Lang, bytes: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return bytes.to_vec();
    };
    if let Some(object) = value.as_object_mut() {
        if let Some(code) = object.get("code").and_then(|v| v.as_str()) {
            let title = error_title(lang, code);
            object.insert("title".to_string(), serde_json::Value::String(title));
        } else if let Some(title) = object.get("title").and_then(|v| v.as_str()) {
            let title = translate_message(lang, title);
            object.insert("title".to_string(), serde_json::Value::String(title));
        }
        if let Some(detail) = object.get("detail").and_then(|v| v.as_str()) {
            let detail = translate_message(lang, detail);
            object.insert("detail".to_string(), serde_json::Value::String(detail));
        }
        if let Some(errors) = object.get_mut("errors").and_then(|v| v.as_array_mut()) {
            for item in errors {
                if let Some(message) = item.get("message").and_then(|v| v.as_str()) {
                    let message = translate_message(lang, message);
                    if let Some(entry) = item.as_object_mut() {
                        entry.insert("message".to_string(), serde_json::Value::String(message));
                    }
                }
            }
        }
    }
    serde_json::to_vec(&value).unwrap_or_else(|_| bytes.to_vec())
}

const LOGIN_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in · Roodle Core 1.0</title>
<style>
:root{color-scheme:light dark}body{margin:0;min-height:100vh;display:grid;place-items:center;background:#f4f6f8;color:#1f2933;font-family:system-ui,-apple-system,'Segoe UI',sans-serif}
.card{width:min(92vw,380px);background:#fff;border:1px solid #d9e2ec;border-radius:12px;padding:28px;box-shadow:0 8px 30px rgba(15,23,42,.08)}
h1{margin:0 0 6px;font-size:1.4rem}p{margin:0 0 18px;color:#52606d;font-size:.95rem}
label{display:block;margin-bottom:12px;font-size:.9rem;font-weight:600}input{display:block;width:100%;box-sizing:border-box;margin-top:5px;padding:10px 12px;border:1px solid #bcccdc;border-radius:8px;font:inherit;background:#fff;color:inherit}
button{width:100%;padding:11px 14px;border:0;border-radius:8px;background:#2563eb;color:#fff;font:inherit;font-weight:600;cursor:pointer}button:hover{background:#1d4ed8}
.lang{display:flex;gap:.75rem;margin:16px 0 0;font-size:.85rem}.lang a{color:#2563eb}
#msg{min-height:1.4em;margin:12px 0 0;color:#b91c1c;font-size:.9rem}.links{margin:16px 0 0;font-size:.85rem}.links a{color:#2563eb}
</style>
</head>
<body>
<main class="card">
<h1>Roodle Core 1.0</h1>
<p>Sign in with the core demo account (default org_id 1, username admin).</p>
<form id="login-form">
<label>Org ID<input name="org_id" value="1" inputmode="numeric" required></label>
<label>Username or email<input name="identifier" value="admin" autocomplete="username" required></label>
<label>Password<input name="password" type="password" autocomplete="current-password" required></label>
<button type="submit">Sign in</button>
<p id="msg" role="alert"></p>
</form>
<nav class="lang" aria-label="Language"><a href="?lang=en">English</a> · <a href="?lang=vi">Vietnamese</a></nav>
<p class="links"><a href="/courses">Courses</a> · <a href="/manage">Admin</a> · <a href="/api/v1/openapi.json">OpenAPI</a></p>
</main>
<script>
const f=document.getElementById('login-form'),msg=document.getElementById('msg');
f.addEventListener('submit',async(e)=>{e.preventDefault();msg.textContent='Signing in...';const d=new FormData(f);const body={org_id:Number(d.get('org_id')),identifier:String(d.get('identifier')),password:String(d.get('password'))};try{const r=await fetch('/api/v1/auth/login',{method:'POST',headers:{'Content-Type':'application/json'},credentials:'same-origin',body:JSON.stringify(body)});if(r.ok){window.location.href='/courses';return}let t='Sign-in failed ('+r.status+')';try{const j=await r.json();if(j.title)t=j.title+' ('+r.status+')'}catch(_){}msg.textContent=t}catch(_){msg.textContent='Connection error'}});
</script>
</body>
</html>
"#;

#[derive(Clone)]
struct ReadyState {
    pool: PgPool,
    ttl_seconds: i64,
}

async fn readyz(State(state): State<ReadyState>) -> Response {
    let report = check_readiness(&state.pool, state.ttl_seconds).await;
    let status = if report.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(report)).into_response()
}

async fn metrics_endpoint() -> Response {
    let body = metrics().render();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

fn metrics() -> &'static roodle_reporting::Metrics {
    use std::sync::OnceLock;
    static METRICS: OnceLock<roodle_reporting::Metrics> = OnceLock::new();
    METRICS.get_or_init(|| {
        let registry = roodle_reporting::Metrics::new();
        registry.describe(
            "roodle_build_info",
            roodle_reporting::MetricKind::Gauge,
            tr(Lang::En, "server.core_lms_build_information"),
        );
        registry.set_gauge(
            "roodle_build_info",
            &[("version", env!("CARGO_PKG_VERSION"))],
            1.0,
        );
        registry
    })
}

/// State router audit (chỉ đọc).
#[derive(Clone)]
struct AuditApiState {
    pool: PgPool,
    auth: AuthService,
}

/// Router audit chỉ đọc: `GET /api/v1/audit-logs`.
///
/// Không có PUT/PATCH/POST/DELETE cho audit: axum trả `405 Method Not Allowed`,
/// còn tầng DB chặn UPDATE/DELETE/TRUNCATE bằng trigger (migration 0012).
fn audit_api_router(pool: PgPool, auth: AuthService) -> Router {
    Router::new()
        .route("/api/v1/audit-logs", get(list_audit_logs))
        .with_state(AuditApiState { pool, auth })
}

#[derive(Debug, Deserialize)]
struct AuditListParams {
    action: Option<String>,
    entity_type: Option<String>,
    entity_id: Option<String>,
    actor_id: Option<String>,
    request_id: Option<String>,
    before_id: Option<String>,
    limit: Option<String>,
    lang: Option<String>,
}

#[derive(Debug, Serialize)]
struct AuditListResponse {
    items: Vec<roodle_reporting::audit::AuditEntry>,
    limit: i64,
    next_before_id: Option<i64>,
}

async fn list_audit_logs(
    State(state): State<AuditApiState>,
    headers: HeaderMap,
    Query(params): Query<AuditListParams>,
) -> Response {
    const INSTANCE: &str = "/api/v1/audit-logs";
    let provider = CoreAuthProvider {
        auth: state.auth.clone(),
    };
    let auth = match <CoreAuthProvider as CourseAuthProvider>::authenticate(
        &provider,
        &headers,
        &Method::GET,
    )
    .await
    {
        Ok(auth) => auth,
        Err(error) => return problem_response(&error, Some(INSTANCE)),
    };
    let cookie_lang = cookie_value(&headers, LANG_COOKIE);
    let ctx = auth.context.with_lang(resolve_lang(
        params.lang.as_deref(),
        cookie_lang.as_deref(),
        None,
    ));
    let Some(actor) = ctx.actor_id else {
        return problem_response(&AppError::Unauthorized, Some(INSTANCE));
    };
    let capabilities = match roodle_identity::load_user_capabilities(
        &state.pool,
        ctx.org_id.get(),
        actor.get(),
        ctx.now,
    )
    .await
    {
        Ok(capabilities) => capabilities,
        Err(error) => return problem_response(&error, Some(INSTANCE)),
    };
    if !capabilities.contains(&roodle_core::Capability::AuditRead)
        || !ctx.allows_capability(roodle_core::Capability::AuditRead)
    {
        return problem_response(
            &AppError::forbidden(tr(Lang::En, "server.missing_permission_audit_read")),
            Some(INSTANCE),
        );
    }

    let mut query = AuditQuery::for_org(ctx.org_id);
    if let Some(action) = params.action.filter(|value| !value.trim().is_empty()) {
        query.action = Some(action);
    }
    if let Some(entity_type) = params.entity_type.filter(|value| !value.trim().is_empty()) {
        query.entity_type = Some(entity_type);
    }
    if let Some(raw) = params.entity_id.filter(|value| !value.trim().is_empty()) {
        match raw.trim().parse::<i64>() {
            Ok(value) => query.entity_id = Some(value),
            Err(_) => {
                return problem_response(
                    &AppError::bad_request(tr(Lang::En, "server.entity_id_must_be_an_integer")),
                    Some(INSTANCE),
                )
            }
        }
    }
    if let Some(raw) = params.actor_id.filter(|value| !value.trim().is_empty()) {
        match raw.trim().parse::<i64>() {
            Ok(value) if value > 0 => query.actor_id = Some(roodle_core::UserId::new(value)),
            _ => {
                return problem_response(
                    &AppError::bad_request(tr(
                        Lang::En,
                        "server.actor_id_must_be_a_positive_integer",
                    )),
                    Some(INSTANCE),
                )
            }
        }
    }
    if let Some(raw) = params.request_id.filter(|value| !value.trim().is_empty()) {
        match Uuid::parse_str(raw.trim()) {
            Ok(value) => query.request_id = Some(value),
            Err(_) => {
                return problem_response(
                    &AppError::bad_request(tr(Lang::En, "server.request_id_must_be_a_uuid")),
                    Some(INSTANCE),
                )
            }
        }
    }
    if let Some(raw) = params.before_id.filter(|value| !value.trim().is_empty()) {
        match raw.trim().parse::<i64>() {
            Ok(value) if value > 0 => query.before_id = Some(value),
            _ => {
                return problem_response(
                    &AppError::bad_request(tr(
                        Lang::En,
                        "server.before_id_must_be_a_positive_integer",
                    )),
                    Some(INSTANCE),
                )
            }
        }
    }
    if let Some(raw) = params.limit.filter(|value| !value.trim().is_empty()) {
        match raw.trim().parse::<i64>() {
            Ok(value) if value > 0 => query.limit = value,
            _ => {
                return problem_response(
                    &AppError::bad_request(tr(Lang::En, "server.limit_must_be_a_positive_integer")),
                    Some(INSTANCE),
                )
            }
        }
    }

    match fetch_audit_logs(&state.pool, &query).await {
        Ok(items) => {
            let next_before_id = if items.len() as i64 >= query.limit.clamp(1, 200) {
                items.last().map(|entry| entry.id)
            } else {
                None
            };
            let body = AuditListResponse {
                items,
                limit: query.limit.clamp(1, 200),
                next_before_id,
            };
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(error) => {
            tracing::error!(
                error = %roodle_core::redact_text(&error.to_string()),
                "{}", tr(ctx.lang, "server.cannot_read_the_audit_log")
            );
            problem_response(
                &AppError::internal(tr(ctx.lang, "server.cannot_read_the_audit_log_2")),
                Some(INSTANCE),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAPI
// ---------------------------------------------------------------------------

/// Dựng tài liệu OpenAPI gộp cho REST `/api/v1` core (identity + course +
/// assessment).
fn openapi_document() -> utoipa::openapi::OpenApi {
    use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityRequirement, SecurityScheme};
    use utoipa::openapi::{Components, Info, OpenApi, Paths, Server};

    let mut info = Info::new("Roodle Core LMS API", env!("CARGO_PKG_VERSION"));
    info.description = Some(
        tr(
            Lang::En,
            "server.rest_api_v1_for_roodle_core_lms_mit_roodle_schema_identity_course_enro",
        )
        .to_string(),
    );
    let mut doc = OpenApi::new(info, Paths::new());
    doc.servers = Some(vec![Server::new("/")]);
    let mut components = Components::new();
    components.add_security_scheme(
        "bearerAuth",
        SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
    );
    doc.components = Some(components);
    doc.security = Some(vec![SecurityRequirement::new(
        "bearerAuth",
        Vec::<String>::new(),
    )]);
    doc.merge(roodle_route_identity::openapi());
    doc.merge(roodle_route_course::openapi());
    doc.merge(roodle_route_assessment::openapi());
    doc
}

#[derive(Clone)]
struct OpenApiState {
    en: Arc<str>,
    vi: Arc<str>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct OpenApiQuery {
    lang: Option<String>,
}

async fn serve_openapi_json(
    State(state): State<OpenApiState>,
    headers: HeaderMap,
    Query(query): Query<OpenApiQuery>,
) -> Response {
    let lang = resolve_lang(
        query.lang.as_deref(),
        cookie_value(&headers, LANG_COOKIE).as_deref(),
        None,
    );
    let body = match lang {
        roodle_core::Lang::En => state.en.to_string(),
        roodle_core::Lang::Vi => state.vi.to_string(),
    };
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn openapi_router(spec: utoipa::openapi::OpenApi) -> Router {
    let raw = spec.to_json().unwrap_or_else(|_| {
        r#"{"openapi":"3.1.0","info":{"title":"Roodle Core LMS API","version":"1.0.0"},"paths":{}}"#
            .to_string()
    });
    let en = crate::openapi_en::translate_raw(&raw, roodle_core::Lang::En);
    let vi = crate::openapi_en::translate_raw(&raw, roodle_core::Lang::Vi);
    Router::new()
        .route("/api/v1/openapi.json", get(serve_openapi_json))
        .with_state(OpenApiState {
            en: Arc::from(en),
            vi: Arc::from(vi),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem_vi(json: &str) -> serde_json::Value {
        let bytes = json.as_bytes();
        let out = localize_problem_bytes(Lang::Vi, bytes);
        serde_json::from_slice(&out).expect("valid localized problem json")
    }

    #[test]
    fn login_page_default_english_and_vi_switch() {
        let en = render_login_page(Lang::En);
        assert!(en.contains("Sign in"));
        assert!(!en.contains(&tr(Lang::Vi, "ui.login.submit")));
        let vi = render_login_page(Lang::Vi);
        assert!(vi.contains(&tr(Lang::Vi, "ui.login.submit")));
        assert!(vi.contains(&tr(Lang::Vi, "ui.login.password")));
        assert!(!vi.contains("<button type=\"submit\">Sign in</button>"));
        assert!(vi.contains("lang=\"vi\""));
    }

    #[test]
    fn request_lang_from_query_and_cookie() {
        let uri: axum::http::Uri = "/api/v1/courses?lang=vi".parse().unwrap();
        let mut headers = HeaderMap::new();
        assert_eq!(request_lang_from_parts(&uri, &headers), Lang::Vi);

        let uri: axum::http::Uri = "/api/v1/courses".parse().unwrap();
        assert_eq!(request_lang_from_parts(&uri, &headers), Lang::En);
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; roodle_lang=vi"),
        );
        assert_eq!(request_lang_from_parts(&uri, &headers), Lang::Vi);
        let uri_en: axum::http::Uri = "/api/v1/courses?lang=en".parse().unwrap();
        assert_eq!(request_lang_from_parts(&uri_en, &headers), Lang::En);
    }

    #[test]
    fn middleware_body_localizes_401_403_404_409_422() {
        let cases = [
            AppError::Unauthorized,
            AppError::forbidden("not allowed: missing permission"),
            AppError::from(roodle_core::DomainError::not_found("course", 9)),
            AppError::conflict("version conflict: expected 3"),
            AppError::unprocessable("invalid value for email: bad"),
        ];
        for err in cases {
            let en =
                serde_json::from_str::<serde_json::Value>(&err.problem_json(Some("/api/v1/x")))
                    .unwrap();
            let vi = problem_vi(&err.problem_json(Some("/api/v1/x")));
            assert_eq!(en["status"], vi["status"]);
            assert_eq!(en["code"], vi["code"]);
            assert_ne!(en["title"], vi["title"], "title must localize: {en}");
            assert_eq!(vi["title"], error_title(Lang::Vi, err.code()));
            assert_eq!(
                vi["title"],
                tr(
                    Lang::Vi,
                    roodle_core::i18n::error_title_key(err.code()).unwrap()
                )
            );
            if let (Some(en_detail), Some(vi_detail)) =
                (en["detail"].as_str(), vi["detail"].as_str())
            {
                assert_ne!(en_detail, vi_detail, "detail must localize: {en}");
            }
        }
    }

    #[test]
    fn middleware_retains_5xx_without_detail() {
        let err = AppError::internal("SELECT password FROM secret");
        let vi = problem_vi(&err.problem_json(Some("/api/v1/x")));
        assert_eq!(vi["status"], 500);
        assert!(vi.get("detail").is_none());
        assert!(!vi.to_string().contains("password"));
        assert_eq!(vi["title"], tr(Lang::Vi, "error.system"));
    }

    #[test]
    fn openapi_default_english_and_vi_translation() {
        let raw = openapi_document()
            .to_json()
            .expect("serialize core openapi document");
        let en = crate::openapi_en::translate_raw(&raw, Lang::En);
        let vi = crate::openapi_en::translate_raw(&raw, Lang::Vi);
        let en_json: serde_json::Value = serde_json::from_str(&en).unwrap();
        let vi_json: serde_json::Value = serde_json::from_str(&vi).unwrap();
        assert_eq!(
            en_json["info"]["description"],
            tr(
                Lang::En,
                "server.rest_api_v1_for_roodle_core_lms_mit_roodle_schema_identity_course_enro"
            )
        );
        assert_eq!(
            vi_json["info"]["description"],
            tr(
                Lang::Vi,
                "server.rest_api_v1_for_roodle_core_lms_mit_roodle_schema_identity_course_enro"
            )
        );
        let en_text = en_json.to_string();
        let vi_text = vi_json.to_string();
        assert!(en_text.contains("Unauthenticated"));
        assert!(vi_text.contains(&tr(Lang::Vi, "openapi.unauthenticated")));
        assert_ne!(en_text, vi_text);
    }
}
