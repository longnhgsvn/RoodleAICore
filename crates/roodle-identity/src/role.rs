//! Service CRUD vai trò (role + capability) (roadmap `identity-service-api`,
//! P3 order 27).
//!
//! - Đọc role cần `user.read@site`; tạo/sửa/xóa role cần `role.manage@site`.
//! - `shortname` khớp `^[a-z][a-z0-9_]{0,63}$`, duy nhất trong org.
//! - Capability lưu `roodle_role_capability` (mã `resource.action`, cho phép cả
//!   mã addon theo regex DB; service validate định dạng).
//! - Chỉ xóa được role `archetype = custom` chưa được gán cho ai; role mẫu và
//!   role đang dùng trả lỗi nghiệp vụ (422/409) để không phá phân quyền.
//! - Mọi truy vấn lọc `org_id = ctx.org_id`; role org khác trả `404`.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{AppError, Capability, Clock, OrgId, Pagination, RequestContext, SystemClock};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::db::{db_err, map_db_error};
use crate::rbac::{RbacService, RoleArchetype, Target};
use crate::validate::{validate_capability_code, validate_role_name, validate_role_shortname};
use roodle_core::i18n::{tr, Lang};

/// Bản ghi vai trò kèm danh sách capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleRecord {
    /// `roodle_role.id`.
    pub id: i64,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Shortname duy nhất trong org.
    pub shortname: String,
    /// Tên hiển thị.
    pub name: String,
    /// Loại hình role (`admin|manager|teacher|student|guest|custom`).
    pub archetype: RoleArchetype,
    /// Mã capability đã cấp (sắp xếp ổn định).
    pub capabilities: Vec<String>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật gần nhất.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo vai trò.
#[derive(Clone, Debug)]
pub struct CreateRoleInput {
    /// Shortname `^[a-z][a-z0-9_]{0,63}$`.
    pub shortname: String,
    /// Tên hiển thị.
    pub name: String,
    /// Archetype (mặc định `custom`).
    pub archetype: Option<RoleArchetype>,
    /// Danh sách mã capability.
    pub capabilities: Vec<String>,
}

/// Input sửa vai trò (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default)]
pub struct UpdateRoleInput {
    /// Tên mới.
    pub name: Option<String>,
    /// Archetype mới.
    pub archetype: Option<RoleArchetype>,
    /// Thay toàn bộ danh sách capability nếu có.
    pub capabilities: Option<Vec<String>>,
}

struct RoleServiceInner {
    pool: PgPool,
    rbac: RbacService,
    clock: Arc<dyn Clock>,
}

/// Service vai trò/permission.
#[derive(Clone)]
pub struct RoleService {
    inner: Arc<RoleServiceInner>,
}

