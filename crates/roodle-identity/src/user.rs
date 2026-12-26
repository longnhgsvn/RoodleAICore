//! Service CRUD người dùng (roadmap `identity-service-api`, P3 order 27).
//!
//! - Validate thuần (username/email/display_name/locale/timezone/password)
//!   trước khi chạm DB.
//! - Hash mật khẩu bằng Argon2id qua [`crate::auth::hash_password`]; DB chỉ
//!   lưu `password_hash`, record trả về chỉ có cờ `has_password`.
//! - Authorize trong service bằng RBAC: đọc cần `user.read@site`, ghi cần
//!   `user.manage@site` (thiếu quyền 403, ẩn danh 401).
//! - Mọi truy vấn lọc `org_id = ctx.org_id`; user org khác trả `404`.
//! - Disable thu hồi session + API token trong cùng transaction để có hiệu lực
//!   ngay (lớp auth cũng kiểm `status = 'active'` khi xác thực).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, DomainError, OrgId, Pagination, RequestContext, SystemClock,
    UserId,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::auth::hash_password;
use crate::db::{db_err, map_db_error};
use crate::rbac::{RbacService, Target};
use crate::validate::{
    validate_display_name, validate_email, validate_locale, validate_password, validate_timezone,
    validate_username,
};

/// Trạng thái người dùng (`roodle_user.status`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserStatus {
    /// Đã tạo, chờ kích hoạt.
    Pending,
    /// Đang hoạt động.
    Active,
    /// Tạm khóa.
    Suspended,
    /// Đã khóa.
    Disabled,
}

impl UserStatus {
    /// Mã lưu DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Disabled => "disabled",
        }
    }

    /// Parse mã trạng thái.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "pending" => Ok(Self::Pending),
            "active" => Ok(Self::Active),
            "suspended" => Ok(Self::Suspended),
            "disabled" => Ok(Self::Disabled),
            other => Err(DomainError::invalid_value("status", other)),
        }
    }
}

