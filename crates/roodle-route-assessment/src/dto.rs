//! DTO HTTP cho REST `/api/v1` của miền đánh giá.
//!
//! DTO tách khỏi record của `roodle-assessment`; chuỗi thời gian RFC3339 và
//! chuỗi số thập phân (`Decimal`) được parse/validate ở biên, lỗi trả
//! `AppError::Domain` → `application/problem+json` 422.

use std::str::FromStr;

use chrono::{DateTime, Utc};
use roodle_assessment::{
    AssignmentRecord, AttemptEventRecord, AttemptQuestionRecord, AttemptRecord, AttendanceRecord,
    AttendanceRecordView, AttendanceReport, AttendanceSessionRecord, AttendanceSessionStatus,
    AttendanceStatus, CategoryGradeSummary, GradeAggregation, GradeCategoryRecord,
    GradeHistoryRecord, GradeItemRecord, GradeRecord, GradeType, GradebookAudience, GradebookRow,
    GradebookView, QuizGradingMethod, QuizQuestionRecord, QuizRecord, SessionAttendanceView,
    StudentAttendanceSummary, SubmissionRecord, SubmissionType,
};
use roodle_core::i18n::{tr, Lang};
use roodle_core::{ActivityId, AppError, DomainError, UserId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Thân lỗi RFC 9457 (`application/problem+json`).
#[derive(Debug, Serialize, ToSchema)]
pub struct ProblemDetails {
    /// URI loại lỗi ổn định.
    #[serde(rename = "type")]
    #[schema(rename = "type")]
    pub type_uri: String,
    /// Tiêu đề ngắn theo loại lỗi.
    pub title: String,
    /// HTTP status code.
    pub status: u16,
    /// Thông điệp an toàn cho người dùng.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Đường dẫn request gây lỗi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Mã lỗi ứng dụng ổn định.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Lỗi theo từng trường.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldError>,
}

/// Lỗi gắn với một trường DTO.
#[derive(Debug, Serialize, ToSchema)]
pub struct FieldError {
    /// Tên trường hoặc quy tắc.
    pub field: String,
    /// Thông điệp cho người dùng.
    pub message: String,
    /// Mã lỗi ổn định.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

// ---------------------------------------------------------------------------
// Helper parse biên
// ---------------------------------------------------------------------------

/// Parse chuỗi thập phân (giữ chính xác, không dùng float).
pub fn parse_decimal(raw: &str, field: &'static str) -> Result<Decimal, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::from(DomainError::invalid_value(
            field,
            tr(Lang::En, "common.must_not_be_empty"),
        )));
    }
    Decimal::from_str(trimmed).map_err(|_| AppError::from(DomainError::invalid_value(field, raw)))
}

/// Parse chuỗi RFC3339 sang UTC; rỗng/null coi là `None`.
pub fn parse_optional_datetime(
    raw: Option<String>,
    field: &'static str,
) -> Result<Option<DateTime<Utc>>, AppError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            DateTime::parse_from_rfc3339(trimmed)
                .map(|parsed| Some(parsed.with_timezone(&Utc)))
                .map_err(|_| AppError::from(DomainError::invalid_value(field, value)))
        }
    }
}

/// Parse chuỗi RFC3339 bắt buộc sang UTC.
pub fn parse_required_datetime(raw: &str, field: &'static str) -> Result<DateTime<Utc>, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::from(DomainError::invalid_value(
            field,
            tr(Lang::En, "common.must_not_be_empty"),
        )));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|_| AppError::from(DomainError::invalid_value(field, raw)))
}

/// Parse danh sách loại nộp (`online_text|online_file`).
pub fn parse_submission_types(raw: &[String]) -> Result<Vec<SubmissionType>, AppError> {
    raw.iter()
        .map(|value| SubmissionType::parse(value).map_err(AppError::from))
        .collect()
}

/// Parse mã trạng thái điểm danh (`present|absent|late|excused`).
pub fn parse_attendance_status(raw: &str) -> Result<AttendanceStatus, AppError> {
    AttendanceStatus::parse(raw).map_err(AppError::from)
}

/// Parse mã trạng thái buổi điểm danh.
pub fn parse_session_status(raw: &str) -> Result<AttendanceSessionStatus, AppError> {
    AttendanceSessionStatus::parse(raw).map_err(AppError::from)
}

