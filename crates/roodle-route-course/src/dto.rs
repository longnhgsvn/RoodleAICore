//! DTO HTTP riêng cho REST `/api/v1` của miền khóa học.
//!
//! DTO tách khỏi record của `roodle-course`; chuỗi thời gian ISO-8601 và mã
//! trạng thái được parse/validate ở biên, lỗi trả `AppError::Domain` →
//! `application/problem+json` 422.

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, CategoryId, CourseId, CourseStatus, DomainError, EnrollmentStatus, OrgId, UserId,
};
use roodle_course::{
    CategoryRecord, CourseRecord, CursorPage, EnrollmentId, EnrollmentRecord, EnrollmentSource,
    SectionId, SectionRecord,
};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

/// Thân lỗi RFC 9457 (`application/problem+json`).
#[derive(Debug, Serialize, ToSchema)]
pub struct ProblemDetails {
    /// URI loại lỗi ổn định, ví dụ `urn:roodle:problem:not_found`.
    #[serde(rename = "type")]
    #[schema(rename = "type")]
    pub type_uri: String,
    /// Tiêu đề ngắn theo loại lỗi.
    pub title: String,
    /// HTTP status code.
    pub status: u16,
    /// Thông điệp an toàn cho người dùng (bỏ khỏi JSON nếu `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Đường dẫn request gây lỗi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Mã lỗi ứng dụng ổn định.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Lỗi theo từng trường (rỗng thì không serialize).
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
    /// Mã lỗi ổn định (tuỳ chọn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// `Option<Option<T>>`: phân biệt vắng mặt (`None`) với `null` (`Some(None)`).
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Parse chuỗi RFC3339 sang UTC; rỗng/null coi là `None`.
pub fn parse_optional_datetime(
    raw: Option<String>,
    field: &'static str,
) -> Result<Option<DateTime<Utc>>, DomainError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            DateTime::parse_from_rfc3339(trimmed)
                .map(|parsed| Some(parsed.with_timezone(&Utc)))
                .map_err(|_| DomainError::invalid_value(field, value))
        }
    }
}

/// Parse trạng thái khóa học (`draft|published|archived`).
pub fn parse_course_status(raw: &str) -> Result<CourseStatus, AppError> {
    CourseStatus::parse(raw).map_err(AppError::from)
}

// ---------------------------------------------------------------------------
// Category DTO
// ---------------------------------------------------------------------------

/// Body tạo danh mục.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCategoryRequest {
    /// Danh mục cha (tùy chọn).
    #[serde(default)]
    pub parent_id: Option<i64>,
    /// Tên.
    pub name: String,
    /// Slug.
    pub slug: String,
    /// Thứ tự.
    #[serde(default)]
    pub position: Option<i32>,
    /// Hiển thị.
    #[serde(default)]
    pub visible: Option<bool>,
}

/// Body sửa danh mục (trường vắng mặt giữ nguyên).
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateCategoryRequest {
    /// Tên mới.
    #[serde(default)]
    pub name: Option<String>,
    /// Slug mới.
    #[serde(default)]
    pub slug: Option<String>,
    /// Thứ tự mới.
    #[serde(default)]
    pub position: Option<i32>,
    /// Hiển thị mới.
    #[serde(default)]
    pub visible: Option<bool>,
}

/// DTO danh mục trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct CategoryResponse {
    /// ID danh mục.
    #[schema(value_type = i64)]
    pub id: CategoryId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// Danh mục cha.
    #[schema(value_type = Option<i64>)]
    pub parent_id: Option<CategoryId>,
    /// Tên.
    pub name: String,
    /// Slug.
    pub slug: String,
    /// Thứ tự.
    pub position: i32,
    /// Hiển thị.
    pub visible: bool,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<CategoryRecord> for CategoryResponse {
    fn from(record: CategoryRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            parent_id: record.parent_id,
            name: record.name,
            slug: record.slug,
            position: record.position,
            visible: record.visible,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Course DTO
// ---------------------------------------------------------------------------

/// Body tạo khóa học.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCourseRequest {
    /// Danh mục chứa khóa học.
    pub category_id: i64,
    /// Mã khóa học.
    pub code: String,
    /// Tiêu đề.
    pub title: String,
    /// Mô tả ngắn.
    #[serde(default)]
    pub summary: Option<String>,
    /// Bắt đầu (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub start_at: Option<String>,
    /// Kết thúc (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub end_at: Option<String>,
}

/// Body sửa khóa học: `version` bắt buộc cho optimistic lock.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateCourseRequest {
    /// Phiên bản client đang thấy (lệch → 409).
    pub version: i32,
    /// Danh mục mới.
    #[serde(default)]
    pub category_id: Option<i64>,
    /// Tiêu đề mới.
    #[serde(default)]
    pub title: Option<String>,
    /// Mô tả mới (`null` để xóa).
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub summary: Option<Option<String>>,
    /// Bắt đầu mới (`null` để xóa).
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub start_at: Option<Option<String>>,
    /// Kết thúc mới (`null` để xóa).
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub end_at: Option<Option<String>>,
}

