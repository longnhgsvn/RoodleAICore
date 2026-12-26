//! Domain thuần của miền khóa học: validate input và event typed.
//!
//! Không dùng hạ tầng (không DB, không web). Mọi quy tắc ở đây phản chiếu
//! CHECK/FK trong `migrations_core/0001_init.sql` để lỗi trả về trước khi chạm
//! transaction.

use chrono::{DateTime, Utc};
use roodle_core::{CategoryId, CourseId, CourseStatus, DomainError, OrgId, UserId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Input tạo khóa học mới từ route/service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCourseInput {
    /// Danh mục chứa khóa học (phải thuộc cùng `org_id`).
    pub category_id: CategoryId,
    /// Mã khóa học trong tổ chức, duy nhất theo `(org_id, code)`.
    pub code: String,
    /// Tiêu đề hiển thị.
    pub title: String,
    /// Mô tả ngắn, tùy chọn.
    pub summary: Option<String>,
    /// Bắt đầu (tùy chọn).
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc (tùy chọn), phải sau `start_at` nếu cả hai có.
    pub end_at: Option<DateTime<Utc>>,
}

/// Input đã validate, sẵn sàng cho repo ghi DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCreateCourse {
    /// Danh mục đã kiểm dương.
    pub category_id: CategoryId,
    /// Mã đã trim và hợp lệ theo regex DB.
    pub code: String,
    /// Tiêu đề đã trim, không rỗng.
    pub title: String,
    /// Mô tả đã chuẩn hóa (chuỗi rỗng thành `None`).
    pub summary: Option<String>,
    /// Trạng thái ban đầu luôn là draft.
    pub status: CourseStatus,
    /// Thời điểm bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Thời điểm kết thúc.
    pub end_at: Option<DateTime<Utc>>,
}

/// Kiểm tra mã khóa học khớp CHECK `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
fn valid_course_code(code: &str) -> bool {
    let mut chars = code.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    let mut total = 1usize;
    for ch in chars {
        total += 1;
        if total > 64 || !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) {
            return false;
        }
    }
    true
}

