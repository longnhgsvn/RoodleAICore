//! Assignment + submission state machine của core LMS (`roodle_*`).
//!
//! Bước roadmap `assignment-domain` (P4, order 35). Phạm vi:
//! - Bảng `roodle_assignment`, `roodle_submission`, `roodle_submission_file`
//!   (đã có trong `migrations_core/0001_init.sql`, không sửa migration cũ).
//! - State machine submission: `draft -> submitted -> graded -> returned`.
//!   Chuyển sai trả `DomainError::InvalidTransition` (409 Conflict).
//! - `attempt_no` unique theo `(assignment_id, user_id, attempt_no)` do DB đảm
//!   bảo; service tính `max(attempt_no) + 1`, map `23505` thành `AppError::Conflict`
//!   nên 2 request nộp đồng thời không thể tạo 2 bản ghi trùng.
//! - Validate thuần `due_at`/`cutoff_at` (`cutoff_at >= due_at`, chặn nộp sau
//!   `cutoff_at`, đánh dấu `late` khi quá `due_at`), `max_attempts` (0 = không
//!   giới hạn) và `submission_types` (`online_text`, `online_file`, `offline`).
//! - Outbox `assignment.submitted` / `assignment.graded` ghi cùng transaction
//!   với mutation submission.
//!
//! Quy ước ADR 0001: service sở hữu transaction, repo nhận `&mut PgConnection`,
//! không có trait `Repository<T>`.

#![allow(clippy::explicit_auto_deref)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{
    ActivityId, ActivityStatus, AppError, Capability, Clock, CourseId, CourseStatus, DomainError,
    FileId, InfraError, OrgId, RequestContext, SubmissionId, SubmissionStatus, SystemClock, UserId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// Số tệp tối đa được đính kèm trong một bài nộp.
pub const MAX_SUBMISSION_FILES: usize = 20;

/// Loại hình nộp bài (`roodle_assignment.submission_types`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubmissionType {
    /// Nộp văn bản trực tuyến.
    OnlineText,
    /// Nộp tệp đính kèm.
    OnlineFile,
    /// Bài làm trên lớp/giấy, giảng viên ghi nhận thủ công.
    Offline,
}

impl SubmissionType {
    /// Tất cả loại hợp lệ.
    pub const ALL: &'static [Self] = &[Self::OnlineText, Self::OnlineFile, Self::Offline];

    /// Mã ổn định trong DB/JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnlineText => "online_text",
            Self::OnlineFile => "online_file",
            Self::Offline => "offline",
        }
    }

    /// Parse mã loại nộp; giá trị lạ là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "online_text" => Ok(Self::OnlineText),
            "online_file" => Ok(Self::OnlineFile),
            "offline" => Ok(Self::Offline),
            other => Err(DomainError::invalid_value("submission_types", other)),
        }
    }
}

impl fmt::Display for SubmissionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SubmissionType {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Kiểm tra chuyển trạng thái bài nộp hợp lệ.
///
/// State machine tuyến tính theo yêu cầu nghiệp vụ:
/// - `draft -> submitted`
/// - `submitted -> graded`
/// - `graded -> returned`
///
/// `returned` là trạng thái kết thúc; học viên muốn làm lại thì tạo `attempt_no`
/// mới (nếu `max_attempts` cho phép). Mọi chuyển trạng thái khác trả
/// `DomainError::InvalidTransition` (409).
pub fn ensure_submission_transition(
    current: SubmissionStatus,
    next: SubmissionStatus,
) -> Result<(), DomainError> {
    let allowed = matches!(
        (current, next),
        (SubmissionStatus::Draft, SubmissionStatus::Submitted)
            | (SubmissionStatus::Submitted, SubmissionStatus::Graded)
            | (SubmissionStatus::Graded, SubmissionStatus::Returned)
    );
    if allowed {
        Ok(())
    } else {
        Err(DomainError::invalid_transition(
            "submission",
            current.as_str(),
            next.as_str(),
        ))
    }
}

/// Input tạo cấu hình assignment cho một activity đã có.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateAssignmentInput {
    /// Activity kind `assignment` đã tồn tại trong org.
    pub activity_id: ActivityId,
    /// Hạn nộp (mềm): quá thời điểm này bài vẫn nộp được (nếu chưa quá cutoff)
    /// nhưng bị đánh dấu `late`.
    pub due_at: Option<DateTime<Utc>>,
    /// Hạn chót (cứng): sau thời điểm này không nhận bài nộp.
    pub cutoff_at: Option<DateTime<Utc>>,
    /// Số lần nộp tối đa; 0 = không giới hạn.
    pub max_attempts: i32,
    /// Các loại nộp được chấp nhận (không rỗng, không trùng).
    pub submission_types: Vec<SubmissionType>,
    /// Grade item liên kết (tùy chọn, cùng org).
    pub grade_item_id: Option<i64>,
    /// Thiết lập mở rộng dạng JSON object.
    pub settings: Option<Value>,
}

/// Cấu hình assignment đã validate, sẵn sàng ghi DB.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedAssignmentConfig {
    /// Activity liên kết.
    pub activity_id: ActivityId,
    /// Hạn nộp mềm.
    pub due_at: Option<DateTime<Utc>>,
    /// Hạn chót cứng.
    pub cutoff_at: Option<DateTime<Utc>>,
    /// Số lần nộp tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Loại nộp đã chuẩn hóa.
    pub submission_types: Vec<SubmissionType>,
    /// Grade item liên kết.
    pub grade_item_id: Option<i64>,
    /// Settings JSON object.
    pub settings: Value,
}