/// Parse phương thức tổng hợp điểm quiz.
pub fn parse_grading_method(raw: &str) -> Result<QuizGradingMethod, AppError> {
    QuizGradingMethod::parse(raw).map_err(AppError::from)
}

/// Parse loại điểm (`points|percent|letter`).
pub fn parse_grade_type(raw: &str) -> Result<GradeType, AppError> {
    GradeType::parse(raw).map_err(AppError::from)
}

/// Parse cách tổng hợp category (`sum|weighted_sum|mean|natural`).
pub fn parse_aggregation(raw: &str) -> Result<GradeAggregation, AppError> {
    GradeAggregation::parse(raw).map_err(AppError::from)
}

// ---------------------------------------------------------------------------
// Assignment DTO
// ---------------------------------------------------------------------------

/// Body tạo cấu hình assignment cho activity kind `assignment`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateAssignmentRequest {
    /// Activity kind `assignment` đã tồn tại.
    pub activity_id: i64,
    /// Hạn nộp mềm (RFC3339, tùy chọn).
    #[serde(default)]
    pub due_at: Option<String>,
    /// Hạn chót cứng (RFC3339, tùy chọn).
    #[serde(default)]
    pub cutoff_at: Option<String>,
    /// Số lần nộp tối đa; 0 = không giới hạn.
    pub max_attempts: i32,
    /// Loại nộp được chấp nhận (`online_text|online_file`).
    pub submission_types: Vec<String>,
    /// Grade item liên kết (tùy chọn).
    #[serde(default)]
    pub grade_item_id: Option<i64>,
    /// Thiết lập mở rộng dạng JSON object.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
}

/// DTO cấu hình assignment trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct AssignmentResponse {
    /// Activity id.
    pub activity_id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Khóa học.
    pub course_id: i64,
    /// Hạn nộp mềm.
    pub due_at: Option<DateTime<Utc>>,
    /// Hạn chót cứng.
    pub cutoff_at: Option<DateTime<Utc>>,
    /// Số lần nộp tối đa.
    pub max_attempts: i32,
    /// Loại nộp chấp nhận.
    pub submission_types: Vec<String>,
    /// Grade item liên kết.
    pub grade_item_id: Option<i64>,
    /// Thiết lập mở rộng.
    pub settings: serde_json::Value,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<AssignmentRecord> for AssignmentResponse {
    fn from(record: AssignmentRecord) -> Self {
        Self {
            activity_id: record.activity_id.get(),
            org_id: record.org_id.get(),
            course_id: record.course_id.get(),
            due_at: record.due_at,
            cutoff_at: record.cutoff_at,
            max_attempts: record.max_attempts,
            submission_types: record
                .submission_types
                .iter()
                .map(|kind| kind.as_str().to_string())
                .collect(),
            grade_item_id: record.grade_item_id,
            settings: record.settings,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body nội dung bài nộp (lưu nháp hoặc nộp).
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct SubmissionContentRequest {
    /// Nội dung văn bản (khi assignment cho `online_text`).
    #[serde(default)]
    pub text_content: Option<String>,
    /// Danh sách file id đính kèm (khi assignment cho `online_file`).
    #[serde(default)]
    pub file_ids: Vec<i64>,
}

/// DTO bài nộp trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubmissionResponse {
    /// ID bài nộp.
    pub id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Assignment/activity id.
    pub assignment_id: i64,
    /// Người nộp.
    pub user_id: i64,
    /// Lần nộp.
    pub attempt_no: i32,
    /// Mã trạng thái.
    pub status: String,
    /// Nội dung văn bản.
    pub text_content: Option<String>,
    /// Thời điểm nộp.
    pub submitted_at: Option<DateTime<Utc>>,
    /// Thời điểm chấm.
    pub graded_at: Option<DateTime<Utc>>,
    /// Người chấm.
    pub graded_by: Option<i64>,
    /// Điểm.
    pub grade: Option<f64>,
    /// Nhận xét.
    pub feedback: Option<String>,
    /// Khóa lạc quan.
    pub version: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
    /// File đính kèm.
    pub file_ids: Vec<i64>,
}

impl From<SubmissionRecord> for SubmissionResponse {
    fn from(record: SubmissionRecord) -> Self {
        Self {
            id: record.id.get(),
            org_id: record.org_id.get(),
            assignment_id: record.assignment_id.get(),
            user_id: record.user_id.get(),
            attempt_no: record.attempt_no,
            status: record.status.as_str().to_string(),
            text_content: record.text_content,
            submitted_at: record.submitted_at,
            graded_at: record.graded_at,
            graded_by: record.graded_by.map(UserId::get),
            grade: record.grade,
            feedback: record.feedback,
            version: record.version,
            created_at: record.created_at,
            updated_at: record.updated_at,
            file_ids: record.file_ids.iter().map(|id| id.get()).collect(),
        }
    }
}

/// Body chấm điểm bài nộp.
#[derive(Debug, Deserialize, ToSchema)]
pub struct GradeSubmissionRequest {
    /// Điểm (>= 0, hữu hạn).
    pub grade: f64,
    /// Nhận xét (tùy chọn).
    #[serde(default)]
    pub feedback: Option<String>,
}

// ---------------------------------------------------------------------------
// Gradebook DTO
// ---------------------------------------------------------------------------

/// Body tạo category điểm.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateGradeCategoryRequest {
    /// Tên category.
    pub name: String,
    /// Trọng số (>= 0, chuỗi thập phân).
    pub weight: String,
    /// Cách tổng hợp (`sum|weighted_sum|mean|natural`).
    pub aggregation: String,
    /// Thứ tự (mặc định 0).
    #[serde(default)]
    pub position: Option<i32>,
}

/// Body tạo hạng mục điểm.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateGradeItemRequest {
    /// Category (tùy chọn).
    #[serde(default)]
    pub category_id: Option<i64>,
    /// Activity (tùy chọn).
    #[serde(default)]
    pub activity_id: Option<i64>,
    /// Tên hạng mục.
    pub name: String,
    /// Loại điểm (`points|percent|letter`).
    pub grade_type: String,
    /// Điểm tối đa (> 0, chuỗi thập phân).
    pub max_points: String,
    /// Trọng số (>= 0, chuỗi thập phân).
    pub weight: String,
    /// Ẩn khỏi học viên.
    #[serde(default)]
    pub hidden: Option<bool>,
    /// Thứ tự.
    #[serde(default)]
    pub position: Option<i32>,
}