impl std::fmt::Display for UserStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Bản ghi người dùng trả cho service/route (không bao giờ chứa `password_hash`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRecord {
    /// `roodle_user.id`.
    pub id: UserId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Tên đăng nhập duy nhất trong org.
    pub username: String,
    /// Email đã chuẩn hóa chữ thường.
    pub email: String,
    /// Có mật khẩu đặt cục bộ hay không (false nếu chỉ SSO).
    pub has_password: bool,
    /// Tên hiển thị.
    pub display_name: String,
    /// Mã ngôn ngữ.
    pub locale: String,
    /// Múi giờ.
    pub timezone: String,
    /// Trạng thái tài khoản.
    pub status: UserStatus,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật gần nhất.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo người dùng.
#[derive(Clone, Debug)]
pub struct CreateUserInput {
    /// Tên đăng nhập.
    pub username: String,
    /// Email.
    pub email: String,
    /// Mật khẩu thô (tùy chọn cho SSO); nếu có sẽ hash Argon2id.
    pub password: Option<String>,
    /// Tên hiển thị.
    pub display_name: String,
    /// Locale (mặc định `vi`).
    pub locale: Option<String>,
    /// Múi giờ (mặc định `UTC`).
    pub timezone: Option<String>,
    /// Trạng thái ban đầu (mặc định `active`).
    pub status: Option<UserStatus>,
}

/// Input sửa người dùng (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default)]
pub struct UpdateUserInput {
    /// Email mới.
    pub email: Option<String>,
    /// Tên hiển thị mới.
    pub display_name: Option<String>,
    /// Locale mới.
    pub locale: Option<String>,
    /// Múi giờ mới.
    pub timezone: Option<String>,
    /// Trạng thái mới.
    pub status: Option<UserStatus>,
    /// Mật khẩu mới (sẽ hash lại).
    pub new_password: Option<String>,
}

struct UserServiceInner {
    pool: PgPool,
    rbac: RbacService,
    clock: Arc<dyn Clock>,
}

/// Service người dùng trong một tổ chức.
#[derive(Clone)]
pub struct UserService {
    inner: Arc<UserServiceInner>,
}

impl UserService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        let rbac = RbacService::with_clock(pool.clone(), clock.clone());
        Self {
            inner: Arc::new(UserServiceInner { pool, rbac, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    async fn authorize_site(
        &self,
        ctx: &RequestContext,
        capability: Capability,
    ) -> Result<(), AppError> {
        self.inner
            .rbac
            .authorize(ctx, capability, Target::Site)
            .await
            .map(|_| ())
    }

    /// Tạo người dùng mới. Cần `user.manage@site`; username/email trùng trong
    /// org trả `409 Conflict` (unique index chống race).
    pub async fn create_user(
        &self,
        ctx: &RequestContext,
        input: CreateUserInput,
    ) -> Result<UserRecord, AppError> {
        self.authorize_site(ctx, Capability::UserManage).await?;

        let username = validate_username(&input.username)?;
        let email = validate_email(&input.email)?;
        let display_name = validate_display_name(&input.display_name)?;
        let locale = match input.locale.as_deref() {
            Some(raw) => validate_locale(raw)?,
            None => "vi".to_string(),
        };
        let timezone = match input.timezone.as_deref() {
            Some(raw) => validate_timezone(raw)?,
            None => "UTC".to_string(),
        };
        let status = input.status.unwrap_or(UserStatus::Active);
        let password_hash = match input.password.as_deref() {
            Some(raw) => Some(hash_password(validate_password(raw)?)?),
            None => None,
        };

        let row = sqlx::query(
            "insert into roodle_user \
               (org_id, username, email, password_hash, display_name, locale, timezone, status) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             returning id, org_id, username, email, (password_hash is not null) as has_password, \
                       display_name, locale, timezone, status, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(&username)
        .bind(&email)
        .bind(password_hash.as_deref())
        .bind(&display_name)
        .bind(&locale)
        .bind(&timezone)
        .bind(status.as_str())
        .fetch_one(&self.inner.pool)
        .await
        .map_err(|error| map_db_error("identity.user_create", error))?;

        map_user_row(&row)
    }

    /// Đọc một người dùng trong org hiện tại. Cần `user.read@site`.
    pub async fn get_user(
        &self,
        ctx: &RequestContext,
        user_id: UserId,
    ) -> Result<UserRecord, AppError> {
        self.authorize_site(ctx, Capability::UserRead).await?;

        let row = sqlx::query(
            "select id, org_id, username, email, (password_hash is not null) as has_password, \
                    display_name, locale, timezone, status, created_at, updated_at \
             from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.user_get", error))?;

        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        map_user_row(&row)
    }

    /// Liệt kê người dùng chưa xóa trong org hiện tại. Cần `user.read@site`.
    pub async fn list_users(
        &self,
        ctx: &RequestContext,
        pagination: Pagination,
    ) -> Result<Vec<UserRecord>, AppError> {
        self.authorize_site(ctx, Capability::UserRead).await?;

        let rows = sqlx::query(
            "select id, org_id, username, email, (password_hash is not null) as has_password, \
                    display_name, locale, timezone, status, created_at, updated_at \
             from roodle_user \
             where org_id = $1 and deleted_at is null \
             order by id \
             limit $2 offset $3",
        )
        .bind(ctx.org_id.get())
        .bind(pagination.limit_i64())
        .bind(pagination.offset_i64())
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.user_list", error))?;

        rows.iter().map(map_user_row).collect()
    }

    /// Sửa người dùng (email/display_name/locale/timezone/status/mật khẩu).
    /// Cần `user.manage@site`. Dùng transaction + `for update` để tránh ghi đè
    /// chéo khi hai request sửa cùng lúc.
    pub async fn update_user(
        &self,
        ctx: &RequestContext,
        user_id: UserId,
        input: UpdateUserInput,
    ) -> Result<UserRecord, AppError> {
        self.authorize_site(ctx, Capability::UserManage).await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.user_update_begin", error))?;

        let current = sqlx::query(
            "select email, password_hash, display_name, locale, timezone, status \
             from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null \
             for update",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| db_err("identity.user_update_lock", error))?;
        let Some(current) = current else {
            return Err(AppError::NotFound);
        };

        let email = match input.email.as_deref() {
            Some(raw) => validate_email(raw)?,
            None => current.get::<String, _>("email"),
        };
        let display_name = match input.display_name.as_deref() {
            Some(raw) => validate_display_name(raw)?,
            None => current.get::<String, _>("display_name"),
        };
        let locale = match input.locale.as_deref() {
            Some(raw) => validate_locale(raw)?,
            None => current.get::<String, _>("locale"),
        };
        let timezone = match input.timezone.as_deref() {
            Some(raw) => validate_timezone(raw)?,
            None => current.get::<String, _>("timezone"),
        };
        let status = match input.status {
            Some(status) => status,
            None => UserStatus::parse(&current.get::<String, _>("status"))?,
        };
        let password_hash = match input.new_password.as_deref() {
            Some(raw) => Some(hash_password(validate_password(raw)?)?),
            None => current.get::<Option<String>, _>("password_hash"),
        };

        let row = sqlx::query(
            "update roodle_user \
             set email = $3, display_name = $4, locale = $5, timezone = $6, \
                 status = $7, password_hash = $8 \
             where org_id = $1 and id = $2 and deleted_at is null \
             returning id, org_id, username, email, (password_hash is not null) as has_password, \
                       display_name, locale, timezone, status, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .bind(&email)
        .bind(&display_name)
        .bind(&locale)
        .bind(&timezone)
        .bind(status.as_str())
        .bind(password_hash.as_deref())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.user_update", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.user_update_commit", error))?;

        map_user_row(&row)
    }

    /// Khóa người dùng (`status = 'disabled'`) và thu hồi session + API token
    /// trong cùng transaction. Cần `user.manage@site`. Idempotent.
    pub async fn disable_user(
        &self,
        ctx: &RequestContext,
        user_id: UserId,
    ) -> Result<UserRecord, AppError> {
        self.authorize_site(ctx, Capability::UserManage).await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.user_disable_begin", error))?;

        let row = sqlx::query(
            "update roodle_user \
             set status = 'disabled' \
             where org_id = $1 and id = $2 and deleted_at is null \
             returning id, org_id, username, email, (password_hash is not null) as has_password, \
                       display_name, locale, timezone, status, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.user_disable", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };

        sqlx::query("delete from roodle_session where org_id = $1 and user_id = $2")
            .bind(ctx.org_id.get())
            .bind(user_id.get())
            .execute(&mut *tx)
            .await
            .map_err(|error| db_err("identity.user_disable_sessions", error))?;

        sqlx::query(
            "update roodle_api_token set revoked_at = $3 \
             where org_id = $1 and user_id = $2 and revoked_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .bind(self.inner.clock.now())
        .execute(&mut *tx)
        .await
        .map_err(|error| db_err("identity.user_disable_tokens", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.user_disable_commit", error))?;

        map_user_row(&row)
    }
}

pub(crate) fn map_user_row(row: &sqlx::postgres::PgRow) -> Result<UserRecord, AppError> {
    let status_raw: String = row.get("status");
    let status = UserStatus::parse(&status_raw).map_err(AppError::from)?;
    Ok(UserRecord {
        id: UserId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        username: row.get("username"),
        email: row.get("email"),
        has_password: row.get("has_password"),
        display_name: row.get("display_name"),
        locale: row.get("locale"),
        timezone: row.get("timezone"),
        status,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}
