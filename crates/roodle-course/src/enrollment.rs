//! Miền ghi danh (enrollment) của core LMS.
//!
//! Bước roadmap `enrollment-service-api` (P3, order 29). Gồm:
//! - State machine: `pending -> active`, `active -> suspended|completed|withdrawn`,
//!   `suspended -> active|withdrawn`; `completed`/`withdrawn`/`cancelled` là
//!   trạng thái kết thúc. Chuyển sai trả `DomainError::InvalidTransition` (409 Conflict).
//! - Enrollment sources are modeled by [`EnrollmentSource`] (`manual`,
//!   `import`, `sync`, ...) so import adapters can call the service with the
//!   matching source.
//! - Unique `(course_id, user_id)` do DB đảm bảo (race-safe); service map
//!   `23505` thành `AppError::Conflict` (409), không tự pre-check.
//! - Outbox `enrollment.confirmed` ghi cùng transaction khi ghi danh và
//!   `enrollment.withdrawn` ghi cùng transaction khi rút khỏi khóa học.
//!
//! Quy ước ADR 0001: service sở hữu transaction, repo nhận `&mut *tx`, không có
//! trait `Repository<T>`.

#![allow(clippy::explicit_auto_deref)]

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, CourseId, DomainError, EnrollmentStatus, InfraError, OrgId,
    RequestContext, SystemClock, UserId,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::model::{clamp_cursor_limit, CursorPage};
use crate::repo;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// ID bản ghi ghi danh (`roodle_enrollment.id`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct EnrollmentId(i64);

impl EnrollmentId {
    /// Tạo ID không kiểm tra (dữ liệu nội bộ đã hợp lệ).
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Tạo ID có kiểm tra `raw > 0`.
    pub fn try_new(raw: i64) -> Result<Self, DomainError> {
        if raw > 0 {
            Ok(Self(raw))
        } else {
            Err(DomainError::invalid_value("EnrollmentId", raw.to_string()))
        }
    }

    /// Giá trị thô.
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl From<i64> for EnrollmentId {
    fn from(raw: i64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for EnrollmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for EnrollmentId {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let raw: i64 = value
            .trim()
            .parse()
            .map_err(|_| DomainError::invalid_value("EnrollmentId", value))?;
        Self::try_new(raw)
    }
}

/// Nguồn ghi danh (`roodle_enrollment.source`).
///
/// `manual` (admin-created), `import` (file or read-only adapter), and `sync`
/// (periodic SIS/cohort sync) are the main core sources; `self`, `api`,
/// `cohort`, and `moodle` are retained for imported data compatibility.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EnrollmentSource {
    /// Quản trị/giảng viên ghi danh thủ công.
    Manual,
    /// Student self-enrollment.
    #[serde(rename = "self")]
    SelfService,
    /// Nhập từ file/adapter một lần.
    Import,
    /// Tạo qua REST API.
    Api,
    /// Sinh từ cohort.
    Cohort,
    /// Đồng bộ định kỳ (adapter SIS/cohort).
    Sync,
    /// Import từ Moodle (read-only adapter).
    Moodle,
}

impl EnrollmentSource {
    /// Mã ổn định trong DB/JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::SelfService => "self",
            Self::Import => "import",
            Self::Api => "api",
            Self::Cohort => "cohort",
            Self::Sync => "sync",
            Self::Moodle => "moodle",
        }
    }

    /// Parse mã nguồn; giá trị lạ trả `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "manual" => Ok(Self::Manual),
            "self" => Ok(Self::SelfService),
            "import" => Ok(Self::Import),
            "api" => Ok(Self::Api),
            "cohort" => Ok(Self::Cohort),
            "sync" => Ok(Self::Sync),
            "moodle" => Ok(Self::Moodle),
            other => Err(DomainError::invalid_value("EnrollmentSource", other)),
        }
    }
}

