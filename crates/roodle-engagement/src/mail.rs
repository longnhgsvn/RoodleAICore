//! Cổng gửi mail (`Mailer`) + hàng đợi `roodle_mail_message` + nhật ký
//! `roodle_mail_log`.
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! ## Port thay vì gắn cứng SMTP
//!
//! [`Mailer`] là trait port (ADR 0001: port cho thành phần có nhiều
//! implementation thật). Ở lab/test dùng [`LogMailer`] (không mạng, ghi bản
//! tóm tắt đã lược secret). Production có thể thêm adapter SMTP/SES ở crate
//! khác mà không sửa domain.
//!
//! ## Không lộ secret
//!
//! - `roodle_mail_log` **không lưu body** và **không lưu địa chỉ đầy đủ**: chỉ
//!   lưu domain người nhận ([`redact_email`]), subject, kind, provider, outcome,
//!   `error` đã lược qua [`sanitize_error`].
//! - [`LogMailer`] chỉ giữ bản tóm tắt `(to_domain, subject, kind, body_bytes)`
//!   và log qua `tracing` các trường đã lược; không bao giờ log body hay mật
//!   khẩu SMTP.
//! - [`redact_sensitive`] che giá trị sau các khoá nhạy cảm (`password=`,
//!   `token=`, `secret=`, `authorization:`, `bearer ...`, userinfo trong URL).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, Lang};
use roodle_core::{AppError, DomainError, InfraError, OrgId, UserId};
use serde::Serialize;
use sqlx::{FromRow, PgConnection, PgPool};

/// Provider name của [`LogMailer`].
pub const MAIL_PROVIDER_LOG: &str = "log";

const MAX_ERROR_CHARS: usize = 300;

/// Trạng thái `roodle_mail_message.status` (khớp CHECK 0011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailStatus {
    Queued,
    Sending,
    Sent,
    Failed,
    Dead,
}

impl MailStatus {
    /// Text lưu DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Dead => "dead",
        }
    }
}

/// Lỗi của cổng mail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailError {
    /// Provider từ chối (địa chỉ không hợp lệ, bị chặn...).
    #[error("mail provider rejected send: {0}")]
    Rejected(String),
    /// Lỗi tạm thời của provider (mạng, 5xx).
    #[error("mail provider error: {0}")]
    Provider(String),
    /// Cấu hình thiếu/sai (không chứa secret, chỉ mô tả thiếu trường nào).
    #[error("invalid mail configuration: {0}")]
    Config(String),
}

/// Mail cần gửi qua port (dữ liệu đã đủ để adapter gửi).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundMail {
    /// Tổ chức gửi.
    pub org_id: i64,
    /// Địa chỉ người nhận.
    pub to_email: String,
    /// Tiêu đề.
    pub subject: String,
    /// Nội dung text.
    pub body: String,
    /// Loại mail.
    pub kind: String,
}

/// Biên nhận từ provider sau khi nhận mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailReceipt {
    /// Tên provider (vd `log`).
    pub provider: String,
    /// Mã message của provider nếu có.
    pub message_id: Option<String>,
    /// Thời điểm provider nhận.
    pub accepted_at: DateTime<Utc>,
}

/// Cổng gửi mail (port).
#[async_trait]
pub trait Mailer: Send + Sync {
    /// Tên provider ổn định để ghi log.
    fn provider(&self) -> &'static str;
    /// Gửi một mail; lỗi trả [`MailError`] (không chứa secret).
    async fn send(&self, mail: &OutboundMail) -> Result<MailReceipt, MailError>;
}

/// Bản tóm tắt mail đã "gửi" bởi [`LogMailer`] (không chứa body/thư đầy đủ).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoggedMail {
    /// Domain người nhận (đã cắt phần local).
    pub to_domain: String,
    /// Tiêu đề.
    pub subject: String,
    /// Loại mail.
    pub kind: String,
    /// Độ dài body (byte).
    pub body_bytes: usize,
    /// Thời điểm gửi.
    pub at: DateTime<Utc>,
}

/// Implementation log/test của [`Mailer`]: không gửi mạng, ghi bản tóm tắt
/// đã lược secret vào bộ nhớ + `tracing`.
#[derive(Debug, Clone, Default)]
pub struct LogMailer {
    sent: Arc<Mutex<Vec<LoggedMail>>>,
}

