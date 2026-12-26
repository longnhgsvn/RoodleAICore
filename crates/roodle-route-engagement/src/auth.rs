//! Cổng xác thực cho router miền tương tác + extractor `ApiContext`/`PageContext`.
//!
//! Theo ADR 0001 (R6), `roodle-route-engagement` không phụ thuộc chéo route
//! khác (`roodle-route-identity`) hay `roodle-identity`: router nhận
//! [`EngagementAuthProvider`] do composition root (`roodle-server`) cài đặt,
//! test dùng `roodle_identity::AuthService` thật.
//!
//! - Request mutation (POST/PATCH/PUT/DELETE) xác thực bằng cookie session phải
//!   có header `X-CSRF-Token` khớp token của session; API token Bearer miễn CSRF.
//! - Form SSR gửi `_csrf` trong body; handler đối chiếu token session.

use std::future::Future;
use std::pin::Pin;

use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use roodle_core::i18n::{lang_from_query_string, resolve_lang, tr, Lang, LANG_COOKIE};
use roodle_core::{AppError, RequestContext, PROBLEM_JSON_CONTENT_TYPE};

/// Header CSRF mà client phải gửi khi mutation bằng cookie session.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Kết quả xác thực một request: context nghiệp vụ + CSRF token (chỉ với cookie).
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

/// Port xác thực cho router tương tác.
pub trait EngagementAuthProvider: Clone + Send + Sync + 'static {
    /// Xác thực header của request và trả `AuthContext`.
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, method: &'a Method) -> AuthFuture<'a>;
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

/// Context nghiệp vụ đã xác thực cho handler JSON (`FromRequestParts`).
#[derive(Clone, Debug)]
pub struct ApiContext(pub RequestContext);

/// Context xác thực cho trang SSR (giữ CSRF token để kiểm form `_csrf`).
#[derive(Clone, Debug)]
pub struct PageContext(pub AuthContext);

impl std::ops::Deref for ApiContext {
    type Target = RequestContext;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S> FromRequestParts<S> for PageContext
where
    S: EngagementAuthProvider + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        let mut auth = state
            .authenticate(&parts.headers, &parts.method)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;
        auth.context = auth.context.with_lang(lang_from_parts(parts));
        Ok(PageContext(auth))
    }
}

impl<S> FromRequestParts<S> for ApiContext
where
    S: EngagementAuthProvider + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        let mut auth = state
            .authenticate(&parts.headers, &parts.method)
            .await
            .map_err(|err| problem_response(&err, Some(&instance)))?;
        auth.context = auth.context.with_lang(lang_from_parts(parts));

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

/// Kiểm `_csrf` trong form SSR với token của session (miễn nếu API token).
pub fn check_form_csrf(auth: &AuthContext, provided: Option<&str>) -> Result<(), AppError> {
    if let Some(expected) = auth.csrf_token.as_deref() {
        if provided.unwrap_or("") != expected {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "route_engagement.missing_or_invalid_csrf_for_cookie_session_form",
            )));
        }
    }
    Ok(())
}
