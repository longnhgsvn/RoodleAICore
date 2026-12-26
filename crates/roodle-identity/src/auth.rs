//! Auth/session/CSRF/API token cho core LMS sạch (roadmap `auth-session-adapter`,
//! P2 order 25; PHAN-TICH mục 12.9).
//!
//! Quyết định bảo mật:
//! - **Session**: cookie opaque random 256-bit (32 byte → 64 hex), DB chỉ lưu
//!   `sid_hash = SHA-256(token)` (khớp CHECK `^[0-9a-f]{64}$` của
//!   `roodle_session.sid_hash`). Cookie `HttpOnly`, `Secure`, `SameSite=Lax`,
//!   `Path=/`; giá trị cookie KHÔNG chứa user id/username/password.
//! - **Password**: Argon2id (PHC string `$argon2id$...`), verify constant-time
//!   do thư viện `argon2` đảm bảo.
//! - **Rate limit login**: theo khóa `org + IP + username/email`, đếm cửa sổ
//!   trượt bằng `Clock` (test tất định), vượt ngưỡng trả
//!   `AppError::TooManyRequests` (429) và vẫn ghi audit.
//! - **Audit**: mọi lần đăng nhập thành công/thất bại/bị chặn ghi
//!   `roodle_audit_log` (`auth.login_success`, `auth.login_failed`,
//!   `auth.login_rate_limited`, `auth.logout`, `auth.api_token_*`).
//! - **CSRF**: token suy ra `HMAC-SHA256(csrf_secret, sid_hash)` nên gắn chặt
//!   với một session, không cần cột DB mới (không đổi migration đã phát hành).
//!   Client gửi qua header `X-CSRF-Token` (hoặc field form); thiếu/sai trả 403.
//!   API token dùng `Authorization: Bearer ...` nên không cần CSRF.
//! - **API token**: raw token `rl3_<64 hex>` chỉ trả một lần lúc tạo; DB lưu
//!   `SHA-256(raw)` trong `roodle_api_token.token_hash` (64 hex). Kiểm
//!   `revoked_at`/`expires_at` mỗi lần xác thực (không cache) nên revoke có
//!   hiệu lực ngay.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use argon2::password_hash::{rand_core::OsRng as PwOsRng, SaltString};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{AppError, Capability, Clock, DomainError, OrgId, SystemClock, UserId};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

/// Tên cookie session mặc định.
pub const SESSION_COOKIE_NAME: &str = "roodle_session";
/// Header mang CSRF token cho request cookie session.
pub const CSRF_HEADER: &str = "x-csrf-token";
/// Tiền tố raw API token (phân biệt với session cookie khi soi log).
pub const API_TOKEN_PREFIX: &str = "rl3_";

type HmacSha256 = Hmac<Sha256>;

/// Cấu hình auth (dùng chung cho service và extractor HTTP).
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Thời hạn session (mặc định 12 giờ).
    pub session_ttl: Duration,
    /// Tên cookie session.
    pub cookie_name: String,
    /// Cờ `Secure` trên cookie (mặc định true; chỉ tắt ở lab HTTP nội bộ qua config).
    pub cookie_secure: bool,
    /// Khóa bí mật 32 byte để suy ra CSRF token từ `sid_hash`.
    pub csrf_secret: [u8; 32],
    /// Chính sách rate limit login.
    pub rate_limit: RateLimitPolicy,
}

impl AuthConfig {
    /// Cấu hình mặc định an toàn với khóa CSRF cho trước.
    pub fn new(csrf_secret: [u8; 32]) -> Self {
        Self {
            session_ttl: Duration::hours(12),
            cookie_name: SESSION_COOKIE_NAME.to_string(),
            cookie_secure: true,
            csrf_secret,
            rate_limit: RateLimitPolicy::default(),
        }
    }

    /// Đặt thời hạn session.
    pub fn with_session_ttl(mut self, ttl: Duration) -> Self {
        self.session_ttl = ttl;
        self
    }

    /// Đặt cờ Secure cho cookie (chỉ tắt khi lab HTTP nội bộ).
    pub fn with_cookie_secure(mut self, secure: bool) -> Self {
        self.cookie_secure = secure;
        self
    }