impl LogMailer {
    /// Tạo log mailer rỗng.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bản sao các mail đã "gửi".
    pub fn sent(&self) -> Vec<LoggedMail> {
        self.sent
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Số mail đã "gửi".
    pub fn sent_count(&self) -> usize {
        self.sent.lock().map(|guard| guard.len()).unwrap_or(0)
    }
}

#[async_trait]
impl Mailer for LogMailer {
    fn provider(&self) -> &'static str {
        MAIL_PROVIDER_LOG
    }

    async fn send(&self, mail: &OutboundMail) -> Result<MailReceipt, MailError> {
        let to_domain = redact_email(&mail.to_email);
        if to_domain == "invalid" {
            return Err(MailError::Rejected(
                tr(Lang::En, "engagement.invalid_recipient_address").to_string(),
            ));
        }
        let summary = LoggedMail {
            to_domain: to_domain.clone(),
            subject: redact_sensitive(&mail.subject),
            kind: mail.kind.clone(),
            body_bytes: mail.body.len(),
            at: Utc::now(),
        };
        tracing::info!(
            provider = MAIL_PROVIDER_LOG,
            to_domain = %summary.to_domain,
            subject = %summary.subject,
            kind = %summary.kind,
            body_bytes = summary.body_bytes,
            "{}", tr(Lang::En, "engagement.mail_log_secrets_redacted_body_not_logged")
        );
        if let Ok(mut guard) = self.sent.lock() {
            guard.push(summary);
        }
        Ok(MailReceipt {
            provider: MAIL_PROVIDER_LOG.to_string(),
            message_id: None,
            accepted_at: Utc::now(),
        })
    }
}

/// Hàng đợi mail `roodle_mail_message`.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct MailMessage {
    pub id: i64,
    pub org_id: i64,
    pub user_id: Option<i64>,
    pub to_email: String,
    pub subject: String,
    pub body: String,
    pub kind: String,
    pub status: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub locked_at: Option<DateTime<Utc>>,
    pub locked_by: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub idempotency_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Dữ liệu đưa mail vào hàng đợi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMail {
    /// Tổ chức gửi.
    pub org_id: OrgId,
    /// Người nhận (nếu là user trong org).
    pub user_id: Option<UserId>,
    /// Địa chỉ nhận.
    pub to_email: String,
    /// Tiêu đề.
    pub subject: String,
    /// Body text.
    pub body: String,
    /// Loại mail (khớp `^[a-z][a-z0-9_.-]{0,63}$`).
    pub kind: String,
    /// Số lần thử tối đa.
    pub max_attempts: i32,
    /// Khoá idempotent theo org (tuỳ chọn).
    pub idempotency_key: Option<String>,
}

impl NewMail {
    /// Mail tối giản với `max_attempts = 3`, `kind = "generic"`.
    pub fn new(
        org_id: OrgId,
        to_email: impl Into<String>,
        subject: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            org_id,
            user_id: None,
            to_email: to_email.into(),
            subject: subject.into(),
            body: body.into(),
            kind: "generic".to_string(),
            max_attempts: 3,
            idempotency_key: None,
        }
    }
}

/// Bản ghi nhật ký gửi mail (không chứa secret/body).
#[derive(Debug, Clone, PartialEq, Eq, FromRow, Serialize)]
pub struct MailLogEntry {
    pub id: i64,
    pub org_id: i64,
    pub mail_id: Option<i64>,
    pub kind: String,
    pub to_domain: String,
    pub subject: String,
    pub provider: String,
    pub outcome: String,
    pub error: Option<String>,
    pub duration_ms: Option<i32>,
    pub created_at: DateTime<Utc>,
}

/// Kết quả một lần gửi mail từ hàng đợi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailDelivery {
    /// Gửi thành công.
    Sent(MailMessage),
    /// Gửi lỗi nhưng còn lượt (đã hẹn lại).
    Retry(MailMessage),
    /// Hết lượt -> dead-letter.
    Dead(MailMessage),
    /// Không claim được (đã gửi/không còn trong hàng đợi).
    Skipped,
}

/// Thống kê một batch xử lý hàng đợi mail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailBatchReport {
    pub sent: usize,
    pub retry: usize,
    pub dead: usize,
}

/// Backoff giây cho mail retry: 30s * 2^(attempts-1), tối đa 3600s.
pub fn backoff_seconds(attempts: i32) -> i64 {
    let exponent = (attempts.max(1) - 1).min(7) as u32;
    (30i64.saturating_mul(1i64 << exponent)).min(3600)
}

