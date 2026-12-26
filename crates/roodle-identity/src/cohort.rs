//! Service CRUD cohort và thành viên cohort (roadmap `identity-service-api`,
//! P3 order 27; schema `roodle_cohort` + `roodle_cohort_member` ở migration
//! `migrations_core/0003_cohort.sql`).
//!
//! - Capability: đọc cohort/thành viên cần `user.read@site`; tạo/sửa/xóa
//!   cohort và thêm/bớt thành viên cần `user.manage@site` (core chưa có
//!   capability riêng cho cohort; cohort là nhóm người dùng phục vụ ghi danh
//!   hàng loạt và đồng bộ nhóm).
//! - Mọi truy vấn lọc `org_id = ctx.org_id`; cohort hoặc user org khác trả
//!   `404` để không lộ dữ liệu tenant khác.
//! - `name` và `code` (nếu có) không phân biệt hoa thường trong cùng org
//!   (unique index DB), trùng trả `409 Conflict`.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, DomainError, OrgId, Pagination, RequestContext, SystemClock,
    UserId,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::db::{db_err, map_db_error};
use crate::rbac::{RbacService, Target};
use crate::user::{map_user_row, UserRecord};
use crate::validate::{validate_cohort_code, validate_cohort_description, validate_cohort_name};

/// Định danh cohort (`roodle_cohort.id`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct CohortId(i64);

impl CohortId {
    /// Tạo ID không kiểm tra (dữ liệu đã hợp lệ).
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Tạo ID có kiểm tra `raw > 0`.
    pub fn try_new(raw: i64) -> Result<Self, DomainError> {
        if raw > 0 {
            Ok(Self(raw))
        } else {
            Err(DomainError::invalid_value("CohortId", raw.to_string()))
        }
    }

    /// Giá trị thô.
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl From<i64> for CohortId {
    fn from(raw: i64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for CohortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for CohortId {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let raw: i64 = value
            .trim()
            .parse()
            .map_err(|_| DomainError::invalid_value("CohortId", value))?;
        Self::try_new(raw)
    }
}

/// Bản ghi cohort kèm số thành viên hiện tại.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CohortRecord {
    /// `roodle_cohort.id`.
    pub id: CohortId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Tên hiển thị (duy nhất không phân biệt hoa thường trong org).
    pub name: String,
    /// Mã tùy chọn (duy nhất không phân biệt hoa thường trong org nếu có).
    pub code: Option<String>,
    /// Mô tả tùy chọn.
    pub description: Option<String>,
    /// Hiển thị cho người dùng cuối.
    pub visible: bool,
    /// Số thành viên chưa bị xóa.
    pub member_count: i64,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật gần nhất.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo cohort.
#[derive(Clone, Debug)]
pub struct CreateCohortInput {
    /// Tên cohort.
    pub name: String,
    /// Mã tùy chọn.
    pub code: Option<String>,
    /// Mô tả tùy chọn.
    pub description: Option<String>,
    /// Hiển thị (mặc định true).
    pub visible: Option<bool>,
}

/// Input sửa cohort (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default)]
pub struct UpdateCohortInput {
    /// Tên mới.
    pub name: Option<String>,
    /// Mã mới; `Some(None)` để xóa mã, `Some(Some(v))` đặt mã, `None` giữ nguyên.
    pub code: Option<Option<String>>,
    /// Mô tả mới.
    pub description: Option<Option<String>>,
    /// Hiển thị mới.
    pub visible: Option<bool>,
}

struct CohortServiceInner {
    pool: PgPool,
    rbac: RbacService,
    clock: Arc<dyn Clock>,
}

/// Service cohort và thành viên cohort.
#[derive(Clone)]
pub struct CohortService {
    inner: Arc<CohortServiceInner>,
}

impl CohortService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn.
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        let rbac = RbacService::with_clock(pool.clone(), clock.clone());
        Self {
            inner: Arc::new(CohortServiceInner { pool, rbac, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    /// Tạo cohort. Cần `user.manage@site`.
    pub async fn create_cohort(
        &self,
        ctx: &RequestContext,
        input: CreateCohortInput,
    ) -> Result<CohortRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserManage, Target::Site)
            .await?;

        let name = validate_cohort_name(&input.name)?;
        let code = validate_cohort_code(input.code.as_deref())?;
        let description = validate_cohort_description(input.description.as_deref())?;
        let visible = input.visible.unwrap_or(true);

        let row = sqlx::query(
            "insert into roodle_cohort (org_id, name, code, description, visible) \
             values ($1, $2, $3, $4, $5) \
             returning id, org_id, name, code, description, visible, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(&name)
        .bind(code.as_deref())
        .bind(description.as_deref())
        .bind(visible)
        .fetch_one(&self.inner.pool)
        .await
        .map_err(|error| map_db_error("identity.cohort_create", error))?;

        Ok(map_cohort_row(&row, 0))
    }

    /// Đọc cohort trong org hiện tại. Cần `user.read@site`.
    pub async fn get_cohort(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
    ) -> Result<CohortRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserRead, Target::Site)
            .await?;

        let row = sqlx::query(
            "select c.id, c.org_id, c.name, c.code, c.description, c.visible, \
                    c.created_at, c.updated_at, \
                    (select count(*) from roodle_cohort_member m \
                     join roodle_user u on u.org_id = m.org_id and u.id = m.user_id \
                     where m.org_id = c.org_id and m.cohort_id = c.id \
                       and u.deleted_at is null) as member_count \
             from roodle_cohort c \
             where c.org_id = $1 and c.id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.cohort_get", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        Ok(map_cohort_row(&row, row.get("member_count")))
    }

    /// Liệt kê cohort trong org hiện tại. Cần `user.read@site`.
    pub async fn list_cohorts(
        &self,
        ctx: &RequestContext,
        pagination: Pagination,
    ) -> Result<Vec<CohortRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserRead, Target::Site)
            .await?;

        let rows = sqlx::query(
            "select c.id, c.org_id, c.name, c.code, c.description, c.visible, \
                    c.created_at, c.updated_at, \
                    (select count(*) from roodle_cohort_member m \
                     join roodle_user u on u.org_id = m.org_id and u.id = m.user_id \
                     where m.org_id = c.org_id and m.cohort_id = c.id \
                       and u.deleted_at is null) as member_count \
             from roodle_cohort c \
             where c.org_id = $1 \
             order by c.id limit $2 offset $3",
        )
        .bind(ctx.org_id.get())
        .bind(pagination.limit_i64())
        .bind(pagination.offset_i64())
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.cohort_list", error))?;

        Ok(rows
            .iter()
            .map(|row| map_cohort_row(row, row.get("member_count")))
            .collect())
    }

