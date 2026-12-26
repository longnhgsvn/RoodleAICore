//! Thông báo in-app (`roodle_notification`).
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! - Cột đã có từ migration 0001: `kind`, `payload` (JSON object), `read_at`;
//!   index `(org_id, user_id, created_at DESC)` và partial index chưa đọc.
//! - Mọi truy vấn đọc/đánh dấu đều lọc `org_id` + `user_id` ⇒ user không đọc
//!   hay đánh dấu được thông báo của người khác hoặc org khác.
//! - Service sở hữu transaction/validate; `mark_read` idempotent.

use chrono::{DateTime, Utc};
use roodle_core::{AppError, DomainError, InfraError, OrgId, RequestContext, UserId};
use serde_json::Value;
use sqlx::{FromRow, PgPool};

/// Độ dài tối đa của `kind` (khớp CHECK `^[a-z][a-z0-9_.-]{0,63}$`).
pub const MAX_KIND_LEN: usize = 64;
/// Số thông báo tối đa trả về trong một lần liệt kê.
pub const MAX_NOTIFICATION_LIMIT: i64 = 100;

/// Một thông báo in-app đã lưu trong `roodle_notification`.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Notification {
    /// Khoá thông báo.
    pub id: i64,
    /// Tổ chức sở hữu.
    pub org_id: i64,
    /// Người nhận.
    pub user_id: i64,
    /// Mã loại thông báo, ví dụ `course.announcement`.
    pub kind: String,
    /// Dữ liệu kèm theo (luôn là JSON object).
    pub payload: Value,
    /// Thời điểm đánh dấu đã đọc.
    pub read_at: Option<DateTime<Utc>>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
}

impl Notification {
    /// Thông báo đã đọc chưa.
    pub fn is_read(&self) -> bool {
        self.read_at.is_some()
    }
}

/// Dữ liệu tạo thông báo mới.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNotification {
    /// Người nhận (phải thuộc org).
    pub user_id: UserId,
    /// Mã loại thông báo.
    pub kind: String,
    /// Payload JSON object.
    pub payload: Value,
}

/// Bộ lọc liệt kê thông báo của một người dùng.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationFilter {
    /// Chỉ lấy thông báo chưa đọc.
    pub unread_only: bool,
    /// Giới hạn số dòng (1..=100).
    pub limit: i64,
}

impl Default for NotificationFilter {
    fn default() -> Self {
        Self {
            unread_only: false,
            limit: 50,
        }
    }
}

/// Kiểm tra `kind` khớp CHECK trong DB.
pub fn validate_kind(kind: &str) -> Result<(), DomainError> {
    let bytes = kind.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_KIND_LEN {
        return Err(DomainError::invalid_value("kind", kind));
    }
    let first_ok = bytes[0].is_ascii_lowercase();
    let rest_ok = bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'));
    if first_ok && rest_ok {
        Ok(())
    } else {
        Err(DomainError::invalid_value("kind", kind))
    }
}

/// Kiểm tra payload là JSON object (khớp CHECK `jsonb_typeof(payload) = 'object'`).
pub fn validate_payload(payload: &Value) -> Result<(), DomainError> {
    if payload.is_object() {
        Ok(())
    } else {
        Err(DomainError::invalid_value("payload", payload.to_string()))
    }
}

/// Service thông báo in-app.
#[derive(Debug, Clone)]
pub struct NotificationService {
    pool: PgPool,
}