impl RoleService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn.
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        let rbac = RbacService::with_clock(pool.clone(), clock.clone());
        Self {
            inner: Arc::new(RoleServiceInner { pool, rbac, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    /// Tạo role mới cùng capability trong một transaction. Cần `role.manage@site`.
    pub async fn create_role(
        &self,
        ctx: &RequestContext,
        input: CreateRoleInput,
    ) -> Result<RoleRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::RoleManage, Target::Site)
            .await?;

        let shortname = validate_role_shortname(&input.shortname)?;
        let name = validate_role_name(&input.name)?;
        let archetype = input.archetype.unwrap_or(RoleArchetype::Custom);
        let capabilities = validate_capabilities(&input.capabilities)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.role_create_begin", error))?;

        let row = sqlx::query(
            "insert into roodle_role (org_id, shortname, name, archetype) \
             values ($1, $2, $3, $4) \
             returning id, org_id, shortname, name, archetype, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(&shortname)
        .bind(&name)
        .bind(archetype.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.role_create", error))?;

        let role_id: i64 = row.get("id");
        for capability in &capabilities {
            sqlx::query(
                "insert into roodle_role_capability (role_id, capability) \
                 select r.id, $3 from roodle_role r \
                 where r.org_id = $1 and r.id = $2 \
                 on conflict (role_id, capability) do nothing",
            )
            .bind(ctx.org_id.get())
            .bind(role_id)
            .bind(capability)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_error("identity.role_create_capability", error))?;
        }

        tx.commit()
            .await
            .map_err(|error| db_err("identity.role_create_commit", error))?;

        Ok(map_role_row(&row, &archetype, capabilities))
    }

    /// Đọc một role trong org hiện tại. Cần `user.read@site`.
    pub async fn get_role(
        &self,
        ctx: &RequestContext,
        role_id: i64,
    ) -> Result<RoleRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserRead, Target::Site)
            .await?;

        let row = sqlx::query(
            "select id, org_id, shortname, name, archetype, created_at, updated_at \
             from roodle_role where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(role_id)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.role_get", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        let mut capabilities = fetch_capabilities(&self.inner.pool, ctx.org_id, &[role_id]).await?;
        build_role_record(&row, capabilities.remove(&role_id).unwrap_or_default())
    }

    /// Liệt kê role trong org hiện tại kèm capability. Cần `user.read@site`.
    pub async fn list_roles(
        &self,
        ctx: &RequestContext,
        pagination: Pagination,
    ) -> Result<Vec<RoleRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::UserRead, Target::Site)
            .await?;

        let rows = sqlx::query(
            "select id, org_id, shortname, name, archetype, created_at, updated_at \
             from roodle_role where org_id = $1 \
             order by id limit $2 offset $3",
        )
        .bind(ctx.org_id.get())
        .bind(pagination.limit_i64())
        .bind(pagination.offset_i64())
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.role_list", error))?;

        let ids: Vec<i64> = rows.iter().map(|row| row.get("id")).collect();
        let mut caps = fetch_capabilities(&self.inner.pool, ctx.org_id, &ids).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let id: i64 = row.get("id");
            let capabilities = caps.remove(&id).unwrap_or_default();
            out.push(build_role_record(row, capabilities)?);
        }
        Ok(out)
    }

    /// Sửa role (name/archetype/capabilities). Cần `role.manage@site`.
    /// `capabilities: Some(danh sách)` thay toàn bộ; `None` giữ nguyên.
    pub async fn update_role(
        &self,
        ctx: &RequestContext,
        role_id: i64,
        input: UpdateRoleInput,
    ) -> Result<RoleRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::RoleManage, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.role_update_begin", error))?;

        let current = sqlx::query(
            "select id, org_id, shortname, name, archetype, created_at, updated_at \
             from roodle_role where org_id = $1 and id = $2 for update",
        )
        .bind(ctx.org_id.get())
        .bind(role_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| db_err("identity.role_update_lock", error))?;
        let Some(current) = current else {
            return Err(AppError::NotFound);
        };

        let name = match input.name.as_deref() {
            Some(raw) => validate_role_name(raw)?,
            None => current.get::<String, _>("name"),
        };
        let archetype = match input.archetype {
            Some(value) => value,
            None => RoleArchetype::parse(&current.get::<String, _>("archetype"))?,
        };

        let row = sqlx::query(
            "update roodle_role set name = $3, archetype = $4 \
             where org_id = $1 and id = $2 \
             returning id, org_id, shortname, name, archetype, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(role_id)
        .bind(&name)
        .bind(archetype.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.role_update", error))?;

        if let Some(raw_caps) = input.capabilities.as_ref() {
            let capabilities = validate_capabilities(raw_caps)?;
            sqlx::query(
                "delete from roodle_role_capability \
                 where role_id = $2 \
                   and exists (select 1 from roodle_role r where r.org_id = $1 and r.id = $2)",
            )
            .bind(ctx.org_id.get())
            .bind(role_id)
            .execute(&mut *tx)
            .await
            .map_err(|error| db_err("identity.role_update_caps_clear", error))?;
            for capability in &capabilities {
                sqlx::query(
                    "insert into roodle_role_capability (role_id, capability) \
                     select r.id, $3 from roodle_role r \
                     where r.org_id = $1 and r.id = $2",
                )
                .bind(ctx.org_id.get())
                .bind(role_id)
                .bind(capability)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_error("identity.role_update_caps", error))?;
            }
        }

        tx.commit()
            .await
            .map_err(|error| db_err("identity.role_update_commit", error))?;

        let capabilities = fetch_capabilities(&self.inner.pool, ctx.org_id, &[role_id])
            .await?
            .remove(&role_id)
            .unwrap_or_default();
        build_role_record(&row, capabilities)
    }

    /// Xóa role tùy biến chưa được gán. Cần `role.manage@site`.
    /// Role mẫu (archetype khác `custom`) trả `422`; role còn assignment trả `409`.
    pub async fn delete_role(&self, ctx: &RequestContext, role_id: i64) -> Result<(), AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::RoleManage, Target::Site)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.role_delete_begin", error))?;

        let current = sqlx::query(
            "select archetype from roodle_role where org_id = $1 and id = $2 for update",
        )
        .bind(ctx.org_id.get())
        .bind(role_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| db_err("identity.role_delete_lock", error))?;
        let Some(current) = current else {
            return Err(AppError::NotFound);
        };
        let archetype = RoleArchetype::parse(&current.get::<String, _>("archetype"))?;
        if archetype != RoleArchetype::Custom {
            return Err(AppError::unprocessable(tr(
                Lang::En,
                "identity.only_custom_roles_archetype_custom_can_be_deleted",
            )));
        }

        let assigned: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_user_role \
             where org_id = $1 and role_id = $2)",
        )
        .bind(ctx.org_id.get())
        .bind(role_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| db_err("identity.role_delete_assigned", error))?;
        if assigned {
            return Err(AppError::conflict(tr(
                Lang::En,
                "identity.role_is_still_assigned_to_users",
            )));
        }

        sqlx::query("delete from roodle_role where org_id = $1 and id = $2")
            .bind(ctx.org_id.get())
            .bind(role_id)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_error("identity.role_delete", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.role_delete_commit", error))?;
        Ok(())
    }
}