/// Validate thuần cấu hình assignment (không cần DB).
pub fn validate_assignment(
    input: &CreateAssignmentInput,
) -> Result<ValidatedAssignmentConfig, DomainError> {
    if input.activity_id.get() <= 0 {
        return Err(DomainError::invalid_value(
            "activity_id",
            tr(Lang::En, "common.must_be_0"),
        ));
    }
    if input.max_attempts < 0 {
        return Err(DomainError::invalid_value(
            "max_attempts",
            tr(Lang::En, "assessment.must_not_be_negative_0_unlimited"),
        ));
    }
    if input.max_attempts > 1000 {
        return Err(DomainError::invalid_value(
            "max_attempts",
            tr(Lang::En, "assessment.at_most_1000"),
        ));
    }
    if input.submission_types.is_empty() {
        return Err(DomainError::invalid_value(
            "submission_types",
            tr(
                Lang::En,
                "assessment.must_have_at_least_one_submission_type",
            ),
        ));
    }
    let mut seen = HashSet::new();
    for kind in &input.submission_types {
        if !seen.insert(kind.as_str()) {
            return Err(DomainError::invalid_value(
                "submission_types",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_submission_type_arg0",
                    &[("arg0", (kind.as_str()).to_string())],
                ),
            ));
        }
    }
    if let (Some(due), Some(cutoff)) = (input.due_at, input.cutoff_at) {
        if cutoff < due {
            return Err(DomainError::invalid_value(
                "cutoff_at",
                tr(Lang::En, "assessment.must_be_due_at"),
            ));
        }
    }
    if let Some(grade_item_id) = input.grade_item_id {
        if grade_item_id <= 0 {
            return Err(DomainError::invalid_value(
                "grade_item_id",
                tr(Lang::En, "common.must_be_0"),
            ));
        }
    }
    let settings = match &input.settings {
        None => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return Err(DomainError::invalid_value(
                "settings",
                tr(Lang::En, "common.must_be_a_json_object"),
            ))
        }
    };
    Ok(ValidatedAssignmentConfig {
        activity_id: input.activity_id,
        due_at: input.due_at,
        cutoff_at: input.cutoff_at,
        max_attempts: input.max_attempts,
        submission_types: input.submission_types.clone(),
        grade_item_id: input.grade_item_id,
        settings,
    })
}

/// Input nội dung bài nộp (dùng cho cả lưu nháp và nộp).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubmitInput {
    /// Nội dung văn bản (chỉ hợp lệ khi assignment cho `online_text`).
    pub text_content: Option<String>,
    /// Tệp đính kèm (chỉ hợp lệ khi assignment cho `online_file`).
    pub file_ids: Vec<FileId>,
}

/// Input lưu nháp (cùng dạng với [`SubmitInput`]).
pub type DraftInput = SubmitInput;

/// Nội dung bài nộp đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedSubmissionContent {
    /// Văn bản đã trim (rỗng thành `None`).
    pub text_content: Option<String>,
    /// Danh sách tệp đã kiểm trùng/giới hạn.
    pub file_ids: Vec<FileId>,
}

/// Validate thuần nội dung bài nộp theo `submission_types` của assignment.
pub fn validate_submission_content(
    types: &[SubmissionType],
    text_content: Option<&str>,
    file_ids: &[FileId],
) -> Result<ValidatedSubmissionContent, DomainError> {
    let text = text_content
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    if file_ids.len() > MAX_SUBMISSION_FILES {
        return Err(DomainError::invalid_value(
            "file_ids",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_submission_files_files",
                &[("MAX_SUBMISSION_FILES", (MAX_SUBMISSION_FILES).to_string())],
            ),
        ));
    }
    let mut seen = HashSet::new();
    for file_id in file_ids {
        if file_id.get() <= 0 {
            return Err(DomainError::invalid_value(
                "file_ids",
                tr(Lang::En, "assessment.id_must_be_0"),
            ));
        }
        if !seen.insert(file_id.get()) {
            return Err(DomainError::invalid_value(
                "file_ids",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_file_arg0",
                    &[("arg0", (file_id.get()).to_string())],
                ),
            ));
        }
    }

    if text.is_some() && !types.contains(&SubmissionType::OnlineText) {
        return Err(DomainError::invalid_value(
            "text_content",
            tr(
                Lang::En,
                "assessment.assignment_does_not_allow_online_text_submission",
            ),
        ));
    }
    if !file_ids.is_empty() && !types.contains(&SubmissionType::OnlineFile) {
        return Err(DomainError::invalid_value(
            "file_ids",
            tr(
                Lang::En,
                "assessment.assignment_does_not_allow_file_attachments",
            ),
        ));
    }
    if text.is_none() && file_ids.is_empty() {
        return Err(DomainError::rule_violation(
            "submission.content",
            tr(
                Lang::En,
                "assessment.online_text_or_file_attachment_is_required",
            ),
        ));
    }
    Ok(ValidatedSubmissionContent {
        text_content: text,
        file_ids: file_ids.to_vec(),
    })
}

/// Input chấm điểm bài nộp.
#[derive(Clone, Debug, PartialEq)]
pub struct GradeInput {
    /// Điểm (>= 0, hữu hạn).
    pub grade: f64,
    /// Nhận xét (tùy chọn).
    pub feedback: Option<String>,
}

/// Validate thuần điểm chấm.
pub fn validate_grade(grade: f64) -> Result<f64, DomainError> {
    if !grade.is_finite() || !(0.0..=1_000_000.0).contains(&grade) {
        return Err(DomainError::invalid_value(
            "grade",
            tr_fmt(
                Lang::En,
                "assessment.grade_must_be_finite_within_0_1000000",
                &[("grade", (grade).to_string())],
            ),
        ));
    }
    Ok(grade)
}

/// Bản ghi cấu hình assignment (`roodle_assignment` + `course_id` từ activity).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentRecord {
    /// Activity id (cũng là PK `roodle_assignment.activity_id`).
    pub activity_id: ActivityId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khóa học của activity.
    pub course_id: CourseId,
    /// Hạn nộp mềm.
    pub due_at: Option<DateTime<Utc>>,
    /// Hạn chót cứng.
    pub cutoff_at: Option<DateTime<Utc>>,
    /// Số lần nộp tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Loại nộp được chấp nhận.
    pub submission_types: Vec<SubmissionType>,
    /// Grade item liên kết.
    pub grade_item_id: Option<i64>,
    /// Thiết lập mở rộng.
    pub settings: Value,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Bản ghi bài nộp (`roodle_submission` + tệp đính kèm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmissionRecord {
    /// ID bài nộp.
    pub id: SubmissionId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Assignment/activity id.
    pub assignment_id: ActivityId,
    /// Người nộp.
    pub user_id: UserId,
    /// Lần nộp thứ mấy (bắt đầu từ 1, unique trong assignment/user).
    pub attempt_no: i32,
    /// Trạng thái hiện tại.
    pub status: SubmissionStatus,
    /// Nội dung văn bản.
    pub text_content: Option<String>,
    /// Thời điểm nộp.
    pub submitted_at: Option<DateTime<Utc>>,
    /// Thời điểm chấm.
    pub graded_at: Option<DateTime<Utc>>,
    /// Người chấm.
    pub graded_by: Option<UserId>,
    /// Điểm.
    pub grade: Option<f64>,
    /// Nhận xét.
    pub feedback: Option<String>,
    /// Khóa lạc quan (tăng mỗi lần sửa).
    pub version: i32,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
    /// Tệp đính kèm theo thứ tự `position`.
    pub file_ids: Vec<FileId>,
}

/// Payload outbox `assignment.submitted`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentSubmittedPayload {
    /// ID bài nộp.
    pub submission_id: SubmissionId,
    /// Assignment/activity id.
    pub assignment_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Người nộp.
    pub user_id: UserId,
    /// Lần nộp.
    pub attempt_no: i32,
    /// Thời điểm nộp.
    pub submitted_at: DateTime<Utc>,
    /// Nộp sau `due_at` hay không.
    pub late: bool,
}