    /// Sửa cohort. Cần `user.manage@site`.
    pub async fn update_cohort(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
        input: UpdateCohortInput,
    ) -> Result<CohortRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserManage, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.cohort_update_begin", error))?;
        let current = sqlx::query(
            "select name, code, description, visible from roodle_cohort \
             where org_id = $1 and id = $2 for update",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| db_err("identity.cohort_update_lock", error))?;
        let Some(current) = current else {
            return Err(AppError::NotFound);
        };

        let name = match input.name.as_deref() {
            Some(raw) => validate_cohort_name(raw)?,
            None => current.get::<String, _>("name"),
        };
        let code = match input.code {
            Some(raw) => validate_cohort_code(raw.as_deref())?,
            None => current.get::<Option<String>, _>("code"),
        };
        let description = match input.description {
            Some(raw) => validate_cohort_description(raw.as_deref())?,
            None => current.get::<Option<String>, _>("description"),
        };
        let visible = input
            .visible
            .unwrap_or_else(|| current.get::<bool, _>("visible"));

        let row = sqlx::query(
            "update roodle_cohort \
             set name = $3, code = $4, description = $5, visible = $6 \
             where org_id = $1 and id = $2 \
             returning id, org_id, name, code, description, visible, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .bind(&name)
        .bind(code.as_deref())
        .bind(description.as_deref())
        .bind(visible)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.cohort_update", error))?;

        let member_count: i64 = sqlx::query_scalar(
            "select count(*) from roodle_cohort_member m \
             join roodle_user u on u.org_id = m.org_id and u.id = m.user_id \
             where m.org_id = $1 and m.cohort_id = $2 and u.deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| db_err("identity.cohort_update_count", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.cohort_update_commit", error))?;