/// Validate thuần input tạo khóa học (test được không cần DB).
pub fn validate_create_course(
    input: &CreateCourseInput,
) -> Result<ValidatedCreateCourse, DomainError> {
    if input.category_id.get() <= 0 {
        return Err(DomainError::invalid_value(
            "category_id",
            tr(Lang::En, "common.must_be_0"),
        ));
    }

    let code = input.code.trim();
    if !valid_course_code(code) {
        return Err(DomainError::invalid_value("code", input.code.clone()));
    }

    let title = input.title.trim();
    if title.is_empty() {
        return Err(DomainError::invalid_value(
            "title",
            tr(Lang::En, "common.must_not_be_empty"),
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

    let summary = input
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    Ok(ValidatedCreateCourse {
        category_id: input.category_id,
        code: code.to_owned(),
        title: title.to_owned(),
        summary,
        status: CourseStatus::Draft,
        start_at: input.start_at,
        end_at: input.end_at,
    })
}

/// Payload JSON của event outbox `course.created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CourseCreatedPayload {
    /// Khóa học vừa tạo.
    pub course_id: CourseId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Mã khóa học.
    pub code: String,
    /// Tiêu đề khóa học.
    pub title: String,
}

/// Event outbox typed cho `course.created`.
#[derive(Debug, Clone)]
pub struct CourseCreatedEvent {
    /// Mã event toàn cục (UNIQUE trong `roodle_outbox.event_id`).
    pub event_id: Uuid,
    /// Loại event đã chuẩn hóa.
    pub event_type: &'static str,
    /// Loại aggregate.
    pub aggregate_type: &'static str,
    /// ID aggregate (khóa học).
    pub aggregate_id: CourseId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Thời điểm phát sinh event (từ `RequestContext`).
    pub occurred_at: DateTime<Utc>,
    /// Payload typed.
    pub payload: CourseCreatedPayload,
}

impl CourseCreatedEvent {
    /// Loại event cố định cho `course.created`.
    pub const EVENT_TYPE: &'static str = "course.created";
    /// Loại aggregate cố định.
    pub const AGGREGATE_TYPE: &'static str = "course";

    /// Tạo event mới với `event_id` sinh mới.
    pub fn new(
        org_id: OrgId,
        course_id: CourseId,
        occurred_at: DateTime<Utc>,
        code: String,
        title: String,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            event_type: Self::EVENT_TYPE,
            aggregate_type: Self::AGGREGATE_TYPE,
            aggregate_id: course_id,
            org_id,
            occurred_at,
            payload: CourseCreatedPayload {
                course_id,
                org_id,
                code,
                title,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn base_input() -> CreateCourseInput {
        CreateCourseInput {
            category_id: CategoryId::new(7),
            code: "CS101".to_string(),
            title: "  Introduction to Computer Science  ".to_string(),
            summary: Some("   ".to_string()),
            start_at: None,
            end_at: None,
        }
    }

    #[test]
    fn validate_ok_trims_and_defaults_draft() {
        let valid = validate_create_course(&base_input()).unwrap();
        assert_eq!(valid.code, "CS101");
        assert_eq!(valid.title, "Introduction to Computer Science");
        assert_eq!(valid.summary, None);
        assert_eq!(valid.status, CourseStatus::Draft);
        assert_eq!(valid.category_id, CategoryId::new(7));
    }

    #[test]
    fn validate_rejects_bad_code() {
        for bad in [
            "",
            "-abc",
            "has space",
            "a/b",
            "A12345678901234567890123456789012345678901234567890123456789012345",
        ] {
            let mut input = base_input();
            input.code = bad.to_string();
            assert!(
                validate_create_course(&input).is_err(),
                "code must be rejected: {bad:?}"
            );
        }
        for good in ["A", "course-1", "CS.101_v2", "a".repeat(64).as_str()] {
            let mut input = base_input();
            input.code = good.to_string();
            assert!(
                validate_create_course(&input).is_ok(),
                "code must be valid: {good:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_empty_title_and_bad_dates_and_category() {
        let mut input = base_input();
        input.title = "   ".to_string();
        assert!(matches!(
            validate_create_course(&input),
            Err(DomainError::InvalidValue { field: "title", .. })
        ));

        let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut input = base_input();
        input.start_at = Some(at);
        input.end_at = Some(at);
        assert!(matches!(
            validate_create_course(&input),
            Err(DomainError::InvalidValue {
                field: "end_at",
                ..
            })
        ));

        let mut input = base_input();
        input.category_id = CategoryId::new(0);
        assert!(matches!(
            validate_create_course(&input),
            Err(DomainError::InvalidValue {
                field: "category_id",
                ..
            })
        ));
    }

    #[test]
    fn validate_accepts_ordered_dates_and_keeps_summary() {
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
        let mut input = base_input();
        input.start_at = Some(start);
        input.end_at = Some(end);
        input.summary = Some("  summary  ".to_string());
        let valid = validate_create_course(&input).unwrap();
        assert_eq!(valid.start_at, Some(start));
        assert_eq!(valid.end_at, Some(end));
        assert_eq!(valid.summary.as_deref(), Some("summary"));
    }
}

// ===========================================================================
// Catalog: category, course update/publish/archive, section, cursor page
// (roadmap `course-category-service-api`, P3 order 28)
// ===========================================================================

use roodle_core::i18n::{tr, tr_fmt, Lang};
use std::fmt;
use std::str::FromStr;

/// Định danh section trong khóa học (`roodle_course_section.id`).
///
/// `roodle-core` chưa có newtype này (chỉ có `CategoryId`/`CourseId`); khai
/// báo ở miền course theo đúng quy tắc không truyền `i64` trần qua domain.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct SectionId(i64);

impl SectionId {
    /// Tạo ID không kiểm tra (dữ liệu nội bộ đã hợp lệ).
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Tạo ID có kiểm tra `raw > 0`.
    pub fn try_new(raw: i64) -> Result<Self, DomainError> {
        if raw > 0 {
            Ok(Self(raw))
        } else {
            Err(DomainError::invalid_value("SectionId", raw.to_string()))
        }
    }

    /// Giá trị thô.
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl From<i64> for SectionId {
    fn from(raw: i64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for SectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for SectionId {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let raw: i64 = value
            .trim()
            .parse()
            .map_err(|_| DomainError::invalid_value("SectionId", value))?;
        Self::try_new(raw)
    }
}

/// Một trang cursor (keyset theo `id` tăng dần) cho REST `/api/v1`.
///
/// Không dùng `offset` để tránh nhảy dòng khi dữ liệu chèn/xóa giữa hai lần
/// lấy trang; `next_cursor` là `id` của bản ghi cuối trang hiện tại (client
/// truyền lại qua query `?cursor=`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorPage<T> {
    /// Các bản ghi của trang hiện tại.
    pub items: Vec<T>,
    /// Cursor cho trang kế tiếp; `None` nếu hết dữ liệu.
    pub next_cursor: Option<i64>,
    /// Số bản ghi tối đa mỗi trang đã áp dụng.
    pub limit: u32,
}

impl<T> CursorPage<T> {
    /// Dựng trang từ danh sách đã lấy (tối đa `limit + 1` dòng để biết còn
    /// trang sau hay không).
    pub fn from_rows(mut rows: Vec<T>, limit: u32, id_of: impl Fn(&T) -> i64) -> Self {
        let has_more = rows.len() > limit as usize;
        if has_more {
            rows.truncate(limit as usize);
        }
        let next_cursor = if has_more {
            rows.last().map(&id_of)
        } else {
            None
        };
        Self {
            items: rows,
            next_cursor,
            limit,
        }
    }
}

/// Kẹp `limit` cursor về `1..=MAX_LIMIT` (mặc định `DEFAULT_LIMIT`).
pub fn clamp_cursor_limit(limit: Option<u32>) -> u32 {
    use roodle_core::{DEFAULT_LIMIT, MAX_LIMIT};
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// Bản ghi danh mục khóa học (`roodle_category`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRecord {
    /// `roodle_category.id`.
    pub id: CategoryId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Danh mục cha (None = cấp gốc).
    pub parent_id: Option<CategoryId>,
    /// Tên hiển thị.
    pub name: String,
    /// Slug duy nhất trong cùng cha.
    pub slug: String,
    /// Thứ tự hiển thị.
    pub position: i32,
    /// Hiển thị cho người dùng.
    pub visible: bool,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo danh mục.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateCategoryInput {
    /// Danh mục cha (None = cấp gốc).
    pub parent_id: Option<CategoryId>,
    /// Tên danh mục.
    pub name: String,
    /// Slug (`^[a-z0-9][a-z0-9_-]{0,63}$`).
    pub slug: String,
    /// Thứ tự (mặc định 0).
    pub position: Option<i32>,
    /// Hiển thị (mặc định true).
    pub visible: Option<bool>,
}

/// Input tạo danh mục đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedCreateCategory {
    /// Danh mục cha.
    pub parent_id: Option<CategoryId>,
    /// Tên đã trim.
    pub name: String,
    /// Slug đã chuẩn hóa chữ thường.
    pub slug: String,
    /// Thứ tự.
    pub position: i32,
    /// Hiển thị.
    pub visible: bool,
}

/// Input sửa danh mục (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateCategoryInput {
    /// Tên mới.
    pub name: Option<String>,
    /// Slug mới.
    pub slug: Option<String>,
    /// Thứ tự mới.
    pub position: Option<i32>,
    /// Hiển thị mới.
    pub visible: Option<bool>,
}

/// Input sửa danh mục đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedUpdateCategory {
    /// Tên mới (nếu có).
    pub name: Option<String>,
    /// Slug mới (nếu có).
    pub slug: Option<String>,
    /// Thứ tự mới (nếu có).
    pub position: Option<i32>,
    /// Hiển thị mới (nếu có).
    pub visible: Option<bool>,
}

fn valid_slug(slug: &str) -> bool {
    let mut chars = slug.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    let mut total = 1usize;
    for ch in chars {
        total += 1;
        if total > 64 || !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
        {
            return false;
        }
    }
    true
}

fn validate_optional_position(position: Option<i32>) -> Result<Option<i32>, DomainError> {
    match position {
        Some(value) if value < 0 => Err(DomainError::invalid_value("position", value.to_string())),
        other => Ok(other),
    }
}

/// Validate thuần input tạo danh mục.
pub fn validate_create_category(
    input: &CreateCategoryInput,
) -> Result<ValidatedCreateCategory, DomainError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(DomainError::invalid_value(
            "name",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    if let Some(parent) = input.parent_id {
        if parent.get() <= 0 {
            return Err(DomainError::invalid_value("parent_id", parent.to_string()));
        }
    }
    let slug = input.slug.trim().to_ascii_lowercase();
    if !valid_slug(&slug) {
        return Err(DomainError::invalid_value("slug", input.slug.clone()));
    }
    let position = validate_optional_position(input.position)?.unwrap_or(0);
    Ok(ValidatedCreateCategory {
        parent_id: input.parent_id,
        name: name.to_owned(),
        slug,
        position,
        visible: input.visible.unwrap_or(true),
    })
}

/// Validate thuần input sửa danh mục.
pub fn validate_update_category(
    input: &UpdateCategoryInput,
) -> Result<ValidatedUpdateCategory, DomainError> {
    let name = match input.name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(DomainError::invalid_value(
                    "name",
                    tr(Lang::En, "common.must_not_be_empty"),
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    let slug = match input.slug.as_deref() {
        Some(raw) => {
            let normalized = raw.trim().to_ascii_lowercase();
            if !valid_slug(&normalized) {
                return Err(DomainError::invalid_value("slug", raw));
            }
            Some(normalized)
        }
        None => None,
    };
    let position = validate_optional_position(input.position)?;
    Ok(ValidatedUpdateCategory {
        name,
        slug,
        position,
        visible: input.visible,
    })
}

/// Bản ghi khóa học (`roodle_course`) trả cho service/route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CourseRecord {
    /// `roodle_course.id`.
    pub id: CourseId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Danh mục chứa khóa học.
    pub category_id: CategoryId,
    /// Mã khóa học duy nhất trong org.
    pub code: String,
    /// Tiêu đề.
    pub title: String,
    /// Mô tả ngắn.
    pub summary: Option<String>,
    /// Trạng thái hiện tại.
    pub status: CourseStatus,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
    /// Người tạo.
    pub created_by: Option<UserId>,
    /// Người cập nhật gần nhất.
    pub updated_by: Option<UserId>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
    /// Phiên bản cho optimistic lock (tăng 1 mỗi lần ghi).
    pub version: i32,
}

/// Input sửa khóa học (trường `None` giữ nguyên).
///
/// `summary`, `start_at`, `end_at` dùng `Option<Option<T>>`: `None` giữ
/// nguyên, `Some(None)` xóa giá trị, `Some(Some(v))` đặt giá trị mới.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateCourseInput {
    /// Đổi danh mục.
    pub category_id: Option<CategoryId>,
    /// Tiêu đề mới.
    pub title: Option<String>,
    /// Mô tả mới.
    pub summary: Option<Option<String>>,
    /// Bắt đầu mới.
    pub start_at: Option<Option<DateTime<Utc>>>,
    /// Kết thúc mới.
    pub end_at: Option<Option<DateTime<Utc>>>,
}

/// Bản vá khóa học đã validate (sẵn sàng ghi DB).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedCourseUpdate {
    /// Danh mục mới (nếu đổi).
    pub category_id: Option<CategoryId>,
    /// Tiêu đề mới (nếu đổi).
    pub title: Option<String>,
    /// Mô tả mới (None giữ nguyên, Some(None) xóa).
    pub summary: Option<Option<String>>,
    /// Bắt đầu mới.
    pub start_at: Option<Option<DateTime<Utc>>>,
    /// Kết thúc mới.
    pub end_at: Option<Option<DateTime<Utc>>>,
}

/// Validate thuần bản vá khóa học dựa trên ngày hiện tại của khóa.
///
/// Kiểm tra kết quả sau khi gộp: `end_at` (nếu cả hai có) phải sau `start_at`.
pub fn validate_update_course(
    current_start_at: Option<DateTime<Utc>>,
    current_end_at: Option<DateTime<Utc>>,
    input: &UpdateCourseInput,
) -> Result<ValidatedCourseUpdate, DomainError> {
    if let Some(category_id) = input.category_id {
        if category_id.get() <= 0 {
            return Err(DomainError::invalid_value(
                "category_id",
                category_id.to_string(),
            ));
        }
    }
    let title = match input.title.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(DomainError::invalid_value(
                    "title",
                    tr(Lang::En, "common.must_not_be_empty"),
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    let summary = input.summary.as_ref().map(|value| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let start_at = input.start_at;
    let end_at = input.end_at;
    let merged_start = match start_at {
        Some(value) => value,
        None => current_start_at,
    };
    let merged_end = match end_at {
        Some(value) => value,
        None => current_end_at,
    };
    if let (Some(start), Some(end)) = (merged_start, merged_end) {
        if end <= start {
            return Err(DomainError::invalid_value(
                "end_at",
                tr(Lang::En, "course.must_be_after_start_at"),
            ));
        }
    }
    Ok(ValidatedCourseUpdate {
        category_id: input.category_id,
        title,
        summary,
        start_at,
        end_at,
    })
}

/// Kiểm tra chuyển trạng thái khóa học hợp lệ.
///
/// Cho phép: `draft -> published`, `draft -> archived`, `published -> archived`.
/// Các chuyển khác (kể cả sửa khóa đã archive) bị từ chối bằng
/// `DomainError::RuleViolation`.
pub fn ensure_course_transition(
    current: CourseStatus,
    next: CourseStatus,
) -> Result<(), DomainError> {
    let allowed = matches!(
        (current, next),
        (CourseStatus::Draft, CourseStatus::Published)
            | (CourseStatus::Draft, CourseStatus::Archived)
            | (CourseStatus::Published, CourseStatus::Archived)
    );
    if allowed {
        Ok(())
    } else {
        Err(DomainError::rule_violation(
            "course.status",
            tr_fmt(
                Lang::En,
                "course.cannot_transition_arg0_arg1",
                &[
                    ("arg0", (current.as_str()).to_string()),
                    ("arg1", (next.as_str()).to_string()),
                ],
            ),
        ))
    }
}

/// Khóa học đã archive không được sửa nội dung.
pub fn ensure_course_editable(current: CourseStatus) -> Result<(), DomainError> {
    if current == CourseStatus::Archived {
        Err(DomainError::rule_violation(
            "course.status",
            tr(Lang::En, "common.course_is_archived_and_cannot_be_edited"),
        ))
    } else {
        Ok(())
    }
}

/// Bộ lọc danh sách khóa học (cursor keyset theo `id`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CourseListFilter {
    /// Lọc theo danh mục.
    pub category_id: Option<CategoryId>,
    /// Lọc theo trạng thái.
    pub status: Option<CourseStatus>,
    /// Cursor: chỉ lấy bản ghi có `id > cursor`.
    pub cursor: Option<i64>,
    /// Số bản ghi mỗi trang (kẹp `1..=MAX_LIMIT`).
    pub limit: Option<u32>,
}

/// Bản ghi section khóa học (`roodle_course_section`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionRecord {
    /// `roodle_course_section.id`.
    pub id: SectionId,
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Khóa học chứa section.
    pub course_id: CourseId,
    /// Tiêu đề section.
    pub title: String,
    /// Thứ tự trong khóa học.
    pub position: i32,
    /// Hiển thị cho học viên.
    pub visible: bool,
    /// Bắt đầu (tùy chọn).
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc (tùy chọn).
    pub end_at: Option<DateTime<Utc>>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Input tạo section (position mặc định = max + 1 trong khóa học).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSectionInput {
    /// Tiêu đề.
    pub title: String,
    /// Thứ tự tường minh (tùy chọn).
    pub position: Option<i32>,
    /// Hiển thị (mặc định true).
    pub visible: Option<bool>,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
}

/// Input tạo section đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedCreateSection {
    /// Tiêu đề đã trim.
    pub title: String,
    /// Thứ tự tường minh (None = lấy max+1 khi ghi DB).
    pub position: Option<i32>,
    /// Hiển thị.
    pub visible: bool,
    /// Bắt đầu.
    pub start_at: Option<DateTime<Utc>>,
    /// Kết thúc.
    pub end_at: Option<DateTime<Utc>>,
}

/// Input sửa section (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateSectionInput {
    /// Tiêu đề mới.
    pub title: Option<String>,
    /// Thứ tự mới.
    pub position: Option<i32>,
    /// Hiển thị mới.
    pub visible: Option<bool>,
    /// Bắt đầu mới (`Some(None)` xóa).
    pub start_at: Option<Option<DateTime<Utc>>>,
    /// Kết thúc mới (`Some(None)` xóa).
    pub end_at: Option<Option<DateTime<Utc>>>,
}

/// Bản vá section đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedUpdateSection {
    /// Tiêu đề mới.
    pub title: Option<String>,
    /// Thứ tự mới.
    pub position: Option<i32>,
    /// Hiển thị mới.
    pub visible: Option<bool>,
    /// Bắt đầu mới.
    pub start_at: Option<Option<DateTime<Utc>>>,
    /// Kết thúc mới.
    pub end_at: Option<Option<DateTime<Utc>>>,
}

/// Validate thuần input tạo section (kể cả ngày bắt đầu/kết thúc).
pub fn validate_create_section(
    input: &CreateSectionInput,
) -> Result<ValidatedCreateSection, DomainError> {
    let title = input.title.trim();
    if title.is_empty() {
        return Err(DomainError::invalid_value(
            "title",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    validate_optional_position(input.position)?;
    validate_date_pair(input.start_at, input.end_at, "end_at")?;
    Ok(ValidatedCreateSection {
        title: title.to_owned(),
        position: input.position,
        visible: input.visible.unwrap_or(true),
        start_at: input.start_at,
        end_at: input.end_at,
    })
}

/// Validate thuần bản vá section dựa trên ngày hiện tại của section.
pub fn validate_update_section(
    current_start_at: Option<DateTime<Utc>>,
    current_end_at: Option<DateTime<Utc>>,
    input: &UpdateSectionInput,
) -> Result<ValidatedUpdateSection, DomainError> {
    let title = match input.title.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(DomainError::invalid_value(
                    "title",
                    tr(Lang::En, "common.must_not_be_empty"),
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    validate_optional_position(input.position)?;
    let merged_start = match input.start_at {
        Some(value) => value,
        None => current_start_at,
    };
    let merged_end = match input.end_at {
        Some(value) => value,
        None => current_end_at,
    };
    validate_date_pair(merged_start, merged_end, "end_at")?;
    Ok(ValidatedUpdateSection {
        title,
        position: input.position,
        visible: input.visible,
        start_at: input.start_at,
        end_at: input.end_at,
    })
}

fn validate_date_pair(
    start_at: Option<DateTime<Utc>>,
    end_at: Option<DateTime<Utc>>,
    field: &'static str,
) -> Result<(), DomainError> {
    if let (Some(start), Some(end)) = (start_at, end_at) {
        if end <= start {
            return Err(DomainError::invalid_value(
                field,
                tr(Lang::En, "course.must_be_after_start_at"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    #[test]
    fn validate_category_rules() {
        let ok = validate_create_category(&CreateCategoryInput {
            parent_id: None,
            name: "  Science  ".to_string(),
            slug: "  Khoa-Hoc_1 ".to_string(),
            position: Some(2),
            visible: None,
        })
        .unwrap();
        assert_eq!(ok.name, "Science");
        assert_eq!(ok.slug, "khoa-hoc_1");
        assert_eq!(ok.position, 2);
        assert!(ok.visible);

        let bad_slug = validate_create_category(&CreateCategoryInput {
            parent_id: None,
            name: "A".to_string(),
            slug: "Bad Slug".to_string(),
            position: None,
            visible: None,
        });
        assert!(matches!(
            bad_slug,
            Err(DomainError::InvalidValue { field: "slug", .. })
        ));

        let bad_pos = validate_update_category(&UpdateCategoryInput {
            position: Some(-1),
            ..Default::default()
        });
        assert!(matches!(
            bad_pos,
            Err(DomainError::InvalidValue {
                field: "position",
                ..
            })
        ));
    }

    #[test]
    fn validate_course_update_merges_dates() {
        let start = at(2026, 1, 1);
        let end = at(2026, 6, 1);
        // Không đổi thì hợp lệ.
        let ok =
            validate_update_course(Some(start), Some(end), &UpdateCourseInput::default()).unwrap();
        assert!(ok.start_at.is_none() && ok.end_at.is_none());
        // Đổi end_at trước start hiện tại -> lỗi.
        let bad = validate_update_course(
            Some(start),
            Some(end),
            &UpdateCourseInput {
                end_at: Some(Some(at(2026, 1, 1))),
                ..Default::default()
            },
        );
        assert!(matches!(
            bad,
            Err(DomainError::InvalidValue {
                field: "end_at",
                ..
            })
        ));
        // Xóa end_at -> hợp lệ.
        let clear = validate_update_course(
            Some(start),
            Some(end),
            &UpdateCourseInput {
                end_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(clear.end_at, Some(None));
    }

    #[test]
    fn transitions_and_editability() {
        use CourseStatus::{Archived, Draft, Published};
        assert!(ensure_course_transition(Draft, Published).is_ok());
        assert!(ensure_course_transition(Draft, Archived).is_ok());
        assert!(ensure_course_transition(Published, Archived).is_ok());
        assert!(ensure_course_transition(Published, Draft).is_err());
        assert!(ensure_course_transition(Archived, Published).is_err());
        assert!(ensure_course_transition(Draft, Draft).is_err());
        assert!(ensure_course_editable(Published).is_ok());
        assert!(ensure_course_editable(Archived).is_err());
    }

    #[test]
    fn validate_section_dates_and_order() {
        let ok = validate_create_section(&CreateSectionInput {
            title: "  Week 1 ".to_string(),
            position: Some(0),
            visible: None,
            start_at: Some(at(2026, 2, 1)),
            end_at: Some(at(2026, 2, 8)),
        })
        .unwrap();
        assert_eq!(ok.title, "Week 1");
        assert!(ok.visible);
        assert_eq!(ok.position, Some(0));

        let bad = validate_create_section(&CreateSectionInput {
            title: "Week 2".to_string(),
            position: None,
            visible: None,
            start_at: Some(at(2026, 2, 8)),
            end_at: Some(at(2026, 2, 8)),
        });
        assert!(matches!(
            bad,
            Err(DomainError::InvalidValue {
                field: "end_at",
                ..
            })
        ));

        let bad_update = validate_update_section(
            Some(at(2026, 2, 1)),
            Some(at(2026, 2, 8)),
            &UpdateSectionInput {
                start_at: Some(Some(at(2026, 3, 1))),
                ..Default::default()
            },
        );
        assert!(bad_update.is_err());

        let bad_pos = validate_create_section(&CreateSectionInput {
            title: "x".to_string(),
            position: Some(-3),
            visible: None,
            start_at: None,
            end_at: None,
        });
        assert!(bad_pos.is_err());
    }

    #[test]
    fn cursor_page_marks_next_cursor() {
        let rows: Vec<(i64, &str)> = vec![(1, "a"), (2, "b"), (3, "c")];
        let page = CursorPage::from_rows(rows.clone(), 2, |row| row.0);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.next_cursor, Some(2));
        assert_eq!(page.limit, 2);

        let page = CursorPage::from_rows(rows, 3, |row| row.0);
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.next_cursor, None);
        assert_eq!(clamp_cursor_limit(None), roodle_core::DEFAULT_LIMIT);
        assert_eq!(clamp_cursor_limit(Some(0)), 1);
        assert_eq!(clamp_cursor_limit(Some(9999)), roodle_core::MAX_LIMIT);
    }

    #[test]
    fn section_id_round_trip() {
        let id: SectionId = "42".parse().unwrap();
        assert_eq!(id.get(), 42);
        assert!("0".parse::<SectionId>().is_err());
        assert!("abc".parse::<SectionId>().is_err());
    }
}