/// Event outbox `assignment.submitted`.
#[derive(Clone, Debug)]
pub struct AssignmentSubmittedEvent {
    /// Mã event toàn cục.
    pub event_id: Uuid,
    /// Thời điểm phát sinh.
    pub occurred_at: DateTime<Utc>,
    /// Tổ chức.
    pub org_id: OrgId,
    /// ID bài nộp.
    pub submission_id: SubmissionId,
    /// Payload typed.
    pub payload: AssignmentSubmittedPayload,
}

impl AssignmentSubmittedEvent {
    /// Loại event cố định.
    pub const EVENT_TYPE: &'static str = "assignment.submitted";
    /// Loại aggregate.
    pub const AGGREGATE_TYPE: &'static str = "submission";

    /// Dựng event từ bài nộp vừa chuyển sang `submitted`.
    pub fn new(record: &SubmissionRecord, late: bool, occurred_at: DateTime<Utc>) -> Self {
        let submitted_at = record.submitted_at.unwrap_or(occurred_at);
        Self {
            event_id: Uuid::new_v4(),
            occurred_at,
            org_id: record.org_id,
            submission_id: record.id,
            payload: AssignmentSubmittedPayload {
                submission_id: record.id,
                assignment_id: record.assignment_id,
                org_id: record.org_id,
                user_id: record.user_id,
                attempt_no: record.attempt_no,
                submitted_at,
                late,
            },
        }
    }

    fn into_outbox(self) -> OutboxRow {
        OutboxRow {
            event_id: self.event_id,
            event_type: Self::EVENT_TYPE,
            aggregate_type: Self::AGGREGATE_TYPE,
            aggregate_id: self.submission_id.get(),
            org_id: self.org_id,
            occurred_at: self.occurred_at,
            payload: serde_json::to_value(&self.payload).unwrap_or_else(|_| json!({})),
        }
    }
}

/// Payload outbox `assignment.graded`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentGradedPayload {
    /// ID bài nộp.
    pub submission_id: SubmissionId,
    /// Assignment/activity id.
    pub assignment_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Người nộp.
    pub user_id: UserId,
    /// Lần nộp.
    pub attempt_no: i32,
    /// Điểm.
    pub grade: Option<f64>,
    /// Người chấm.
    pub graded_by: Option<UserId>,
    /// Thời điểm chấm.
    pub graded_at: DateTime<Utc>,
}

/// Event outbox `assignment.graded`.
#[derive(Clone, Debug)]
pub struct AssignmentGradedEvent {
    /// Mã event toàn cục.
    pub event_id: Uuid,
    /// Thời điểm phát sinh.
    pub occurred_at: DateTime<Utc>,
    /// Tổ chức.
    pub org_id: OrgId,
    /// ID bài nộp.
    pub submission_id: SubmissionId,
    /// Payload typed.
    pub payload: AssignmentGradedPayload,
}

impl AssignmentGradedEvent {
    /// Loại event cố định.
    pub const EVENT_TYPE: &'static str = "assignment.graded";
    /// Loại aggregate.
    pub const AGGREGATE_TYPE: &'static str = "submission";

    /// Dựng event từ bài nộp vừa chuyển sang `graded`.
    pub fn new(record: &SubmissionRecord, occurred_at: DateTime<Utc>) -> Self {
        let graded_at = record.graded_at.unwrap_or(occurred_at);
        Self {
            event_id: Uuid::new_v4(),
            occurred_at,
            org_id: record.org_id,
            submission_id: record.id,
            payload: AssignmentGradedPayload {
                submission_id: record.id,
                assignment_id: record.assignment_id,
                org_id: record.org_id,
                user_id: record.user_id,
                attempt_no: record.attempt_no,
                grade: record.grade,
                graded_by: record.graded_by,
                graded_at,
            },
        }
    }

    fn into_outbox(self) -> OutboxRow {
        OutboxRow {
            event_id: self.event_id,
            event_type: Self::EVENT_TYPE,
            aggregate_type: Self::AGGREGATE_TYPE,
            aggregate_id: self.submission_id.get(),
            org_id: self.org_id,
            occurred_at: self.occurred_at,
            payload: serde_json::to_value(&self.payload).unwrap_or_else(|_| json!({})),
        }
    }
}

struct OutboxRow {
    event_id: Uuid,
    event_type: &'static str,
    aggregate_type: &'static str,
    aggregate_id: i64,
    org_id: OrgId,
    occurred_at: DateTime<Utc>,
    payload: Value,
}

// ===========================================================================
// Error mapping và row mapping
// ===========================================================================