/// Lấy domain người nhận (cắt phần local). Trả `"invalid"` nếu không hợp lệ.
pub fn redact_email(email: &str) -> String {
    let trimmed = email.trim();
    match trimmed.rsplit_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.is_empty() => {
            domain.to_ascii_lowercase()
        }
        _ => "invalid".to_string(),
    }
}

/// Che giá trị sau các khoá nhạy cảm và userinfo trong URL.
pub fn redact_sensitive(input: &str) -> String {
    let masked_url = mask_url_userinfo(input);
    let lower = masked_url.to_ascii_lowercase();
    const MARKERS: [&str; 8] = [
        "password=",
        "passwd=",
        "secret=",
        "token=",
        "api_key=",
        "apikey=",
        "authorization:",
        "bearer ",
    ];
    let bytes = masked_url.as_bytes();
    let mut out = String::with_capacity(masked_url.len());
    let mut cursor = 0usize;
    while cursor < masked_url.len() {
        let mut best: Option<usize> = None;
        for marker in MARKERS {
            if let Some(rel) = lower[cursor..].find(marker) {
                let pos = cursor + rel;
                if best.is_none_or(|b| pos < b) {
                    best = Some(pos);
                }
            }
        }
        let Some(marker_start) = best else {
            out.push_str(&masked_url[cursor..]);
            break;
        };
        // Tìm vị trí bắt đầu giá trị = sau dấu '=' / ':' / khoảng trắng của marker.
        let mut value_start = marker_start;
        while value_start < bytes.len() && bytes[value_start] != b'=' && bytes[value_start] != b':'
        {
            value_start += 1;
        }
        if value_start < bytes.len() {
            value_start += 1;
        }
        if value_start > masked_url.len() {
            out.push_str(&masked_url[cursor..]);
            break;
        }
        while value_start < bytes.len() && bytes[value_start] == b' ' {
            value_start += 1;
        }
        out.push_str(&masked_url[cursor..value_start]);
        if value_start >= bytes.len() {
            out.push_str("***");
            break;
        }
        let mut value_end = value_start;
        while value_end < bytes.len()
            && !matches!(
                bytes[value_end],
                b' ' | b'&' | b';' | b',' | b'\n' | b'\t' | b'"' | b'\'' | b')'
            )
        {
            value_end += 1;
        }
        if value_end == value_start {
            out.push_str(&masked_url[value_start..]);
            break;
        }
        // "Authorization: Bearer <token>" -> che ca scheme va token.
        let word = masked_url[value_start..value_end].to_ascii_lowercase();
        if word == "bearer" || word == "basic" {
            let mut next = value_end;
            while next < bytes.len() && bytes[next] == b' ' {
                next += 1;
            }
            let mut next_end = next;
            while next_end < bytes.len()
                && !matches!(
                    bytes[next_end],
                    b' ' | b'&' | b';' | b',' | b'\n' | b'\t' | b'"' | b'\'' | b')'
                )
            {
                next_end += 1;
            }
            if next_end > next {
                value_end = next_end;
            }
        }
        out.push_str("***");
        cursor = value_end;
    }
    out
}

fn mask_url_userinfo(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some(scheme_pos) = rest.find("://") else {
            result.push_str(rest);
            break;
        };
        let after_scheme = scheme_pos + 3;
        let authority_end = rest[after_scheme..]
            .find(['/', ' ', '\n', '\t', '"', '\''])
            .map(|rel| after_scheme + rel)
            .unwrap_or(rest.len());
        let authority = &rest[after_scheme..authority_end];
        match authority.rfind('@') {
            Some(at_pos) => {
                result.push_str(&rest[..after_scheme]);
                result.push_str("***@");
                result.push_str(&rest[after_scheme + at_pos + 1..authority_end]);
                rest = &rest[authority_end..];
                // Nếu không còn gì sau authority thì vòng lặp kết thúc.
                if rest.is_empty() {
                    break;
                }
            }
            None => {
                result.push_str(&rest[..authority_end]);
                rest = &rest[authority_end..];
                if rest.is_empty() {
                    break;
                }
            }
        }
    }
    result
}

