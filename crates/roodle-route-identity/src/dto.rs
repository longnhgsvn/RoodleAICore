//! DTO HTTP riêng cho REST `/api/v1` của miền identity.
//!
//! DTO tách khỏi record của `roodle-identity`: route không serialize thẳng
//! struct DB/service (tránh lộ trường nội bộ khi service đổi) và tự chuyển
//! chuỗi mã (`status`, `archetype`) sang enum ở biên.

use chrono::{DateTime, Utc};
use roodle_core::{OrgId, Page, Pagination, UserId};
use roodle_identity::{CohortId, CohortRecord, OrgRecord, RoleRecord, UserRecord};
use serde::{Deserialize, Serialize};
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

/// Metadata phân trang offset cho danh sách identity (schema OpenAPI).
#[derive(Debug, Serialize, ToSchema)]
pub struct PageMeta {
    /// Số bản ghi mỗi trang (1..=100).
    pub limit: u32,
    /// Vị trí bắt đầu (0-based).
    pub offset: u32,
}

/// Tham số phân trang dạng query (`?limit=&offset=`), kẹp biên theo core.
#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    /// Số bản ghi mỗi trang.
    pub limit: Option<u32>,
    /// Vị trí bắt đầu (0-based).
    pub offset: Option<u32>,
}

impl PageQuery {
    /// Chuyển sang `Pagination` đã kẹp biên.
    pub fn pagination(&self) -> Pagination {
        Pagination::clamped(self.limit, self.offset)
    }
}

/// Bọc danh sách thành `Page<T>` của core (có `pagination`).
pub fn page<T>(items: Vec<T>, pagination: Pagination) -> Page<T> {
    Page::new(items, None, pagination)
}

// ---------------------------------------------------------------------------
// User DTO
// ---------------------------------------------------------------------------

/// Body tạo người dùng.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateUserRequest {
    /// Tên đăng nhập.
    pub username: String,
    /// Email.
    pub email: String,
    /// Mật khẩu thô (tùy chọn cho SSO).
    #[serde(default)]
    pub password: Option<String>,
    /// Tên hiển thị.
    pub display_name: String,
    /// Locale.
    #[serde(default)]
    pub locale: Option<String>,
    /// Múi giờ.
    #[serde(default)]
    pub timezone: Option<String>,
    /// Trạng thái (`pending|active|suspended|disabled`).
    #[serde(default)]
    pub status: Option<String>,
}

/// Body sửa người dùng (trường vắng mặt giữ nguyên).
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateUserRequest {
    /// Email mới.
    #[serde(default)]
    pub email: Option<String>,
    /// Tên hiển thị mới.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Locale mới.
    #[serde(default)]
    pub locale: Option<String>,
    /// Múi giờ mới.
    #[serde(default)]
    pub timezone: Option<String>,
    /// Trạng thái mới.
    #[serde(default)]
    pub status: Option<String>,
    /// Mật khẩu mới.
    #[serde(default)]
    pub new_password: Option<String>,
}