fn map_db_error(operation: &'static str, error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &error {
        match db.code().as_deref() {
            Some("23505") => {
                return AppError::Conflict {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_unique_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23503") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_invalid_reference",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23514") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_data_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            _ => {}
        }
    }
    AppError::Infra(InfraError::database(operation, error.to_string()))
}

fn infra_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

fn submission_types_from_row(row: &PgRow) -> Result<Vec<SubmissionType>, AppError> {
    let raw: Vec<String> = row.get("submission_types");
    raw.iter()
        .map(|value| SubmissionType::parse(value))
        .collect::<Result<Vec<_>, _>>()
        .map_err(AppError::from)
}

fn assignment_from_row(row: &PgRow, course_id: CourseId) -> Result<AssignmentRecord, AppError> {
    Ok(AssignmentRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        course_id,
        due_at: row.get("due_at"),
        cutoff_at: row.get("cutoff_at"),
        max_attempts: row.get("max_attempts"),
        submission_types: submission_types_from_row(row)?,
        grade_item_id: row.get("grade_item_id"),
        settings: row.get("settings"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn submission_from_row(row: &PgRow, file_ids: Vec<FileId>) -> Result<SubmissionRecord, AppError> {
    let status =
        SubmissionStatus::parse(&row.get::<String, _>("status")).map_err(AppError::from)?;
    Ok(SubmissionRecord {
        id: SubmissionId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        assignment_id: ActivityId::new(row.get("assignment_id")),
        user_id: UserId::new(row.get("user_id")),
        attempt_no: row.get("attempt_no"),
        status,
        text_content: row.get("text_content"),
        submitted_at: row.get("submitted_at"),
        graded_at: row.get("graded_at"),
        graded_by: row.get::<Option<i64>, _>("graded_by").map(UserId::new),
        grade: row.get("grade"),
        feedback: row.get("feedback"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        file_ids,
    })
}

const SUBMISSION_COLUMNS: &str = "id, org_id, assignment_id, user_id, attempt_no, status, \
    text_content, submitted_at, graded_at, graded_by, \
    grade::double precision as grade, feedback, version, created_at, updated_at";

const ASSIGNMENT_COLUMNS: &str = "activity_id, org_id, due_at, cutoff_at, max_attempts, \
    submission_types, grade_item_id, settings, created_at, updated_at";

// ===========================================================================
// Repo (nhận &mut PgConnection từ transaction của service)
// ===========================================================================

async fn load_activity_context(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<Option<ActivityContext>, AppError> {
    let row = sqlx::query(
        "select course_id, kind, status, visible from roodle_activity \
         where org_id = $1 and id = $2 and deleted_at is null",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_activity", error))?;
    match row {
        None => Ok(None),
        Some(row) => {
            let status =
                ActivityStatus::parse(&row.get::<String, _>("status")).map_err(AppError::from)?;
            Ok(Some(ActivityContext {
                course_id: CourseId::new(row.get("course_id")),
                kind: row.get("kind"),
                status,
                visible: row.get("visible"),
            }))
        }
    }
}

async fn find_assignment(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<Option<AssignmentRecord>, AppError> {
    let row = sqlx::query(
        "select a.activity_id, a.org_id, act.course_id, a.due_at, a.cutoff_at, \
                a.max_attempts, a.submission_types, a.grade_item_id, a.settings, \
                a.created_at, a.updated_at \
         from roodle_assignment a \
         join roodle_activity act \
           on act.org_id = a.org_id and act.id = a.activity_id \
         where a.org_id = $1 and a.activity_id = $2 and act.deleted_at is null",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_assignment", error))?;
    match row {
        None => Ok(None),
        Some(row) => {
            let course_id = CourseId::new(row.get("course_id"));
            Ok(Some(assignment_from_row(&row, course_id)?))
        }
    }
}

async fn insert_assignment(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    valid: &ValidatedAssignmentConfig,
) -> Result<AssignmentRecord, AppError> {
    let type_codes: Vec<String> = valid
        .submission_types
        .iter()
        .map(|kind| kind.as_str().to_owned())
        .collect();
    let sql = format!(
        "insert into roodle_assignment \
           (activity_id, org_id, due_at, cutoff_at, max_attempts, submission_types, \
            grade_item_id, settings) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) \
         returning {ASSIGNMENT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(valid.activity_id.get())
        .bind(org_id.get())
        .bind(valid.due_at)
        .bind(valid.cutoff_at)
        .bind(valid.max_attempts)
        .bind(&type_codes)
        .bind(valid.grade_item_id)
        .bind(&valid.settings)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_assignment", error))?;
    assignment_from_row(&row, course_id)
}

async fn load_submission_file_ids(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<Vec<FileId>, AppError> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "select file_id from roodle_submission_file \
         where org_id = $1 and submission_id = $2 \
         order by \"position\", file_id",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("select roodle_submission_file", error))?;
    Ok(ids.into_iter().map(FileId::new).collect())
}

async fn find_submission(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<Option<SubmissionRecord>, AppError> {
    let sql = format!(
        "select {SUBMISSION_COLUMNS} from roodle_submission \
         where org_id = $1 and id = $2"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(submission_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_submission", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let file_ids = load_submission_file_ids(&mut *conn, org_id, submission_id).await?;
    Ok(Some(submission_from_row(&row, file_ids)?))
}

async fn find_submission_course(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<Option<CourseId>, AppError> {
    let course_id: Option<i64> = sqlx::query_scalar(
        "select act.course_id \
         from roodle_submission s \
         join roodle_assignment a \
           on a.org_id = s.org_id and a.activity_id = s.assignment_id \
         join roodle_activity act \
           on act.org_id = s.org_id and act.id = a.activity_id \
         where s.org_id = $1 and s.id = $2",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find submission course", error))?;
    Ok(course_id.map(CourseId::new))
}

async fn find_latest_draft(
    conn: &mut PgConnection,
    org_id: OrgId,
    assignment_id: ActivityId,
    user_id: UserId,
) -> Result<Option<SubmissionRecord>, AppError> {
    let id: Option<i64> = sqlx::query_scalar(
        "select id from roodle_submission \
         where org_id = $1 and assignment_id = $2 and user_id = $3 and status = 'draft' \
         order by attempt_no desc, id desc limit 1",
    )
    .bind(org_id.get())
    .bind(assignment_id.get())
    .bind(user_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find draft submission", error))?;
    match id {
        None => Ok(None),
        Some(id) => find_submission(&mut *conn, org_id, SubmissionId::new(id)).await,
    }
}

async fn attempt_stats(
    conn: &mut PgConnection,
    org_id: OrgId,
    assignment_id: ActivityId,
    user_id: UserId,
) -> Result<(i32, i64), AppError> {
    let row = sqlx::query(
        "select coalesce(max(attempt_no), 0) as max_no, count(*) as total \
         from roodle_submission \
         where org_id = $1 and assignment_id = $2 and user_id = $3",
    )
    .bind(org_id.get())
    .bind(assignment_id.get())
    .bind(user_id.get())
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| map_db_error("attempt stats", error))?;
    Ok((row.get("max_no"), row.get("total")))
}

struct NewSubmission<'a> {
    org_id: OrgId,
    assignment_id: ActivityId,
    user_id: UserId,
    attempt_no: i32,
    status: SubmissionStatus,
    text_content: Option<&'a str>,
    submitted_at: Option<DateTime<Utc>>,
}

async fn insert_submission(
    conn: &mut PgConnection,
    new: &NewSubmission<'_>,
) -> Result<SubmissionId, AppError> {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_submission \
           (org_id, assignment_id, user_id, attempt_no, status, text_content, submitted_at) \
         values ($1, $2, $3, $4, $5, $6, $7) \
         returning id",
    )
    .bind(new.org_id.get())
    .bind(new.assignment_id.get())
    .bind(new.user_id.get())
    .bind(new.attempt_no)
    .bind(new.status.as_str())
    .bind(new.text_content)
    .bind(new.submitted_at)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_submission", error))?;
    Ok(SubmissionId::new(id))
}

async fn replace_submission_files(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
    file_ids: &[FileId],
) -> Result<(), AppError> {
    sqlx::query("delete from roodle_submission_file where org_id = $1 and submission_id = $2")
        .bind(org_id.get())
        .bind(submission_id.get())
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_error("delete roodle_submission_file", error))?;
    for (position, file_id) in file_ids.iter().enumerate() {
        sqlx::query(
            "insert into roodle_submission_file (submission_id, file_id, org_id, \"position\") \
             values ($1, $2, $3, $4)",
        )
        .bind(submission_id.get())
        .bind(file_id.get())
        .bind(org_id.get())
        .bind(position as i32)
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_submission_file", error))?;
    }
    Ok(())
}

async fn update_submission_content(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
    valid: &ValidatedSubmissionContent,
) -> Result<(), AppError> {
    sqlx::query(
        "update roodle_submission \
         set text_content = $3, version = version + 1 \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .bind(valid.text_content.as_deref())
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("update submission content", error))?;
    replace_submission_files(&mut *conn, org_id, submission_id, &valid.file_ids).await
}

async fn set_submission_submitted(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
    submitted_at: DateTime<Utc>,
) -> Result<SubmissionRecord, AppError> {
    sqlx::query(
        "update roodle_submission \
         set status = 'submitted', submitted_at = $3, version = version + 1 \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .bind(submitted_at)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("set submission submitted", error))?;
    find_submission(&mut *conn, org_id, submission_id)
        .await?
        .ok_or_else(|| {
            AppError::internal(tr(
                Lang::En,
                "assessment.updated_submission_could_not_be_read_back",
            ))
        })
}

async fn set_submission_graded(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
    grade: f64,
    feedback: Option<&str>,
    graded_by: UserId,
    graded_at: DateTime<Utc>,
) -> Result<SubmissionRecord, AppError> {
    sqlx::query(
        "update roodle_submission \
         set status = 'graded', grade = $3::double precision, feedback = $4, \
             graded_by = $5, graded_at = $6, version = version + 1 \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .bind(grade)
    .bind(feedback)
    .bind(graded_by.get())
    .bind(graded_at)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("set submission graded", error))?;
    find_submission(&mut *conn, org_id, submission_id)
        .await?
        .ok_or_else(|| {
            AppError::internal(tr(
                Lang::En,
                "assessment.graded_submission_could_not_be_read_back",
            ))
        })
}

async fn set_submission_returned(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<SubmissionRecord, AppError> {
    sqlx::query(
        "update roodle_submission \
         set status = 'returned', graded_at = null, version = version + 1 \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("set submission returned", error))?;
    find_submission(&mut *conn, org_id, submission_id)
        .await?
        .ok_or_else(|| {
            AppError::internal(tr(
                Lang::En,
                "assessment.returned_submission_could_not_be_read_back",
            ))
        })
}

async fn enqueue_outbox(conn: &mut PgConnection, event: &OutboxRow) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_outbox \
           (org_id, event_id, event_type, aggregate_type, aggregate_id, payload, occurred_at) \
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event.org_id.get())
    .bind(event.event_id)
    .bind(event.event_type)
    .bind(event.aggregate_type)
    .bind(event.aggregate_id)
    .bind(&event.payload)
    .bind(event.occurred_at)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_outbox", error))?;
    Ok(())
}

async fn ensure_files_usable(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    file_ids: &[FileId],
) -> Result<(), AppError> {
    if file_ids.is_empty() {
        return Ok(());
    }
    // Đọc mọi tệp trong một câu lệnh thay vì một truy vấn mỗi tệp (tránh N+1).
    let ids: Vec<i64> = file_ids.iter().map(|file_id| file_id.get()).collect();
    let rows = sqlx::query(
        "select id, course_id from roodle_file \
         where org_id = $1 and id = any($2) and deleted_at is null",
    )
    .bind(org_id.get())
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_file", error))?;
    let files: HashMap<i64, Option<i64>> = rows
        .iter()
        .map(|row| (row.get("id"), row.get::<Option<i64>, _>("course_id")))
        .collect();
    for file_id in file_ids {
        let Some(file_course) = files.get(&file_id.get()) else {
            return Err(AppError::from(DomainError::invalid_value(
                "file_ids",
                tr_fmt(
                    Lang::En,
                    "assessment.file_arg0_does_not_exist_in_the_organization",
                    &[("arg0", (file_id.get()).to_string())],
                ),
            )));
        };
        if let Some(file_course_id) = file_course {
            if *file_course_id != course_id.get() {
                return Err(AppError::from(DomainError::invalid_value(
                    "file_ids",
                    tr_fmt(
                        Lang::En,
                        "assessment.file_arg0_belongs_to_another_course",
                        &[("arg0", (file_id.get()).to_string())],
                    ),
                )));
            }
        }
    }
    Ok(())
}

struct ActivityContext {
    course_id: CourseId,
    kind: String,
    status: ActivityStatus,
    visible: bool,
}

fn ensure_activity_published(activity: &ActivityContext) -> Result<(), DomainError> {
    if activity.status == ActivityStatus::Published && activity.visible {
        Ok(())
    } else {
        Err(DomainError::rule_violation(
            "activity.status",
            tr(
                Lang::En,
                "assessment.activity_is_not_published_for_students",
            ),
        ))
    }
}

/// Chặn nộp sau `cutoff_at`; trả `late = true` khi đã quá `due_at`.
fn ensure_submission_window(
    assignment: &AssignmentRecord,
    now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    if let Some(cutoff) = assignment.cutoff_at {
        if now > cutoff {
            return Err(DomainError::rule_violation(
                "assignment.cutoff_at",
                tr(Lang::En, "assessment.submission_deadline_has_passed"),
            ));
        }
    }
    let late = assignment.due_at.map(|due| now > due).unwrap_or(false);
    Ok(late)
}

// ===========================================================================
// Service
// ===========================================================================

struct AssignmentServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service assignment/submission: validate, authorize, transaction + outbox.
#[derive(Clone)]
pub struct AssignmentService {
    inner: Arc<AssignmentServiceInner>,
}

impl AssignmentService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(AssignmentServiceInner { pool, clock }),
        }
    }

    /// Pool nội bộ (dùng cho service/route ghép cùng pool).
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Authorize `capability` trên khóa học `course_id` trong org của `ctx`.
    /// Khóa học không thuộc org → `404`.
    async fn authorize_course(
        &self,
        ctx: &RequestContext,
        capability: Capability,
        course_id: CourseId,
    ) -> Result<(), AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if !ctx.allows_capability(capability) {
            return Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "assessment.token_missing_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )));
        }
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("assignment.authorize.acquire", error))?;
        let category_id: Option<i64> = sqlx::query_scalar(
            "select category_id from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| infra_err("assignment.authorize.course", error))?;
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
        .map_err(|error| infra_err("assignment.authorize.grants", error))?;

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

    /// Học viên nộp bài: cần actor đã ghi danh `active` trong khóa học.
    async fn authorize_submitter(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
    ) -> Result<UserId, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("assignment.submitter.acquire", error))?;
        let status: Option<String> = sqlx::query_scalar(
            "select status from roodle_enrollment \
             where org_id = $1 and course_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .bind(actor.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| infra_err("assignment.submitter.enrollment", error))?;
        match status.as_deref() {
            Some("active") => Ok(actor),
            Some(_) => Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.course_enrollment_is_not_active",
            ))),
            None => Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.user_is_not_enrolled_in_the_course",
            ))),
        }
    }

    /// Tạo cấu hình assignment cho activity kind `assignment` đã có.
    pub async fn create_assignment(
        &self,
        ctx: &RequestContext,
        input: CreateAssignmentInput,
    ) -> Result<AssignmentRecord, AppError> {
        let valid = validate_assignment(&input).map_err(AppError::from)?;
        let activity_id = valid.activity_id;

        let act = {
            let mut conn = self
                .inner
                .pool
                .acquire()
                .await
                .map_err(|error| infra_err("assignment.create.acquire", error))?;
            load_activity_context(&mut conn, ctx.org_id, activity_id)
                .await?
                .ok_or(AppError::NotFound)?
        };
        if act.kind != "assignment" {
            return Err(AppError::from(DomainError::rule_violation(
                "activity.kind",
                tr(
                    Lang::En,
                    "assessment.assignments_can_only_be_created_for_activity_kind_assignment",
                ),
            )));
        }
        self.authorize_course(ctx, Capability::AssessmentManage, act.course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin assignment.create", error))?;
        let act = load_activity_context(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if act.kind != "assignment" {
            return Err(AppError::from(DomainError::rule_violation(
                "activity.kind",
                tr(
                    Lang::En,
                    "assessment.assignments_can_only_be_created_for_activity_kind_assignment",
                ),
            )));
        }
        let course_status: Option<String> = sqlx::query_scalar(
            "select status from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(act.course_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("assignment.create.course", error))?;
        let Some(course_status) = course_status else {
            return Err(AppError::NotFound);
        };
        if CourseStatus::parse(&course_status).map_err(AppError::from)? == CourseStatus::Archived {
            return Err(AppError::from(DomainError::rule_violation(
                "course.status",
                tr(
                    Lang::En,
                    "assessment.course_is_archived_cannot_create_assignment",
                ),
            )));
        }
        let record = insert_assignment(&mut *tx, ctx.org_id, act.course_id, &valid).await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit assignment.create", error))?;
        Ok(record)
    }

    /// Đọc cấu hình assignment (cần `assessment.read` trên khóa học).
    pub async fn get_assignment(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<AssignmentRecord, AppError> {
        let act = {
            let mut conn = self
                .inner
                .pool
                .acquire()
                .await
                .map_err(|error| infra_err("assignment.get.acquire", error))?;
            load_activity_context(&mut conn, ctx.org_id, activity_id)
                .await?
                .ok_or(AppError::NotFound)?
        };
        self.authorize_course(ctx, Capability::AssessmentRead, act.course_id)
            .await?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("assignment.get.conn", error))?;
        find_assignment(&mut conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Lưu nháp bài nộp của chính người đang đăng nhập.
    ///
    /// Nếu đã có bản nháp cho assignment này thì cập nhật nội dung (không tiêu
    /// thêm lượt); nếu chưa có thì tạo `attempt_no` mới với trạng thái `draft`.
    pub async fn save_draft(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        input: DraftInput,
    ) -> Result<SubmissionRecord, AppError> {
        let act = self.load_activity_for_request(ctx, activity_id).await?;
        let actor = self.authorize_submitter(ctx, act.course_id).await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin assignment.save_draft", error))?;
        let act = load_activity_context(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_activity_published(&act).map_err(AppError::from)?;
        let assignment = find_assignment(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let valid = validate_submission_content(
            &assignment.submission_types,
            input.text_content.as_deref(),
            &input.file_ids,
        )
        .map_err(AppError::from)?;
        ensure_files_usable(&mut *tx, ctx.org_id, act.course_id, &valid.file_ids).await?;
        let now = self.now();
        ensure_submission_window(&assignment, now).map_err(AppError::from)?;

        let record = if let Some(draft) =
            find_latest_draft(&mut *tx, ctx.org_id, activity_id, actor).await?
        {
            update_submission_content(&mut *tx, ctx.org_id, draft.id, &valid).await?;
            find_submission(&mut *tx, ctx.org_id, draft.id)
                .await?
                .ok_or_else(|| {
                    AppError::internal(tr(
                        Lang::En,
                        "assessment.updated_draft_could_not_be_read_back",
                    ))
                })?
        } else {
            let (max_no, total) = attempt_stats(&mut *tx, ctx.org_id, activity_id, actor).await?;
            if assignment.max_attempts > 0 && total >= i64::from(assignment.max_attempts) {
                return Err(AppError::from(DomainError::rule_violation(
                    "assignment.max_attempts",
                    tr(Lang::En, "assessment.no_submission_attempts_left"),
                )));
            }
            let id = insert_submission(
                &mut *tx,
                &NewSubmission {
                    org_id: ctx.org_id,
                    assignment_id: activity_id,
                    user_id: actor,
                    attempt_no: max_no + 1,
                    status: SubmissionStatus::Draft,
                    text_content: valid.text_content.as_deref(),
                    submitted_at: None,
                },
            )
            .await?;
            replace_submission_files(&mut *tx, ctx.org_id, id, &valid.file_ids).await?;
            find_submission(&mut *tx, ctx.org_id, id)
                .await?
                .ok_or_else(|| {
                    AppError::internal(tr(
                        Lang::En,
                        "assessment.created_draft_could_not_be_read_back",
                    ))
                })?
        };
        tx.commit()
            .await
            .map_err(|error| infra_err("commit assignment.save_draft", error))?;
        Ok(record)
    }

    /// Nộp bài của chính người đang đăng nhập (tạo mới hoặc chuyển nháp sang
    /// `submitted`) và phát `assignment.submitted` cùng transaction.
    pub async fn submit(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        input: SubmitInput,
    ) -> Result<SubmissionRecord, AppError> {
        let act = self.load_activity_for_request(ctx, activity_id).await?;
        let actor = self.authorize_submitter(ctx, act.course_id).await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin assignment.submit", error))?;
        let act = load_activity_context(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_activity_published(&act).map_err(AppError::from)?;
        let assignment = find_assignment(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let valid = validate_submission_content(
            &assignment.submission_types,
            input.text_content.as_deref(),
            &input.file_ids,
        )
        .map_err(AppError::from)?;
        ensure_files_usable(&mut *tx, ctx.org_id, act.course_id, &valid.file_ids).await?;
        let now = self.now();
        let late = ensure_submission_window(&assignment, now).map_err(AppError::from)?;

        let record = if let Some(draft) =
            find_latest_draft(&mut *tx, ctx.org_id, activity_id, actor).await?
        {
            update_submission_content(&mut *tx, ctx.org_id, draft.id, &valid).await?;
            set_submission_submitted(&mut *tx, ctx.org_id, draft.id, now).await?
        } else {
            let (max_no, total) = attempt_stats(&mut *tx, ctx.org_id, activity_id, actor).await?;
            if assignment.max_attempts > 0 && total >= i64::from(assignment.max_attempts) {
                return Err(AppError::from(DomainError::rule_violation(
                    "assignment.max_attempts",
                    tr(Lang::En, "assessment.no_submission_attempts_left"),
                )));
            }
            let id = insert_submission(
                &mut *tx,
                &NewSubmission {
                    org_id: ctx.org_id,
                    assignment_id: activity_id,
                    user_id: actor,
                    attempt_no: max_no + 1,
                    status: SubmissionStatus::Submitted,
                    text_content: valid.text_content.as_deref(),
                    submitted_at: Some(now),
                },
            )
            .await?;
            replace_submission_files(&mut *tx, ctx.org_id, id, &valid.file_ids).await?;
            find_submission(&mut *tx, ctx.org_id, id)
                .await?
                .ok_or_else(|| {
                    AppError::internal(tr(
                        Lang::En,
                        "assessment.created_submission_could_not_be_read_back",
                    ))
                })?
        };

        let event = AssignmentSubmittedEvent::new(&record, late, now);
        enqueue_outbox(&mut *tx, &event.into_outbox()).await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit assignment.submit", error))?;
        Ok(record)
    }

    /// Chuyển bản nháp đã lưu sang `submitted` (`draft -> submitted`).
    pub async fn submit_submission(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
    ) -> Result<SubmissionRecord, AppError> {
        let (existing, course_id) = self.load_submission_for_actor(ctx, submission_id).await?;
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if existing.user_id != actor {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.only_the_submitter_may_submit",
            )));
        }
        self.authorize_submitter(ctx, course_id).await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin submit_submission", error))?;
        let current = find_submission(&mut *tx, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_submission_transition(current.status, SubmissionStatus::Submitted)
            .map_err(AppError::from)?;
        let act = load_activity_context(&mut *tx, ctx.org_id, current.assignment_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_activity_published(&act).map_err(AppError::from)?;
        let assignment = find_assignment(&mut *tx, ctx.org_id, current.assignment_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let now = self.now();
        let late = ensure_submission_window(&assignment, now).map_err(AppError::from)?;
        let record = set_submission_submitted(&mut *tx, ctx.org_id, submission_id, now).await?;
        let event = AssignmentSubmittedEvent::new(&record, late, now);
        enqueue_outbox(&mut *tx, &event.into_outbox()).await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit submit_submission", error))?;
        Ok(record)
    }

    /// Chấm điểm (`submitted -> graded`) và phát `assignment.graded` cùng
    /// transaction. Cần `grade.manage` trên khóa học.
    pub async fn grade_submission(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
        input: GradeInput,
    ) -> Result<SubmissionRecord, AppError> {
        let grade = validate_grade(input.grade).map_err(AppError::from)?;
        let feedback = input
            .feedback
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let (_, course_id) = self.load_submission_for_actor(ctx, submission_id).await?;
        self.authorize_course(ctx, Capability::GradeManage, course_id)
            .await?;
        let actor = ctx.require_actor().map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin grade_submission", error))?;
        let current = find_submission(&mut *tx, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_submission_transition(current.status, SubmissionStatus::Graded)
            .map_err(AppError::from)?;
        let now = self.now();
        let record = set_submission_graded(
            &mut *tx,
            ctx.org_id,
            submission_id,
            grade,
            feedback.as_deref(),
            actor,
            now,
        )
        .await?;
        let event = AssignmentGradedEvent::new(&record, now);
        enqueue_outbox(&mut *tx, &event.into_outbox()).await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit grade_submission", error))?;
        Ok(record)
    }

    /// Trả bài cho học viên (`graded -> returned`). Cần `grade.manage`.
    pub async fn return_submission(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
    ) -> Result<SubmissionRecord, AppError> {
        let (_, course_id) = self.load_submission_for_actor(ctx, submission_id).await?;
        self.authorize_course(ctx, Capability::GradeManage, course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin return_submission", error))?;
        let current = find_submission(&mut *tx, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_submission_transition(current.status, SubmissionStatus::Returned)
            .map_err(AppError::from)?;
        let record = set_submission_returned(&mut *tx, ctx.org_id, submission_id).await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit return_submission", error))?;
        Ok(record)
    }

    /// Đọc một bài nộp: chủ bài nộp hoặc người có `assessment.read`.
    pub async fn get_submission(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
    ) -> Result<SubmissionRecord, AppError> {
        let (record, course_id) = self.load_submission_for_actor(ctx, submission_id).await?;
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if record.user_id != actor {
            self.authorize_course(ctx, Capability::AssessmentRead, course_id)
                .await?;
        }
        Ok(record)
    }

    async fn load_activity_for_request(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<ActivityContext, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("assignment.activity.acquire", error))?;
        load_activity_context(&mut conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    async fn load_submission_for_actor(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
    ) -> Result<(SubmissionRecord, CourseId), AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("assignment.submission.acquire", error))?;
        let record = find_submission(&mut conn, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let course_id = find_submission_course(&mut conn, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;
        Ok((record, course_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, 0, 0, 0).unwrap()
    }

    #[test]
    fn submission_state_machine_matrix() {
        use SubmissionStatus::*;
        for (from, to) in [(Draft, Submitted), (Submitted, Graded), (Graded, Returned)] {
            assert!(
                ensure_submission_transition(from, to).is_ok(),
                "{from:?} -> {to:?} must be valid"
            );
        }
        for (from, to) in [
            (Draft, Graded),
            (Draft, Returned),
            (Draft, Draft),
            (Submitted, Submitted),
            (Submitted, Draft),
            (Submitted, Returned),
            (Graded, Submitted),
            (Graded, Graded),
            (Returned, Draft),
            (Returned, Submitted),
            (Returned, Graded),
            (Returned, Returned),
        ] {
            let err =
                ensure_submission_transition(from, to).expect_err("transition must be rejected");
            assert!(
                matches!(
                    err,
                    DomainError::InvalidTransition {
                        entity: "submission",
                        ..
                    }
                ),
                "wrong error for {from:?} -> {to:?}: {err:?}"
            );
        }
    }

    #[test]
    fn submission_type_round_trip() {
        for kind in SubmissionType::ALL {
            assert_eq!(SubmissionType::parse(kind.as_str()).unwrap(), *kind);
        }
        assert!(SubmissionType::parse("bogus").is_err());
    }

    #[test]
    fn validate_assignment_rules() {
        let valid = CreateAssignmentInput {
            activity_id: ActivityId::new(10),
            due_at: Some(at(2026, 2, 1)),
            cutoff_at: Some(at(2026, 2, 8)),
            max_attempts: 2,
            submission_types: vec![SubmissionType::OnlineText, SubmissionType::OnlineFile],
            grade_item_id: None,
            settings: None,
        };
        let ok = validate_assignment(&valid).expect("valid");
        assert_eq!(ok.max_attempts, 2);
        assert_eq!(ok.settings, json!({}));

        let mut cutoff_before_due = valid.clone();
        cutoff_before_due.cutoff_at = Some(at(2026, 1, 31));
        assert!(matches!(
            validate_assignment(&cutoff_before_due),
            Err(DomainError::InvalidValue {
                field: "cutoff_at",
                ..
            })
        ));

        let mut empty_types = valid.clone();
        empty_types.submission_types = vec![];
        assert!(matches!(
            validate_assignment(&empty_types),
            Err(DomainError::InvalidValue {
                field: "submission_types",
                ..
            })
        ));

        let mut duplicate_types = valid.clone();
        duplicate_types.submission_types =
            vec![SubmissionType::OnlineText, SubmissionType::OnlineText];
        assert!(matches!(
            validate_assignment(&duplicate_types),
            Err(DomainError::InvalidValue {
                field: "submission_types",
                ..
            })
        ));

        let mut negative_attempts = valid.clone();
        negative_attempts.max_attempts = -1;
        assert!(matches!(
            validate_assignment(&negative_attempts),
            Err(DomainError::InvalidValue {
                field: "max_attempts",
                ..
            })
        ));

        let mut bad_settings = valid;
        bad_settings.settings = Some(json!([1, 2]));
        assert!(matches!(
            validate_assignment(&bad_settings),
            Err(DomainError::InvalidValue {
                field: "settings",
                ..
            })
        ));
    }

    #[test]
    fn validate_submission_content_rules() {
        let both = [SubmissionType::OnlineText, SubmissionType::OnlineFile];
        let ok = validate_submission_content(&both, Some("  submission text  "), &[FileId::new(3)])
            .expect("valid");
        assert_eq!(ok.text_content.as_deref(), Some("submission text"));
        assert_eq!(ok.file_ids, vec![FileId::new(3)]);

        assert!(matches!(
            validate_submission_content(&[SubmissionType::OnlineFile], Some("text"), &[]),
            Err(DomainError::InvalidValue {
                field: "text_content",
                ..
            })
        ));
        assert!(matches!(
            validate_submission_content(&[SubmissionType::OnlineText], None, &[FileId::new(1)]),
            Err(DomainError::InvalidValue {
                field: "file_ids",
                ..
            })
        ));
        assert!(matches!(
            validate_submission_content(&both, None, &[]),
            Err(DomainError::RuleViolation {
                rule: "submission.content",
                ..
            })
        ));
        assert!(matches!(
            validate_submission_content(&both, Some("x"), &[FileId::new(1), FileId::new(1)]),
            Err(DomainError::InvalidValue {
                field: "file_ids",
                ..
            })
        ));
        assert!(matches!(
            validate_submission_content(&both, Some("x"), &[FileId::new(0)]),
            Err(DomainError::InvalidValue {
                field: "file_ids",
                ..
            })
        ));

        let many: Vec<FileId> = (1..=(MAX_SUBMISSION_FILES as i64 + 1))
            .map(FileId::new)
            .collect();
        assert!(matches!(
            validate_submission_content(&both, None, &many),
            Err(DomainError::InvalidValue {
                field: "file_ids",
                ..
            })
        ));
    }

    #[test]
    fn validate_grade_rules() {
        assert_eq!(validate_grade(0.0).unwrap(), 0.0);
        assert_eq!(validate_grade(8.5).unwrap(), 8.5);
        for bad in [-0.1, f64::NAN, f64::INFINITY, 1_000_001.0] {
            assert!(
                matches!(
                    validate_grade(bad),
                    Err(DomainError::InvalidValue { field: "grade", .. })
                ),
                "grade {bad} must be rejected"
            );
        }
    }

    #[test]
    fn submission_window_cutoff_and_late() {
        let mut assignment = AssignmentRecord {
            activity_id: ActivityId::new(1),
            org_id: OrgId::new(1),
            course_id: CourseId::new(1),
            due_at: Some(at(2026, 3, 1)),
            cutoff_at: Some(at(2026, 3, 8)),
            max_attempts: 1,
            submission_types: vec![SubmissionType::OnlineText],
            grade_item_id: None,
            settings: json!({}),
            created_at: at(2026, 1, 1),
            updated_at: at(2026, 1, 1),
        };
        assert!(!ensure_submission_window(&assignment, at(2026, 2, 1)).unwrap());
        assert!(ensure_submission_window(&assignment, at(2026, 3, 3)).unwrap());
        assert!(ensure_submission_window(&assignment, at(2026, 3, 8)).unwrap());
        assert!(matches!(
            ensure_submission_window(&assignment, at(2026, 3, 9)),
            Err(DomainError::RuleViolation {
                rule: "assignment.cutoff_at",
                ..
            })
        ));

        assignment.cutoff_at = None;
        assert!(ensure_submission_window(&assignment, at(2027, 1, 1)).unwrap());
    }
}