/// Làm sạch thông điệp lỗi trước khi ghi DB/log: lược secret + cắt ngắn.
pub fn sanitize_error(raw: &str) -> String {
    let redacted = redact_sensitive(raw);
    let trimmed: String = redacted.trim().chars().take(MAX_ERROR_CHARS).collect();
    if trimmed.is_empty() {
        tr(Lang::En, "engagement.unknown_error").to_string()
    } else {
        trimmed
    }
}

fn validate_new_mail(mail: &NewMail) -> Result<(), DomainError> {
    let to = mail.to_email.trim();
    if !to.contains('@') || to.starts_with('@') || to.ends_with('@') {
        return Err(DomainError::invalid_value("to_email", &mail.to_email));
    }
    if mail.subject.trim().is_empty() {
        return Err(DomainError::invalid_value(
            "subject",
            tr(Lang::En, "common.empty"),
        ));
    }
    crate::notification::validate_kind(&mail.kind)?;
    if mail.max_attempts <= 0 {
        return Err(DomainError::invalid_value(
            "max_attempts",
            mail.max_attempts.to_string(),
        ));
    }
    if let Some(key) = &mail.idempotency_key {
        if key.trim().is_empty() || key.chars().count() > 128 {
            return Err(DomainError::invalid_value("idempotency_key", key));
        }
    }
    Ok(())
}

const MAIL_COLUMNS: &str = "id, org_id, user_id, to_email, subject, body, kind, status, \
    attempts, max_attempts, next_attempt_at, locked_at, locked_by, sent_at, last_error, \
    idempotency_key, created_at, updated_at";

/// Đưa mail vào hàng đợi trong transaction đã mở (idempotent theo
/// `(org_id, idempotency_key)` nếu có khoá).
pub async fn enqueue_mail_tx(
    conn: &mut PgConnection,
    mail: &NewMail,
) -> Result<MailMessage, AppError> {
    validate_new_mail(mail).map_err(AppError::from)?;
    let insert_sql = format!(
        "insert into roodle_mail_message \
           (org_id, user_id, to_email, subject, body, kind, max_attempts, idempotency_key) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) \
         on conflict (org_id, idempotency_key) do nothing \
         returning {MAIL_COLUMNS}"
    );
    let inserted = sqlx::query_as::<_, MailMessage>(&insert_sql)
        .bind(mail.org_id.get())
        .bind(mail.user_id.map(|id| id.get()))
        .bind(mail.to_email.trim())
        .bind(mail.subject.trim())
        .bind(&mail.body)
        .bind(&mail.kind)
        .bind(mail.max_attempts)
        .bind(mail.idempotency_key.as_deref())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| db_err("mail.enqueue", error))?;
    if let Some(row) = inserted {
        return Ok(row);
    }
    let key = mail.idempotency_key.as_deref().unwrap_or("");
    let existing = sqlx::query_as::<_, MailMessage>(&format!(
        "select {MAIL_COLUMNS} from roodle_mail_message \
         where org_id = $1 and idempotency_key = $2"
    ))
    .bind(mail.org_id.get())
    .bind(key)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| db_err("mail.enqueue_existing", error))?;
    Ok(existing)
}

/// Đưa mail vào hàng đợi (transaction riêng cho một câu insert).
pub async fn enqueue_mail(pool: &PgPool, mail: &NewMail) -> Result<MailMessage, AppError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| AppError::from(InfraError::database("mail.begin", error.to_string())))?;
    let row = enqueue_mail_tx(&mut tx, mail).await?;
    tx.commit()
        .await
        .map_err(|error| AppError::from(InfraError::database("mail.commit", error.to_string())))?;
    Ok(row)
}

/// Claim mail kế tiếp (`FOR UPDATE SKIP LOCKED`), đánh dấu `sending`,
/// `attempts + 1`, commit ngay để không giữ transaction trong lúc gửi.
async fn claim_next_mail(pool: &PgPool, worker_id: &str) -> Result<Option<MailMessage>, AppError> {
    let mut tx = pool.begin().await.map_err(|error| {
        AppError::from(InfraError::database("mail.claim_begin", error.to_string()))
    })?;
    let row = sqlx::query_as::<_, MailMessage>(&format!(
        "with candidate as ( \
            select id from roodle_mail_message \
            where status in ('queued', 'failed') \
              and next_attempt_at <= now() \
              and attempts < max_attempts \
            order by next_attempt_at asc, id asc \
            for update skip locked \
            limit 1 \
         ) \
         update roodle_mail_message m \
         set status = 'sending', attempts = m.attempts + 1, \
             locked_at = now(), locked_by = $1, updated_at = now() \
         from candidate c \
         where m.id = c.id \
         returning m.{MAIL_COLUMNS_COLON}"
    ))
    .bind(worker_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| db_err("mail.claim", error))?;
    tx.commit().await.map_err(|error| {
        AppError::from(InfraError::database("mail.claim_commit", error.to_string()))
    })?;
    Ok(row)
}