    /// Đặt chính sách rate limit login.
    pub fn with_rate_limit(mut self, policy: RateLimitPolicy) -> Self {
        self.rate_limit = policy;
        self
    }
}

/// Chính sách rate limit login: tối đa `max_failures` lần sai trong `window`.
#[derive(Clone, Copy, Debug)]
pub struct RateLimitPolicy {
    /// Số lần sai tối đa trước khi bị chặn.
    pub max_failures: u32,
    /// Cửa sổ thời gian tính từ lần sai đầu tiên.
    pub window: Duration,
}

impl Default for RateLimitPolicy {
    fn default() -> Self {
        Self {
            max_failures: 5,
            window: Duration::minutes(15),
        }
    }
}

#[derive(Debug, Clone)]
struct FailEntry {
    started_at: DateTime<Utc>,
    failures: u32,
}

/// Bộ đếm đăng nhập sai trong bộ nhớ tiến trình (khóa theo org+IP+identifier).
///
/// Dùng `Clock` để test tất định mà không phải `sleep`. Mỗi instance
/// `AuthService` giữ một limiter; triển khai nhiều instance cần chuyển sang
/// store dùng chung (Redis/DB) ở bước sau.
#[derive(Clone, Default)]
pub struct RateLimiter {
    inner: Arc<Mutex<HashMap<String, FailEntry>>>,
}

impl RateLimiter {
    /// Tạo bộ đếm rỗng.
    pub fn new() -> Self {
        Self::default()
    }

    /// Kiểm khóa có đang bị chặn không. `Err(giây còn lại)` nếu đang chặn.
    pub fn check(&self, key: &str, now: DateTime<Utc>, policy: RateLimitPolicy) -> Result<(), i64> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune(&mut map, now, policy.window);
        let Some(entry) = map.get(key) else {
            return Ok(());
        };
        if now.signed_duration_since(entry.started_at) >= policy.window {
            map.remove(key);
            return Ok(());
        }
        if entry.failures < policy.max_failures {
            return Ok(());
        }
        let remaining = (entry.started_at + policy.window) - now;
        Err(remaining.num_seconds().max(1))
    }

    /// Ghi nhận một lần đăng nhập sai.
    pub fn record_failure(&self, key: &str, now: DateTime<Utc>, policy: RateLimitPolicy) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.to_string()).or_insert(FailEntry {
            started_at: now,
            failures: 0,
        });
        if now.signed_duration_since(entry.started_at) >= policy.window {
            entry.started_at = now;
            entry.failures = 0;
        }
        entry.failures = entry.failures.saturating_add(1);
    }

    /// Xóa bộ đếm của khóa (sau khi đăng nhập thành công).
    pub fn reset(&self, key: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }
}

fn prune(map: &mut HashMap<String, FailEntry>, now: DateTime<Utc>, window: Duration) {
    if map.len() > 10_000 {
        map.retain(|_, entry| now.signed_duration_since(entry.started_at) < window);
    }
}

/// Khóa rate limit login (org + IP + identifier chuẩn hóa chữ thường).
pub fn login_limiter_key(org_id: OrgId, ip: Option<IpAddr>, identifier: &str) -> String {
    let ip_part = ip.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string());
    format!(
        "{}|{}|{}",
        org_id.get(),
        ip_part,
        identifier.trim().to_ascii_lowercase()
    )
}

/// Hash mật khẩu bằng Argon2id (PHC string `$argon2id$...`).
pub fn hash_password(password: &str) -> Result<String, AppError> {
    if password.is_empty() {
        return Err(AppError::bad_request(tr(
            Lang::En,
            "identity.password_must_not_be_empty",
        )));
    }
    let salt = SaltString::generate(&mut PwOsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| {
            AppError::internal(tr_fmt(
                Lang::En,
                "identity.cannot_hash_password_e",
                &[("e", (e).to_string())],
            ))
        })
}

