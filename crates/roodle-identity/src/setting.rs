//! Service cấu hình cấp tổ chức `roodle_setting` (roadmap `admin-minimal`,
//! P5 order 49).
//!
//! - Khóa cấu hình ghép `(org_id, scope, key)`; `scope`/`key` validate thuần
//!   theo CHECK của schema trước khi chạm DB.
//! - Giá trị là JSON object, giới hạn 64 KiB để chặn payload lạ.
//! - Đọc cần `org.read@site`; ghi/xóa cần `org.manage@site` (chỉ role admin).
//! - Ghi/xóa ghi audit `setting.upsert` / `setting.delete` **cùng transaction**
//!   với mutation (rollback thì mất cả hai); audit che secret/PII bằng
//!   `roodle_core::redact_json`.
//! - Mọi truy vấn lọc `org_id = ctx.org_id` (org isolation).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    redact_json, AppError, Capability, Clock, DomainError, OrgId, RequestContext, SystemClock,
    UserId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::db::{db_err, map_db_error};
use crate::rbac::{RbacService, Target};
use crate::validate::{validate_setting_key, validate_setting_scope};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Giới hạn kích thước JSON của một giá trị setting (64 KiB).
pub const MAX_SETTING_VALUE_BYTES: usize = 64 * 1024;

/// Bản ghi `roodle_setting`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingRecord {
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Nhóm cấu hình (`site`, `admin.general`, ...).
    pub scope: String,
    /// Khóa trong scope.
    pub key: String,
    /// Giá trị JSON object.
    pub value: Value,
    /// Người cập nhật gần nhất.
    pub updated_by: Option<UserId>,
    /// Thời điểm cập nhật gần nhất.
    pub updated_at: DateTime<Utc>,
}

struct SettingServiceInner {
    pool: PgPool,
    rbac: RbacService,
    clock: Arc<dyn Clock>,
}

/// Service cấu hình tổ chức (admin tối thiểu).
#[derive(Clone)]
pub struct SettingService {
    inner: Arc<SettingServiceInner>,
}

impl SettingService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn.
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        let rbac = RbacService::with_clock(pool.clone(), clock.clone());
        Self {
            inner: Arc::new(SettingServiceInner { pool, rbac, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    /// Liệt kê setting trong org hiện tại (lọc theo `scope` nếu có).
    /// Cần `org.read@site`.
    pub async fn list_settings(
        &self,
        ctx: &RequestContext,
        scope: Option<&str>,
    ) -> Result<Vec<SettingRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgRead, Target::Site)
            .await?;
        let scope = match scope {
            Some(raw) if !raw.trim().is_empty() => Some(validate_setting_scope(raw)?),
            _ => None,
        };
        let rows = sqlx::query(
            "select org_id, scope, key, value, updated_by, updated_at \
             from roodle_setting \
             where org_id = $1 and ($2::text is null or scope = $2) \
             order by scope, key",
        )
        .bind(ctx.org_id.get())
        .bind(scope.as_deref())
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|error| db_err("identity.setting_list", error))?;
        rows.iter().map(map_setting_row).collect()
    }

    /// Đọc một setting theo `(scope, key)`. `None` nếu chưa đặt.
    /// Cần `org.read@site`.
    pub async fn get_setting(
        &self,
        ctx: &RequestContext,
        scope: &str,
        key: &str,
    ) -> Result<Option<SettingRecord>, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgRead, Target::Site)
            .await?;
        let scope = validate_setting_scope(scope)?;
        let key = validate_setting_key(key)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| db_err("identity.setting_get_acquire", error))?;
        fetch_setting(&mut conn, ctx.org_id, &scope, &key).await
    }

    /// Tạo/cập nhật một setting trong transaction kèm audit.
    /// Cần `org.manage@site`; giá trị phải là JSON object <= 64 KiB.
    pub async fn upsert_setting(
        &self,
        ctx: &RequestContext,
        scope: &str,
        key: &str,
        value: Value,
    ) -> Result<SettingRecord, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgManage, Target::Site)
            .await?;
        let scope = validate_setting_scope(scope)?;
        let key = validate_setting_key(key)?;
        let actor_id = ctx.require_actor().map_err(AppError::from)?;
        validate_setting_value(&value)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.setting_upsert_begin", error))?;
        let before = fetch_setting(&mut tx, ctx.org_id, &scope, &key).await?;
        let row = sqlx::query(
            "insert into roodle_setting (org_id, scope, key, value, updated_by) \
             values ($1, $2, $3, $4, $5) \
             on conflict (org_id, scope, key) do update \
             set value = excluded.value, updated_by = excluded.updated_by, updated_at = now() \
             returning org_id, scope, key, value, updated_by, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(&scope)
        .bind(&key)
        .bind(&value)
        .bind(actor_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("identity.setting_upsert", error))?;
        let after = map_setting_row(&row)?;

        let payload_before = before.as_ref().map(setting_audit_payload);
        let payload_after = setting_audit_payload(&after);
        write_audit(
            &mut tx,
            ctx,
            "setting.upsert",
            payload_before,
            Some(payload_after),
        )
        .await?;

        tx.commit()
            .await
            .map_err(|error| db_err("identity.setting_upsert_commit", error))?;
        Ok(after)
    }

    /// Xóa một setting; trả `true` nếu có dòng bị xóa. Ghi audit cùng
    /// transaction. Cần `org.manage@site`.
    pub async fn delete_setting(
        &self,
        ctx: &RequestContext,
        scope: &str,
        key: &str,
    ) -> Result<bool, AppError> {
        self.inner
            .rbac
            .authorize(ctx, Capability::OrgManage, Target::Site)
            .await?;
        let scope = validate_setting_scope(scope)?;
        let key = validate_setting_key(key)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("identity.setting_delete_begin", error))?;
        let before = fetch_setting(&mut tx, ctx.org_id, &scope, &key).await?;
        let Some(before) = before else {
            tx.commit()
                .await
                .map_err(|error| db_err("identity.setting_delete_commit", error))?;
            return Ok(false);
        };
        sqlx::query("delete from roodle_setting where org_id = $1 and scope = $2 and key = $3")
            .bind(ctx.org_id.get())
            .bind(&scope)
            .bind(&key)
            .execute(&mut *tx)
            .await
            .map_err(|error| db_err("identity.setting_delete", error))?;
        write_audit(
            &mut tx,
            ctx,
            "setting.delete",
            Some(setting_audit_payload(&before)),
            None,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| db_err("identity.setting_delete_commit", error))?;
        Ok(true)
    }
}