/// DTO trả về cho người dùng (không có `password_hash`).
#[derive(Debug, Serialize, ToSchema)]
pub struct UserResponse {
    /// ID người dùng.
    #[schema(value_type = i64)]
    pub id: UserId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// Tên đăng nhập.
    pub username: String,
    /// Email.
    pub email: String,
    /// Có mật khẩu cục bộ hay không.
    pub has_password: bool,
    /// Tên hiển thị.
    pub display_name: String,
    /// Locale.
    pub locale: String,
    /// Múi giờ.
    pub timezone: String,
    /// Trạng thái.
    pub status: String,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<UserRecord> for UserResponse {
    fn from(record: UserRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            username: record.username,
            email: record.email,
            has_password: record.has_password,
            display_name: record.display_name,
            locale: record.locale,
            timezone: record.timezone,
            status: record.status.as_str().to_string(),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Org DTO
// ---------------------------------------------------------------------------

/// Body tạo tổ chức.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateOrgRequest {
    /// Slug.
    pub slug: String,
    /// Tên.
    pub name: String,
    /// Settings JSON object.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
}

/// Body sửa tổ chức.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateOrgRequest {
    /// Slug mới.
    #[serde(default)]
    pub slug: Option<String>,
    /// Tên mới.
    #[serde(default)]
    pub name: Option<String>,
    /// Settings mới.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
}

/// DTO trả về cho tổ chức.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgResponse {
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub id: OrgId,
    /// Slug.
    pub slug: String,
    /// Tên.
    pub name: String,
    /// Settings.
    pub settings: serde_json::Value,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<OrgRecord> for OrgResponse {
    fn from(record: OrgRecord) -> Self {
        Self {
            id: record.id,
            slug: record.slug,
            name: record.name,
            settings: record.settings,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Role DTO
// ---------------------------------------------------------------------------

/// Body tạo vai trò.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRoleRequest {
    /// Shortname.
    pub shortname: String,
    /// Tên.
    pub name: String,
    /// Archetype (mặc định `custom`).
    #[serde(default)]
    pub archetype: Option<String>,
    /// Mã capability.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Body sửa vai trò.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateRoleRequest {
    /// Tên mới.
    #[serde(default)]
    pub name: Option<String>,
    /// Archetype mới.
    #[serde(default)]
    pub archetype: Option<String>,
    /// Thay toàn bộ capability nếu có mặt.
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

/// DTO trả về cho vai trò.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoleResponse {
    /// ID vai trò.
    pub id: i64,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// Shortname.
    pub shortname: String,
    /// Tên.
    pub name: String,
    /// Archetype.
    pub archetype: String,
    /// Capability.
    pub capabilities: Vec<String>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

impl From<RoleRecord> for RoleResponse {
    fn from(record: RoleRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            shortname: record.shortname,
            name: record.name,
            archetype: record.archetype.as_str().to_string(),
            capabilities: record.capabilities,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Cohort DTO
// ---------------------------------------------------------------------------

/// Body tạo cohort.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCohortRequest {
    /// Tên cohort.
    pub name: String,
    /// Mã tùy chọn.
    #[serde(default)]
    pub code: Option<String>,
    /// Mô tả tùy chọn.
    #[serde(default)]
    pub description: Option<String>,
    /// Hiển thị.
    #[serde(default)]
    pub visible: Option<bool>,
}

/// Body sửa cohort.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct UpdateCohortRequest {
    /// Tên mới.
    #[serde(default)]
    pub name: Option<String>,
    /// Mã mới (chuỗi rỗng để xóa mã).
    #[serde(default)]
    pub code: Option<String>,
    /// Mô tả mới (chuỗi rỗng để xóa mô tả).
    #[serde(default)]
    pub description: Option<String>,
    /// Hiển thị mới.
    #[serde(default)]
    pub visible: Option<bool>,
}

/// Body thêm thành viên cohort.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AddCohortMemberRequest {
    /// ID người dùng.
    pub user_id: i64,
}

/// DTO trả về cho cohort.
#[derive(Debug, Serialize, ToSchema)]
pub struct CohortResponse {
    /// ID cohort.
    #[schema(value_type = i64)]
    pub id: CohortId,
    /// ID tổ chức.
    #[schema(value_type = i64)]
    pub org_id: OrgId,
    /// Tên.
    pub name: String,
    /// Mã.
    pub code: Option<String>,
    /// Mô tả.
    pub description: Option<String>,
    /// Hiển thị.
    pub visible: bool,
    /// Số thành viên.
    pub member_count: i64,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// Trang danh sách (schema OpenAPI; runtime trả `Page<T>` cùng hình dạng)
// ---------------------------------------------------------------------------

/// Trang người dùng.
#[derive(Debug, Serialize, ToSchema)]
pub struct UserPage {
    /// Danh sách người dùng.
    pub items: Vec<UserResponse>,
    /// Tổng số bản ghi nếu có.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tham số phân trang đã dùng.
    pub pagination: PageMeta,
}

/// Trang vai trò.
#[derive(Debug, Serialize, ToSchema)]
pub struct RolePage {
    /// Danh sách vai trò.
    pub items: Vec<RoleResponse>,
    /// Tổng số bản ghi nếu có.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tham số phân trang đã dùng.
    pub pagination: PageMeta,
}

/// Trang tổ chức.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgPage {
    /// Danh sách tổ chức.
    pub items: Vec<OrgResponse>,
    /// Tổng số bản ghi nếu có.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tham số phân trang đã dùng.
    pub pagination: PageMeta,
}

/// Trang cohort.
#[derive(Debug, Serialize, ToSchema)]
pub struct CohortPage {
    /// Danh sách cohort.
    pub items: Vec<CohortResponse>,
    /// Tổng số bản ghi nếu có.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tham số phân trang đã dùng.
    pub pagination: PageMeta,
}

impl From<CohortRecord> for CohortResponse {
    fn from(record: CohortRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            name: record.name,
            code: record.code,
            description: record.description,
            visible: record.visible,
            member_count: record.member_count,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Auth (đăng nhập/đăng xuất bằng session cookie)
// ---------------------------------------------------------------------------

/// Body đăng nhập bằng username/email + mật khẩu trong một tổ chức.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginRequest {
    /// ID tổ chức/tenant.
    pub org_id: i64,
    /// Username hoặc email (không phân biệt hoa thường).
    pub identifier: String,
    /// Mật khẩu thô.
    pub password: String,
}

/// Phản hồi đăng nhập thành công (session nằm trong cookie `roodle_session`).
#[derive(Debug, Serialize, ToSchema)]
pub struct LoginResponse {
    /// ID người dùng.
    pub user_id: i64,
    /// ID tổ chức/tenant.
    pub org_id: i64,
    /// Tên đăng nhập.
    pub username: String,
    /// Tên hiển thị.
    pub display_name: String,
    /// CSRF token của session (gửi qua header `X-CSRF-Token` khi mutation).
    pub csrf_token: String,
    /// Thời điểm hết hạn session (RFC3339).
    #[schema(format = DateTime)]
    pub expires_at: DateTime<Utc>,
}