/// Kiểm mật khẩu với PHC string Argon2id; mọi lỗi parse/verify trả `false`.
pub fn verify_password(password: &str, password_hash: &str) -> bool {
    if password.is_empty() || password_hash.is_empty() {
        return false;
    }
    match PasswordHash::new(password_hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(digest)
}

fn random_token_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

fn csrf_token_for(secret: &[u8; 32], sid_hash: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret)
        .expect(&tr(Lang::En, "identity.hmac_accepts_a_32_byte_key"));
    mac.update(sid_hash.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Cookie session dựng header `Set-Cookie` không phụ thuộc `axum`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCookie {
    /// Tên cookie.
    pub name: String,
    /// Giá trị opaque (raw session token) — chỉ trả client một lần qua cookie.
    pub value: String,
    /// Max-Age tính bằng giây.
    pub max_age_seconds: i64,
    /// Cờ `Secure`.
    pub secure: bool,
}

impl SessionCookie {
    /// Giá trị header `Set-Cookie` đầy đủ (HttpOnly, SameSite=Lax, Path=/).
    pub fn to_set_cookie_header(&self) -> String {
        let mut header = format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
            self.name, self.value, self.max_age_seconds
        );
        if self.secure {
            header.push_str("; Secure");
        }
        header
    }

    /// Header `Set-Cookie` xóa cookie khi đăng xuất.
    pub fn clear_set_cookie_header(name: &str, secure: bool) -> String {
        let mut header =
            format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT");
        if secure {
            header.push_str("; Secure");
        }
        header
    }
}

/// Thông tin người dùng đã xác thực qua cookie session.
#[derive(Clone, Debug)]
pub struct SessionAuth {
    /// ID người dùng.
    pub user_id: UserId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Tên đăng nhập.
    pub username: String,
    /// Tên hiển thị.
    pub display_name: String,
    /// SHA-256 của raw session token (khóa `roodle_session.sid_hash`).
    pub sid_hash: String,
    /// CSRF token suy ra cho session này.
    pub csrf_token: String,
    /// Thời điểm hết hạn.
    pub expires_at: DateTime<Utc>,
    /// Capability resolve từ RBAC (`roodle_user_role` + `roodle_role_capability`).
    pub capabilities: Vec<Capability>,
}

impl SessionAuth {
    /// Có capability yêu cầu không (chỉ dựa RBAC đã resolve).
    pub fn has_capability(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Thông tin xác thực qua API token Bearer.
#[derive(Clone, Debug)]
pub struct ApiTokenAuth {
    /// ID dòng `roodle_api_token`.
    pub token_id: i64,
    /// Người dùng sở hữu token.
    pub user_id: UserId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Scope capability của token.
    pub scopes: Vec<Capability>,
    /// Hết hạn (nếu có).
    pub expires_at: Option<DateTime<Utc>>,
}

impl ApiTokenAuth {
    /// Token có scope cần thiết không.
    pub fn has_capability(&self, capability: Capability) -> bool {
        self.scopes.contains(&capability)
    }
}

/// Thông tin một kind đã xác thực (dùng trong extractor HTTP).
#[derive(Clone, Debug)]
pub enum AuthenticatedPrincipal {
    /// Cookie session.
    Session(SessionAuth),
    /// API token Bearer.
    ApiToken(ApiTokenAuth),
}

impl AuthenticatedPrincipal {
    /// ID người dùng.
    pub fn user_id(&self) -> UserId {
        match self {
            Self::Session(s) => s.user_id,
            Self::ApiToken(t) => t.user_id,
        }
    }

    /// Tổ chức/tenant.
    pub fn org_id(&self) -> OrgId {
        match self {
            Self::Session(s) => s.org_id,
            Self::ApiToken(t) => t.org_id,
        }
    }

    /// Có capability không.
    pub fn has_capability(&self, capability: Capability) -> bool {
        match self {
            Self::Session(s) => s.has_capability(capability),
            Self::ApiToken(t) => t.has_capability(capability),
        }
    }

    /// CSRF token nếu đang xác thực bằng cookie session.
    pub fn csrf_token(&self) -> Option<&str> {
        match self {
            Self::Session(s) => Some(&s.csrf_token),
            Self::ApiToken(_) => None,
        }
    }
}

/// Input đăng nhập.
#[derive(Clone, Debug)]
pub struct LoginInput<'a> {
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Username hoặc email (không phân biệt hoa thường).
    pub identifier: &'a str,
    /// Mật khẩu thô.
    pub password: &'a str,
    /// IP client (rate limit + audit).
    pub ip: Option<IpAddr>,
    /// User-Agent (audit).
    pub user_agent: Option<&'a str>,
}

/// Kết quả đăng nhập thành công.
#[derive(Clone, Debug)]
pub struct LoginResult {
    /// Session đã tạo (kèm CSRF token).
    pub session: SessionAuth,
    /// Cookie cần đặt cho client (chứa raw session token).
    pub cookie: SessionCookie,
    /// Raw session token (chỉ nên dùng cho cookie; không log).
    pub raw_token: String,
}

/// Input tạo API token.
#[derive(Clone, Debug)]
pub struct CreateApiTokenInput<'a> {
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Người dùng sở hữu.
    pub user_id: UserId,
    /// Tên hiển thị/quản lý token.
    pub name: &'a str,
    /// Scope capability.
    pub scopes: &'a [Capability],
    /// Hạn dùng (None = không hết hạn).
    pub expires_at: Option<DateTime<Utc>>,
    /// IP audit.
    pub ip: Option<IpAddr>,
    /// User-Agent audit.
    pub user_agent: Option<&'a str>,
}

/// API token vừa tạo; `raw_token` chỉ trả một lần.
#[derive(Clone, Debug)]
pub struct CreatedApiToken {
    /// ID dòng DB.
    pub id: i64,
    /// Raw token cho client (`rl3_...`).
    pub raw_token: String,
    /// SHA-256 hash lưu DB.
    pub token_hash: String,
    /// Hạn dùng.
    pub expires_at: Option<DateTime<Utc>>,
}

struct AuthInner {
    pool: PgPool,
    config: AuthConfig,
    clock: Arc<dyn Clock>,
    limiter: RateLimiter,
}

/// Service xác thực: session cookie, CSRF, API token, rate limit, audit.
#[derive(Clone)]
pub struct AuthService {
    inner: Arc<AuthInner>,
}

impl AuthService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool, config: AuthConfig) -> Self {
        Self::with_clock(pool, config, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, config: AuthConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(AuthInner {
                pool,
                config,
                clock,
                limiter: RateLimiter::new(),
            }),
        }
    }

    /// Cấu hình đang dùng.
    pub fn config(&self) -> &AuthConfig {
        &self.inner.config
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Đăng nhập bằng username/email + mật khẩu.
    ///
    /// Thứ tự: rate limit → tra user → verify Argon2id → tạo session → audit.
    /// Mọi thất bại đều trả `AppError::Unauthorized` (không lộ user tồn tại hay
    /// không) trừ khi đang bị rate limit (`TooManyRequests`).
    pub async fn login(&self, input: LoginInput<'_>) -> Result<LoginResult, AppError> {
        let identifier = input.identifier.trim();
        let now = self.now();
        let limiter_key = login_limiter_key(input.org_id, input.ip, identifier);

        if let Err(retry_after) =
            self.inner
                .limiter
                .check(&limiter_key, now, self.inner.config.rate_limit)
        {
            self.audit(
                input.org_id,
                None,
                "auth.login_rate_limited",
                "user",
                None,
                Some(serde_json::json!({
                    "identifier": identifier,
                    "retry_after_seconds": retry_after,
                })),
                input.ip,
                input.user_agent,
            )
            .await?;
            return Err(AppError::TooManyRequests);
        }

        if identifier.is_empty() || input.password.is_empty() {
            self.inner
                .limiter
                .record_failure(&limiter_key, now, self.inner.config.rate_limit);
            self.audit(
                input.org_id,
                None,
                "auth.login_failed",
                "user",
                None,
                Some(serde_json::json!({"identifier": identifier, "reason": "empty_credentials"})),
                input.ip,
                input.user_agent,
            )
            .await?;
            return Err(AppError::Unauthorized);
        }

        let row = sqlx::query(
            "select id, password_hash, status, username, display_name \
             from roodle_user \
             where org_id = $1 and deleted_at is null \
               and (lower(username) = lower($2) or lower(email) = lower($2)) \
             limit 1",
        )
        .bind(input.org_id.get())
        .bind(identifier)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.login",
                e.to_string(),
            ))
        })?;

        let Some(row) = row else {
            self.inner
                .limiter
                .record_failure(&limiter_key, now, self.inner.config.rate_limit);
            self.audit(
                input.org_id,
                None,
                "auth.login_failed",
                "user",
                None,
                Some(serde_json::json!({"identifier": identifier, "reason": "user_not_found"})),
                input.ip,
                input.user_agent,
            )
            .await?;
            return Err(AppError::Unauthorized);
        };

        let user_id: i64 = row.get("id");
        let status: String = row.get("status");
        let username: String = row.get("username");
        let display_name: String = row.get("display_name");
        let password_hash: Option<String> = row.get("password_hash");

        let password_ok = status == "active"
            && password_hash
                .as_deref()
                .map(|h| verify_password(input.password, h))
                .unwrap_or(false);

        if !password_ok {
            self.inner
                .limiter
                .record_failure(&limiter_key, now, self.inner.config.rate_limit);
            self.audit(
                input.org_id,
                Some(user_id),
                "auth.login_failed",
                "user",
                Some(user_id),
                Some(serde_json::json!({
                    "identifier": identifier,
                    "reason": if status != "active" { "inactive_user" } else { "bad_password" },
                })),
                input.ip,
                input.user_agent,
            )
            .await?;
            return Err(AppError::Unauthorized);
        }

        self.inner.limiter.reset(&limiter_key);

        let raw_token = random_token_hex(32);
        let sid_hash = sha256_hex(&raw_token);
        let csrf_token = csrf_token_for(&self.inner.config.csrf_secret, &sid_hash);
        let expires_at = now + self.inner.config.session_ttl;

        sqlx::query(
            "insert into roodle_session \
               (sid_hash, user_id, org_id, ip, user_agent, created_at, last_seen_at, expires_at) \
             values ($1, $2, $3, $4::inet, $5, $6, $6, $7)",
        )
        .bind(&sid_hash)
        .bind(user_id)
        .bind(input.org_id.get())
        .bind(input.ip.map(|ip| ip.to_string()))
        .bind(input.user_agent)
        .bind(now)
        .bind(expires_at)
        .execute(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.session_create",
                e.to_string(),
            ))
        })?;

        let capabilities =
            load_capabilities(&self.inner.pool, input.org_id.get(), user_id, now).await?;

        self.audit(
            input.org_id,
            Some(user_id),
            "auth.login_success",
            "session",
            None,
            Some(serde_json::json!({"username": username})),
            input.ip,
            input.user_agent,
        )
        .await?;

        let cookie = SessionCookie {
            name: self.inner.config.cookie_name.clone(),
            value: raw_token.clone(),
            max_age_seconds: self.inner.config.session_ttl.num_seconds().max(1),
            secure: self.inner.config.cookie_secure,
        };

        Ok(LoginResult {
            session: SessionAuth {
                user_id: UserId::new(user_id),
                org_id: input.org_id,
                username,
                display_name,
                sid_hash,
                csrf_token,
                expires_at,
                capabilities,
            },
            cookie,
            raw_token,
        })
    }

    /// Xác thực raw session token từ cookie. Không chấp nhận token rỗng/sai
    /// định dạng; session hết hạn hoặc user bị khóa đều trả `Unauthorized`.
    pub async fn authenticate_session(&self, raw_token: &str) -> Result<SessionAuth, AppError> {
        if raw_token.len() != 64 || !raw_token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AppError::Unauthorized);
        }
        let now = self.now();
        let sid_hash = sha256_hex(raw_token);
        let row = sqlx::query(
            "select s.user_id, s.org_id, s.expires_at, u.username, u.display_name \
             from roodle_session s \
             join roodle_user u on u.org_id = s.org_id and u.id = s.user_id \
             where s.sid_hash = $1 and s.expires_at > $2 \
               and u.deleted_at is null and u.status = 'active' \
             limit 1",
        )
        .bind(&sid_hash)
        .bind(now)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.session_lookup",
                e.to_string(),
            ))
        })?;

        let Some(row) = row else {
            return Err(AppError::Unauthorized);
        };
        let user_id: i64 = row.get("user_id");
        let org_id: i64 = row.get("org_id");
        let expires_at: DateTime<Utc> = row.get("expires_at");
        let username: String = row.get("username");
        let display_name: String = row.get("display_name");

        sqlx::query("update roodle_session set last_seen_at = $2 where sid_hash = $1")
            .bind(&sid_hash)
            .bind(now)
            .execute(&self.inner.pool)
            .await
            .map_err(|e| {
                AppError::from(roodle_core::InfraError::database(
                    "auth.session_touch",
                    e.to_string(),
                ))
            })?;

        let capabilities = load_capabilities(&self.inner.pool, org_id, user_id, now).await?;
        let csrf_token = csrf_token_for(&self.inner.config.csrf_secret, &sid_hash);

        Ok(SessionAuth {
            user_id: UserId::new(user_id),
            org_id: OrgId::new(org_id),
            username,
            display_name,
            sid_hash,
            csrf_token,
            expires_at,
            capabilities,
        })
    }

    /// Xác thực session rồi kiểm CSRF token (header `X-CSRF-Token`).
    /// Session thiếu/hết hạn → 401; CSRF thiếu/sai → 403.
    pub async fn authenticate_session_with_csrf(
        &self,
        raw_token: &str,
        provided_csrf: Option<&str>,
    ) -> Result<SessionAuth, AppError> {
        let session = self.authenticate_session(raw_token).await?;
        let provided = provided_csrf.unwrap_or("").trim();
        let expected = session.csrf_token.as_bytes();
        if provided.is_empty() || !constant_time_eq(provided.as_bytes(), expected) {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "identity.invalid_csrf_token",
            )));
        }
        Ok(session)
    }

    /// Đăng xuất: xóa session trong DB (revoke tức thì). Idempotent.
    pub async fn logout(&self, raw_token: &str) -> Result<(), AppError> {
        if raw_token.len() != 64 || !raw_token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(());
        }
        let sid_hash = sha256_hex(raw_token);
        let deleted = sqlx::query(
            "delete from roodle_session where sid_hash = $1 \
             returning user_id, org_id",
        )
        .bind(&sid_hash)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.logout",
                e.to_string(),
            ))
        })?;

        if let Some(row) = deleted {
            let user_id: i64 = row.get("user_id");
            let org_id: i64 = row.get("org_id");
            self.audit(
                OrgId::new(org_id),
                Some(user_id),
                "auth.logout",
                "session",
                None,
                None,
                None,
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// Tạo API token: raw chỉ trả một lần, DB lưu SHA-256 hash + scopes/expiry.
    pub async fn create_api_token(
        &self,
        input: CreateApiTokenInput<'_>,
    ) -> Result<CreatedApiToken, AppError> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(AppError::bad_request(tr(
                Lang::En,
                "identity.api_token_name_must_not_be_empty",
            )));
        }
        let scopes: Vec<String> = input
            .scopes
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        let raw_token = format!("{API_TOKEN_PREFIX}{}", random_token_hex(32));
        let token_hash = sha256_hex(&raw_token);

        let id: i64 = sqlx::query_scalar(
            "insert into roodle_api_token \
               (org_id, user_id, token_hash, name, scopes, expires_at, created_at) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             returning id",
        )
        .bind(input.org_id.get())
        .bind(input.user_id.get())
        .bind(&token_hash)
        .bind(name)
        .bind(&scopes)
        .bind(input.expires_at)
        .bind(self.now())
        .fetch_one(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.api_token_create",
                e.to_string(),
            ))
        })?;

        self.audit(
            input.org_id,
            Some(input.user_id.get()),
            "auth.api_token_created",
            "api_token",
            Some(id),
            Some(serde_json::json!({"name": name, "scopes": scopes})),
            input.ip,
            input.user_agent,
        )
        .await?;

        Ok(CreatedApiToken {
            id,
            raw_token,
            token_hash,
            expires_at: input.expires_at,
        })
    }

    /// Xác thực `Authorization: Bearer <token>`.
    ///
    /// Luôn kiểm `revoked_at is null` và `expires_at` trong DB (không cache) nên
    /// revoke có hiệu lực ngay request kế tiếp.
    pub async fn authenticate_api_token(&self, raw_token: &str) -> Result<ApiTokenAuth, AppError> {
        if raw_token.len() < 16 || raw_token.len() > 128 {
            return Err(AppError::Unauthorized);
        }
        let now = self.now();
        let token_hash = sha256_hex(raw_token);
        let row = sqlx::query(
            "select t.id, t.org_id, t.user_id, t.scopes, t.expires_at \
             from roodle_api_token t \
             join roodle_user u on u.org_id = t.org_id and u.id = t.user_id \
             where t.token_hash = $1 \
               and t.revoked_at is null \
               and (t.expires_at is null or t.expires_at > $2) \
               and u.deleted_at is null and u.status = 'active' \
             limit 1",
        )
        .bind(&token_hash)
        .bind(now)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.api_token_lookup",
                e.to_string(),
            ))
        })?;

        let Some(row) = row else {
            return Err(AppError::Unauthorized);
        };
        let token_id: i64 = row.get("id");
        let org_id: i64 = row.get("org_id");
        let user_id: i64 = row.get("user_id");
        let raw_scopes: Vec<String> = row.get("scopes");
        let expires_at: Option<DateTime<Utc>> = row.get("expires_at");

        sqlx::query("update roodle_api_token set last_used_at = $2 where id = $1")
            .bind(token_id)
            .bind(now)
            .execute(&self.inner.pool)
            .await
            .map_err(|e| {
                AppError::from(roodle_core::InfraError::database(
                    "auth.api_token_touch",
                    e.to_string(),
                ))
            })?;

        let scopes = raw_scopes
            .iter()
            .filter_map(|s| Capability::parse(s).ok())
            .collect();

        Ok(ApiTokenAuth {
            token_id,
            user_id: UserId::new(user_id),
            org_id: OrgId::new(org_id),
            scopes,
            expires_at,
        })
    }

    /// Thu hồi API token (set `revoked_at = now`). Idempotent nếu đã thu hồi.
    pub async fn revoke_api_token(&self, org_id: OrgId, token_id: i64) -> Result<(), AppError> {
        let now = self.now();
        sqlx::query(
            "update roodle_api_token set revoked_at = $3 \
             where org_id = $1 and id = $2 and revoked_at is null",
        )
        .bind(org_id.get())
        .bind(token_id)
        .bind(now)
        .execute(&self.inner.pool)
        .await
        .map_err(|e| {
            AppError::from(roodle_core::InfraError::database(
                "auth.api_token_revoke",
                e.to_string(),
            ))
        })?;

        self.audit(
            org_id,
            None,
            "auth.api_token_revoked",
            "api_token",
            Some(token_id),
            None,
            None,
            None,
        )
        .await?;
        Ok(())
    }

    /// Kiểm capability trên principal đã xác thực; thiếu → 403.
    pub fn require_capability(
        &self,
        principal: &AuthenticatedPrincipal,
        capability: Capability,
    ) -> Result<(), AppError> {
        if principal.has_capability(capability) {
            Ok(())
        } else {
            Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.missing_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )))
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn audit(
        &self,
        org_id: OrgId,
        actor_id: Option<i64>,
        action: &str,
        entity_type: &str,
        entity_id: Option<i64>,
        after: Option<serde_json::Value>,
        ip: Option<IpAddr>,
        user_agent: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "insert into roodle_audit_log \
               (org_id, actor_id, action, entity_type, entity_id, after, ip, user_agent, created_at) \
             values ($1, $2, $3, $4, $5, $6, $7::inet, $8, $9)",
        )
        .bind(org_id.get())
        .bind(actor_id)
        .bind(action)
        .bind(entity_type)
        .bind(entity_id)
        .bind(after)
        .bind(ip.map(|v| v.to_string()))
        .bind(user_agent)
        .bind(self.now())
        .execute(&self.inner.pool)
        .await
        .map_err(|e| AppError::from(roodle_core::InfraError::database("auth.audit", e.to_string())))?;
        Ok(())
    }
}

