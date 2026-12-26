//! DTO HTTP cho admin tối thiểu: parse ở biên, map sang service input và
//! response JSON (không chứa `password_hash`).

use chrono::{DateTime, Utc};
use roodle_core::{CategoryId, CourseId, CourseStatus, DomainError, OrgId, UserId};
use roodle_course::{CategoryRecord, CourseRecord};
use roodle_identity::{OrgRecord, RoleRecord, SettingRecord, UserRecord};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Org
// ---------------------------------------------------------------------------

/// Response tổ chức hiện tại.
#[derive(Debug, Serialize)]
pub struct OrgResponse {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub settings: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<OrgRecord> for OrgResponse {
    fn from(record: OrgRecord) -> Self {
        Self {
            id: record.id.get(),
            slug: record.slug,
            name: record.name,
            settings: record.settings,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body sửa tổ chức (trường vắng mặt giữ nguyên).
#[derive(Debug, Default, Deserialize)]
pub struct UpdateOrgRequest {
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub settings: Option<Value>,
}

// ---------------------------------------------------------------------------
// User
// ---------------------------------------------------------------------------

/// Response người dùng (không có `password_hash`).
#[derive(Debug, Serialize)]
pub struct UserResponse {
    pub id: i64,
    pub org_id: i64,
    pub username: String,
    pub email: String,
    pub display_name: String,
    pub locale: String,
    pub timezone: String,
    pub status: String,
    pub has_password: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<UserRecord> for UserResponse {
    fn from(record: UserRecord) -> Self {
        Self {
            id: record.id.get(),
            org_id: record.org_id.get(),
            username: record.username,
            email: record.email,
            display_name: record.display_name,
            locale: record.locale,
            timezone: record.timezone,
            status: record.status.as_str().to_string(),
            has_password: record.has_password,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body tạo người dùng.
#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub email: String,
    #[serde(default)]
    pub password: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

/// Body sửa người dùng (trường vắng mặt giữ nguyên).
#[derive(Debug, Default, Deserialize)]
pub struct UpdateUserRequest {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub new_password: Option<String>,
}

/// Payload audit rút gọn cho user (không có mật khẩu).
pub fn user_audit_json(record: &UserRecord) -> Value {
    json!({
        "username": record.username,
        "email": record.email,
        "display_name": record.display_name,
        "status": record.status.as_str(),
    })
}

// ---------------------------------------------------------------------------
// Role
// ---------------------------------------------------------------------------

/// Response vai trò.
#[derive(Debug, Serialize)]
pub struct RoleResponse {
    pub id: i64,
    pub org_id: i64,
    pub shortname: String,
    pub name: String,
    pub archetype: String,
    pub capabilities: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<RoleRecord> for RoleResponse {
    fn from(record: RoleRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id.get(),
            shortname: record.shortname,
            name: record.name,
            archetype: record.archetype.as_str().to_string(),
            capabilities: record.capabilities,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body tạo vai trò.
#[derive(Debug, Deserialize)]
pub struct CreateRoleRequest {
    pub shortname: String,
    pub name: String,
    #[serde(default)]
    pub archetype: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Body sửa vai trò.
#[derive(Debug, Default, Deserialize)]
pub struct UpdateRoleRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub archetype: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// Category / Course
// ---------------------------------------------------------------------------

/// Response danh mục.
#[derive(Debug, Serialize)]
pub struct CategoryResponse {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub position: i32,
    pub visible: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<CategoryRecord> for CategoryResponse {
    fn from(record: CategoryRecord) -> Self {
        Self {
            id: record.id.get(),
            parent_id: record.parent_id.map(CategoryId::get),
            name: record.name,
            slug: record.slug,
            position: record.position,
            visible: record.visible,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body tạo danh mục.
#[derive(Debug, Deserialize)]
pub struct CreateCategoryRequest {
    #[serde(default)]
    pub parent_id: Option<i64>,
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub position: Option<i32>,
    #[serde(default)]
    pub visible: Option<bool>,
}

/// Response khóa học.
#[derive(Debug, Serialize)]
pub struct CourseResponse {
    pub id: i64,
    pub category_id: i64,
    pub code: String,
    pub title: String,
    pub summary: Option<String>,
    pub status: String,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<CourseRecord> for CourseResponse {
    fn from(record: CourseRecord) -> Self {
        Self {
            id: record.id.get(),
            category_id: record.category_id.get(),
            code: record.code,
            title: record.title,
            summary: record.summary,
            status: record.status.as_str().to_string(),
            version: record.version,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// Body tạo khóa học.
#[derive(Debug, Deserialize)]
pub struct CreateCourseRequest {
    pub category_id: i64,
    pub code: String,
    pub title: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub end_at: Option<String>,
}

/// Body publish khóa học (optimistic lock).
#[derive(Debug, Deserialize)]
pub struct PublishRequest {
    pub version: i32,
}

// ---------------------------------------------------------------------------
// Setting
// ---------------------------------------------------------------------------

/// Response một setting.
#[derive(Debug, Serialize)]
pub struct SettingResponse {
    pub scope: String,
    pub key: String,
    pub value: Value,
    pub updated_by: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

impl From<SettingRecord> for SettingResponse {
    fn from(record: SettingRecord) -> Self {
        Self {
            scope: record.scope,
            key: record.key,
            value: record.value,
            updated_by: record.updated_by.map(UserId::get),
            updated_at: record.updated_at,
        }
    }
}

/// Body tạo/cập nhật setting (giá trị là JSON object).
#[derive(Debug, Deserialize)]
pub struct UpsertSettingRequest {
    pub value: Value,
}

// ---------------------------------------------------------------------------
// Query chung
// ---------------------------------------------------------------------------

/// Query phân trang offset/limit cho danh sách admin.
#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

/// Query cursor cho danh mục/khóa học.
#[derive(Debug, Default, Deserialize)]
pub struct CursorQuery {
    #[serde(default)]
    pub cursor: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Query danh sách setting (`?scope=site`).
#[derive(Debug, Default, Deserialize)]
pub struct SettingListQuery {
    #[serde(default)]
    pub scope: Option<String>,
}

impl PageQuery {
    /// Chuyển sang `Pagination` của kernel (kẹp biên 1..=100).
    pub fn pagination(&self) -> roodle_core::Pagination {
        roodle_core::Pagination::clamped(self.limit, self.offset)
    }
}

/// Parse thời gian RFC3339 tùy chọn ở biên.
pub fn parse_optional_datetime(
    raw: Option<String>,
    field: &'static str,
) -> Result<Option<DateTime<Utc>>, DomainError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| Some(parsed.with_timezone(&Utc)))
        .map_err(|_| DomainError::invalid_value(field, raw))
}

/// Parse trạng thái khóa học từ query/body.
pub fn parse_course_status(raw: &str) -> Result<CourseStatus, DomainError> {
    CourseStatus::parse(raw)
}

/// Parse ID đường dẫn dương.
pub fn parse_positive_id(raw: &str, field: &'static str) -> Result<i64, DomainError> {
    let parsed: i64 = raw
        .trim()
        .parse()
        .map_err(|_| DomainError::invalid_value(field, raw))?;
    if parsed > 0 {
        Ok(parsed)
    } else {
        Err(DomainError::invalid_value(field, raw))
    }
}

/// Khóa học: chuyển ID đường dẫn sang `CourseId` sau khi đã dương.
pub fn course_id(raw: i64) -> CourseId {
    CourseId::new(raw)
}

/// Người dùng: chuyển ID đường dẫn sang `UserId`.
pub fn user_id(raw: i64) -> UserId {
    UserId::new(raw)
}

/// Tổ chức: chuyển ID sang `OrgId` (chỉ org hiện tại được thao tác).
pub fn org_id(raw: i64) -> OrgId {
    OrgId::new(raw)
}