const MAIL_COLUMNS_COLON: &str = "id, m.org_id, m.user_id, m.to_email, m.subject, m.body, m.kind, \
    m.status, m.attempts, m.max_attempts, m.next_attempt_at, m.locked_at, m.locked_by, \
    m.sent_at, m.last_error, m.idempotency_key, m.created_at, m.updated_at";

async fn claim_mail_by_id(
    pool: &PgPool,
    mail_id: i64,
    worker_id: &str,
) -> Result<Option<MailMessage>, AppError> {
    let mut tx = pool.begin().await.map_err(|error| {
        AppError::from(InfraError::database(
            "mail.claim_id_begin",
            error.to_string(),
        ))
    })?;
    let row = sqlx::query_as::<_, MailMessage>(&format!(
        "update roodle_mail_message m \
         set status = 'sending', attempts = m.attempts + 1, \
             locked_at = now(), locked_by = $1, updated_at = now() \
         where m.id = $2 and m.status in ('queued', 'failed') and m.attempts < m.max_attempts \
         returning m.{MAIL_COLUMNS_COLON}"
    ))
    .bind(worker_id)
    .bind(mail_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| db_err("mail.claim_id", error))?;
    tx.commit().await.map_err(|error| {
        AppError::from(InfraError::database(
            "mail.claim_id_commit",
            error.to_string(),
        ))
    })?;
    Ok(row)
}

async fn finish_sent(
    pool: &PgPool,
    mail: &MailMessage,
    receipt: &MailReceipt,
    duration_ms: i32,
) -> Result<MailMessage, AppError> {
    let mut tx = pool.begin().await.map_err(|error| {
        AppError::from(InfraError::database("mail.sent_begin", error.to_string()))
    })?;
    let row = sqlx::query_as::<_, MailMessage>(&format!(
        "update roodle_mail_message \
         set status = 'sent', sent_at = now(), last_error = null, \
             locked_at = null, locked_by = null, updated_at = now() \
         where id = $1 and status = 'sending' \
         returning {MAIL_COLUMNS}"
    ))
    .bind(mail.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| db_err("mail.sent_update", error))?;
    let Some(row) = row else {
        tx.rollback().await.ok();
        return Ok(mail.clone());
    };
    insert_mail_log_tx(
        &mut tx,
        mail,
        &receipt.provider,
        "sent",
        None,
        Some(duration_ms),
    )
    .await?;
    tx.commit().await.map_err(|error| {
        AppError::from(InfraError::database("mail.sent_commit", error.to_string()))
    })?;
    Ok(row)
}

async fn finish_failed(
    pool: &PgPool,
    mail: &MailMessage,
    provider: &str,
    error_text: &str,
    duration_ms: i32,
) -> Result<MailDelivery, AppError> {
    let sanitized = sanitize_error(error_text);
    let exhausted = mail.attempts >= mail.max_attempts;
    let new_status = if exhausted {
        MailStatus::Dead
    } else {
        MailStatus::Failed
    };
    let backoff = backoff_seconds(mail.attempts);
    let mut tx = pool.begin().await.map_err(|error| {
        AppError::from(InfraError::database("mail.failed_begin", error.to_string()))
    })?;
    let row = sqlx::query_as::<_, MailMessage>(&format!(
        "update roodle_mail_message \
         set status = $2, last_error = $3, \
             next_attempt_at = now() + make_interval(secs => $4), \
             locked_at = null, locked_by = null, updated_at = now() \
         where id = $1 and status = 'sending' \
         returning {MAIL_COLUMNS}"
    ))
    .bind(mail.id)
    .bind(new_status.as_str())
    .bind(&sanitized)
    .bind(backoff as f64)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| db_err("mail.failed_update", error))?;
    let Some(row) = row else {
        tx.rollback().await.ok();
        return Ok(MailDelivery::Skipped);
    };
    insert_mail_log_tx(
        &mut tx,
        mail,
        provider,
        "failed",
        Some(&sanitized),
        Some(duration_ms),
    )
    .await?;
    tx.commit().await.map_err(|error| {
        AppError::from(InfraError::database(
            "mail.failed_commit",
            error.to_string(),
        ))
    })?;
    if exhausted {
        Ok(MailDelivery::Dead(row))
    } else {
        Ok(MailDelivery::Retry(row))
    }
}