async fn load_capabilities(
    pool: &PgPool,
    org_id: i64,
    user_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<Capability>, AppError> {
    // Dung chung truy van voi RBAC: loc org_id, role thuoc org, grant chua het han.
    crate::rbac::load_user_capabilities(pool, org_id, user_id, now).await
}

/// Tiện ích parse Bearer token từ header `Authorization`.
pub fn parse_bearer(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Ánh xạ lỗi service sang `DomainError` khi cần (ví dụ dùng trong domain thuần).
pub fn ensure_csrf_domain(expected: &str, provided: &str) -> Result<(), DomainError> {
    if constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
        Ok(())
    } else {
        Err(DomainError::forbidden(tr(
            Lang::En,
            "identity.invalid_csrf_token",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn token_helpers_shape() {
        let token = random_token_hex(32);
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        let hash = sha256_hex(&token);
        assert_eq!(hash.len(), 64);
        assert_ne!(hash, token);
    }

    #[test]
    fn csrf_token_is_session_bound_and_constant_time() {
        let secret = [7u8; 32];
        let a = csrf_token_for(&secret, "aaaa");
        let b = csrf_token_for(&secret, "bbbb");
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert!(constant_time_eq(a.as_bytes(), a.as_bytes()));
        assert!(!constant_time_eq(a.as_bytes(), b.as_bytes()));
        assert!(ensure_csrf_domain(&a, &a).is_ok());
        assert!(ensure_csrf_domain(&a, &b).is_err());
    }

    #[test]
    fn password_hash_is_argon2id_and_verifies() {
        let hash = hash_password("MatKhau-Lab-2026!").unwrap();
        assert!(hash.starts_with("$argon2id$"), "phai la argon2id: {hash}");
        assert!(verify_password("MatKhau-Lab-2026!", &hash));
        assert!(!verify_password("sai-mat-khau", &hash));
        assert!(!verify_password("", &hash));
        assert!(hash_password("").is_err());
    }

    #[test]
    fn cookie_header_attributes_no_identity() {
        let cookie = SessionCookie {
            name: SESSION_COOKIE_NAME.to_string(),
            value: "a".repeat(64),
            max_age_seconds: 3600,
            secure: true,
        };
        let header = cookie.to_set_cookie_header();
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("Secure"));
        assert!(header.contains("SameSite=Lax"));
        assert!(header.contains("Path=/"));
        assert!(header.contains("Max-Age=3600"));
        let clear = SessionCookie::clear_set_cookie_header(SESSION_COOKIE_NAME, true);
        assert!(clear.contains("Max-Age=0"));
    }

    #[test]
    fn rate_limiter_blocks_and_recovers_with_clock() {
        let limiter = RateLimiter::new();
        let policy = RateLimitPolicy {
            max_failures: 3,
            window: Duration::seconds(60),
        };
        let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap();
        let key = login_limiter_key(OrgId::new(1), Some("127.0.0.1".parse().unwrap()), "Alice");
        for _ in 0..3 {
            assert!(limiter.check(&key, t0, policy).is_ok());
            limiter.record_failure(&key, t0, policy);
        }
        let retry = limiter.check(&key, t0, policy).unwrap_err();
        assert_eq!(retry, 60);
        // Sau cửa sổ trở lại bình thường.
        let t1 = t0 + Duration::seconds(61);
        assert!(limiter.check(&key, t1, policy).is_ok());
        // Reset thủ công cũng mở khóa.
        limiter.reset(&key);
        assert!(limiter.check(&key, t0, policy).is_ok());
    }

    #[test]
    fn bearer_parser() {
        assert_eq!(parse_bearer("Bearer abc123"), Some("abc123"));
        assert_eq!(parse_bearer("bearer   abc123  "), Some("abc123"));
        assert_eq!(parse_bearer("Basic abc"), None);
        assert_eq!(parse_bearer("Bearer "), None);
    }
}
