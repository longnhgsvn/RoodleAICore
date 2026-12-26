//! Middleware CSRF cho cookie session.
//!
//! - Request an toàn (`GET`, `HEAD`, `OPTIONS`) đi qua.
//! - Request có `Authorization: Bearer ...` (API token) đi qua vì không dựa
//!   cookie trình duyệt; extractor `AuthUser` sẽ xác thực token đó.
//! - Request mutation dùng cookie session PHẢI có `X-CSRF-Token` khớp token
//!   suy ra từ session; thiếu/sai session → 401, thiếu/sai CSRF → 403.

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use roodle_core::AppError;

use crate::extract::{problem_response, session_cookie_value, HasAuthService};

/// Middleware bảo vệ mutation cho cookie session.
pub async fn csrf_guard<S>(State(state): State<S>, req: Request, next: Next) -> Response
where
    S: HasAuthService,
{
    let instance = req.uri().path().to_string();
    let method = req.method().clone();
    if method == Method::GET || method == Method::HEAD || method == Method::OPTIONS {
        return next.run(req).await;
    }
    // Đăng nhập không có session cookie nên không thể kiểm CSRF; handler tự
    // xác thực mật khẩu và phát session mới.
    if instance == "/api/v1/auth/login" {
        return next.run(req).await;
    }

    if let Some(auth_header) = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if auth_header
            .trim()
            .to_ascii_lowercase()
            .starts_with("bearer")
        {
            return next.run(req).await;
        }
    }

    let auth = state.auth_service();
    let cookie_name = auth.config().cookie_name.clone();
    let Some(raw_token) = session_cookie_value(req.headers(), &cookie_name) else {
        return problem_response(&AppError::Unauthorized, Some(&instance));
    };
    let csrf = req
        .headers()
        .get(roodle_identity::CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    match auth
        .authenticate_session_with_csrf(&raw_token, csrf.as_deref())
        .await
    {
        Ok(_) => next.run(req).await,
        Err(err) => problem_response(&err, Some(&instance)),
    }
}
