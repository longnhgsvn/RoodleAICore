//! Attendance (điểm danh) của core LMS (schema `roodle_*`).
//!
//! Bước roadmap `attendance-domain` (P4, order 38). Phạm vi:
//! - Bảng `roodle_attendance_session`, `roodle_attendance_record` đã có sẵn
//!   trong `migrations_core/0001_init.sql` (không cần migration mới).
//! - Trạng thái buổi: `scheduled -> open -> closed`, có thể hủy
//!   (`cancelled`) từ `scheduled`/`open`; `closed`/`cancelled` là trạng thái
//!   kết thúc. Chuyển sai trả `DomainError::InvalidTransition` (409).
//! - Trạng thái điểm danh: `present`, `absent`, `late`, `excused` (khớp CHECK
//!   `roodle_attendance_record_status_check`).
//! - Unique `(session_id, user_id)` do khóa chính DB đảm bảo; service map
//!   `23505` thành `AppError::Conflict` (409), không tự pre-check.
//! - Service tạo buổi, đổi trạng thái buổi, điểm danh, sửa/xóa có audit
//!   (`roodle_audit_log` ghi cùng transaction), kiểm tra ghi danh học viên
//!   (`roodle_enrollment.status = 'active'`) trước khi điểm danh.
//! - API đọc: `list_sessions`, `session_records`, `attendance_report` cho
//!   teacher (có `assessment.manage`) và student (cần `assessment.read` +
//!   ghi danh `active`, chỉ thấy dữ liệu của mình).
//!
//! Quy ước ADR 0001: service sở hữu transaction, repo nhận
//! `&mut PgConnection`, không có trait `Repository<T>`.
//!
//! Công thức báo cáo (làm tròn 4 chữ số, `MidpointAwayFromZero`):
//! - `attended = present + late` (có mặt hoặc đi muộn).
//! - `recorded = present + absent + late + excused`.
//! - `attendance_rate = attended * 100 / recorded` (0 nếu `recorded = 0`).
//! - `total_sessions` chỉ đếm buổi không bị `cancelled`.

#![allow(clippy::explicit_auto_deref)]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, CourseId, DomainError, OrgId, RequestContext, SystemClock, UserId,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::authz::authorize_course_capability;
use crate::rubric::{infra_err, map_db_error, round_grade};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Độ dài tối đa tiêu đề buổi điểm danh.
pub const MAX_TITLE_LEN: usize = 200;

/// Độ dài tối đa ghi chú điểm danh.
pub const MAX_NOTE_LEN: usize = 1000;

/// Số buổi trả về mặc định khi liệt kê.
pub const DEFAULT_SESSION_LIMIT: i64 = 100;

/// Số buổi trả về tối đa khi liệt kê.
pub const MAX_SESSION_LIMIT: i64 = 500;

const SESSION_COLUMNS: &str = "id, org_id, course_id, section_id, title, starts_at, \
                               ends_at, status, created_by, created_at, updated_at";

const RECORD_COLUMNS: &str = "session_id, user_id, org_id, status, note, recorded_by, recorded_at";

// ===========================================================================
// Enum trạng thái
// ===========================================================================

/// Trạng thái điểm danh của một học viên trong một buổi.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttendanceStatus {
    /// Có mặt.
    Present,
    /// Vắng.
    Absent,
    /// Đi muộn.
    Late,
    /// Vắng có phép.
    Excused,
}

impl AttendanceStatus {
    /// Tất cả trạng thái hợp lệ.
    pub const ALL: &'static [Self] = &[Self::Present, Self::Absent, Self::Late, Self::Excused];