/// Body publish/archive: `version` bắt buộc.
#[derive(Debug, Deserialize, ToSchema)]
pub struct VersionRequest {
    /// Phiên bản client đang thấy.
    pub version: i32,
}

/// DTO khóa học trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct CourseResponse {
    /// ID khóa học.
    #[schema(value_type = i64)]
    pub id: CourseId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// ID danh mục.
    #[schema(value_type = i64)]
    pub category_id: CategoryId,
    /// Mã khóa học.
    pub code: String,
    /// Tiêu đề.
    pub title: String,
    /// Mô tả ngắn.
    pub summary: Option<String>,
    /// Trạng thái (`draft|published|archived`).
    pub status: String,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
    /// Người tạo.
    #[schema(value_type = Option<i64>)]
    pub created_by: Option<UserId>,
    /// Người cập nhật.
    #[schema(value_type = Option<i64>)]
    pub updated_by: Option<UserId>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
    /// Phiên bản hiện tại (dùng cho optimistic lock).
    pub version: i32,
}

impl From<CourseRecord> for CourseResponse {
    fn from(record: CourseRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            category_id: record.category_id,
            code: record.code,
            title: record.title,
            summary: record.summary,
            status: record.status.as_str().to_string(),
            start_at: record.start_at,
            end_at: record.end_at,
            created_by: record.created_by,
            updated_by: record.updated_by,
            created_at: record.created_at,
            updated_at: record.updated_at,
            version: record.version,
        }
    }
}

// ---------------------------------------------------------------------------
// Section DTO
// ---------------------------------------------------------------------------

/// Body tạo section.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSectionRequest {
    /// Tiêu đề.
    pub title: String,
    /// Thứ tự (mặc định max+1).
    #[serde(default)]
    pub position: Option<i32>,
    /// Hiển thị.
    #[serde(default)]
    pub visible: Option<bool>,
    /// Bắt đầu (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub start_at: Option<String>,
    /// Kết thúc (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub end_at: Option<String>,
}

/// Body sửa section.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateSectionRequest {
    /// Tiêu đề mới.
    #[serde(default)]
    pub title: Option<String>,
    /// Thứ tự mới.
    #[serde(default)]
    pub position: Option<i32>,
    /// Hiển thị mới.
    #[serde(default)]
    pub visible: Option<bool>,
    /// Bắt đầu mới (`null` để xóa).
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub start_at: Option<Option<String>>,
    /// Kết thúc mới (`null` để xóa).
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub end_at: Option<Option<String>>,
}