fn validate_setting_value(value: &Value) -> Result<(), AppError> {
    if !value.is_object() {
        return Err(AppError::from(DomainError::invalid_value(
            "value",
            tr(Lang::En, "common.must_be_a_json_object"),
        )));
    }
    let size = serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if size > MAX_SETTING_VALUE_BYTES {
        return Err(AppError::from(DomainError::invalid_value(
            "value",
            tr_fmt(
                Lang::En,
                "identity.too_large_maximum_max_setting_value_bytes_bytes",
                &[(
                    "MAX_SETTING_VALUE_BYTES",
                    (MAX_SETTING_VALUE_BYTES).to_string(),
                )],
            ),
        )));
    }
    Ok(())
}

fn setting_audit_payload(record: &SettingRecord) -> Value {
    serde_json::json!({
        "scope": record.scope,
        "key": record.key,
        "value": redact_json(&record.value),
    })
}

async fn fetch_setting(
    conn: &mut PgConnection,
    org_id: OrgId,
    scope: &str,
    key: &str,
) -> Result<Option<SettingRecord>, AppError> {
    let row = sqlx::query(
        "select org_id, scope, key, value, updated_by, updated_at \
         from roodle_setting where org_id = $1 and scope = $2 and key = $3",
    )
    .bind(org_id.get())
    .bind(scope)
    .bind(key)
    .fetch_optional(conn)
    .await
    .map_err(|error| db_err("identity.setting_fetch", error))?;
    row.as_ref().map(map_setting_row).transpose()
}

async fn write_audit(
    conn: &mut PgConnection,
    ctx: &RequestContext,
    action: &str,
    before: Option<Value>,
    after: Option<Value>,
) -> Result<(), AppError> {
    let before = before.map(|value| redact_json(&value));
    let after = after.map(|value| redact_json(&value));
    sqlx::query(
        "insert into roodle_audit_log \
           (org_id, actor_id, action, entity_type, entity_id, before, after, request_id) \
         values ($1, $2, $3, 'setting', null, $4, $5, $6)",
    )
    .bind(ctx.org_id.get())
    .bind(ctx.actor_id.map(UserId::get))
    .bind(action)
    .bind(before.as_ref())
    .bind(after.as_ref())
    .bind(ctx.request_id)
    .execute(conn)
    .await
    .map_err(|error| db_err("identity.setting_audit", error))?;
    Ok(())
}

fn map_setting_row(row: &sqlx::postgres::PgRow) -> Result<SettingRecord, AppError> {
    let updated_by: Option<i64> = row
        .try_get("updated_by")
        .map_err(|error| db_err("identity.setting_row", error))?;
    Ok(SettingRecord {
        org_id: OrgId::new(
            row.try_get("org_id")
                .map_err(|error| db_err("identity.setting_row", error))?,
        ),
        scope: row
            .try_get("scope")
            .map_err(|error| db_err("identity.setting_row", error))?,
        key: row
            .try_get("key")
            .map_err(|error| db_err("identity.setting_row", error))?,
        value: row
            .try_get("value")
            .map_err(|error| db_err("identity.setting_row", error))?,
        updated_by: updated_by.map(UserId::new),
        updated_at: row
            .try_get("updated_at")
            .map_err(|error| db_err("identity.setting_row", error))?,
    })
}