impl fmt::Display for EnrollmentSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Kiểm tra chuyển trạng thái ghi danh hợp lệ.
///
/// - `pending -> active | withdrawn`
/// - `active -> suspended | completed | withdrawn`
/// - `suspended -> active | withdrawn`
/// - `completed`, `withdrawn`, `cancelled` là trạng thái kết thúc.
pub fn ensure_enrollment_transition(
    current: EnrollmentStatus,
    next: EnrollmentStatus,
) -> Result<(), DomainError> {
    let allowed = matches!(
        (current, next),
        (EnrollmentStatus::Pending, EnrollmentStatus::Active)
            | (EnrollmentStatus::Pending, EnrollmentStatus::Withdrawn)
            | (EnrollmentStatus::Active, EnrollmentStatus::Suspended)
            | (EnrollmentStatus::Active, EnrollmentStatus::Completed)
            | (EnrollmentStatus::Active, EnrollmentStatus::Withdrawn)
            | (EnrollmentStatus::Suspended, EnrollmentStatus::Active)
            | (EnrollmentStatus::Suspended, EnrollmentStatus::Withdrawn)
    );
    if allowed {
        Ok(())
    } else {
        Err(DomainError::invalid_transition(
            "enrollment",
            current.as_str(),
            next.as_str(),
        ))
    }
}

/// Input ghi danh một người học vào khóa học.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollInput {
    /// Người học (phải thuộc cùng `org_id` với khóa học).
    pub user_id: UserId,
    /// Nguồn ghi danh (`manual`/`import`/`sync`...).
    pub source: EnrollmentSource,
    /// Bắt đầu hiệu lực (tùy chọn).
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc hiệu lực (tùy chọn, phải sau `start_at` nếu cả hai có).
    pub end_at: Option<DateTime<Utc>>,
}

/// Input ghi danh đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedEnroll {
    /// Người học.
    pub user_id: UserId,
    /// Nguồn đã chuẩn hóa.
    pub source: EnrollmentSource,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
}

/// Validate thuần input ghi danh (chưa chạm DB).
pub fn validate_enroll(input: &EnrollInput) -> Result<ValidatedEnroll, DomainError> {
    if input.user_id.get() <= 0 {
        return Err(DomainError::invalid_value(
            "user_id",
            input.user_id.get().to_string(),
        ));
    }
    if let (Some(start), Some(end)) = (input.start_at, input.end_at) {
        if end <= start {
            return Err(DomainError::invalid_value(
                "end_at",
                tr(Lang::En, "course.must_be_after_start_at"),
            ));
        }
    }
    Ok(ValidatedEnroll {
        user_id: input.user_id,
        source: input.source,
        start_at: input.start_at,
        end_at: input.end_at,
    })
}

/// Bản ghi ghi danh (`roodle_enrollment`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentRecord {
    /// `roodle_enrollment.id`.
    pub id: EnrollmentId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Người học.
    pub user_id: UserId,
    /// Trạng thái ghi danh.
    pub status: EnrollmentStatus,
    /// Nguồn ghi danh.
    pub source: EnrollmentSource,
    /// Thời điểm ghi danh.
    pub enrolled_at: DateTime<Utc>,
    /// Bắt đầu hiệu lực.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc hiệu lực.
    pub end_at: Option<DateTime<Utc>>,
    /// Thời điểm hoàn thành (chỉ có khi `status = completed`).
    pub completed_at: Option<DateTime<Utc>>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Bộ lọc danh sách ghi danh theo khóa học (cursor keyset theo `id`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollmentListFilter {
    /// Khóa học cần xem danh sách.
    pub course_id: CourseId,
    /// Lọc theo người học.
    pub user_id: Option<UserId>,
    /// Lọc theo trạng thái.
    pub status: Option<EnrollmentStatus>,
    /// Cursor: chỉ lấy bản ghi có `id > cursor`.
    pub cursor: Option<i64>,
    /// Số bản ghi mỗi trang (kẹp `1..=MAX_LIMIT`).
    pub limit: Option<u32>,
}

/// Payload JSON của event outbox `enrollment.confirmed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentConfirmedPayload {
    /// Bản ghi ghi danh vừa tạo.
    pub enrollment_id: EnrollmentId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Người học.
    pub user_id: UserId,
    /// Nguồn ghi danh.
    pub source: EnrollmentSource,
}