fn validate_capabilities(raw: &[String]) -> Result<Vec<String>, AppError> {
    let mut set = BTreeSet::new();
    for item in raw {
        set.insert(validate_capability_code(item)?);
    }
    Ok(set.into_iter().collect())
}

async fn fetch_capabilities(
    pool: &PgPool,
    org_id: OrgId,
    role_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<String>>, AppError> {
    let mut map: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
    if role_ids.is_empty() {
        return Ok(map);
    }
    let rows = sqlx::query(
        "select rc.role_id, rc.capability \
         from roodle_role_capability rc \
         join roodle_role r on r.id = rc.role_id \
         where r.org_id = $1 and rc.role_id = any($2) \
         order by rc.role_id, rc.capability",
    )
    .bind(org_id.get())
    .bind(role_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| db_err("identity.role_capabilities", error))?;
    for row in rows {
        map.entry(row.get("role_id"))
            .or_default()
            .push(row.get("capability"));
    }
    Ok(map)
}

fn map_role_row(
    row: &sqlx::postgres::PgRow,
    archetype: &RoleArchetype,
    capabilities: Vec<String>,
) -> RoleRecord {
    RoleRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        shortname: row.get("shortname"),
        name: row.get("name"),
        archetype: *archetype,
        capabilities,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn build_role_record(
    row: &sqlx::postgres::PgRow,
    capabilities: Vec<String>,
) -> Result<RoleRecord, AppError> {
    let archetype = RoleArchetype::parse(&row.get::<String, _>("archetype"))?;
    Ok(map_role_row(row, &archetype, capabilities))
}
