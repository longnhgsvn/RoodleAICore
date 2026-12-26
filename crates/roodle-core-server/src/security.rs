//! Tiêu đề bảo mật HTTP toàn cục cho `roodle-core-server` (core LMS 1.0).
//!
//! Cùng chính sách với `docs/21-security-audit.md`: CSP, X-Frame-Options,
//! X-Content-Type-Options, Referrer-Policy, Permissions-Policy; HSTS chỉ khi
//! `COOKIE_SECURE=1`. Chỉ đặt khi phản hồi chưa có header (không ghi đè CSP
//! chặt hơn của route chuyên dụng).

use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

pub const CSP: &str = "default-src 'self'; \
script-src 'self' 'unsafe-inline' https:; \
style-src 'self' 'unsafe-inline' https:; \
img-src 'self' data: blob: https: http:; \
font-src 'self' data: https:; \
media-src 'self' data: blob: https:; \
frame-src 'self' https:; \
connect-src 'self' https:; \
object-src 'none'; \
base-uri 'self'; \
form-action 'self'; \
frame-ancestors 'self'";

pub const REFERRER_POLICY: &str = "strict-origin-when-cross-origin";
pub const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=()";
pub const HSTS: &str = "max-age=31536000";

fn set_if_absent(headers: &mut HeaderMap, name: HeaderName, value: &'static str) {
    if headers.contains_key(&name) {
        return;
    }
    headers.insert(name, HeaderValue::from_static(value));
}

pub fn apply(headers: &mut HeaderMap, secure_transport: bool) {
    set_if_absent(headers, header::CONTENT_SECURITY_POLICY, CSP);
    set_if_absent(headers, header::X_FRAME_OPTIONS, "SAMEORIGIN");
    set_if_absent(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set_if_absent(headers, header::REFERRER_POLICY, REFERRER_POLICY);
    set_if_absent(
        headers,
        HeaderName::from_static("permissions-policy"),
        PERMISSIONS_POLICY,
    );
    if secure_transport {
        set_if_absent(headers, header::STRICT_TRANSPORT_SECURITY, HSTS);
    }
}

pub async fn security_headers(request: Request, next: Next, secure_transport: bool) -> Response {
    let mut response = next.run(request).await;
    apply(response.headers_mut(), secure_transport);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_headers_when_absent() {
        let mut headers = HeaderMap::new();
        apply(&mut headers, false);
        assert_eq!(
            headers
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert!(!headers.contains_key(header::STRICT_TRANSPORT_SECURITY));
    }

    #[test]
    fn hsts_only_when_secure_transport() {
        let mut headers = HeaderMap::new();
        apply(&mut headers, true);
        assert_eq!(
            headers
                .get(header::STRICT_TRANSPORT_SECURITY)
                .and_then(|v| v.to_str().ok()),
            Some(HSTS)
        );
    }
}