/// Payload JSON của event outbox `enrollment.withdrawn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentWithdrawnPayload {
    /// Bản ghi ghi danh vừa rút.
    pub enrollment_id: EnrollmentId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Người học.
    pub user_id: UserId,
    /// Nguồn ghi danh.
    pub source: EnrollmentSource,
}

/// Payload typed của event ghi danh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnrollmentEventPayload {
    /// `enrollment.confirmed`.
    Confirmed(EnrollmentConfirmedPayload),
    /// `enrollment.withdrawn`.
    Withdrawn(EnrollmentWithdrawnPayload),
}

/// Event outbox typed cho ghi danh.
#[derive(Clone, Debug)]
pub struct EnrollmentEvent {
    /// Mã event toàn cục (UNIQUE trong `roodle_outbox.event_id`).
    pub event_id: Uuid,
    /// Loại event đã chuẩn hóa.
    pub event_type: &'static str,
    /// Loại aggregate.
    pub aggregate_type: &'static str,
    /// ID aggregate (bản ghi ghi danh).
    pub aggregate_id: EnrollmentId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Thời điểm phát sinh.
    pub occurred_at: DateTime<Utc>,
    /// Payload typed.
    pub payload: EnrollmentEventPayload,
}

impl EnrollmentEvent {
    /// Loại event cố định cho `enrollment.confirmed`.
    pub const CONFIRMED: &'static str = "enrollment.confirmed";
    /// Loại event cố định cho `enrollment.withdrawn`.
    pub const WITHDRAWN: &'static str = "enrollment.withdrawn";
    /// Loại aggregate cố định.
    pub const AGGREGATE_TYPE: &'static str = "enrollment";

    /// Event `enrollment.confirmed`.
    pub fn confirmed(record: &EnrollmentRecord, occurred_at: DateTime<Utc>) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            event_type: Self::CONFIRMED,
            aggregate_type: Self::AGGREGATE_TYPE,
            aggregate_id: record.id,
            org_id: record.org_id,
            occurred_at,
            payload: EnrollmentEventPayload::Confirmed(EnrollmentConfirmedPayload {
                enrollment_id: record.id,
                org_id: record.org_id,
                course_id: record.course_id,
                user_id: record.user_id,
                source: record.source,
            }),
        }
    }

    /// Event `enrollment.withdrawn`.
    pub fn withdrawn(record: &EnrollmentRecord, occurred_at: DateTime<Utc>) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            event_type: Self::WITHDRAWN,
            aggregate_type: Self::AGGREGATE_TYPE,
            aggregate_id: record.id,
            org_id: record.org_id,
            occurred_at,
            payload: EnrollmentEventPayload::Withdrawn(EnrollmentWithdrawnPayload {
                enrollment_id: record.id,
                org_id: record.org_id,
                course_id: record.course_id,
                user_id: record.user_id,
                source: record.source,
            }),
        }
    }
}

fn enrollment_db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

struct EnrollmentServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service ghi danh: state machine + unique constraint + outbox trong cùng
/// transaction. Authorize theo RBAC (`enrollment.read`/`enrollment.manage`)
/// với scope site/category/course trong org hiện tại.
#[derive(Clone)]
pub struct EnrollmentService {
    inner: Arc<EnrollmentServiceInner>,
}

