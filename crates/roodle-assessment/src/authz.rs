//! Kiểm quyền theo khóa học dùng chung cho các service trong
//! `roodle-assessment` (assignment, rubric, gradebook).
//!
//! Quy tắc: người dùng phải có `capability` qua role đang hoạt động, với scope
//! `site`, `category` của khóa học, hoặc `course` đúng khóa học; khóa học phải
//! thuộc `ctx.org_id` (nếu không → `404`).

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr_fmt, Lang};
use roodle_core::{AppError, Capability, CourseId, DomainError, OrgId, RequestContext, UserId};
use sqlx::{PgPool, Row};

/// Kiểm tra `ctx.actor` có `capability` trên `course_id` hay không.
///
/// Trả `401` khi ẩn danh, `403` khi thiếu quyền, `404` khi khóa học không
/// thuộc tổ chức của request.
pub async fn authorize_course_capability(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    capability: Capability,
    course_id: CourseId,
) -> Result<UserId, AppError> {
    let actor = ctx.require_actor().map_err(AppError::from)?;
    if !ctx.allows_capability(capability) {
        return Err(AppError::forbidden(tr_fmt(
            Lang::En,
            "assessment.token_missing_permission_arg0",
            &[("arg0", (capability.as_str()).to_string())],
        )));
    }
    let mut conn = pool.acquire().await.map_err(|error| {
        AppError::from(roodle_core::InfraError::database(
            "authz.acquire",
            error.to_string(),
        ))
    })?;
    authorize_on_conn(&mut conn, ctx.org_id, actor, now, capability, course_id).await
}

async fn authorize_on_conn(
    conn: &mut sqlx::PgConnection,
    org_id: OrgId,
    actor: UserId,
    now: DateTime<Utc>,
    capability: Capability,
    course_id: CourseId,
) -> Result<UserId, AppError> {
    let category_id: Option<i64> = sqlx::query_scalar(
        "select category_id from roodle_course \
         where org_id = $1 and id = $2 and deleted_at is null",
    )
    .bind(org_id.get())
    .bind(course_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| {
        AppError::from(roodle_core::InfraError::database(
            "authz.course",
            error.to_string(),
        ))
    })?;
    let Some(category_id) = category_id else {
        return Err(AppError::NotFound);
    };

    let rows = sqlx::query(
        "select ur.scope_type, ur.scope_id \
         from roodle_user_role ur \
         join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
         join roodle_role_capability rc on rc.role_id = r.id \
         join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
         where ur.org_id = $1 and ur.user_id = $2 and rc.capability = $3 \
           and u.deleted_at is null and u.status = 'active' \
           and (ur.expires_at is null or ur.expires_at > $4)",
    )
    .bind(org_id.get())
    .bind(actor.get())
    .bind(capability.as_str())
    .bind(now)
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| {
        AppError::from(roodle_core::InfraError::database(
            "authz.grants",
            error.to_string(),
        ))
    })?;

    let allowed = rows.iter().any(|row| {
        let scope_type: String = row.get("scope_type");
        let scope_id: i64 = row.get("scope_id");
        match scope_type.as_str() {
            "site" => true,
            "category" => scope_id == category_id,
            "course" => scope_id == course_id.get(),
            _ => false,
        }
    });
    if allowed {
        Ok(actor)
    } else {
        Err(AppError::forbidden(tr_fmt(
            Lang::En,
            "common.missing_permission_arg0",
            &[("arg0", (capability.as_str()).to_string())],
        )))
    }
}

/// Đảm bảo `capability` không bị chặn bởi API token (dùng khi không cần đọc
/// khóa học). Trả actor hoặc lỗi 401/403.
pub fn ensure_token_capability(
    ctx: &RequestContext,
    capability: Capability,
) -> Result<UserId, DomainError> {
    let actor = ctx.require_actor()?;
    if !ctx.allows_capability(capability) {
        return Err(DomainError::forbidden(tr_fmt(
            Lang::En,
            "assessment.token_missing_permission_arg0",
            &[("arg0", (capability.as_str()).to_string())],
        )));
    }
    Ok(actor)
}
