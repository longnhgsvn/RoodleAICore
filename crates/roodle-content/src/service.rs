//! Service miền nội dung: đọc/cập nhật nội dung chi tiết (page/url/folder/book)
//! gắn với `roodle_activity`, authorize trong service, optimistic lock version.
//!
//! Activity base (tạo/move/xóa/registry) thuộc `roodle-course` (crate miền
//! khác nên không phụ thuộc chéo theo R4); miền này sở hữu payload bảng con và
//! các thao tác đọc/sửa chi tiết.

#![allow(clippy::explicit_auto_deref)]

use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    ActivityId, AppError, Capability, Clock, CourseId, DomainError, InfraError, OrgId,
    RequestContext, SystemClock,
};
use sqlx::{PgPool, Row};

use crate::model::{
    validate_book, validate_folder, validate_page, validate_url, ContentPayload, UpdateContentInput,
};
use crate::repo;
use roodle_core::i18n::{tr, tr_fmt, Lang};

fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

struct ContentServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service nội dung chi tiết theo activity.
#[derive(Clone)]
pub struct ContentService {
    inner: Arc<ContentServiceInner>,
}

impl ContentService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn.
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(ContentServiceInner { pool, clock }),
        }
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Authorize `capability` trên khóa học `course_id` trong org của `ctx`.
    async fn authorize_course(
        &self,
        ctx: &RequestContext,
        capability: Capability,
        course_id: CourseId,
    ) -> Result<(), AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| db_err("content.authorize.acquire", error))?;
        let category_id: Option<i64> = sqlx::query_scalar(
            "select category_id from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| db_err("content.authorize.course", error))?;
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
        .bind(ctx.org_id.get())
        .bind(actor.get())
        .bind(capability.as_str())
        .bind(self.now())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| db_err("content.authorize.grants", error))?;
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
            Ok(())
        } else {
            Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.missing_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )))
        }
    }

    async fn activity_context(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<(String, CourseId), AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| db_err("content.activity.acquire", error))?;
        let row = sqlx::query(
            "select kind, course_id from roodle_activity \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| db_err("content.activity.find", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        Ok((
            row.get::<String, _>("kind"),
            CourseId::new(row.get("course_id")),
        ))
    }

    /// Đọc nội dung chi tiết cần `content.read` trên khóa học chứa activity.
    pub async fn get_content(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<ContentPayload, AppError> {
        let (kind, course_id) = self.activity_context(ctx, activity_id).await?;
        self.authorize_course(ctx, Capability::ContentRead, course_id)
            .await?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| db_err("content.get.acquire", error))?;
        repo::load_content(&mut conn, ctx.org_id, activity_id, &kind).await
    }

    /// Cập nhật nội dung chi tiết có optimistic lock `roodle_activity.version`.
    /// Cần `content.manage`; course đã archive bị chặn 422.
    pub async fn update_content(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        expected_version: i32,
        input: UpdateContentInput,
    ) -> Result<ContentPayload, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        let (kind, course_id) = self.activity_context(ctx, activity_id).await?;
        self.authorize_course(ctx, Capability::ContentManage, course_id)
            .await?;
        if input.kind() != kind {
            return Err(AppError::from(DomainError::invalid_value(
                "content",
                tr_fmt(
                    Lang::En,
                    "common.content_arg0_does_not_match_kind_arg1",
                    &[
                        ("arg0", (input.kind()).to_string()),
                        ("arg1", (kind).to_string()),
                    ],
                ),
            )));
        }
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| db_err("begin update_content", error))?;
        let course_status: String = sqlx::query_scalar(
            "select status::text from roodle_course where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| db_err("update_content.course", error))?;
        if course_status == "archived" {
            return Err(AppError::from(DomainError::rule_violation(
                "course.status",
                tr(Lang::En, "common.course_is_archived_and_cannot_be_edited"),
            )));
        }
        let bumped: Option<i64> = sqlx::query_scalar(
            "update roodle_activity set version = version + 1 \
             where org_id = $1 and id = $2 and version = $3 and deleted_at is null \
             returning id",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .bind(expected_version)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| db_err("update_content.bump_activity", error))?;
        if bumped.is_none() {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "common.version_conflict_expected_expected_version",
                &[("expected_version", (expected_version).to_string())],
            )));
        }
        let payload = match input {
            UpdateContentInput::Page(page) => {
                let valid = validate_page(&page).map_err(AppError::from)?;
                ContentPayload::Page(
                    repo::update_page(&mut *tx, ctx.org_id, activity_id, &valid).await?,
                )
            }
            UpdateContentInput::Url(url) => {
                let valid = validate_url(&url).map_err(AppError::from)?;
                ContentPayload::Url(
                    repo::update_url(&mut *tx, ctx.org_id, activity_id, &valid).await?,
                )
            }
            UpdateContentInput::Folder(folder) => {
                let valid = validate_folder(&folder).map_err(AppError::from)?;
                ContentPayload::Folder(
                    repo::update_folder(&mut *tx, ctx.org_id, activity_id, &valid).await?,
                )
            }
            UpdateContentInput::Book(book) => {
                let valid = validate_book(&book).map_err(AppError::from)?;
                ContentPayload::Book(
                    repo::update_book(&mut *tx, ctx.org_id, activity_id, &valid).await?,
                )
            }
        };
        tx.commit()
            .await
            .map_err(|error| db_err("commit update_content", error))?;
        Ok(payload)
    }

    /// Helper giữ OrgId được dùng trong tài liệu/route sau này.
    pub fn org_of(ctx: &RequestContext) -> OrgId {
        ctx.org_id
    }
}