        Ok(map_cohort_row(&row, member_count))
    }

    /// Xóa cohort (cascade thành viên). Cần `user.manage@site`.
    pub async fn delete_cohort(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
    ) -> Result<(), AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserManage, Target::Site)
            .await?;

        let result = sqlx::query("delete from roodle_cohort where org_id = $1 and id = $2")
            .bind(ctx.org_id.get())
            .bind(cohort_id.get())
            .execute(&self.inner.pool)
            .await
            .map_err(|error| map_db_error("identity.cohort_delete", error))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        Ok(())
    }

    /// Thêm người dùng vào cohort. Cần `user.manage@site`.
    /// Trả `true` nếu thêm mới, `false` nếu đã là thành viên (idempotent).
    pub async fn add_member(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
        user_id: UserId,
    ) -> Result<bool, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserManage, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.cohort_member_add_begin", error))?;

        ensure_cohort_in_org(&mut tx, ctx.org_id, cohort_id).await?;

        let user_ok: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null)",
        )
        .bind(ctx.org_id.get())
        .bind(user_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| db_err("identity.cohort_member_add_user", error))?;
        if !user_ok {
            return Err(AppError::NotFound);
        }

        let result = sqlx::query(
            "insert into roodle_cohort_member (org_id, cohort_id, user_id, added_by, added_at) \
             select c.org_id, c.id, u.id, $4, $5 \
             from roodle_cohort c \
             join roodle_user u on u.org_id = c.org_id \
             where c.org_id = $1 and c.id = $2 and u.id = $3 \
             on conflict (cohort_id, user_id) do nothing",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .bind(user_id.get())
        .bind(ctx.actor_id.map(|v| v.get()))
        .bind(self.inner.clock.now())
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.cohort_member_add", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.cohort_member_add_commit", error))?;

        Ok(result.rows_affected() > 0)
    }

    /// Bỏ người dùng khỏi cohort. Cần `user.manage@site`.
    /// Trả `true` nếu có xóa; `false` nếu không phải thành viên.
    pub async fn remove_member(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
        user_id: UserId,
    ) -> Result<bool, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserManage, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.cohort_member_remove_begin", error))?;
        ensure_cohort_in_org(&mut tx, ctx.org_id, cohort_id).await?;

        let result = sqlx::query(
            "delete from roodle_cohort_member \
             where org_id = $1 and cohort_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .bind(user_id.get())
        .execute(&mut *tx)
        .await
        .map_err(|error| db_err("identity.cohort_member_remove", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.cohort_member_remove_commit", error))?;
        Ok(result.rows_affected() > 0)
    }

    /// Liệt kê thành viên cohort (người dùng chưa xóa, không có mật khẩu).
    /// Cần `user.read@site`.
    pub async fn list_members(
        &self,
        ctx: &RequestContext,
        cohort_id: CohortId,
        pagination: Pagination,
    ) -> Result<Vec<UserRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserRead, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.cohort_members_begin", error))?;
        ensure_cohort_in_org(&mut tx, ctx.org_id, cohort_id).await?;

        let rows = sqlx::query(
            "select u.id, u.org_id, u.username, u.email, \
                    (u.password_hash is not null) as has_password, \
                    u.display_name, u.locale, u.timezone, u.status, \
                    u.created_at, u.updated_at \
             from roodle_cohort_member m \
             join roodle_user u on u.org_id = m.org_id and u.id = m.user_id \
             where m.org_id = $1 and m.cohort_id = $2 and u.deleted_at is null \
             order by u.id limit $3 offset $4",
        )
        .bind(ctx.org_id.get())
        .bind(cohort_id.get())
        .bind(pagination.limit_i64())
        .bind(pagination.offset_i64())
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| db_err("identity.cohort_members_list", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.cohort_members_commit", error))?;

        rows.iter().map(map_user_row).collect()
    }
}

async fn ensure_cohort_in_org(
    tx: &mut sqlx::PgConnection,
    org_id: OrgId,
    cohort_id: CohortId,
) -> Result<(), AppError> {
    let ok: bool = sqlx::query_scalar(
        "select exists(select 1 from roodle_cohort where org_id = $1 and id = $2)",
    )
    .bind(org_id.get())
    .bind(cohort_id.get())
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| db_err("identity.cohort_lookup", error))?;
    if ok {
        Ok(())
    } else {
        Err(AppError::NotFound)
    }
}

fn map_cohort_row(row: &sqlx::postgres::PgRow, member_count: i64) -> CohortRecord {
    CohortRecord {
        id: CohortId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        name: row.get("name"),
        code: row.get("code"),
        description: row.get("description"),
        visible: row.get("visible"),
        member_count,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}
