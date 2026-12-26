//! Webhook public: ký HMAC-SHA256, xác minh chữ ký, transport và idempotent phía nhận.
//!
//! Định dạng chữ ký (header `X-Roodle-Signature`):
//!
//! ```text
//! t=<unix_seconds>,v1=<hex(hmac_sha256(secret, "{t}.{body}"))>
//! ```
//!
//! Bên nhận PHẢI:
//! 1. Đọc `X-Roodle-Event-Id` (UUID trùng `id` trong body) và ghi lại id đã xử lý
//!    (bảng dedupe của bên nhận) trước khi thực hiện side effect; gặp lại cùng id
//!    thì trả 2xx và bỏ qua (at-least-once delivery -> xử lý đúng một lần).
//! 2. Gọi [`verify_signature`] với secret của endpoint và tolerance thời gian
//!    (mặc định 300 giây) để chống replay.
//!
//! Secret KHÔNG bao giờ được log/commit; `crate::outbox::WebhookEndpointTarget`
//! tự che secret khi in `Debug`.

use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use sha2::Sha256;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Header chứa chữ ký `t=...,v1=...`.
pub const SIGNATURE_HEADER: &str = "x-roodle-signature";
/// Header chứa `id` của event (UUID, trùng `id` trong body) để bên nhận dedupe.
pub const EVENT_ID_HEADER: &str = "x-roodle-event-id";
/// Header chứa id dòng delivery log (chẩn đoán, không dùng dedupe).
pub const DELIVERY_ID_HEADER: &str = "x-roodle-delivery-id";
/// Header chứa timestamp (unix giây) đã dùng khi ký.
pub const TIMESTAMP_HEADER: &str = "x-roodle-timestamp";

/// Tolerance mặc định giữa timestamp ký và đồng hồ bên nhận.
pub const DEFAULT_TOLERANCE_SECONDS: i64 = 300;

/// Lý do chữ ký không hợp lệ.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("malformed signature header")]
    MalformedHeader,
    #[error("timestamp outside allowed tolerance")]
    TimestampOutOfRange,
    #[error("HMAC signature mismatch")]
    Mismatch,
}

/// Tính HMAC-SHA256 (hex) của `"{timestamp}.{body}"` với `secret`.
///
/// Dùng đúng chuỗi này ở cả phía gửi ([`signature_header`]) và phía nhận
/// ([`verify_signature`]).
pub fn sign_payload(secret: &str, timestamp: i64, body: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect(&tr(Lang::En, "jobs.hmac_sha256_accepts_any_key_length"));
    mac.update(format!("{timestamp}.{body}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Tạo giá trị header `X-Roodle-Signature` cho `body` tại thời điểm `timestamp`.
pub fn signature_header(secret: &str, timestamp: i64, body: &str) -> String {
    format!("t={timestamp},v1={}", sign_payload(secret, timestamp, body))
}

/// Tách header `t=...,v1=...` thành `(timestamp, hex_signature)`.
pub fn parse_signature_header(header: &str) -> Option<(i64, String)> {
    let mut timestamp: Option<i64> = None;
    let mut signature: Option<String> = None;
    for part in header.split(',') {
        let part = part.trim();
        let (key, value) = part.split_once('=')?;
        match key.trim() {
            "t" => timestamp = value.trim().parse::<i64>().ok(),
            "v1" => signature = Some(value.trim().to_ascii_lowercase()),
            // Bỏ qua scheme lạ để bên nhận nâng cấp dần (v2...).
            _ => {}
        }
    }
    match (timestamp, signature) {
        (Some(t), Some(sig)) if !sig.is_empty() => Some((t, sig)),
        _ => None,
    }
}

/// Xác minh header chữ ký cho `body` tại thời điểm `now_unix`.
///
/// Từ chối timestamp lệch quá `tolerance_seconds` (chống replay), header sai
/// định dạng, hex lỗi hoặc HMAC không khớp (so sánh constant-time qua `hmac`).
pub fn verify_signature(
    secret: &str,
    header: &str,
    body: &str,
    now_unix: i64,
    tolerance_seconds: i64,
) -> Result<(), SignatureError> {
    let (timestamp, signature_hex) =
        parse_signature_header(header).ok_or(SignatureError::MalformedHeader)?;
    let skew = (now_unix - timestamp).abs();
    if tolerance_seconds < 0 || skew > tolerance_seconds {
        return Err(SignatureError::TimestampOutOfRange);
    }
    let provided = hex::decode(&signature_hex).map_err(|_| SignatureError::MalformedHeader)?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect(&tr(Lang::En, "jobs.hmac_sha256_accepts_any_key_length"));
    mac.update(format!("{timestamp}.{body}").as_bytes());
    mac.verify_slice(&provided)
        .map_err(|_| SignatureError::Mismatch)
}

/// Bộ đếm idempotent phía bên nhận: chấp nhận mỗi `event id` (UUID) đúng một lần.
///
/// Trong worker thật, bên nhận lưu id này vào DB của họ cùng side effect trong
/// cùng transaction; đây là helper cho test và cho adapter đơn giản.
#[derive(Debug, Default)]
pub struct IdempotencyTracker {
    seen: HashSet<Uuid>,
}

impl IdempotencyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Trả `true` nếu `event_id` lần đầu được gặp (cần xử lý), `false` nếu trùng.
    pub fn accept_id(&mut self, event_id: Uuid) -> bool {
        self.seen.insert(event_id)
    }

    /// Số event id khác nhau đã ghi nhận.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// Yêu cầu gửi một webhook (đủ dữ liệu để transport thực hiện POST).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Phản hồi HTTP rút gọn từ transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookResponse {
    pub status: u16,
}

/// Port gửi webhook ra ngoài. Test tiêm transport giả; production dùng
/// [`ReqwestTransport`].
#[async_trait]
pub trait WebhookTransport: Send + Sync {
    /// Trả `Ok(response)` cho mọi phản hồi HTTP nhận được (kể cả 4xx/5xx), `Err`
    /// cho lỗi mạng/timeout. Dispatcher coi 2xx là thành công.
    async fn send(&self, request: WebhookRequest) -> Result<WebhookResponse, String>;
}

/// Transport production bằng `reqwest` (chỉ HTTP/HTTPS, có timeout).
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// Tạo transport với timeout mỗi request (giây). Phải > 0.
    pub fn new(timeout_seconds: u64) -> Result<Self, crate::outbox::JobsError> {
        if timeout_seconds == 0 {
            return Err(crate::outbox::JobsError::Config(
                tr(Lang::En, "jobs.webhook_timeout_must_be_0_seconds").to_string(),
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("roodle-webhook/0.1")
            .build()
            .map_err(|error| {
                crate::outbox::JobsError::Config(tr_fmt(
                    Lang::En,
                    "jobs.cannot_create_http_client_error",
                    &[("error", (error).to_string())],
                ))
            })?;
        Ok(Self { client })
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new(10).expect(&tr(Lang::En, "jobs.default_timeout_of_10_seconds_is_valid"))
    }
}

#[async_trait]
impl WebhookTransport for ReqwestTransport {
    async fn send(&self, request: WebhookRequest) -> Result<WebhookResponse, String> {
        let mut builder = self.client.post(&request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder.body(request.body).send().await.map_err(|error| {
            tr_fmt(
                Lang::En,
                "jobs.failed_to_send_webhook_error",
                &[("error", (error).to_string())],
            )
        })?;
        Ok(WebhookResponse {
            status: response.status().as_u16(),
        })
    }
}
