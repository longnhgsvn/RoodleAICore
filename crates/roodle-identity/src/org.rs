//! Service CRUD tổ chức (roadmap `identity-service-api`, P3 order 27).
//!
//! - `create_org_system`: tạo tenant mới cho bootstrap/seed (không có actor).
//! - Các thao tác có actor (`create_org`, `get_org`, `list_orgs`, `update_org`)
//!   authorize bằng RBAC (`org.read@site` / `org.manage@site`) và **chỉ thao
//!   tác trên chính `ctx.org_id`**: đọc/sửa org khác trả `404` để không lộ
//!   tenant khác tồn tại (org isolation).
//! - `settings` luôn là JSON object (khớp CHECK `jsonb_typeof(settings) = 'object'`).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{AppError, Capability, Clock, OrgId, Pagination, RequestContext, SystemClock};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::db::{db_err, map_db_error};
use crate::rbac::{RbacService, Target};
use crate::validate::{validate_org_name, validate_org_settings, validate_org_slug};

/// Bản ghi tổ chức/tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgRecord {
    /// `roodle_org.id`.
    pub id: OrgId,
    /// Slug duy nhất toàn hệ thống.
    pub slug: String,
    /// Tên hiển thị.
    pub name: String,
    /// Cấu hình JSON object.
    pub settings: serde_json::Value,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật gần nhất.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo tổ chức.
#[derive(Clone, Debug)]
pub struct CreateOrgInput {
    /// Slug `^[a-z0-9][a-z0-9_-]{0,63}$`.
    pub slug: String,
    /// Tên hiển thị.
    pub name: String,
    /// Cấu hình JSON object (mặc định `{}`).
    pub settings: Option<serde_json::Value>,
}

/// Input sửa tổ chức (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default)]
pub struct UpdateOrgInput {
    /// Slug mới.
    pub slug: Option<String>,
    /// Tên mới.
    pub name: Option<String>,
    /// Settings mới (phải là JSON object).
    pub settings: Option<serde_json::Value>,
}

struct OrgServiceInner {
    pool: PgPool,
    rbac: RbacService,
    clock: Arc<dyn Clock>,
}

/// Service tổ chức/tenant.
#[derive(Clone)]
pub struct OrgService {
    inner: Arc<OrgServiceInner>,
}

impl OrgService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn.
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        let rbac = RbacService::with_clock(pool.clone(), clock.clone());
        Self {
            inner: Arc::new(OrgServiceInner { pool, rbac, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    /// Tạo tenant mới không qua RBAC (bootstrap/seed/test). Mọi đường HTTP phải
    /// dùng [`Self::create_org`] có kiểm quyền.
    pub async fn create_org_system(&self, input: CreateOrgInput) -> Result<OrgRecord, AppError> {
        let slug = validate_org_slug(&input.slug)?;
        let name = validate_org_name(&input.name)?;
        let settings = match input.settings.as_ref() {
            Some(value) => validate_org_settings(value)?,
            None => serde_json::json!({}),
        };
        insert_org(&self.inner.pool, &slug, &name, &settings).await
    }

    /// Tạo tổ chức mới với kiểm quyền `org.manage@site` của actor hiện tại.
    pub async fn create_org(
        &self,
        ctx: &RequestContext,
        input: CreateOrgInput,
    ) -> Result<OrgRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgManage, Target::Site)
            .await?;
        self.create_org_system(input).await
    }

    /// Đọc tổ chức hiện tại (`ctx.org_id`). Org khác `ctx.org_id` → `404`.
    pub async fn get_org(
        &self,
        ctx: &RequestContext,
        org_id: OrgId,
    ) -> Result<OrgRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgRead, Target::Site)
            .await?;
        if org_id != ctx.org_id {
            return Err(AppError::NotFound);
        }
        fetch_org(&self.inner.pool, ctx.org_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Danh sách tổ chức actor được thấy: chỉ tổ chức của `ctx.org_id`
    /// (tenant isolation, không liệt kê tenant khác).
    pub async fn list_orgs(
        &self,
        ctx: &RequestContext,
        _pagination: Pagination,
    ) -> Result<Vec<OrgRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgRead, Target::Site)
            .await?;
        let org = fetch_org(&self.inner.pool, ctx.org_id)
            .await?
            .ok_or(AppError::NotFound)?;
        Ok(vec![org])
    }

    /// Sửa tổ chức hiện tại. Cần `org.manage@site`; org khác `ctx.org_id` → `404`.
    pub async fn update_org(
        &self,
        ctx: &RequestContext,
        org_id: OrgId,
        input: UpdateOrgInput,
    ) -> Result<OrgRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgManage, Target::Site)
            .await?;
        if org_id != ctx.org_id {
            return Err(AppError::NotFound);
        }

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.org_update_begin", error))?;
        let current =
            sqlx::query("select slug, name, settings from roodle_org where id = $1 for update")
                .bind(org_id.get())
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| db_err("identity.org_update_lock", error))?;
        let Some(current) = current else {
            return Err(AppError::NotFound);
        };

        let slug = match input.slug.as_deref() {
            Some(raw) => validate_org_slug(raw)?,
            None => current.get::<String, _>("slug"),
        };
        let name = match input.name.as_deref() {
            Some(raw) => validate_org_name(raw)?,
            None => current.get::<String, _>("name"),
        };
        let settings = match input.settings.as_ref() {
            Some(value) => validate_org_settings(value)?,
            None => current.get::<serde_json::Value, _>("settings"),
        };

        let row = sqlx::query(
            "update roodle_org set slug = $2, name = $3, settings = $4 \
             where id = $1 \
             returning id, slug, name, settings, created_at, updated_at",
        )
        .bind(org_id.get())
        .bind(&slug)
        .bind(&name)
        .bind(&settings)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.org_update", error))?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.org_update_commit", error))?;

        Ok(map_org_row(&row))
    }
}

async fn insert_org(
    pool: &PgPool,
    slug: &str,
    name: &str,
    settings: &serde_json::Value,
) -> Result<OrgRecord, AppError> {
    let row = sqlx::query(
        "insert into roodle_org (slug, name, settings) values ($1, $2, $3) \
         returning id, slug, name, settings, created_at, updated_at",
    )
    .bind(slug)
    .bind(name)
    .bind(settings)
    .fetch_one(pool)
    .await
    .map_err(|error| map_db_error("identity.org_create", error))?;
    Ok(map_org_row(&row))
}

async fn fetch_org(pool: &PgPool, org_id: OrgId) -> Result<Option<OrgRecord>, AppError> {
    let row = sqlx::query(
        "select id, slug, name, settings, created_at, updated_at from roodle_org where id = $1",
    )
    .bind(org_id.get())
    .fetch_optional(pool)
    .await
    .map_err(|error| db_err("identity.org_get", error))?;
    Ok(row.as_ref().map(map_org_row))
}

fn map_org_row(row: &sqlx::postgres::PgRow) -> OrgRecord {
    OrgRecord {
        id: OrgId::new(row.get("id")),
        slug: row.get("slug"),
        name: row.get("name"),
        settings: row.get("settings"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}
