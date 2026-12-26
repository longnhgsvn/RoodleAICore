//! Extractor `AuthUser` / `RequestContext` cho Axum 0.8.
//!
//! Xác thực theo thứ tự:
//! 1. `Authorization: Bearer <token>` → API token (DB lưu hash, scope/expiry/revoke).
//! 2. Cookie session opaque → tra `roodle_session.sid_hash` + hạn dùng.
//!
//! Thiếu/sai credential trả `401` dạng `application/problem+json`; thiếu
//! capability trả `403` (xem `AuthUser::require_capability`).

use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use roodle_core::i18n::{lang_from_query_string, resolve_lang, tr_fmt, Lang, LANG_COOKIE};
use roodle_core::{
    AppError, Capability, OrgId, RequestContext as CoreRequestContext, UserId,
    PROBLEM_JSON_CONTENT_TYPE,
};
use roodle_identity::{
    parse_bearer, AuthService, AuthenticatedPrincipal, CSRF_HEADER, SESSION_COOKIE_NAME,
};
use uuid::Uuid;

/// Trait để state router cung cấp `AuthService` cho extractor.
pub trait HasAuthService: Clone + Send + Sync + 'static {
    /// Service auth dùng chung.
    fn auth_service(&self) -> AuthService;
}

/// State tối thiểu cho router cần auth (bọc sẵn `AuthService`).
#[derive(Clone)]
pub struct AuthState {
    /// Service auth.
    pub auth: AuthService,
}

impl AuthState {
    /// Tạo state từ service.
    pub fn new(auth: AuthService) -> Self {
        Self { auth }
    }
}

impl HasAuthService for AuthState {
    fn auth_service(&self) -> AuthService {
        self.auth.clone()
    }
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

/// Lấy giá trị cookie theo tên từ header `Cookie` (không cần crate cookie).
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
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

/// Ngôn ngữ request theo thứ tự `?lang=` > cookie `roodle_lang` > English.
pub fn lang_from_parts(parts: &Parts) -> Lang {
    let query_lang = parts.uri.query().and_then(lang_from_query_string);
    let cookie_lang = cookie_value(&parts.headers, LANG_COOKIE);
    resolve_lang(query_lang, cookie_lang.as_deref(), None)
}

/// Lấy session token từ cookie (tên theo config, mặc định `roodle_session`).
pub fn session_cookie_value(headers: &HeaderMap, cookie_name: &str) -> Option<String> {
    cookie_value(headers, cookie_name).or_else(|| cookie_value(headers, SESSION_COOKIE_NAME))
}

fn request_id_from_headers(headers: &HeaderMap) -> Uuid {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .unwrap_or_else(Uuid::new_v4)
}

/// Người dùng/principal đã xác thực cho một request.
#[derive(Clone, Debug)]
pub struct AuthUser {
    /// Principal (session hoặc API token).
    pub principal: AuthenticatedPrincipal,
    /// Request id (từ header `X-Request-Id` hoặc sinh mới).
    pub request_id: Uuid,
}

impl AuthUser {
    /// ID người dùng.
    pub fn user_id(&self) -> UserId {
        self.principal.user_id()
    }

    /// Tổ chức/tenant.
    pub fn org_id(&self) -> OrgId {
        self.principal.org_id()
    }

    /// Có capability không.
    pub fn has_capability(&self, capability: Capability) -> bool {
        self.principal.has_capability(capability)
    }

    /// Yêu cầu capability; thiếu trả `AppError::Forbidden` (403).
    pub fn require_capability(&self, capability: Capability) -> Result<(), AppError> {
        if self.has_capability(capability) {
            Ok(())
        } else {
            Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.missing_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )))
        }
    }

    /// Đang xác thực bằng cookie session (cần CSRF cho mutation).
    pub fn is_session(&self) -> bool {
        matches!(self.principal, AuthenticatedPrincipal::Session(_))
    }

    /// CSRF token của session (None với API token).
    pub fn csrf_token(&self) -> Option<&str> {
        self.principal.csrf_token()
    }

    /// Dựng `RequestContext` lõi với đồng hồ cho trước.
    pub fn request_context(&self, now: chrono::DateTime<chrono::Utc>) -> CoreRequestContext {
        let ctx =
            CoreRequestContext::new(self.request_id, self.org_id(), Some(self.user_id()), now);
        match &self.principal {
            AuthenticatedPrincipal::ApiToken(api) => {
                ctx.with_allowed_capabilities(api.scopes.clone())
            }
            AuthenticatedPrincipal::Session(_) => ctx,
        }
    }
}

async fn authenticate_parts<S>(
    parts: &Parts,
    state: &S,
    instance: Option<&str>,
) -> Result<AuthUser, Response>
where
    S: HasAuthService,
{
    let auth = state.auth_service();
    let request_id = request_id_from_headers(&parts.headers);

    if let Some(auth_header) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if auth_header
            .trim()
            .to_ascii_lowercase()
            .starts_with("bearer")
        {
            let token = parse_bearer(auth_header)
                .ok_or_else(|| problem_response(&AppError::Unauthorized, instance))?;
            let api = auth
                .authenticate_api_token(token)
                .await
                .map_err(|err| problem_response(&err, instance))?;
            return Ok(AuthUser {
                principal: AuthenticatedPrincipal::ApiToken(api),
                request_id,
            });
        }
    }

    let cookie_name = auth.config().cookie_name.as_str();
    let raw_token = session_cookie_value(&parts.headers, cookie_name)
        .ok_or_else(|| problem_response(&AppError::Unauthorized, instance))?;
    let session = auth
        .authenticate_session(&raw_token)
        .await
        .map_err(|err| problem_response(&err, instance))?;
    Ok(AuthUser {
        principal: AuthenticatedPrincipal::Session(session),
        request_id,
    })
}

impl<S> FromRequestParts<S> for AuthUser
where
    S: HasAuthService + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        authenticate_parts(parts, state, Some(&instance)).await
    }
}

/// Context nghiệp vụ đã xác thực (`org_id`, `actor_id`, `request_id`, `now`).
#[derive(Clone, Debug)]
pub struct RequestContext(pub CoreRequestContext);

impl std::ops::Deref for RequestContext {
    type Target = CoreRequestContext;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S> FromRequestParts<S> for RequestContext
where
    S: HasAuthService + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let instance = parts.uri.path().to_string();
        let user = authenticate_parts(parts, state, Some(&instance)).await?;
        let now = state.auth_service().clock().now();
        let lang = lang_from_parts(parts);
        Ok(RequestContext(user.request_context(now).with_lang(lang)))
    }
}

/// Header CSRF theo tên chuẩn (tiện cho route/test).
pub fn csrf_header_name() -> &'static str {
    CSRF_HEADER
}