impl NotificationService {
    /// Tạo service từ pool.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Pool nội bộ (dùng cho test/route không cần driver).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Tạo thông báo cho một người dùng trong org.
    ///
    /// Trả `404` nếu người nhận không tồn tại (hoặc đã xoá) trong org.
    pub async fn create(
        &self,
        org_id: OrgId,
        input: NewNotification,
    ) -> Result<Notification, AppError> {
        validate_kind(&input.kind).map_err(AppError::from)?;
        validate_payload(&input.payload).map_err(AppError::from)?;

        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null)",
        )
        .bind(org_id.get())
        .bind(input.user_id.get())
        .fetch_one(&self.pool)
        .await
        .map_err(|error| db_err("notification.check_user", error))?;
        if !exists {
            return Err(AppError::NotFound);
        }

        let row = sqlx::query_as::<_, Notification>(
            "insert into roodle_notification (org_id, user_id, kind, payload) \
             values ($1, $2, $3, $4) \
             returning id, org_id, user_id, kind, payload, read_at, created_at",
        )
        .bind(org_id.get())
        .bind(input.user_id.get())
        .bind(&input.kind)
        .bind(&input.payload)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| db_err("notification.create", error))?;
        Ok(row)
    }

    /// Liệt kê thông báo của chính `user_id` trong org, mới nhất trước.
    pub async fn list_for_user(
        &self,
        org_id: OrgId,
        user_id: UserId,
        filter: NotificationFilter,
    ) -> Result<Vec<Notification>, AppError> {
        let limit = clamp_limit(filter.limit);
        let rows = sqlx::query_as::<_, Notification>(
            "select id, org_id, user_id, kind, payload, read_at, created_at \
             from roodle_notification \
             where org_id = $1 and user_id = $2 \
               and ($3::bool = false or read_at is null) \
             order by created_at desc, id desc \
             limit $4",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .bind(filter.unread_only)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| db_err("notification.list", error))?;
        Ok(rows)
    }

    /// Đếm số thông báo chưa đọc của người dùng.
    pub async fn unread_count(&self, org_id: OrgId, user_id: UserId) -> Result<i64, AppError> {
        let count: i64 = sqlx::query_scalar(
            "select count(*) from roodle_notification \
             where org_id = $1 and user_id = $2 and read_at is null",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .fetch_one(&self.pool)
        .await
        .map_err(|error| db_err("notification.unread_count", error))?;
        Ok(count)
    }

    /// Lấy một thông báo của chính người dùng; `404` nếu không có/không thuộc.
    pub async fn get_for_user(
        &self,
        org_id: OrgId,
        user_id: UserId,
        notification_id: i64,
    ) -> Result<Notification, AppError> {
        let row = sqlx::query_as::<_, Notification>(
            "select id, org_id, user_id, kind, payload, read_at, created_at \
             from roodle_notification \
             where org_id = $1 and user_id = $2 and id = $3",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .bind(notification_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| db_err("notification.get", error))?;
        row.ok_or(AppError::NotFound)
    }

    /// Đánh dấu đã đọc một thông báo của chính người dùng (idempotent: giữ
    /// `read_at` cũ nếu đã đọc). `404` nếu thông báo không thuộc người dùng/org.
    pub async fn mark_read(
        &self,
        org_id: OrgId,
        user_id: UserId,
        notification_id: i64,
    ) -> Result<Notification, AppError> {
        let row = sqlx::query_as::<_, Notification>(
            "update roodle_notification \
             set read_at = coalesce(read_at, now()) \
             where org_id = $1 and user_id = $2 and id = $3 \
             returning id, org_id, user_id, kind, payload, read_at, created_at",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .bind(notification_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| db_err("notification.mark_read", error))?;
        row.ok_or(AppError::NotFound)
    }

    /// Đánh dấu tất cả thông báo chưa đọc của người dùng; trả số dòng đổi.
    pub async fn mark_all_read(&self, org_id: OrgId, user_id: UserId) -> Result<u64, AppError> {
        let result = sqlx::query(
            "update roodle_notification set read_at = now() \
             where org_id = $1 and user_id = $2 and read_at is null",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .execute(&self.pool)
        .await
        .map_err(|error| db_err("notification.mark_all_read", error))?;
        Ok(result.rows_affected())
    }

    /// Người dùng chỉ được thao tác thông báo của chính mình ⇒ trả actor từ
    /// `RequestContext` (401 nếu ẩn danh). Dùng ở tầng route để thống nhất.
    pub fn actor_of(ctx: &RequestContext) -> Result<UserId, AppError> {
        ctx.require_actor().map_err(AppError::from)
    }
}

fn clamp_limit(limit: i64) -> i64 {
    if limit <= 0 {
        NotificationFilter::default().limit
    } else {
        limit.min(MAX_NOTIFICATION_LIMIT)
    }
}

fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}