    /// Mã ổn định khớp CHECK constraint DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Late => "late",
            Self::Excused => "excused",
        }
    }

    /// Parse mã trạng thái; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "present" => Ok(Self::Present),
            "absent" => Ok(Self::Absent),
            "late" => Ok(Self::Late),
            "excused" => Ok(Self::Excused),
            other => Err(DomainError::invalid_value(
                "attendance_status",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_present_absent_late_excused",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }

    /// Có được tính là tham gia buổi học (present hoặc late).
    pub const fn is_attended(self) -> bool {
        matches!(self, Self::Present | Self::Late)
    }
}

impl fmt::Display for AttendanceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttendanceStatus {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Trạng thái buổi điểm danh (`roodle_attendance_session.status`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttendanceSessionStatus {
    /// Đã lên lịch, chưa mở điểm danh.
    Scheduled,
    /// Đang mở điểm danh.
    Open,
    /// Đã chốt điểm danh.
    Closed,
    /// Đã hủy.
    Cancelled,
}

impl AttendanceSessionStatus {
    /// Tất cả trạng thái hợp lệ.
    pub const ALL: &'static [Self] = &[Self::Scheduled, Self::Open, Self::Closed, Self::Cancelled];

    /// Mã ổn định khớp CHECK constraint DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse mã trạng thái; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "scheduled" => Ok(Self::Scheduled),
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(DomainError::invalid_value(
                "attendance_session_status",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_scheduled_open_closed_cancelled",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }

    /// Trạng thái kết thúc (không thể chuyển tiếp).
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Cancelled)
    }

    /// Kiểm tra chuyển trạng thái hợp lệ.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Scheduled, Self::Open)
                | (Self::Scheduled, Self::Cancelled)
                | (Self::Open, Self::Closed)
                | (Self::Open, Self::Cancelled)
        )
    }
}

impl fmt::Display for AttendanceSessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttendanceSessionStatus {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Kiểm tra chuyển trạng thái buổi điểm danh; sai trả
/// `DomainError::InvalidTransition` (409).
pub fn ensure_session_transition(
    current: AttendanceSessionStatus,
    next: AttendanceSessionStatus,
) -> Result<(), DomainError> {
    if current.can_transition_to(next) {
        Ok(())
    } else {
        Err(DomainError::invalid_transition(
            "attendance_session",
            current.as_str(),
            next.as_str(),
        ))
    }
}

// ===========================================================================
// Validate thuần
// ===========================================================================

fn normalize_title(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::invalid_value(
            "title",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    if trimmed.chars().count() > MAX_TITLE_LEN {
        return Err(DomainError::invalid_value(
            "title",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_title_len_characters",
                &[("MAX_TITLE_LEN", (MAX_TITLE_LEN).to_string())],
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_note(raw: Option<&str>) -> Result<Option<String>, DomainError> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_NOTE_LEN {
        return Err(DomainError::invalid_value(
            "note",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_note_len_characters",
                &[("MAX_NOTE_LEN", (MAX_NOTE_LEN).to_string())],
            ),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Input tạo buổi điểm danh.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSessionInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Section (tùy chọn; phải thuộc cùng khóa học).
    pub section_id: Option<i64>,
    /// Tiêu đề buổi.
    pub title: String,
    /// Bắt đầu.
    pub starts_at: DateTime<Utc>,
    /// Kết thúc (phải sau `starts_at`).
    pub ends_at: DateTime<Utc>,
}

/// Input tạo buổi đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedSessionInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Section.
    pub section_id: Option<i64>,
    /// Tiêu đề đã trim.
    pub title: String,
    /// Bắt đầu.
    pub starts_at: DateTime<Utc>,
    /// Kết thúc.
    pub ends_at: DateTime<Utc>,
}

/// Validate thuần input tạo buổi điểm danh.
pub fn validate_create_session(
    input: &CreateSessionInput,
) -> Result<ValidatedSessionInput, DomainError> {
    let title = normalize_title(&input.title)?;
    if input.ends_at <= input.starts_at {
        return Err(DomainError::invalid_value(
            "ends_at",
            tr(Lang::En, "assessment.must_be_after_starts_at"),
        ));
    }
    if let Some(section_id) = input.section_id {
        if section_id <= 0 {
            return Err(DomainError::invalid_value(
                "section_id",
                tr(Lang::En, "common.must_be_0"),
            ));
        }
    }
    Ok(ValidatedSessionInput {
        course_id: input.course_id,
        section_id: input.section_id,
        title,
        starts_at: input.starts_at,
        ends_at: input.ends_at,
    })
}

/// Input điểm danh (tạo bản ghi mới).
#[derive(Clone, Debug, PartialEq)]
pub struct MarkAttendanceInput {
    /// Buổi điểm danh.
    pub session_id: i64,
    /// Học viên.
    pub user_id: UserId,
    /// Trạng thái.
    pub status: AttendanceStatus,
    /// Ghi chú (tùy chọn).
    pub note: Option<String>,
}

/// Input sửa bản ghi điểm danh.
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateAttendanceInput {
    /// Buổi điểm danh.
    pub session_id: i64,
    /// Học viên.
    pub user_id: UserId,
    /// Trạng thái mới.
    pub status: AttendanceStatus,
    /// Ghi chú mới (`None` = xóa ghi chú).
    pub note: Option<String>,
}

/// Bộ lọc liệt kê buổi điểm danh.
#[derive(Clone, Debug, PartialEq)]
pub struct ListSessionsInput {
    /// Khóa học.
    pub course_id: CourseId,
    /// Chỉ lấy buổi `starts_at >= from`.
    pub from: Option<DateTime<Utc>>,
    /// Chỉ lấy buổi `starts_at <= to`.
    pub to: Option<DateTime<Utc>>,
    /// Lọc theo trạng thái.
    pub status: Option<AttendanceSessionStatus>,
    /// Giới hạn (mặc định [`DEFAULT_SESSION_LIMIT`], tối đa [`MAX_SESSION_LIMIT`]).
    pub limit: Option<i64>,
}

// ===========================================================================
// Bản ghi
// ===========================================================================

/// Buổi điểm danh (`roodle_attendance_session`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendanceSessionRecord {
    /// `roodle_attendance_session.id`.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Section (tùy chọn).
    pub section_id: Option<i64>,
    /// Tiêu đề.
    pub title: String,
    /// Bắt đầu.
    pub starts_at: DateTime<Utc>,
    /// Kết thúc.
    pub ends_at: DateTime<Utc>,
    /// Trạng thái buổi.
    pub status: AttendanceSessionStatus,
    /// Người tạo.
    pub created_by: Option<UserId>,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Bản ghi điểm danh (`roodle_attendance_record`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendanceRecord {
    /// Buổi điểm danh.
    pub session_id: i64,
    /// Học viên.
    pub user_id: UserId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Trạng thái điểm danh.
    pub status: AttendanceStatus,
    /// Ghi chú.
    pub note: Option<String>,
    /// Người ghi nhận.
    pub recorded_by: Option<UserId>,
    /// Ghi nhận lúc.
    pub recorded_at: DateTime<Utc>,
}

/// Đối tượng xem dữ liệu điểm danh.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttendanceAudience {
    /// Giảng viên/quản trị (có `assessment.manage`): thấy toàn bộ.
    Teacher,
    /// Học viên: chỉ thấy dữ liệu của mình.
    Student,
}

/// Một dòng trong bảng điểm danh một buổi (học viên + trạng thái nếu có).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendanceRecordView {
    /// Học viên.
    pub user_id: UserId,
    /// Trạng thái; `None` = chưa điểm danh.
    pub status: Option<AttendanceStatus>,
    /// Ghi chú.
    pub note: Option<String>,
    /// Người ghi nhận.
    pub recorded_by: Option<UserId>,
    /// Ghi nhận lúc.
    pub recorded_at: Option<DateTime<Utc>>,
}

/// Kết quả xem điểm danh một buổi.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAttendanceView {
    /// Buổi điểm danh.
    pub session: AttendanceSessionRecord,
    /// Đối tượng xem.
    pub audience: AttendanceAudience,
    /// Số học viên đang ghi danh `active` của khóa học.
    pub enrolled_count: usize,
    /// Các dòng điểm danh (teacher: toàn bộ học viên; student: chỉ mình).
    pub records: Vec<AttendanceRecordView>,
}

/// Tổng hợp điểm danh của một học viên trong khóa học.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudentAttendanceSummary {
    /// Học viên.
    pub user_id: UserId,
    /// Số buổi có mặt.
    pub present: i64,
    /// Số buổi vắng.
    pub absent: i64,
    /// Số buổi đi muộn.
    pub late: i64,
    /// Số buổi vắng có phép.
    pub excused: i64,
    /// Tổng số bản ghi điểm danh (`present + absent + late + excused`).
    pub recorded: i64,
    /// Số buổi có mặt hoặc đi muộn (`present + late`).
    pub attended: i64,
    /// Tổng số buổi không bị hủy trong khóa học.
    pub total_sessions: i64,
    /// Tỉ lệ tham gia phần trăm (4 chữ số thập phân).
    pub attendance_rate: Decimal,
}

/// Báo cáo điểm danh cơ bản của khóa học.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendanceReport {
    /// Khóa học.
    pub course_id: CourseId,
    /// Đối tượng xem.
    pub audience: AttendanceAudience,
    /// Số buổi không bị hủy.
    pub sessions_count: i64,
    /// Tổng số bản ghi điểm danh trong các buổi không bị hủy.
    pub recorded: i64,
    /// Tổng số lượt tham gia (`present + late`).
    pub attended: i64,
    /// Tỉ lệ tham gia toàn khóa (phần trăm, 4 chữ số thập phân).
    pub attendance_rate: Decimal,
    /// Tổng hợp theo từng học viên.
    pub per_student: Vec<StudentAttendanceSummary>,
}

/// Tính tỉ lệ tham gia phần trăm `attended * 100 / recorded`, làm tròn 4 chữ
/// số thập phân; `recorded <= 0` trả `0`.
pub fn attendance_rate(attended: i64, recorded: i64) -> Decimal {
    if recorded <= 0 {
        return Decimal::ZERO;
    }
    let value = Decimal::from(attended) * Decimal::from(100) / Decimal::from(recorded);
    round_grade(value)
}

// ===========================================================================
// Row mapping + helper DB
// ===========================================================================

fn session_from_row(row: &PgRow) -> Result<AttendanceSessionRecord, AppError> {
    let status: String = row.get("status");
    let raw_org: i64 = row.get("org_id");
    let raw_course: i64 = row.get("course_id");
    let raw_created_by: Option<i64> = row.get("created_by");
    Ok(AttendanceSessionRecord {
        id: row.get("id"),
        org_id: OrgId::new(raw_org),
        course_id: CourseId::new(raw_course),
        section_id: row.get("section_id"),
        title: row.get("title"),
        starts_at: row.get("starts_at"),
        ends_at: row.get("ends_at"),
        status: AttendanceSessionStatus::parse(&status).map_err(AppError::from)?,
        created_by: raw_created_by.map(UserId::new),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn record_from_row(row: &PgRow) -> Result<AttendanceRecord, AppError> {
    let status: String = row.get("status");
    let raw_org: i64 = row.get("org_id");
    let raw_user: i64 = row.get("user_id");
    let raw_recorded_by: Option<i64> = row.get("recorded_by");
    Ok(AttendanceRecord {
        session_id: row.get("session_id"),
        user_id: UserId::new(raw_user),
        org_id: OrgId::new(raw_org),
        status: AttendanceStatus::parse(&status).map_err(AppError::from)?,
        note: row.get("note"),
        recorded_by: raw_recorded_by.map(UserId::new),
        recorded_at: row.get("recorded_at"),
    })
}

async fn fetch_session(
    conn: &mut PgConnection,
    org_id: OrgId,
    session_id: i64,
) -> Result<Option<AttendanceSessionRecord>, AppError> {
    let sql = format!(
        "select {SESSION_COLUMNS} from roodle_attendance_session \
         where org_id = $1 and id = $2"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| infra_err("attendance.session.load", error))?;
    row.as_ref().map(session_from_row).transpose()
}

async fn fetch_session_for_update(
    conn: &mut PgConnection,
    org_id: OrgId,
    session_id: i64,
) -> Result<Option<AttendanceSessionRecord>, AppError> {
    let sql = format!(
        "select {SESSION_COLUMNS} from roodle_attendance_session \
         where org_id = $1 and id = $2 for update"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| infra_err("attendance.session.load_for_update", error))?;
    row.as_ref().map(session_from_row).transpose()
}

async fn fetch_record_for_update(
    conn: &mut PgConnection,
    org_id: OrgId,
    session_id: i64,
    user_id: UserId,
) -> Result<Option<AttendanceRecord>, AppError> {
    let sql = format!(
        "select {RECORD_COLUMNS} from roodle_attendance_record \
         where org_id = $1 and session_id = $2 and user_id = $3 for update"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(session_id)
        .bind(user_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| infra_err("attendance.record.load_for_update", error))?;
    row.as_ref().map(record_from_row).transpose()
}

fn record_snapshot(record: &AttendanceRecord) -> Value {
    json!({
        "session_id": record.session_id,
        "user_id": record.user_id.get(),
        "status": record.status.as_str(),
        "note": record.note,
    })
}

fn session_snapshot(session: &AttendanceSessionRecord) -> Value {
    json!({
        "course_id": session.course_id.get(),
        "title": session.title,
        "starts_at": session.starts_at,
        "ends_at": session.ends_at,
        "status": session.status.as_str(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn insert_audit(
    conn: &mut PgConnection,
    ctx: &RequestContext,
    actor: UserId,
    action: &str,
    entity_type: &str,
    entity_id: Option<i64>,
    before: Option<Value>,
    after: Option<Value>,
    at: DateTime<Utc>,
) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_audit_log \
           (org_id, actor_id, action, entity_type, entity_id, before, after, \
            request_id, created_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(ctx.org_id.get())
    .bind(actor.get())
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(before)
    .bind(after)
    .bind(ctx.request_id)
    .bind(at)
    .execute(&mut *conn)
    .await
    .map_err(|error| infra_err("attendance.audit.insert", error))?;
    Ok(())
}

/// Kiểm tra học viên tồn tại trong org và có ghi danh `active` trong khóa học.
async fn ensure_active_enrollment(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    user_id: UserId,
) -> Result<(), AppError> {
    let status: Option<String> = sqlx::query_scalar(
        "select e.status from roodle_enrollment e \
         join roodle_user u on u.org_id = e.org_id and u.id = e.user_id \
         where e.org_id = $1 and e.course_id = $2 and e.user_id = $3 \
           and u.deleted_at is null",
    )
    .bind(org_id.get())
    .bind(course_id.get())
    .bind(user_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("attendance.enrollment", error))?;
    match status.as_deref() {
        Some("active") => Ok(()),
        Some(_) => Err(AppError::from(DomainError::invalid_value(
            "user_id",
            tr(Lang::En, "assessment.course_enrollment_is_not_active"),
        ))),
        None => Err(AppError::from(DomainError::invalid_value(
            "user_id",
            tr(
                Lang::En,
                "assessment.user_is_not_enrolled_in_the_course_or_not_in_the_organization",
            ),
        ))),
    }
}

async fn actor_is_manager(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    course_id: CourseId,
) -> Result<bool, AppError> {
    match authorize_course_capability(pool, now, ctx, Capability::AssessmentManage, course_id).await
    {
        Ok(_) => Ok(true),
        Err(AppError::Forbidden { .. }) => Ok(false),
        Err(other) => Err(other),
    }
}

/// Xác định quyền đọc dữ liệu điểm danh của khóa học: trả `(actor, manager)`.
///
/// - Ẩn danh → 401; thiếu `assessment.read` → 403; khóa học khác org → 404.
/// - Không phải manager (không có `assessment.manage`) thì phải có ghi danh
///   `active` trong khóa học, nếu không → 403.
async fn resolve_read_access(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    course_id: CourseId,
) -> Result<(UserId, bool), AppError> {
    let actor =
        authorize_course_capability(pool, now, ctx, Capability::AssessmentRead, course_id).await?;
    let manager = actor_is_manager(pool, now, ctx, course_id).await?;
    if manager {
        return Ok((actor, true));
    }
    let mut conn = pool
        .acquire()
        .await
        .map_err(|error| infra_err("attendance.read.acquire", error))?;
    let status: Option<String> = sqlx::query_scalar(
        "select status from roodle_enrollment \
         where org_id = $1 and course_id = $2 and user_id = $3",
    )
    .bind(ctx.org_id.get())
    .bind(course_id.get())
    .bind(actor.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| infra_err("attendance.read.enrollment", error))?;
    match status.as_deref() {
        Some("active") => Ok((actor, false)),
        Some(_) => Err(AppError::forbidden(tr(
            Lang::En,
            "assessment.course_enrollment_is_not_active",
        ))),
        None => Err(AppError::forbidden(tr(
            Lang::En,
            "assessment.not_enrolled_in_the_course",
        ))),
    }
}

// ===========================================================================
// Service
// ===========================================================================

struct AttendanceServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service điểm danh: buổi, bản ghi, audit và báo cáo cơ bản.
#[derive(Clone)]
pub struct AttendanceService {
    inner: Arc<AttendanceServiceInner>,
}

impl AttendanceService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(AttendanceServiceInner { pool, clock }),
        }
    }

    /// Pool nội bộ (dùng cho test/service ghép).
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Tạo buổi điểm danh (trạng thái `scheduled`). Cần `assessment.manage`
    /// trên khóa học. Ghi audit `attendance.session.create`.
    pub async fn create_session(
        &self,
        ctx: &RequestContext,
        input: CreateSessionInput,
    ) -> Result<AttendanceSessionRecord, AppError> {
        let valid = validate_create_session(&input).map_err(AppError::from)?;
        let now = self.now();
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            valid.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.session.begin", error))?;

        if let Some(section_id) = valid.section_id {
            let section_ok: Option<i64> = sqlx::query_scalar(
                "select id from roodle_course_section \
                 where org_id = $1 and course_id = $2 and id = $3",
            )
            .bind(ctx.org_id.get())
            .bind(valid.course_id.get())
            .bind(section_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("attendance.session.section", error))?;
            if section_ok.is_none() {
                return Err(AppError::from(DomainError::invalid_value(
                    "section_id",
                    tr(Lang::En, "assessment.section_does_not_belong_to_the_course"),
                )));
            }
        }

        let sql = format!(
            "insert into roodle_attendance_session \
               (org_id, course_id, section_id, title, starts_at, ends_at, \
                status, created_by, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, 'scheduled', $7, $8, $8) \
             returning {SESSION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(valid.course_id.get())
            .bind(valid.section_id)
            .bind(&valid.title)
            .bind(valid.starts_at)
            .bind(valid.ends_at)
            .bind(actor.get())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("insert roodle_attendance_session", error))?;
        let session = session_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.session.create",
            "attendance_session",
            Some(session.id),
            None,
            Some(session_snapshot(&session)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.session.commit", error))?;
        Ok(session)
    }

    /// Đổi trạng thái buổi điểm danh theo state machine. Ghi audit
    /// `attendance.session.status` (before/after).
    pub async fn set_session_status(
        &self,
        ctx: &RequestContext,
        session_id: i64,
        next: AttendanceSessionStatus,
    ) -> Result<AttendanceSessionRecord, AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.status.acquire", error))?;
        let Some(current) = fetch_session(&mut conn, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            current.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.status.begin", error))?;
        let Some(before) = fetch_session_for_update(&mut tx, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        ensure_session_transition(before.status, next).map_err(AppError::from)?;
        let sql = format!(
            "update roodle_attendance_session set status = $3, updated_at = $4 \
             where org_id = $1 and id = $2 returning {SESSION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(session_id)
            .bind(next.as_str())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_attendance_session.status", error))?;
        let after = session_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.session.status",
            "attendance_session",
            Some(session_id),
            Some(session_snapshot(&before)),
            Some(session_snapshot(&after)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.status.commit", error))?;
        Ok(after)
    }

    /// Xóa buổi điểm danh (cascade bản ghi điểm danh). Ghi audit
    /// `attendance.session.delete` với snapshot trước khi xóa.
    pub async fn delete_session(
        &self,
        ctx: &RequestContext,
        session_id: i64,
    ) -> Result<(), AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.session.delete.acquire", error))?;
        let Some(current) = fetch_session(&mut conn, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            current.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.session.delete.begin", error))?;
        let Some(before) = fetch_session_for_update(&mut tx, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        let deleted =
            sqlx::query("delete from roodle_attendance_session where org_id = $1 and id = $2")
                .bind(ctx.org_id.get())
                .bind(session_id)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_error("delete roodle_attendance_session", error))?;
        if deleted.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.session.delete",
            "attendance_session",
            Some(session_id),
            Some(session_snapshot(&before)),
            None,
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.session.delete.commit", error))?;
        Ok(())
    }

    /// Liệt kê buổi điểm danh của khóa học theo thời gian bắt đầu tăng dần.
    ///
    /// Teacher thấy mọi buổi; student phải ghi danh `active` và vẫn thấy các
    /// buổi của khóa học. Khóa học khác org → 404; thiếu quyền → 403.
    pub async fn list_sessions(
        &self,
        ctx: &RequestContext,
        filter: ListSessionsInput,
    ) -> Result<Vec<AttendanceSessionRecord>, AppError> {
        let now = self.now();
        resolve_read_access(&self.inner.pool, now, ctx, filter.course_id).await?;
        if let (Some(from), Some(to)) = (filter.from, filter.to) {
            if to < from {
                return Err(AppError::from(DomainError::invalid_value(
                    "to",
                    tr(Lang::En, "assessment.must_be_from"),
                )));
            }
        }
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_SESSION_LIMIT)
            .clamp(1, MAX_SESSION_LIMIT);

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.list.acquire", error))?;
        let sql = format!(
            "select {SESSION_COLUMNS} from roodle_attendance_session \
             where org_id = $1 and course_id = $2 \
               and ($3::timestamptz is null or starts_at >= $3) \
               and ($4::timestamptz is null or starts_at <= $4) \
               and ($5::text is null or status = $5) \
             order by starts_at asc, id asc limit $6"
        );
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(filter.course_id.get())
            .bind(filter.from)
            .bind(filter.to)
            .bind(filter.status.map(|status| status.as_str()))
            .bind(limit)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("list roodle_attendance_session", error))?;
        rows.iter().map(session_from_row).collect()
    }

    /// Điểm danh một học viên trong buổi (tạo bản ghi mới).
    ///
    /// - Cần `assessment.manage` trên khóa học của buổi.
    /// - Buổi `cancelled` bị từ chối (rule violation 422).
    /// - Học viên phải thuộc org và có ghi danh `active` trong khóa học.
    /// - Trùng `(session_id, user_id)` → `AppError::Conflict` (409) nhờ khóa
    ///   chính DB (map `23505`).
    /// - Ghi audit `attendance.record.create` cùng transaction.
    pub async fn mark_attendance(
        &self,
        ctx: &RequestContext,
        input: MarkAttendanceInput,
    ) -> Result<AttendanceRecord, AppError> {
        let note = normalize_note(input.note.as_deref()).map_err(AppError::from)?;
        if input.session_id <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "session_id",
                tr(Lang::En, "common.must_be_0"),
            )));
        }
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.mark.acquire", error))?;
        let Some(session) = fetch_session(&mut conn, ctx.org_id, input.session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            session.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.mark.begin", error))?;
        let Some(current) = fetch_session_for_update(&mut tx, ctx.org_id, input.session_id).await?
        else {
            return Err(AppError::NotFound);
        };
        if current.status == AttendanceSessionStatus::Cancelled {
            return Err(AppError::from(DomainError::rule_violation(
                "attendance.session",
                tr(
                    Lang::En,
                    "assessment.session_is_cancelled_attendance_cannot_be_recorded",
                ),
            )));
        }
        ensure_active_enrollment(&mut tx, ctx.org_id, current.course_id, input.user_id).await?;

        let sql = format!(
            "insert into roodle_attendance_record \
               (session_id, user_id, org_id, status, note, recorded_by, recorded_at) \
             values ($1, $2, $3, $4, $5, $6, $7) returning {RECORD_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(input.session_id)
            .bind(input.user_id.get())
            .bind(ctx.org_id.get())
            .bind(input.status.as_str())
            .bind(note.as_deref())
            .bind(actor.get())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("insert roodle_attendance_record", error))?;
        let record = record_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.record.create",
            "attendance_record",
            Some(input.session_id),
            None,
            Some(record_snapshot(&record)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.mark.commit", error))?;
        Ok(record)
    }

    /// Sửa bản ghi điểm danh đã có; ghi audit `attendance.record.update` với
    /// before/after. Cần `assessment.manage`; bản ghi không tồn tại → 404.
    pub async fn update_attendance(
        &self,
        ctx: &RequestContext,
        input: UpdateAttendanceInput,
    ) -> Result<AttendanceRecord, AppError> {
        let note = normalize_note(input.note.as_deref()).map_err(AppError::from)?;
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.update.acquire", error))?;
        let Some(session) = fetch_session(&mut conn, ctx.org_id, input.session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            session.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.update.begin", error))?;
        let Some(before) =
            fetch_record_for_update(&mut tx, ctx.org_id, input.session_id, input.user_id).await?
        else {
            return Err(AppError::NotFound);
        };
        let sql = format!(
            "update roodle_attendance_record \
             set status = $4, note = $5, recorded_by = $6, recorded_at = $7 \
             where org_id = $1 and session_id = $2 and user_id = $3 \
             returning {RECORD_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(input.session_id)
            .bind(input.user_id.get())
            .bind(input.status.as_str())
            .bind(note.as_deref())
            .bind(actor.get())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_attendance_record", error))?;
        let after = record_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.record.update",
            "attendance_record",
            Some(input.session_id),
            Some(record_snapshot(&before)),
            Some(record_snapshot(&after)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.update.commit", error))?;
        Ok(after)
    }

    /// Xóa bản ghi điểm danh; ghi audit `attendance.record.delete` với snapshot
    /// trước khi xóa. Cần `assessment.manage`; không tồn tại → 404.
    pub async fn delete_attendance(
        &self,
        ctx: &RequestContext,
        session_id: i64,
        user_id: UserId,
    ) -> Result<(), AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.delete.acquire", error))?;
        let Some(session) = fetch_session(&mut conn, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            session.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("attendance.delete.begin", error))?;
        let Some(before) =
            fetch_record_for_update(&mut tx, ctx.org_id, session_id, user_id).await?
        else {
            return Err(AppError::NotFound);
        };
        let deleted = sqlx::query(
            "delete from roodle_attendance_record \
             where org_id = $1 and session_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(session_id)
        .bind(user_id.get())
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("delete roodle_attendance_record", error))?;
        if deleted.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "attendance.record.delete",
            "attendance_record",
            Some(session_id),
            Some(record_snapshot(&before)),
            None,
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("attendance.delete.commit", error))?;
        Ok(())
    }

    /// Xem điểm danh một buổi.
    ///
    /// Teacher (có `assessment.manage`): thấy toàn bộ học viên đang ghi danh
    /// `active` (kèm bản ghi nếu có) và các bản ghi của học viên đã rời lớp.
    /// Student: chỉ thấy dòng của chính mình.
    pub async fn session_records(
        &self,
        ctx: &RequestContext,
        session_id: i64,
    ) -> Result<SessionAttendanceView, AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.session_records.acquire", error))?;
        let Some(session) = fetch_session(&mut conn, ctx.org_id, session_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let (actor, manager) =
            resolve_read_access(&self.inner.pool, now, ctx, session.course_id).await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.session_records.conn", error))?;
        let enrolled_ids: Vec<i64> = sqlx::query_scalar(
            "select user_id from roodle_enrollment \
             where org_id = $1 and course_id = $2 and status = 'active' \
             order by user_id",
        )
        .bind(ctx.org_id.get())
        .bind(session.course_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("attendance.session_records.enrollments", error))?;

        let sql = format!(
            "select {RECORD_COLUMNS} from roodle_attendance_record \
             where org_id = $1 and session_id = $2 order by user_id"
        );
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(session_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("attendance.session_records.records", error))?;
        let mut existing: BTreeMap<i64, AttendanceRecord> = BTreeMap::new();
        for row in &rows {
            let record = record_from_row(row)?;
            existing.insert(record.user_id.get(), record);
        }

        let audience = if manager {
            AttendanceAudience::Teacher
        } else {
            AttendanceAudience::Student
        };

        let mut records = Vec::new();
        if manager {
            let mut seen = BTreeMap::new();
            for raw_user_id in &enrolled_ids {
                let record = existing.get(raw_user_id);
                seen.insert(*raw_user_id, true);
                records.push(record_view(UserId::new(*raw_user_id), record));
            }
            for (raw_user_id, record) in &existing {
                if !seen.contains_key(raw_user_id) {
                    records.push(record_view(record.user_id, Some(record)));
                }
            }
        } else {
            records.push(record_view(actor, existing.get(&actor.get())));
        }

        Ok(SessionAttendanceView {
            session,
            audience,
            enrolled_count: enrolled_ids.len(),
            records,
        })
    }

    /// Báo cáo tỉ lệ điểm danh cơ bản của khóa học.
    ///
    /// Teacher thấy mọi học viên đang ghi danh `active` (cộng học viên đã có
    /// bản ghi); student chỉ thấy dòng của mình. Các buổi `cancelled` không
    /// được tính vào `sessions_count` và bị loại khỏi mọi phép đếm.
    pub async fn attendance_report(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
    ) -> Result<AttendanceReport, AppError> {
        let now = self.now();
        let (actor, manager) = resolve_read_access(&self.inner.pool, now, ctx, course_id).await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("attendance.report.acquire", error))?;

        let sessions_count: i64 = sqlx::query_scalar(
            "select count(*) from roodle_attendance_session \
             where org_id = $1 and course_id = $2 and status <> 'cancelled'",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| map_db_error("attendance.report.sessions", error))?;

        let rows = sqlx::query(
            "select r.user_id, r.status, count(*)::bigint as n \
             from roodle_attendance_record r \
             join roodle_attendance_session s \
               on s.org_id = r.org_id and s.id = r.session_id \
             where s.org_id = $1 and s.course_id = $2 and s.status <> 'cancelled' \
             group by r.user_id, r.status",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("attendance.report.records", error))?;

        // user_id -> [present, absent, late, excused]
        let mut counts: HashMap<i64, [i64; 4]> = HashMap::new();
        for row in &rows {
            let raw_user: i64 = row.get("user_id");
            let status_text: String = row.get("status");
            let n: i64 = row.get("n");
            let status = AttendanceStatus::parse(&status_text).map_err(AppError::from)?;
            let slot = counts.entry(raw_user).or_insert([0; 4]);
            match status {
                AttendanceStatus::Present => slot[0] += n,
                AttendanceStatus::Absent => slot[1] += n,
                AttendanceStatus::Late => slot[2] += n,
                AttendanceStatus::Excused => slot[3] += n,
            }
        }

        let user_ids: Vec<i64> = if manager {
            let enrolled: Vec<i64> = sqlx::query_scalar(
                "select user_id from roodle_enrollment \
                 where org_id = $1 and course_id = $2 and status = 'active' \
                 order by user_id",
            )
            .bind(ctx.org_id.get())
            .bind(course_id.get())
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("attendance.report.enrollments", error))?;
            let mut ids: BTreeMap<i64, bool> = enrolled.into_iter().map(|id| (id, true)).collect();
            for raw_user_id in counts.keys() {
                ids.insert(*raw_user_id, true);
            }
            ids.into_keys().collect()
        } else {
            vec![actor.get()]
        };

        let mut total_recorded = 0i64;
        let mut total_attended = 0i64;
        let mut per_student = Vec::with_capacity(user_ids.len());
        for raw_user_id in user_ids {
            let [present, absent, late, excused] =
                counts.get(&raw_user_id).copied().unwrap_or([0; 4]);
            let attended = present + late;
            let recorded = present + absent + late + excused;
            total_recorded += recorded;
            total_attended += attended;
            per_student.push(StudentAttendanceSummary {
                user_id: UserId::new(raw_user_id),
                present,
                absent,
                late,
                excused,
                recorded,
                attended,
                total_sessions: sessions_count,
                attendance_rate: attendance_rate(attended, recorded),
            });
        }

        Ok(AttendanceReport {
            course_id,
            audience: if manager {
                AttendanceAudience::Teacher
            } else {
                AttendanceAudience::Student
            },
            sessions_count,
            recorded: total_recorded,
            attended: total_attended,
            attendance_rate: attendance_rate(total_attended, total_recorded),
            per_student,
        })
    }
}

fn record_view(user_id: UserId, record: Option<&AttendanceRecord>) -> AttendanceRecordView {
    match record {
        Some(record) => AttendanceRecordView {
            user_id,
            status: Some(record.status),
            note: record.note.clone(),
            recorded_by: record.recorded_by,
            recorded_at: Some(record.recorded_at),
        },
        None => AttendanceRecordView {
            user_id,
            status: None,
            note: None,
            recorded_by: None,
            recorded_at: None,
        },
    }
}
