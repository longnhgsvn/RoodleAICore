//! Audit log append-only trên `roodle_audit_log` (P5, order 47).
//!
//! Nguyên tắc:
//! - Chỉ có `INSERT` và truy vấn đọc ([`fetch_audit_logs`]). Module **không**
//!   cung cấp hàm UPDATE/DELETE; migration `0012_audit_observability.sql` còn
//!   chặn UPDATE/DELETE/TRUNCATE bằng trigger ở tầng PostgreSQL.
//! - `record_audit` nhận `&mut PgConnection` để caller ghi audit **cùng
//!   transaction** với mutation nghiệp vụ (rollback thì mất cả hai).
//! - `before`/`after` phải là JSON object (khớp CHECK của schema) và được che
//!   secret/PII bằng `roodle_core::redact` trước khi ghi.
//! - Mọi truy vấn đọc luôn lọc theo `org_id` (org isolation).

use std::net::IpAddr;

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{redact_json, redact_text, AppError, InfraError, OrgId, RequestContext, UserId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// Giới hạn mặc định/max khi đọc audit.
pub const DEFAULT_AUDIT_LIMIT: i64 = 50;
pub const MAX_AUDIT_LIMIT: i64 = 200;
/// Độ dài tối đa của user-agent lưu vào audit.
pub const MAX_USER_AGENT_LEN: usize = 512;

/// Lỗi của miền audit.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("invalid audit: {0}")]
    Validation(String),
    #[error("audit database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// Kết quả audit.
pub type AuditResult<T> = Result<T, AuditError>;

/// Bản ghi audit mới (chưa insert).
#[derive(Debug, Clone)]
pub struct NewAuditEntry {
    pub org_id: OrgId,
    pub actor_id: Option<UserId>,
    pub action: String,
    pub entity_type: String,
    pub entity_id: Option<i64>,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub request_id: Option<Uuid>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

impl NewAuditEntry {
    /// Dựng bản ghi với các trường bắt buộc, phần còn lại `None`.
    pub fn new(
        org_id: OrgId,
        actor_id: Option<UserId>,
        action: impl Into<String>,
        entity_type: impl Into<String>,
    ) -> Self {
        Self {
            org_id,
            actor_id,
            action: action.into(),
            entity_type: entity_type.into(),
            entity_id: None,
            before: None,
            after: None,
            request_id: None,
            ip: None,
            user_agent: None,
        }
    }

    pub fn with_entity_id(mut self, entity_id: i64) -> Self {
        self.entity_id = Some(entity_id);
        self
    }

    pub fn with_before(mut self, before: Value) -> Self {
        self.before = Some(before);
        self
    }

    pub fn with_after(mut self, after: Value) -> Self {
        self.after = Some(after);
        self
    }

    pub fn with_request_id(mut self, request_id: Uuid) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_ip(mut self, ip: impl Into<String>) -> Self {
        self.ip = Some(ip.into());
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// Validate trường khớp CHECK của schema trước khi chạm DB.
    pub fn validate(&self) -> AuditResult<()> {
        if !valid_action(&self.action) {
            return Err(AuditError::Validation(tr_fmt(
                Lang::En,
                "reporting.action_must_match_a_z_a_z0_9_0_99_arg0",
                &[("arg0", (self.action).to_string())],
            )));
        }
        if !valid_entity_type(&self.entity_type) {
            return Err(AuditError::Validation(tr_fmt(
                Lang::En,
                "reporting.entity_type_must_match_a_z_a_z0_9_0_63_arg0",
                &[("arg0", (self.entity_type).to_string())],
            )));
        }
        for (name, value) in [("before", &self.before), ("after", &self.after)] {
            if let Some(value) = value {
                if !value.is_object() {
                    return Err(AuditError::Validation(tr_fmt(
                        Lang::En,
                        "reporting.name_must_be_a_json_object_or_null",
                        &[("name", (name).to_string())],
                    )));
                }
            }
        }
        if let Some(ip) = &self.ip {
            if ip.trim().parse::<IpAddr>().is_err() {
                return Err(AuditError::Validation(
                    tr(Lang::En, "reporting.invalid_ip").to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Bản sao đã che secret/PII ở `before`/`after` và cắt gọn user-agent.
    fn sanitized(&self) -> Self {
        let mut out = self.clone();
        out.before = self.before.as_ref().map(redact_json);
        out.after = self.after.as_ref().map(redact_json);
        out.user_agent = self.user_agent.as_ref().map(|ua| {
            let redacted = redact_text(ua);
            truncate_chars(&redacted, MAX_USER_AGENT_LEN)
        });
        out
    }
}

/// Một dòng `roodle_audit_log` đọc ra.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub org_id: i64,
    pub actor_id: Option<i64>,
    pub action: String,
    pub entity_type: String,
    pub entity_id: Option<i64>,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub request_id: Option<Uuid>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Bộ lọc đọc audit (luôn bắt buộc `org_id`).
#[derive(Debug, Clone)]
pub struct AuditQuery {
    pub org_id: OrgId,
    pub action: Option<String>,
    pub entity_type: Option<String>,
    pub entity_id: Option<i64>,
    pub actor_id: Option<UserId>,
    pub request_id: Option<Uuid>,
    /// Con trỏ phân trang: chỉ lấy bản ghi có `id < before_id` (mới nhất trước).
    pub before_id: Option<i64>,
    /// Số dòng tối đa (kẹp 1..=200, mặc định 50).
    pub limit: i64,
}

impl AuditQuery {
    pub fn for_org(org_id: OrgId) -> Self {
        Self {
            org_id,
            action: None,
            entity_type: None,
            entity_id: None,
            actor_id: None,
            request_id: None,
            before_id: None,
            limit: DEFAULT_AUDIT_LIMIT,
        }
    }

    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    pub fn with_entity_type(mut self, entity_type: impl Into<String>) -> Self {
        self.entity_type = Some(entity_type.into());
        self
    }

    pub fn with_entity_id(mut self, entity_id: i64) -> Self {
        self.entity_id = Some(entity_id);
        self
    }

    pub fn with_actor_id(mut self, actor_id: UserId) -> Self {
        self.actor_id = Some(actor_id);
        self
    }

    pub fn with_request_id(mut self, request_id: Uuid) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_before_id(mut self, before_id: i64) -> Self {
        self.before_id = Some(before_id);
        self
    }

    pub fn with_limit(mut self, limit: i64) -> Self {
        self.limit = limit;
        self
    }

    fn clamped_limit(&self) -> i64 {
        self.limit.clamp(1, MAX_AUDIT_LIMIT)
    }
}

/// Ghi một dòng audit trong transaction/connection đã có (không tự mở tx).
///
/// Đây là **đường ghi duy nhất**; không có API sửa/xóa.
pub async fn record_audit(conn: &mut PgConnection, entry: &NewAuditEntry) -> AuditResult<i64> {
    entry.validate()?;
    let clean = entry.sanitized();
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_audit_log \
           (org_id, actor_id, action, entity_type, entity_id, before, after, \
            request_id, ip, user_agent) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9::inet, $10) \
         returning id",
    )
    .bind(clean.org_id.get())
    .bind(clean.actor_id.map(UserId::get))
    .bind(&clean.action)
    .bind(&clean.entity_type)
    .bind(clean.entity_id)
    .bind(clean.before.as_ref())
    .bind(clean.after.as_ref())
    .bind(clean.request_id)
    .bind(clean.ip.as_deref())
    .bind(clean.user_agent.as_deref())
    .fetch_one(conn)
    .await?;
    Ok(id)
}

/// Ghi audit với transaction riêng từ pool (dùng khi không có mutation kèm theo).
pub async fn record_audit_pool(pool: &PgPool, entry: &NewAuditEntry) -> AuditResult<i64> {
    let mut tx = pool.begin().await?;
    let id = record_audit(&mut tx, entry).await?;
    tx.commit().await?;
    Ok(id)
}

/// Ghi audit cho thao tác admin (P5 order 49 `admin-minimal`).
///
/// Bọc `PgPool` để tầng route không phải giữ kiểu `sqlx` trong state/handler;
/// mỗi lần gọi mở transaction riêng qua [`record_audit_pool`].
#[derive(Clone)]
pub struct AuditRecorder {
    pool: PgPool,
}

impl AuditRecorder {
    /// Tạo recorder từ pool DB (composition root truyền pool vào).
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Ghi một bản ghi audit đã dựng sẵn.
    pub async fn record(&self, entry: &NewAuditEntry) -> Result<i64, AppError> {
        record_audit_pool(&self.pool, entry).await.map_err(|error| {
            AppError::from(InfraError::database("audit.record", error.to_string()))
        })
    }

    /// Ghi nhanh thao tác từ `RequestContext` (org/actor/request_id lấy từ đó).
    pub async fn record_action(
        &self,
        ctx: &RequestContext,
        action: &str,
        entity_type: &str,
        entity_id: Option<i64>,
        before: Option<Value>,
        after: Option<Value>,
    ) -> Result<i64, AppError> {
        let mut entry = NewAuditEntry::new(ctx.org_id, ctx.actor_id, action, entity_type)
            .with_request_id(ctx.request_id);
        if let Some(id) = entity_id {
            entry = entry.with_entity_id(id);
        }
        if let Some(before) = before {
            entry = entry.with_before(before);
        }
        if let Some(after) = after {
            entry = entry.with_after(after);
        }
        self.record(&entry).await
    }
}

/// Đọc audit log theo bộ lọc (chỉ đọc, lọc org_id bắt buộc, mới nhất trước).
pub async fn fetch_audit_logs(pool: &PgPool, query: &AuditQuery) -> AuditResult<Vec<AuditEntry>> {
    let rows = sqlx::query(
        "select id, org_id, actor_id, action, entity_type, entity_id, before, after, \
                request_id, host(ip) as ip, user_agent, created_at \
         from roodle_audit_log \
         where org_id = $1 \
           and ($2::text is null or action = $2) \
           and ($3::text is null or entity_type = $3) \
           and ($4::bigint is null or entity_id = $4) \
           and ($5::bigint is null or actor_id = $5) \
           and ($6::uuid is null or request_id = $6) \
           and ($7::bigint is null or id < $7) \
         order by id desc \
         limit $8",
    )
    .bind(query.org_id.get())
    .bind(query.action.as_deref())
    .bind(query.entity_type.as_deref())
    .bind(query.entity_id)
    .bind(query.actor_id.map(UserId::get))
    .bind(query.request_id)
    .bind(query.before_id)
    .bind(query.clamped_limit())
    .fetch_all(pool)
    .await?;

    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        entries.push(AuditEntry {
            id: row.try_get("id")?,
            org_id: row.try_get("org_id")?,
            actor_id: row.try_get("actor_id")?,
            action: row.try_get("action")?,
            entity_type: row.try_get("entity_type")?,
            entity_id: row.try_get("entity_id")?,
            before: row.try_get("before")?,
            after: row.try_get("after")?,
            request_id: row.try_get("request_id")?,
            ip: row.try_get("ip")?,
            user_agent: row.try_get("user_agent")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(entries)
}

fn valid_action(action: &str) -> bool {
    let mut chars = action.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() || action.len() > 100 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '.' | '-'))
}

fn valid_entity_type(entity_type: &str) -> bool {
    let mut chars = entity_type.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() || entity_type.len() > 64 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_action_and_entity_type() {
        let entry = NewAuditEntry::new(OrgId::new(1), None, "user.update", "user");
        assert!(entry.validate().is_ok());

        let mut bad_action = entry.clone();
        bad_action.action = "User.Update".into();
        assert!(matches!(
            bad_action.validate(),
            Err(AuditError::Validation(_))
        ));

        let mut bad_entity = entry.clone();
        bad_entity.entity_type = "bad-type".into();
        assert!(matches!(
            bad_entity.validate(),
            Err(AuditError::Validation(_))
        ));

        let mut bad_before = entry.clone();
        bad_before.before = Some(json!(["not", "object"]));
        assert!(matches!(
            bad_before.validate(),
            Err(AuditError::Validation(_))
        ));

        let mut bad_ip = entry;
        bad_ip.ip = Some("not-an-ip".into());
        assert!(matches!(bad_ip.validate(), Err(AuditError::Validation(_))));
    }

    #[test]
    fn sanitizes_before_after_and_user_agent() {
        let entry = NewAuditEntry::new(OrgId::new(1), Some(UserId::new(7)), "user.create", "user")
            .with_before(json!({"email": "old@example.edu", "password": "hunter2"}))
            .with_after(json!({"email": "new@example.edu", "api_token": "rl3_secret0123456789"}))
            .with_user_agent("Mozilla contact old@example.edu");
        let clean = entry.sanitized();
        let before = clean.before.unwrap().to_string();
        let after = clean.after.unwrap().to_string();
        assert!(!before.contains("hunter2"));
        assert!(!before.contains("old@example.edu"));
        assert!(!after.contains("rl3_secret0123456789"));
        assert!(!after.contains("new@example.edu"));
        assert!(!clean.user_agent.unwrap().contains("old@example.edu"));
    }
}