async fn insert_mail_log_tx(
    conn: &mut PgConnection,
    mail: &MailMessage,
    provider: &str,
    outcome: &str,
    error: Option<&str>,
    duration_ms: Option<i32>,
) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_mail_log \
           (org_id, mail_id, kind, to_domain, subject, provider, outcome, error, duration_ms) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(mail.org_id)
    .bind(mail.id)
    .bind(&mail.kind)
    .bind(redact_email(&mail.to_email))
    .bind(redact_sensitive(&mail.subject))
    .bind(provider)
    .bind(outcome)
    .bind(error)
    .bind(duration_ms)
    .execute(&mut *conn)
    .await
    .map_err(|error| db_err("mail.log_insert", error))?;
    Ok(())
}

async fn send_claimed<M: Mailer + ?Sized>(
    pool: &PgPool,
    mailer: &M,
    mail: MailMessage,
) -> Result<MailDelivery, AppError> {
    let outbound = OutboundMail {
        org_id: mail.org_id,
        to_email: mail.to_email.clone(),
        subject: mail.subject.clone(),
        body: mail.body.clone(),
        kind: mail.kind.clone(),
    };
    let started = Instant::now();
    match mailer.send(&outbound).await {
        Ok(receipt) => {
            let duration_ms = started.elapsed().as_millis().min(i32::MAX as u128) as i32;
            let row = finish_sent(pool, &mail, &receipt, duration_ms).await?;
            Ok(MailDelivery::Sent(row))
        }
        Err(error) => {
            let duration_ms = started.elapsed().as_millis().min(i32::MAX as u128) as i32;
            finish_failed(
                pool,
                &mail,
                mailer.provider(),
                &error.to_string(),
                duration_ms,
            )
            .await
        }
    }
}

/// Gửi một mail cụ thể theo `mail_id` (dùng cho job `mail.send`).
///
/// Claim `FOR UPDATE` mail còn `queued`/`failed` (và còn lượt), gửi qua port,
/// cập nhật trạng thái + ghi `roodle_mail_log` (không secret).
pub async fn deliver_mail_by_id<M: Mailer + ?Sized>(
    pool: &PgPool,
    mailer: &M,
    mail_id: i64,
    worker_id: &str,
) -> Result<MailDelivery, AppError> {
    let Some(mail) = claim_mail_by_id(pool, mail_id, worker_id).await? else {
        return Ok(MailDelivery::Skipped);
    };
    send_claimed(pool, mailer, mail).await
}

/// Xử lý tối đa `limit` mail trong hàng đợi (dùng cho job `mail.queue.process`).
pub async fn process_queue_batch<M: Mailer + ?Sized>(
    pool: &PgPool,
    mailer: &M,
    worker_id: &str,
    limit: usize,
) -> Result<MailBatchReport, AppError> {
    let mut report = MailBatchReport::default();
    for _ in 0..limit {
        let Some(mail) = claim_next_mail(pool, worker_id).await? else {
            break;
        };
        match send_claimed(pool, mailer, mail).await? {
            MailDelivery::Sent(_) => report.sent += 1,
            MailDelivery::Retry(_) => report.retry += 1,
            MailDelivery::Dead(_) => report.dead += 1,
            MailDelivery::Skipped => {}
        }
    }
    Ok(report)
}

/// Liệt kê nhật ký gửi mail của org (mới nhất trước, tối đa 200 dòng).
pub async fn list_mail_log(
    pool: &PgPool,
    org_id: OrgId,
    limit: i64,
) -> Result<Vec<MailLogEntry>, AppError> {
    let limit = if limit <= 0 { 50 } else { limit.min(200) };
    let rows = sqlx::query_as::<_, MailLogEntry>(
        "select id, org_id, mail_id, kind, to_domain, subject, provider, outcome, error, \
                duration_ms, created_at \
         from roodle_mail_log \
         where org_id = $1 \
         order by created_at desc, id desc \
         limit $2",
    )
    .bind(org_id.get())
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(|error| db_err("mail.log_list", error))?;
    Ok(rows)
}

fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}