impl EnrollmentService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(EnrollmentServiceInner { pool, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Authorize `capability` trên khóa học `course_id` trong org của `ctx`.
    /// Khóa học không thuộc org → `404`.
    async fn authorize(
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
            .map_err(|error| enrollment_db_err("enrollment.authorize.acquire", error))?;

        let Some(course) = repo::find_course(&mut conn, ctx.org_id, course_id).await? else {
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
        .map_err(|error| enrollment_db_err("enrollment.authorize.grants", error))?;

        let course_scope = course_id.get();
        let category_scope = course.category_id.get();
        let allowed = rows.iter().any(|row| {
            use sqlx::Row;
            let scope_type: String = row.get("scope_type");
            let scope_id: i64 = row.get("scope_id");
            match scope_type.as_str() {
                "site" => true,
                "category" => scope_id == category_scope,
                "course" => scope_id == course_scope,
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

    /// Liệt kê ghi danh của khóa học (cursor keyset `id`). Cần
    /// `enrollment.read` trên khóa học.
    pub async fn list(
        &self,
        ctx: &RequestContext,
        filter: EnrollmentListFilter,
    ) -> Result<CursorPage<EnrollmentRecord>, AppError> {
        self.authorize(ctx, Capability::EnrollmentRead, filter.course_id)
            .await?;
        let limit = clamp_cursor_limit(filter.limit);
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| enrollment_db_err("enrollment.list.acquire", error))?;
        let rows =
            repo::list_enrollments(&mut conn, ctx.org_id, &filter, i64::from(limit) + 1).await?;
        Ok(CursorPage::from_rows(rows, limit, |row| row.id.get()))
    }

    /// Ghi danh người học vào khóa học.
    ///
    /// - Validate ngày `start_at < end_at` (sai → 422 `invalid_value`).
    /// - Trùng `(course_id, user_id)` → `409 Conflict` (unique DB, race-safe).
    /// - Ghi `enrollment.confirmed` ra outbox cùng transaction.
    pub async fn enroll(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        input: EnrollInput,
    ) -> Result<EnrollmentRecord, AppError> {
        let valid = validate_enroll(&input).map_err(AppError::from)?;
        self.authorize(ctx, Capability::EnrollmentManage, course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| enrollment_db_err("begin enroll", error))?;
        // Khóa học phải còn tồn tại trong org (authorize đã kiểm, kiểm lại
        // trong transaction để tránh race với xóa).
        if repo::find_course(&mut *tx, ctx.org_id, course_id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound);
        }
        let record = repo::insert_enrollment(&mut *tx, ctx.org_id, course_id, &valid).await?;
        let event = EnrollmentEvent::confirmed(&record, self.now());
        repo::enqueue_enrollment_outbox(&mut *tx, &event).await?;
        tx.commit()
            .await
            .map_err(|error| enrollment_db_err("commit enroll", error))?;
        Ok(record)
    }

    /// Chuyển `pending|active -> suspended`. Cần `enrollment.manage`.
    pub async fn suspend(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        enrollment_id: EnrollmentId,
    ) -> Result<EnrollmentRecord, AppError> {
        self.transition(ctx, course_id, enrollment_id, EnrollmentStatus::Suspended)
            .await
    }

    /// Chuyển `active -> completed` (đặt `completed_at`). Cần
    /// `enrollment.manage`.
    pub async fn complete(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        enrollment_id: EnrollmentId,
    ) -> Result<EnrollmentRecord, AppError> {
        self.transition(ctx, course_id, enrollment_id, EnrollmentStatus::Completed)
            .await
    }

    /// Chuyển `pending|active|suspended -> withdrawn` và phát
    /// `enrollment.withdrawn` ra outbox cùng transaction. Cần
    /// `enrollment.manage`.
    pub async fn withdraw(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        enrollment_id: EnrollmentId,
    ) -> Result<EnrollmentRecord, AppError> {
        self.transition(ctx, course_id, enrollment_id, EnrollmentStatus::Withdrawn)
            .await
    }

    /// Khôi phục `suspended -> active`. Cần `enrollment.manage`.
    pub async fn resume(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        enrollment_id: EnrollmentId,
    ) -> Result<EnrollmentRecord, AppError> {
        self.transition(ctx, course_id, enrollment_id, EnrollmentStatus::Active)
            .await
    }

    async fn transition(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        enrollment_id: EnrollmentId,
        next: EnrollmentStatus,
    ) -> Result<EnrollmentRecord, AppError> {
        self.authorize(ctx, Capability::EnrollmentManage, course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| enrollment_db_err("begin enrollment.transition", error))?;
        let current = repo::find_enrollment(&mut *tx, ctx.org_id, course_id, enrollment_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_enrollment_transition(current.status, next).map_err(AppError::from)?;
        let completed_at = if next == EnrollmentStatus::Completed {
            Some(self.now())
        } else {
            None
        };
        let updated = repo::set_enrollment_status(
            &mut *tx,
            ctx.org_id,
            course_id,
            enrollment_id,
            next,
            completed_at,
        )
        .await?
        .ok_or(AppError::NotFound)?;
        if next == EnrollmentStatus::Withdrawn {
            let event = EnrollmentEvent::withdrawn(&updated, self.now());
            repo::enqueue_enrollment_outbox(&mut *tx, &event).await?;
        }
        tx.commit()
            .await
            .map_err(|error| enrollment_db_err("commit enrollment.transition", error))?;
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_matrix() {
        use EnrollmentStatus::*;
        for (from, to) in [
            (Pending, Active),
            (Pending, Withdrawn),
            (Active, Suspended),
            (Active, Completed),
            (Active, Withdrawn),
            (Suspended, Active),
            (Suspended, Withdrawn),
        ] {
            assert!(
                ensure_enrollment_transition(from, to).is_ok(),
                "{from:?} -> {to:?} must be valid"
            );
        }
        for (from, to) in [
            (Active, Pending),
            (Active, Active),
            (Suspended, Completed),
            (Suspended, Suspended),
            (Completed, Active),
            (Completed, Withdrawn),
            (Withdrawn, Active),
            (Withdrawn, Suspended),
            (Withdrawn, Withdrawn),
            (Cancelled, Active),
        ] {
            let err =
                ensure_enrollment_transition(from, to).expect_err("transition must be rejected");
            assert!(
                matches!(
                    err,
                    DomainError::InvalidTransition {
                        entity: "enrollment",
                        ..
                    }
                ),
                "wrong error for {from:?} -> {to:?}: {err:?}"
            );
        }
    }

    #[test]
    fn source_round_trip() {
        for source in [
            EnrollmentSource::Manual,
            EnrollmentSource::Import,
            EnrollmentSource::Sync,
            EnrollmentSource::SelfService,
            EnrollmentSource::Api,
            EnrollmentSource::Cohort,
            EnrollmentSource::Moodle,
        ] {
            assert_eq!(EnrollmentSource::parse(source.as_str()).unwrap(), source);
        }
        assert!(EnrollmentSource::parse("bogus").is_err());
    }

    #[test]
    fn validate_dates() {
        let base = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 1, 0, 0, 0).unwrap();
        let ok = validate_enroll(&EnrollInput {
            user_id: UserId::new(5),
            source: EnrollmentSource::Manual,
            start_at: Some(base),
            end_at: Some(base + chrono::Duration::days(30)),
        })
        .unwrap();
        assert_eq!(ok.source, EnrollmentSource::Manual);

        let bad = validate_enroll(&EnrollInput {
            user_id: UserId::new(5),
            source: EnrollmentSource::Import,
            start_at: Some(base),
            end_at: Some(base),
        });
        assert!(matches!(
            bad,
            Err(DomainError::InvalidValue {
                field: "end_at",
                ..
            })
        ));

        let bad_user = validate_enroll(&EnrollInput {
            user_id: UserId::new(0),
            source: EnrollmentSource::Sync,
            start_at: None,
            end_at: None,
        });
        assert!(matches!(
            bad_user,
            Err(DomainError::InvalidValue {
                field: "user_id",
                ..
            })
        ));
    }
}
