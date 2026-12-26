//! Cổng xác thực + extractor cho router admin tối thiểu (Axum 0.8).
//!
//! Theo ADR 0001 (R6), `roodle-route-admin-min` không phụ thuộc chéo route
//! crate khác. Composition root (`roodle-server`) cài [`AdminAuthProvider`]
//! bằng `AuthService` (session cookie hoặc API token Bearer).
//!
//! - Handler REST dùng [`ApiContext`]: mutation bằng cookie session phải có
//!   `X-CSRF-Token`; API token Bearer được miễn CSRF.
//! - Handler SSR dùng [`PageContext`]: form có trường `_csrf`, handler đối
//!   chiếu bằng [`verify_form_csrf`].
//! - Lỗi xác thực/thiếu quyền trả `application/problem+json` (401/403).

use std::future::Future;
use std::pin::Pin;

use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use roodle_core::i18n::{lang_from_query_string, resolve_lang, tr, Lang, LANG_COOKIE};
use roodle_core::{AppError, RequestContext, PROBLEM_JSON_CONTENT_TYPE};
use uuid::Uuid;

/// Header CSRF mà client phải gửi khi mutation bằng cookie session.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Kết quả xác thực một request: context nghiệp vụ + CSRF token (chỉ có với
/// cookie session; API token Bearer trả `None`).
#[derive(Clone, Debug)]
pub struct AuthContext {
    /// Ngữ cảnh request (org, actor, request_id, thời điểm).
    pub context: RequestContext,
    /// CSRF token của session (nếu xác thực bằng cookie).
    pub csrf_token: Option<String>,
}

impl AuthContext {
    /// Dựng từ context lõi (không CSRF — API token hoặc test).
    pub fn new(context: RequestContext) -> Self {
        Self {
            context,
            csrf_token: None,
        }
    }

    /// Dựng kèm CSRF token của session.
    pub fn with_csrf(context: RequestContext, csrf_token: impl Into<String>) -> Self {
        Self {
            context,
            csrf_token: Some(csrf_token.into()),
        }
    }
}

/// Future trả về kết quả xác thực (boxed vì trait dùng trong `dyn`).
pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = Result<AuthContext, AppError>> + Send + 'a>>;

/// Future kiểm tra quyền admin (capability + scope).
pub type GateFuture<'a> = Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;

/// Port xác thực cho router admin tối thiểu.
pub trait AdminAuthProvider: Clone + Send + Sync + 'static {
    /// Xác thực header của request và trả [AuthContext].
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, method: &'a Method) -> AuthFuture<'a>;
}

/// Cổng phân quyền admin tối thiểu: mọi route `/api/v1/admin/*` và `/manage/*`
/// yêu cầu capability `org.manage@site` (chỉ role admin mặc định có).
///
/// Cổng này chạy ngay ở extractor (trước handler), còn từng service vẫn tự
/// authorize theo capability cụ thể (defense in depth).
pub trait AdminGate: AdminAuthProvider {
    /// Kiểm tra actor trong `ctx` có quyền admin tối thiểu không.
    fn ensure_admin<'a>(&'a self, ctx: &'a RequestContext) -> GateFuture<'a>;
}

/// Chuyển `AppError` thành response `application/problem+json`.
pub fn problem_response(err: &AppError, instance: Option<&str>) -> Response {
    let body = err.problem_json(instance);
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(PROBLEM_JSON_CONTENT_TYPE),
    );
    response
}

/// Ngôn ngữ request theo thứ tự `?lang=` > cookie `roodle_lang` > English.
fn lang_from_parts(parts: &Parts) -> Lang {
    let query_lang = parts.uri.query().and_then(lang_from_query_string);
    let cookie_lang = parts
        .headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| {
            raw.split(';')
                .filter_map(|pair| pair.trim().split_once('='))
                .find(|(key, _)| key.trim() == LANG_COOKIE)
                .map(|(_, value)| value.trim().to_string())
        });
    resolve_lang(query_lang, cookie_lang.as_deref(), None)
}

fn is_mutation(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn request_id_from_headers(headers: &HeaderMap) -> Uuid {
    headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
        .unwrap_or_else(Uuid::new_v4)
}

/// Dựng `AuthContext` từ thông tin đã xác thực (dùng cho test/composition).
pub fn build_context(
    headers: &HeaderMap,
    org_id: roodle_core::OrgId,
    user_id: roodle_core::UserId,
    now: DateTime<Utc>,
    csrf_token: Option<String>,
) -> AuthContext {
    let ctx = RequestContext::new(request_id_from_headers(headers), org_id, Some(user_id), now);
    match csrf_token {
        Some(token) => AuthContext::with_csrf(ctx, token),
        None => AuthContext::new(ctx),
    }
}

/// Context nghiệp vụ đã xác thực cho handler REST (`FromRequestParts`).
#[derive(Clone, Debug)]
pub struct ApiContext(pub RequestContext);

impl std::ops::Deref for ApiContext {
    type Target = RequestContext;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S> FromRequestParts<S> for ApiContext
where
    S: AdminGate + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        let mut auth = state
            .authenticate(&parts.headers, &parts.method)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;
        auth.context = auth.context.with_lang(lang_from_parts(parts));

        // Cổng admin tối thiểu: mọi route admin yêu cầu org.manage@site.
        state
            .ensure_admin(&auth.context)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;

        if is_mutation(&parts.method) {
            if let Some(expected) = auth.csrf_token.as_deref() {
                let provided = parts
                    .headers
                    .get(CSRF_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("");
                if provided != expected {
                    return Err(problem_response(
                        &AppError::forbidden(tr(
                            Lang::En,
                            "common.missing_or_invalid_x_csrf_token_for_cookie_session",
                        )),
                        Some(&instance),
                    ));
                }
            }
        }
        Ok(ApiContext(auth.context))
    }
}

/// Context xác thực cho trang SSR (Askama): giữ `AuthContext` để handler
/// kiểm tra CSRF token của form `_csrf` khi POST bằng cookie session.
#[derive(Clone, Debug)]
pub struct PageContext(pub AuthContext);

impl<S> FromRequestParts<S> for PageContext
where
    S: AdminGate + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        let mut auth = state
            .authenticate(&parts.headers, &parts.method)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;
        auth.context = auth.context.with_lang(lang_from_parts(parts));
        state
            .ensure_admin(&auth.context)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;
        Ok(PageContext(auth))
    }
}

/// Đối chiếu trường `_csrf` của form SSR với token của session.
///
/// Request dùng API token (không có `csrf_token`) được miễn; request dùng
/// cookie session phải gửi đúng token đã render trong form.
pub fn verify_form_csrf(auth: &AuthContext, provided: Option<&str>) -> Result<(), AppError> {
    match auth.csrf_token.as_deref() {
        None => Ok(()),
        Some(expected) => {
            if provided.unwrap_or("") == expected {
                Ok(())
            } else {
                Err(AppError::forbidden(tr(
                    Lang::En,
                    "route_admin.missing_or_invalid_csrf_in_form_cookie_session",
                )))
            }
        }
    }
}