/// DTO section trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct SectionResponse {
    /// ID section.
    #[schema(value_type = i64)]
    pub id: SectionId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// ID khóa học.
    #[schema(value_type = i64)]
    pub course_id: CourseId,
    /// Tiêu đề.
    pub title: String,
    /// Thứ tự.
    pub position: i32,
    /// Hiển thị.
    pub visible: bool,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<SectionRecord> for SectionResponse {
    fn from(record: SectionRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            course_id: record.course_id,
            title: record.title,
            position: record.position,
            visible: record.visible,
            start_at: record.start_at,
            end_at: record.end_at,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Query cursor pagination
// ---------------------------------------------------------------------------

/// Query list cursor: `?cursor=<id>&limit=<n>` (kẹp 1..=100 ở service).
#[derive(Debug, Default, Deserialize)]
pub struct CursorQuery {
    /// Cursor: `id` bản ghi cuối trang trước.
    pub cursor: Option<i64>,
    /// Số bản ghi mỗi trang.
    pub limit: Option<u32>,
}

/// Query list course: cursor + lọc danh mục/trạng thái.
#[derive(Debug, Default, Deserialize)]
pub struct CourseListQuery {
    /// Cursor: `id` bản ghi cuối trang trước.
    pub cursor: Option<i64>,
    /// Số bản ghi mỗi trang.
    pub limit: Option<u32>,
    /// Lọc theo danh mục.
    pub category_id: Option<i64>,
    /// Lọc theo trạng thái (`draft|published|archived`).
    pub status: Option<String>,
}

/// Trang cursor DTO (serialize `items`, `next_cursor`, `limit`).
pub fn map_cursor_page<T, U>(page: CursorPage<T>, map: impl Fn(T) -> U) -> CursorPage<U> {
    CursorPage {
        items: page.items.into_iter().map(map).collect(),
        next_cursor: page.next_cursor,
        limit: page.limit,
    }
}

// ---------------------------------------------------------------------------
// Enrollment DTO (roadmap `enrollment-service-api`, P3 order 29)
// ---------------------------------------------------------------------------

/// Parse nguồn ghi danh (`manual|import|sync|self|api|cohort|moodle`).
pub fn parse_enrollment_source(raw: &str) -> Result<EnrollmentSource, AppError> {
    EnrollmentSource::parse(raw).map_err(AppError::from)
}

/// Parse trạng thái ghi danh (`pending|active|suspended|completed|withdrawn|cancelled`).
pub fn parse_enrollment_status(raw: &str) -> Result<EnrollmentStatus, AppError> {
    EnrollmentStatus::parse(raw).map_err(AppError::from)
}

/// Body ghi danh người học vào khóa học.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EnrollRequest {
    /// ID người học.
    pub user_id: i64,
    /// Nguồn ghi danh (mặc định `manual`).
    #[serde(default)]
    pub source: Option<String>,
    /// Bắt đầu hiệu lực (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub start_at: Option<String>,
    /// Kết thúc hiệu lực (RFC3339).
    #[serde(default)]
    #[schema(format = DateTime)]
    pub end_at: Option<String>,
}

/// Query list ghi danh của khóa học: cursor + lọc người học/trạng thái.
#[derive(Debug, Default, Deserialize)]
pub struct EnrollmentListQuery {
    /// Cursor: `id` bản ghi cuối trang trước.
    pub cursor: Option<i64>,
    /// Số bản ghi mỗi trang.
    pub limit: Option<u32>,
    /// Lọc theo người học.
    pub user_id: Option<i64>,
    /// Lọc theo trạng thái.
    pub status: Option<String>,
}

/// DTO ghi danh trả về.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnrollmentResponse {
    /// ID ghi danh.
    #[schema(value_type = i64)]
    pub id: EnrollmentId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// ID khóa học.
    #[schema(value_type = i64)]
    pub course_id: CourseId,
    /// ID người học.
    #[schema(value_type = i64)]
    pub user_id: UserId,
    /// Trạng thái.
    pub status: String,
    /// Nguồn.
    pub source: String,
    /// Thời điểm ghi danh.
    pub enrolled_at: DateTime<Utc>,
    /// Bắt đầu hiệu lực.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc hiệu lực.
    pub end_at: Option<DateTime<Utc>>,
    /// Thời điểm hoàn thành.
    pub completed_at: Option<DateTime<Utc>>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<EnrollmentRecord> for EnrollmentResponse {
    fn from(record: EnrollmentRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            course_id: record.course_id,
            user_id: record.user_id,
            status: record.status.as_str().to_string(),
            source: record.source.as_str().to_string(),
            enrolled_at: record.enrolled_at,
            start_at: record.start_at,
            end_at: record.end_at,
            completed_at: record.completed_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Trang cursor (schema OpenAPI; runtime trả `CursorPage<T>` cùng hình dạng)
// ---------------------------------------------------------------------------

/// Trang danh mục khóa học.
#[derive(Debug, Serialize, ToSchema)]
pub struct CategoryPage {
    /// Danh sách danh mục.
    pub items: Vec<CategoryResponse>,
    /// Cursor trang kế tiếp.
    pub next_cursor: Option<i64>,
    /// `limit` đã áp dụng (1..=100).
    pub limit: u32,
}

/// Trang khóa học.
#[derive(Debug, Serialize, ToSchema)]
pub struct CoursePage {
    /// Danh sách khóa học.
    pub items: Vec<CourseResponse>,
    /// Cursor trang kế tiếp.
    pub next_cursor: Option<i64>,
    /// `limit` đã áp dụng (1..=100).
    pub limit: u32,
}

/// Trang section.
#[derive(Debug, Serialize, ToSchema)]
pub struct SectionPage {
    /// Danh sách section.
    pub items: Vec<SectionResponse>,
    /// Cursor trang kế tiếp.
    pub next_cursor: Option<i64>,
    /// `limit` đã áp dụng (1..=100).
    pub limit: u32,
}

/// Trang ghi danh.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnrollmentPage {
    /// Danh sách ghi danh.
    pub items: Vec<EnrollmentResponse>,
    /// Cursor trang kế tiếp.
    pub next_cursor: Option<i64>,
    /// `limit` đã áp dụng (1..=100).
    pub limit: u32,
}

/// Danh sách section theo khóa học (không phân trang).
#[derive(Debug, Serialize, ToSchema)]
pub struct SectionList {
    /// Danh sách section.
    pub items: Vec<SectionResponse>,
}