/// Body sửa hạng mục điểm (thay toàn bộ cấu hình, có version).
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateGradeItemRequest {
    /// Version hiện tại client đã đọc.
    pub expected_version: i32,
    /// Category (tùy chọn).
    #[serde(default)]
    pub category_id: Option<i64>,
    /// Tên hạng mục.
    pub name: String,
    /// Loại điểm.
    pub grade_type: String,
    /// Điểm tối đa.
    pub max_points: String,
    /// Trọng số.
    pub weight: String,
    /// Ẩn khỏi học viên.
    #[serde(default)]
    pub hidden: bool,
    /// Thứ tự.
    #[serde(default)]
    pub position: i32,
}

/// Body nhập/sửa điểm một học viên.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetGradeRequest {
    /// Học viên.
    pub user_id: i64,
    /// Version hiện tại nếu sửa điểm (`null`/vắng = tạo mới).
    #[serde(default)]
    pub expected_version: Option<i32>,
    /// Điểm thô (chuỗi thập phân, `0..=max_points`).
    pub score: String,
    /// Nhận xét (tùy chọn).
    #[serde(default)]
    pub feedback: Option<String>,
    /// Lý do sửa (tùy chọn).
    #[serde(default)]
    pub reason: Option<String>,
}

/// DTO category điểm.
#[derive(Debug, Serialize, ToSchema)]
pub struct CategoryResponse {
    /// ID category.
    pub id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Khóa học.
    pub course_id: i64,
    /// Tên.
    pub name: String,
    /// Trọng số (chuỗi thập phân).
    pub weight: String,
    /// Cách tổng hợp.
    pub aggregation: String,
    /// Thứ tự.
    pub position: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<GradeCategoryRecord> for CategoryResponse {
    fn from(record: GradeCategoryRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id.get(),
            course_id: record.course_id.get(),
            name: record.name,
            weight: record.weight.to_string(),
            aggregation: record.aggregation.as_str().to_string(),
            position: record.position,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// DTO hạng mục điểm.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradeItemResponse {
    /// ID hạng mục.
    pub id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Khóa học.
    pub course_id: i64,
    /// Category.
    pub category_id: Option<i64>,
    /// Activity.
    pub activity_id: Option<i64>,
    /// Tên.
    pub name: String,
    /// Loại điểm.
    pub grade_type: String,
    /// Điểm tối đa (chuỗi thập phân).
    pub max_points: String,
    /// Trọng số (chuỗi thập phân).
    pub weight: String,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
    /// Thứ tự.
    pub position: i32,
    /// Khóa lạc quan.
    pub version: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<GradeItemRecord> for GradeItemResponse {
    fn from(record: GradeItemRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id.get(),
            course_id: record.course_id.get(),
            category_id: record.category_id,
            activity_id: record.activity_id.map(ActivityId::get),
            name: record.name,
            grade_type: record.grade_type.as_str().to_string(),
            max_points: record.max_points.to_string(),
            weight: record.weight.to_string(),
            hidden: record.hidden,
            position: record.position,
            version: record.version,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// DTO điểm của một học viên cho một hạng mục.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradeResponse {
    /// ID điểm.
    pub id: i64,
    /// Grade item.
    pub grade_item_id: i64,
    /// Học viên.
    pub user_id: i64,
    /// Điểm thô (chuỗi thập phân).
    pub raw_score: Option<String>,
    /// Điểm cuối (chuỗi thập phân).
    pub final_score: Option<String>,
    /// Nhận xét.
    pub feedback: Option<String>,
    /// Người chấm.
    pub graded_by: Option<i64>,
    /// Thời điểm chấm.
    pub graded_at: Option<DateTime<Utc>>,
    /// Khóa lạc quan.
    pub version: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<GradeRecord> for GradeResponse {
    fn from(record: GradeRecord) -> Self {
        Self {
            id: record.id,
            grade_item_id: record.grade_item_id,
            user_id: record.user_id.get(),
            raw_score: record.raw_score.map(|value| value.to_string()),
            final_score: record.final_score.map(|value| value.to_string()),
            feedback: record.feedback,
            graded_by: record.graded_by.map(UserId::get),
            graded_at: record.graded_at,
            version: record.version,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// DTO một dòng lịch sử điểm.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradeHistoryResponse {
    /// ID dòng.
    pub id: i64,
    /// Grade id.
    pub grade_id: i64,
    /// Điểm thô cũ.
    pub old_raw_score: Option<String>,
    /// Điểm cuối cũ.
    pub old_final_score: Option<String>,
    /// Điểm thô mới.
    pub new_raw_score: Option<String>,
    /// Điểm cuối mới.
    pub new_final_score: Option<String>,
    /// Người thay đổi.
    pub changed_by: Option<i64>,
    /// Thời điểm thay đổi.
    pub changed_at: DateTime<Utc>,
    /// Lý do.
    pub reason: Option<String>,
}

impl From<GradeHistoryRecord> for GradeHistoryResponse {
    fn from(record: GradeHistoryRecord) -> Self {
        Self {
            id: record.id,
            grade_id: record.grade_id,
            old_raw_score: record.old_raw_score.map(|value| value.to_string()),
            old_final_score: record.old_final_score.map(|value| value.to_string()),
            new_raw_score: record.new_raw_score.map(|value| value.to_string()),
            new_final_score: record.new_final_score.map(|value| value.to_string()),
            changed_by: record.changed_by.map(UserId::get),
            changed_at: record.changed_at,
            reason: record.reason,
        }
    }
}

/// Tổng hợp một category trong một dòng gradebook.
#[derive(Debug, Serialize, ToSchema)]
pub struct CategoryGradeSummaryResponse {
    /// Category (null = item không thuộc category).
    pub category_id: Option<i64>,
    /// Phần trăm `0..=100`.
    pub final_score: String,
    /// Số hạng mục có điểm.
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm.
    pub missing_items: usize,
}

impl From<CategoryGradeSummary> for CategoryGradeSummaryResponse {
    fn from(summary: CategoryGradeSummary) -> Self {
        Self {
            category_id: summary.category_id,
            final_score: summary.final_score.to_string(),
            graded_items: summary.graded_items,
            missing_items: summary.missing_items,
        }
    }
}

/// Một dòng học viên trong gradebook.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradebookRowResponse {
    /// Học viên.
    pub user_id: i64,
    /// Điểm theo từng item (cùng thứ tự `items`; null = chưa có điểm).
    pub grades: Vec<Option<GradeResponse>>,
    /// Tổng hợp theo category.
    pub category_grades: Vec<CategoryGradeSummaryResponse>,
    /// Điểm cuối khóa học (phần trăm).
    pub final_score: String,
    /// Số hạng mục có điểm.
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm.
    pub missing_items: usize,
}

impl From<GradebookRow> for GradebookRowResponse {
    fn from(row: GradebookRow) -> Self {
        Self {
            user_id: row.user_id.get(),
            grades: row
                .grades
                .into_iter()
                .map(|grade| grade.map(GradeResponse::from))
                .collect(),
            category_grades: row
                .category_grades
                .into_iter()
                .map(CategoryGradeSummaryResponse::from)
                .collect(),
            final_score: row.final_score.to_string(),
            graded_items: row.graded_items,
            missing_items: row.missing_items,
        }
    }
}

/// DTO gradebook trả về cho teacher/student.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradebookResponse {
    /// Khóa học.
    pub course_id: i64,
    /// Đối tượng xem (`teacher|student`).
    pub audience: String,
    /// Các category.
    pub categories: Vec<CategoryResponse>,
    /// Các hạng mục.
    pub items: Vec<GradeItemResponse>,
    /// Các dòng điểm.
    pub rows: Vec<GradebookRowResponse>,
}

impl From<GradebookView> for GradebookResponse {
    fn from(view: GradebookView) -> Self {
        let audience = match view.audience {
            GradebookAudience::Teacher => "teacher",
            GradebookAudience::Student => "student",
        };
        Self {
            course_id: view.course_id.get(),
            audience: audience.to_string(),
            categories: view
                .categories
                .into_iter()
                .map(CategoryResponse::from)
                .collect(),
            items: view
                .items
                .into_iter()
                .map(GradeItemResponse::from)
                .collect(),
            rows: view
                .rows
                .into_iter()
                .map(GradebookRowResponse::from)
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Attendance DTO
// ---------------------------------------------------------------------------

/// Body tạo buổi điểm danh.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSessionRequest {
    /// Section (tùy chọn).
    #[serde(default)]
    pub section_id: Option<i64>,
    /// Tiêu đề buổi.
    pub title: String,
    /// Bắt đầu (RFC3339).
    pub starts_at: String,
    /// Kết thúc (RFC3339).
    pub ends_at: String,
}

/// Body điểm danh một học viên.
#[derive(Debug, Deserialize, ToSchema)]
pub struct MarkAttendanceRequest {
    /// Học viên.
    pub user_id: i64,
    /// Trạng thái (`present|absent|late|excused`).
    pub status: String,
    /// Ghi chú (tùy chọn).
    #[serde(default)]
    pub note: Option<String>,
}

/// Body sửa bản ghi điểm danh.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateAttendanceRequest {
    /// Trạng thái mới.
    pub status: String,
    /// Ghi chú mới.
    #[serde(default)]
    pub note: Option<String>,
}

/// Query liệt kê buổi điểm danh của khóa học.
#[derive(Debug, Default, Deserialize)]
pub struct SessionListQuery {
    /// `starts_at >= from` (RFC3339).
    #[serde(default)]
    pub from: Option<String>,
    /// `starts_at <= to` (RFC3339).
    #[serde(default)]
    pub to: Option<String>,
    /// Lọc trạng thái buổi.
    #[serde(default)]
    pub status: Option<String>,
    /// Giới hạn.
    #[serde(default)]
    pub limit: Option<i64>,
}

/// DTO buổi điểm danh.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttendanceSessionResponse {
    /// ID buổi.
    pub id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Khóa học.
    pub course_id: i64,
    /// Section.
    pub section_id: Option<i64>,
    /// Tiêu đề.
    pub title: String,
    /// Bắt đầu.
    pub starts_at: DateTime<Utc>,
    /// Kết thúc.
    pub ends_at: DateTime<Utc>,
    /// Trạng thái buổi.
    pub status: String,
    /// Người tạo.
    pub created_by: Option<i64>,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<AttendanceSessionRecord> for AttendanceSessionResponse {
    fn from(record: AttendanceSessionRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id.get(),
            course_id: record.course_id.get(),
            section_id: record.section_id,
            title: record.title,
            starts_at: record.starts_at,
            ends_at: record.ends_at,
            status: record.status.as_str().to_string(),
            created_by: record.created_by.map(UserId::get),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// DTO bản ghi điểm danh.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttendanceRecordResponse {
    /// Buổi điểm danh.
    pub session_id: i64,
    /// Học viên.
    pub user_id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Trạng thái.
    pub status: String,
    /// Ghi chú.
    pub note: Option<String>,
    /// Người ghi nhận.
    pub recorded_by: Option<i64>,
    /// Ghi nhận lúc.
    pub recorded_at: DateTime<Utc>,
}

impl From<AttendanceRecord> for AttendanceRecordResponse {
    fn from(record: AttendanceRecord) -> Self {
        Self {
            session_id: record.session_id,
            user_id: record.user_id.get(),
            org_id: record.org_id.get(),
            status: record.status.as_str().to_string(),
            note: record.note,
            recorded_by: record.recorded_by.map(UserId::get),
            recorded_at: record.recorded_at,
        }
    }
}

/// DTO một dòng điểm danh trong buổi.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttendanceRecordViewResponse {
    /// Học viên.
    pub user_id: i64,
    /// Trạng thái (null = chưa điểm danh).
    pub status: Option<String>,
    /// Ghi chú.
    pub note: Option<String>,
    /// Người ghi nhận.
    pub recorded_by: Option<i64>,
    /// Ghi nhận lúc.
    pub recorded_at: Option<DateTime<Utc>>,
}

impl From<AttendanceRecordView> for AttendanceRecordViewResponse {
    fn from(view: AttendanceRecordView) -> Self {
        Self {
            user_id: view.user_id.get(),
            status: view.status.map(|status| status.as_str().to_string()),
            note: view.note,
            recorded_by: view.recorded_by.map(UserId::get),
            recorded_at: view.recorded_at,
        }
    }
}

/// DTO điểm danh một buổi.
#[derive(Debug, Serialize, ToSchema)]
pub struct SessionAttendanceResponse {
    /// Buổi điểm danh.
    pub session: AttendanceSessionResponse,
    /// Đối tượng xem (`teacher|student`).
    pub audience: String,
    /// Số học viên đang ghi danh active.
    pub enrolled_count: usize,
    /// Các dòng điểm danh.
    pub records: Vec<AttendanceRecordViewResponse>,
}

impl From<SessionAttendanceView> for SessionAttendanceResponse {
    fn from(view: SessionAttendanceView) -> Self {
        let audience = match view.audience {
            roodle_assessment::AttendanceAudience::Teacher => "teacher",
            roodle_assessment::AttendanceAudience::Student => "student",
        };
        Self {
            session: AttendanceSessionResponse::from(view.session),
            audience: audience.to_string(),
            enrolled_count: view.enrolled_count,
            records: view
                .records
                .into_iter()
                .map(AttendanceRecordViewResponse::from)
                .collect(),
        }
    }
}

/// DTO tổng hợp điểm danh một học viên.
#[derive(Debug, Serialize, ToSchema)]
pub struct StudentAttendanceSummaryResponse {
    /// Học viên.
    pub user_id: i64,
    /// Có mặt.
    pub present: i64,
    /// Vắng.
    pub absent: i64,
    /// Muộn.
    pub late: i64,
    /// Có phép.
    pub excused: i64,
    /// Tổng bản ghi.
    pub recorded: i64,
    /// Có mặt hoặc muộn.
    pub attended: i64,
    /// Tổng số buổi không hủy.
    pub total_sessions: i64,
    /// Tỉ lệ tham gia phần trăm.
    pub attendance_rate: String,
}

impl From<StudentAttendanceSummary> for StudentAttendanceSummaryResponse {
    fn from(summary: StudentAttendanceSummary) -> Self {
        Self {
            user_id: summary.user_id.get(),
            present: summary.present,
            absent: summary.absent,
            late: summary.late,
            excused: summary.excused,
            recorded: summary.recorded,
            attended: summary.attended,
            total_sessions: summary.total_sessions,
            attendance_rate: summary.attendance_rate.to_string(),
        }
    }
}

/// DTO báo cáo điểm danh khóa học.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttendanceReportResponse {
    /// Khóa học.
    pub course_id: i64,
    /// Đối tượng xem (`teacher|student`).
    pub audience: String,
    /// Số buổi không hủy.
    pub sessions_count: i64,
    /// Tổng bản ghi.
    pub recorded: i64,
    /// Tổng lượt tham gia.
    pub attended: i64,
    /// Tỉ lệ tham gia toàn khóa.
    pub attendance_rate: String,
    /// Tổng hợp theo học viên.
    pub per_student: Vec<StudentAttendanceSummaryResponse>,
}

impl From<AttendanceReport> for AttendanceReportResponse {
    fn from(report: AttendanceReport) -> Self {
        let audience = match report.audience {
            roodle_assessment::AttendanceAudience::Teacher => "teacher",
            roodle_assessment::AttendanceAudience::Student => "student",
        };
        Self {
            course_id: report.course_id.get(),
            audience: audience.to_string(),
            sessions_count: report.sessions_count,
            recorded: report.recorded,
            attended: report.attended,
            attendance_rate: report.attendance_rate.to_string(),
            per_student: report
                .per_student
                .into_iter()
                .map(StudentAttendanceSummaryResponse::from)
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Quiz DTO
// ---------------------------------------------------------------------------

/// Body tạo cấu hình quiz cho activity kind `quiz`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateQuizRequest {
    /// Activity kind `quiz`.
    pub activity_id: i64,
    /// Giới hạn thời gian (giây).
    #[serde(default)]
    pub time_limit_secs: Option<i32>,
    /// Số lần làm tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Phương thức tổng hợp điểm (`highest|average|first|last`).
    pub grading_method: String,
    /// Xáo thứ tự lựa chọn.
    #[serde(default)]
    pub shuffle_answers: Option<bool>,
    /// Xáo thứ tự câu hỏi.
    #[serde(default)]
    pub shuffle_questions: Option<bool>,
    /// Grade item gắn điểm.
    #[serde(default)]
    pub grade_item_id: Option<i64>,
    /// Cấu hình mở rộng.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
}

/// Một câu hỏi gán vào quiz.
#[derive(Debug, Deserialize, ToSchema)]
pub struct QuizQuestionInputRequest {
    /// Id câu hỏi trong `roodle_question`.
    pub question_id: i64,
    /// Thứ tự (>= 0).
    pub position: i32,
    /// Điểm tối đa (chuỗi thập phân, > 0).
    pub max_marks: String,
}

/// Body gán danh sách câu hỏi cho quiz.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetQuizQuestionsRequest {
    /// Danh sách câu hỏi (thay thế toàn bộ).
    pub questions: Vec<QuizQuestionInputRequest>,
}

/// Body lưu câu trả lời cho một slot.
#[derive(Debug, Deserialize, Default, ToSchema)]
pub struct SaveResponseRequest {
    /// Response JSON object (null để xóa câu trả lời).
    #[serde(default)]
    pub response: Option<serde_json::Value>,
}

/// DTO quiz.
#[derive(Debug, Serialize, ToSchema)]
pub struct QuizResponse {
    /// Activity id.
    pub activity_id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Khóa học.
    pub course_id: i64,
    /// Giới hạn thời gian (giây).
    pub time_limit_secs: Option<i32>,
    /// Số lần làm tối đa.
    pub max_attempts: i32,
    /// Phương thức tổng hợp điểm.
    pub grading_method: String,
    /// Xáo lựa chọn.
    pub shuffle_answers: bool,
    /// Xáo câu hỏi.
    pub shuffle_questions: bool,
    /// Grade item.
    pub grade_item_id: Option<i64>,
    /// Cấu hình mở rộng.
    pub settings: serde_json::Value,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

impl From<QuizRecord> for QuizResponse {
    fn from(record: QuizRecord) -> Self {
        Self {
            activity_id: record.activity_id.get(),
            org_id: record.org_id.get(),
            course_id: record.course_id.get(),
            time_limit_secs: record.time_limit_secs,
            max_attempts: record.max_attempts,
            grading_method: record.grading_method.as_str().to_string(),
            shuffle_answers: record.shuffle_answers,
            shuffle_questions: record.shuffle_questions,
            grade_item_id: record.grade_item_id,
            settings: record.settings,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// DTO câu hỏi gán vào quiz.
#[derive(Debug, Serialize, ToSchema)]
pub struct QuizQuestionResponse {
    /// Quiz/activity id.
    pub quiz_id: i64,
    /// Câu hỏi.
    pub question_id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Thứ tự.
    pub position: i32,
    /// Điểm tối đa (chuỗi thập phân).
    pub max_marks: String,
}

impl From<QuizQuestionRecord> for QuizQuestionResponse {
    fn from(record: QuizQuestionRecord) -> Self {
        Self {
            quiz_id: record.quiz_id.get(),
            question_id: record.question_id,
            org_id: record.org_id.get(),
            position: record.position,
            max_marks: record.max_marks.to_string(),
        }
    }
}

/// DTO một lần làm bài.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttemptResponse {
    /// Id attempt.
    pub id: i64,
    /// Tổ chức.
    pub org_id: i64,
    /// Quiz/activity id.
    pub quiz_id: i64,
    /// Người làm.
    pub user_id: i64,
    /// Lần làm thứ mấy.
    pub attempt_no: i32,
    /// Trạng thái.
    pub status: String,
    /// Bắt đầu.
    pub started_at: DateTime<Utc>,
    /// Nộp.
    pub submitted_at: Option<DateTime<Utc>>,
    /// Chấm điểm.
    pub graded_at: Option<DateTime<Utc>>,
    /// Version optimistic.
    pub version: i32,
    /// Tổng điểm các câu.
    pub total_score: Option<String>,
}

impl From<AttemptRecord> for AttemptResponse {
    fn from(record: AttemptRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id.get(),
            quiz_id: record.quiz_id.get(),
            user_id: record.user_id.get(),
            attempt_no: record.attempt_no,
            status: record.status.as_str().to_string(),
            started_at: record.started_at,
            submitted_at: record.submitted_at,
            graded_at: record.graded_at,
            version: record.version,
            total_score: record.total_score.map(|value| value.to_string()),
        }
    }
}

/// DTO câu hỏi trong một attempt.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttemptQuestionResponse {
    /// Attempt.
    pub attempt_id: i64,
    /// Slot.
    pub slot: i32,
    /// Tổ chức.
    pub org_id: i64,
    /// Câu hỏi.
    pub question_id: i64,
    /// Loại câu hỏi.
    pub qtype: String,
    /// Response JSON.
    pub response: Option<serde_json::Value>,
    /// Điểm câu hỏi (chuỗi thập phân).
    pub score: Option<String>,
    /// Chấm lúc.
    pub graded_at: Option<DateTime<Utc>>,
}

impl From<AttemptQuestionRecord> for AttemptQuestionResponse {
    fn from(record: AttemptQuestionRecord) -> Self {
        Self {
            attempt_id: record.attempt_id,
            slot: record.slot,
            org_id: record.org_id.get(),
            question_id: record.question_id,
            qtype: record.qtype.as_str().to_string(),
            response: record.response,
            score: record.score.map(|value| value.to_string()),
            graded_at: record.graded_at,
        }
    }
}

/// DTO event của attempt.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttemptEventResponse {
    /// Id event.
    pub id: i64,
    /// Attempt.
    pub attempt_id: i64,
    /// Người thực hiện.
    pub user_id: i64,
    /// Loại event.
    pub event_type: String,
    /// Payload JSON.
    pub payload: serde_json::Value,
    /// Thời điểm.
    pub created_at: DateTime<Utc>,
}

impl From<AttemptEventRecord> for AttemptEventResponse {
    fn from(record: AttemptEventRecord) -> Self {
        Self {
            id: record.id,
            attempt_id: record.attempt_id,
            user_id: record.user_id.get(),
            event_type: record.event_type,
            payload: record.payload,
            created_at: record.created_at,
        }
    }
}
