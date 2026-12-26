//! Activity registry và service cho `roodle_activity` + bảng con nội dung cơ bản.
//!
//! Bước roadmap `activity-registry` (P3, order 30). Phạm vi:
//! - [`ActivityKind`] là newtype chuỗi hợp lệ (`^[a-z][a-z0-9_]{0,63}$`) với
//!   hằng built-in `page`, `url`, `folder`, `book`. Không dùng enum đóng để
//!   thêm loại mới chỉ cần đăng ký handler (compile-time, D5), không sửa
//!   `match` trong core.
//! - [`ActivityRegistry`] ánh xạ kind → handler. [`ActivityRegistry::with_builtins`]
//!   đăng ký 4 handler ghi bảng con `roodle_page`, `roodle_url`, `roodle_folder`,
//!   `roodle_book` (+ `roodle_book_chapter`). Không có plugin `.so`/libloading.
//! - [`ActivityService`] tạo/đọc/sửa/move/xóa mềm activity, kiểm quyền course
//!   qua RBAC (`content.read`/`content.manage`, scope site/category/course),
//!   org isolation 404, optimistic lock `version` 409, course archived 422.
//! - Dữ liệu loại riêng nằm ở bảng con có cột thật + CHECK/FK; không EAV,
//!   không nhồi payload vào JSONB chung.

#![allow(clippy::explicit_auto_deref)]

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    ActivityId, ActivityStatus, AppError, Capability, Clock, CourseId, DomainError, InfraError,
    OrgId, RequestContext, SystemClock,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Row};

use crate::model::{clamp_cursor_limit, ensure_course_editable, CursorPage};

/// Hằng kind built-in của core.
pub const BUILTIN_KINDS: [&str; 4] = [
    ActivityKind::PAGE,
    ActivityKind::URL,
    ActivityKind::FOLDER,
    ActivityKind::BOOK,
];

/// Định danh loại hoạt động (`roodle_activity.kind`).
///
/// Không phải enum đóng: mọi kind khớp regex DB đều parse được; service tra
/// [`ActivityRegistry`] để lấy handler. Thêm loại mới = đăng ký handler mới.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActivityKind(String);

impl ActivityKind {
    /// Kind trang nội dung.
    pub const PAGE: &'static str = "page";
    /// Kind liên kết ngoài.
    pub const URL: &'static str = "url";
    /// Kind thư mục.
    pub const FOLDER: &'static str = "folder";
    /// Kind sách nhiều chương.
    pub const BOOK: &'static str = "book";

    /// Parse kind theo đúng CHECK `^[a-z][a-z0-9_]{0,63}$`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        let trimmed = value.trim();
        let mut chars = trimmed.chars();
        match chars.next() {
            Some(first) if first.is_ascii_lowercase() => {}
            _ => return Err(DomainError::invalid_value("kind", value)),
        }
        let mut len = 1usize;
        for ch in chars {
            len += 1;
            if len > 64 || !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_') {
                return Err(DomainError::invalid_value("kind", value));
            }
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Kind `page`.
    pub fn page() -> Self {
        Self(Self::PAGE.to_owned())
    }

    /// Kind `url`.
    pub fn url() -> Self {
        Self(Self::URL.to_owned())
    }

    /// Kind `folder`.
    pub fn folder() -> Self {
        Self(Self::FOLDER.to_owned())
    }

    /// Kind `book`.
    pub fn book() -> Self {
        Self(Self::BOOK.to_owned())
    }

    /// Mã kind ổn định trong DB/JSON.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActivityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ActivityKind {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Cách ghi nhận hoàn thành activity (`roodle_activity.completion_mode`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompletionMode {
    /// Không theo dõi.
    None,
    /// Học viên tự đánh dấu.
    Manual,
    /// Tự động khi xem/xong nội dung.
    Automatic,
    /// Đạt điều kiện (ví dụ điểm pass).
    Pass,
}

impl CompletionMode {
    /// Mã ổn định.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Manual => "manual",
            Self::Automatic => "automatic",
            Self::Pass => "pass",
        }
    }

    /// Parse mã; giá trị lạ là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "none" => Ok(Self::None),
            "manual" => Ok(Self::Manual),
            "automatic" => Ok(Self::Automatic),
            "pass" => Ok(Self::Pass),
            other => Err(DomainError::invalid_value("completion_mode", other)),
        }
    }
}

impl fmt::Display for CompletionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Định dạng nội dung trang (`roodle_page.format`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageFormat {
    /// HTML.
    Html,
    /// Markdown.
    Markdown,
    /// Văn bản thuần.
    Text,
}

impl PageFormat {
    /// Mã ổn định.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Markdown => "markdown",
            Self::Text => "text",
        }
    }

    /// Parse mã.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "html" => Ok(Self::Html),
            "markdown" => Ok(Self::Markdown),
            "text" => Ok(Self::Text),
            other => Err(DomainError::invalid_value("page.format", other)),
        }
    }
}

/// Cách hiển thị page/url (`display`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    /// Cùng trang.
    Open,
    /// Cửa sổ bật lên.
    Popup,
    /// Nhúng.
    Embed,
}

impl DisplayMode {
    /// Mã ổn định.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Popup => "popup",
            Self::Embed => "embed",
        }
    }

    /// Parse mã.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "open" => Ok(Self::Open),
            "popup" => Ok(Self::Popup),
            "embed" => Ok(Self::Embed),
            other => Err(DomainError::invalid_value("display", other)),
        }
    }
}

/// Kiểu đánh số chương sách (`roodle_book.numbering`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookNumbering {
    /// Không đánh số.
    None,
    /// 1, 2, 3.
    Numbers,
    /// Dấu đầu dòng.
    Bullets,
}

impl BookNumbering {
    /// Mã ổn định.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Numbers => "numbers",
            Self::Bullets => "bullets",
        }
    }

    /// Parse mã.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "none" => Ok(Self::None),
            "numbers" => Ok(Self::Numbers),
            "bullets" => Ok(Self::Bullets),
            other => Err(DomainError::invalid_value("book.numbering", other)),
        }
    }
}

/// Input nội dung page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageContentInput {
    /// Nội dung (không rỗng).
    pub content: String,
    /// Định dạng nội dung.
    pub format: PageFormat,
    /// Cách hiển thị.
    pub display: DisplayMode,
}

/// Input nội dung url.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlContentInput {
    /// URL http/https, không khoảng trắng.
    pub url: String,
    /// Cách hiển thị.
    pub display: DisplayMode,
}

/// Input nội dung folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderContentInput {
    /// Mô tả ngắn, tùy chọn.
    pub intro: Option<String>,
    /// Mở rộng mặc định hay không.
    pub show_expanded: bool,
}

/// Input một chương sách.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookChapterInput {
    /// Tiêu đề chương (không rỗng).
    pub title: String,
    /// Nội dung chương (không rỗng).
    pub content: String,
}

/// Input nội dung book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookContentInput {
    /// Mô tả đầu sách, tùy chọn.
    pub intro: Option<String>,
    /// Kiểu đánh số chương.
    pub numbering: BookNumbering,
    /// Hiển thị tên chương tùy chỉnh.
    pub custom_titles: bool,
    /// Danh sách chương (tối thiểu 1).
    pub chapters: Vec<BookChapterInput>,
}

/// Input nội dung riêng theo loại khi tạo/sửa activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityContentInput {
    /// Nội dung `page`.
    Page(PageContentInput),
    /// Nội dung `url`.
    Url(UrlContentInput),
    /// Nội dung `folder`.
    Folder(FolderContentInput),
    /// Nội dung `book`.
    Book(BookContentInput),
    /// Nội dung của kind mở rộng (handler compile-time tự validate/ghi).
    Custom {
        /// Kind đã đăng ký handler.
        kind: String,
        /// Dữ liệu opaque của handler mở rộng.
        data: serde_json::Value,
    },
}

impl ActivityContentInput {
    /// Kind tương ứng của nội dung này.
    pub fn kind(&self) -> &str {
        match self {
            Self::Page(_) => ActivityKind::PAGE,
            Self::Url(_) => ActivityKind::URL,
            Self::Folder(_) => ActivityKind::FOLDER,
            Self::Book(_) => ActivityKind::BOOK,
            Self::Custom { kind, .. } => kind.as_str(),
        }
    }
}

/// Nội dung đã validate (sẵn sàng ghi bảng con).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidatedContent {
    /// Page đã chuẩn hóa.
    Page {
        /// Nội dung đã trim.
        content: String,
        /// Định dạng.
        format: PageFormat,
        /// Hiển thị.
        display: DisplayMode,
    },
    /// URL đã kiểm.
    Url {
        /// URL đã trim.
        url: String,
        /// Hiển thị.
        display: DisplayMode,
    },
    /// Folder đã chuẩn hóa.
    Folder {
        /// Intro đã trim (`None` nếu rỗng).
        intro: Option<String>,
        /// Mở rộng mặc định.
        show_expanded: bool,
    },
    /// Book đã chuẩn hóa.
    Book {
        /// Intro đã trim.
        intro: Option<String>,
        /// Kiểu đánh số.
        numbering: BookNumbering,
        /// Tên chương tùy chỉnh.
        custom_titles: bool,
        /// Chương đã chuẩn hóa.
        chapters: Vec<ValidatedBookChapter>,
    },
    /// Nội dung kind mở rộng đã validate bởi handler của nó.
    Custom {
        /// Kind.
        kind: String,
        /// Dữ liệu đã validate.
        data: serde_json::Value,
    },
}

/// Chương sách đã chuẩn hóa.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedBookChapter {
    /// Tiêu đề.
    pub title: String,
    /// Nội dung.
    pub content: String,
}

/// Bản ghi page (`roodle_page`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageContentRecord {
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Nội dung.
    pub content: String,
    /// Định dạng.
    pub format: PageFormat,
    /// Hiển thị.
    pub display: DisplayMode,
    /// Lần sửa nội dung.
    pub revision: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Bản ghi url (`roodle_url`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlContentRecord {
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// URL.
    pub url: String,
    /// Hiển thị.
    pub display: DisplayMode,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Bản ghi folder (`roodle_folder`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderContentRecord {
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Mô tả.
    pub intro: Option<String>,
    /// Mở rộng mặc định.
    pub show_expanded: bool,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Chương sách (`roodle_book_chapter`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookChapterRecord {
    /// `roodle_book_chapter.id`.
    pub id: i64,
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Tiêu đề.
    pub title: String,
    /// Nội dung.
    pub content: String,
    /// Thứ tự.
    pub position: i32,
}

/// Bản ghi book (`roodle_book` + chương).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookContentRecord {
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Mô tả.
    pub intro: Option<String>,
    /// Kiểu đánh số.
    pub numbering: BookNumbering,
    /// Tên chương tùy chỉnh.
    pub custom_titles: bool,
    /// Danh sách chương theo `position`.
    pub chapters: Vec<BookChapterRecord>,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Nội dung trả kèm activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "content_kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ActivityContent {
    /// Page.
    Page(PageContentRecord),
    /// Url.
    Url(UrlContentRecord),
    /// Folder.
    Folder(FolderContentRecord),
    /// Book.
    Book(BookContentRecord),
    /// Nội dung của handler mở rộng (compile-time extension).
    Custom {
        /// Kind đã đăng ký.
        kind: String,
        /// Dữ liệu opaque do handler mở rộng trả về.
        data: serde_json::Value,
    },
}

/// Bản ghi activity (`roodle_activity`) trả cho service/route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRecord {
    /// `roodle_activity.id`.
    pub id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Section chứa (nếu có).
    pub section_id: Option<SectionRef>,
    /// Loại hoạt động.
    pub kind: ActivityKind,
    /// Tiêu đề.
    pub title: String,
    /// Hiển thị cho học viên.
    pub visible: bool,
    /// Thứ tự trong khóa học.
    pub position: i32,
    /// Chế độ hoàn thành.
    pub completion_mode: CompletionMode,
    /// Điều kiện khả dụng (JSON object).
    pub availability: serde_json::Value,
    /// Trạng thái.
    pub status: ActivityStatus,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
    /// Xóa mềm lúc.
    pub deleted_at: Option<DateTime<Utc>>,
    /// Phiên bản optimistic lock.
    pub version: i32,
}

/// Section id trong activity (dùng newtype của miền course).
pub use crate::model::SectionId as SectionRef;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Activity kèm nội dung riêng theo loại.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDetail {
    /// Bản ghi base.
    pub activity: ActivityRecord,
    /// Nội dung riêng (từ bảng con).
    pub content: ActivityContent,
}

/// Input tạo activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateActivityInput {
    /// Section chứa (None = chưa xếp section).
    pub section_id: Option<SectionRef>,
    /// Kind (built-in hoặc kind mở rộng đã đăng ký).
    pub kind: ActivityKind,
    /// Tiêu đề (không rỗng).
    pub title: String,
    /// Hiển thị (mặc định true).
    pub visible: Option<bool>,
    /// Thứ tự (None = max + 1 trong khóa học).
    pub position: Option<i32>,
    /// Chế độ hoàn thành (mặc định none).
    pub completion_mode: CompletionMode,
    /// Điều kiện khả dụng (object, mặc định `{}`).
    pub availability: serde_json::Value,
    /// Nội dung riêng theo loại.
    pub content: ActivityContentInput,
}

/// Input tạo activity đã validate phần chung.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedCreateActivity {
    /// Section.
    pub section_id: Option<SectionRef>,
    /// Kind.
    pub kind: ActivityKind,
    /// Tiêu đề đã trim.
    pub title: String,
    /// Hiển thị.
    pub visible: bool,
    /// Thứ tự tường minh.
    pub position: Option<i32>,
    /// Chế độ hoàn thành.
    pub completion_mode: CompletionMode,
    /// Availability object.
    pub availability: serde_json::Value,
}

/// Input sửa activity (trường `None` giữ nguyên).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateActivityInput {
    /// Tiêu đề mới.
    pub title: Option<String>,
    /// Hiển thị mới.
    pub visible: Option<bool>,
    /// Thứ tự mới.
    pub position: Option<i32>,
    /// Section mới: `None` giữ nguyên, `Some(None)` bỏ khỏi section,
    /// `Some(Some(id))` chuyển section.
    pub section_id: Option<Option<SectionRef>>,
    /// Chế độ hoàn thành mới.
    pub completion_mode: Option<CompletionMode>,
    /// Availability mới.
    pub availability: Option<serde_json::Value>,
    /// Nội dung riêng mới.
    pub content: Option<ActivityContentInput>,
}

/// Input move activity sang section/vị trí mới.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MoveActivityInput {
    /// Section đích (`None` = bỏ khỏi mọi section).
    pub section_id: Option<SectionRef>,
    /// Vị trí đích (`None` = cuối danh sách trong khóa học).
    pub position: Option<i32>,
}

/// Bộ lọc danh sách activity của khóa học.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityListFilter {
    /// Lọc theo section (None = tất cả).
    pub section_id: Option<SectionRef>,
    /// Lọc theo kind.
    pub kind: Option<ActivityKind>,
    /// Cursor keyset `id > cursor`.
    pub cursor: Option<i64>,
    /// Số dòng mỗi trang.
    pub limit: Option<u32>,
}

fn validate_availability(value: &serde_json::Value) -> Result<serde_json::Value, DomainError> {
    if !value.is_object() {
        return Err(DomainError::invalid_value(
            "availability",
            tr(Lang::En, "common.must_be_a_json_object"),
        ));
    }
    Ok(value.clone())
}

fn validate_optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Validate thuần phần chung của activity (không DB).
pub fn validate_create_activity(
    input: &CreateActivityInput,
) -> Result<ValidatedCreateActivity, DomainError> {
    if let Some(section) = input.section_id {
        if section.get() <= 0 {
            return Err(DomainError::invalid_value(
                "section_id",
                section.to_string(),
            ));
        }
    }
    let title = input.title.trim();
    if title.is_empty() {
        return Err(DomainError::invalid_value(
            "title",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    if let Some(position) = input.position {
        if position < 0 {
            return Err(DomainError::invalid_value("position", position.to_string()));
        }
    }
    if input.content.kind() != input.kind.as_str() {
        return Err(DomainError::invalid_value(
            "content",
            tr_fmt(
                Lang::En,
                "common.content_arg0_does_not_match_kind_arg1",
                &[
                    ("arg0", (input.content.kind()).to_string()),
                    ("arg1", (input.kind).to_string()),
                ],
            ),
        ));
    }
    Ok(ValidatedCreateActivity {
        section_id: input.section_id,
        kind: input.kind.clone(),
        title: title.to_owned(),
        visible: input.visible.unwrap_or(true),
        position: input.position,
        completion_mode: input.completion_mode,
        availability: validate_availability(&input.availability)?,
    })
}

type ActivityUpdatePatch = (Option<String>, Option<i32>, Option<serde_json::Value>);

/// Validate bản vá activity dựa trên giá trị hiện tại (không DB).
pub fn validate_update_activity(
    input: &UpdateActivityInput,
) -> Result<ActivityUpdatePatch, DomainError> {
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
    if let Some(position) = input.position {
        if position < 0 {
            return Err(DomainError::invalid_value("position", position.to_string()));
        }
    }
    if let Some(Some(section)) = input.section_id {
        if section.get() <= 0 {
            return Err(DomainError::invalid_value(
                "section_id",
                section.to_string(),
            ));
        }
    }
    let availability = match &input.availability {
        Some(value) => Some(validate_availability(value)?),
        None => None,
    };
    Ok((title, input.position, availability))
}

/// Validate nội dung page.
pub fn validate_page_content(input: &PageContentInput) -> Result<ValidatedContent, DomainError> {
    let content = input.content.trim();
    if content.is_empty() {
        return Err(DomainError::invalid_value(
            "page.content",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    Ok(ValidatedContent::Page {
        content: content.to_owned(),
        format: input.format,
        display: input.display,
    })
}

/// URL hợp lệ: bắt đầu `http://` hoặc `https://`, không khoảng trắng.
pub fn valid_http_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty() && !rest.chars().any(char::is_whitespace)
}

/// Validate nội dung url.
pub fn validate_url_content(input: &UrlContentInput) -> Result<ValidatedContent, DomainError> {
    let url = input.url.trim();
    if !valid_http_url(url) {
        return Err(DomainError::invalid_value("url.url", input.url.clone()));
    }
    Ok(ValidatedContent::Url {
        url: url.to_owned(),
        display: input.display,
    })
}

/// Validate nội dung folder.
pub fn validate_folder_content(
    input: &FolderContentInput,
) -> Result<ValidatedContent, DomainError> {
    Ok(ValidatedContent::Folder {
        intro: validate_optional_text(input.intro.as_deref()),
        show_expanded: input.show_expanded,
    })
}

/// Validate nội dung book (tối thiểu 1 chương, tiêu đề/nội dung không rỗng).
pub fn validate_book_content(input: &BookContentInput) -> Result<ValidatedContent, DomainError> {
    if input.chapters.is_empty() {
        return Err(DomainError::invalid_value(
            "book.chapters",
            tr(Lang::En, "common.must_have_at_least_1_chapter"),
        ));
    }
    let mut chapters = Vec::with_capacity(input.chapters.len());
    for (idx, chapter) in input.chapters.iter().enumerate() {
        let title = chapter.title.trim();
        if title.is_empty() {
            return Err(DomainError::invalid_value(
                "book.chapter.title",
                tr_fmt(
                    Lang::En,
                    "common.chapter_idx_is_empty",
                    &[("idx", (idx).to_string())],
                ),
            ));
        }
        let content = chapter.content.trim();
        if content.is_empty() {
            return Err(DomainError::invalid_value(
                "book.chapter.content",
                tr_fmt(
                    Lang::En,
                    "common.chapter_idx_is_empty",
                    &[("idx", (idx).to_string())],
                ),
            ));
        }
        chapters.push(ValidatedBookChapter {
            title: title.to_owned(),
            content: content.to_owned(),
        });
    }
    Ok(ValidatedContent::Book {
        intro: validate_optional_text(input.intro.as_deref()),
        numbering: input.numbering,
        custom_titles: input.custom_titles,
        chapters,
    })
}

/// Future trả về của handler (boxed để dyn-dispatch, compile-time extension).
pub type HandlerFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AppError>> + Send + 'a>>;

/// Handler của một loại activity (port compile-time, không plugin động).
///
/// `insert`/`update`/`load` làm việc trên bảng con của loại đó trong
/// transaction do [`ActivityService`] sở hữu.
pub trait ActivityKindHandler: Send + Sync {
    /// Mã kind mà handler này phụ trách.
    fn kind(&self) -> &'static str;

    /// Validate nội dung theo kind.
    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError>;

    /// Ghi dòng con khi tạo activity trong transaction.
    fn insert<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()>;

    /// Cập nhật dòng con khi sửa nội dung.
    fn update<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()>;

    /// Đọc dòng con của activity.
    fn load<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent>;
}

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

fn page_from_row(row: &sqlx::postgres::PgRow) -> Result<PageContentRecord, AppError> {
    Ok(PageContentRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        content: row.get("content"),
        format: PageFormat::parse(&row.get::<String, _>("format")).map_err(AppError::from)?,
        display: DisplayMode::parse(&row.get::<String, _>("display")).map_err(AppError::from)?,
        revision: row.get("revision"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn url_from_row(row: &sqlx::postgres::PgRow) -> Result<UrlContentRecord, AppError> {
    Ok(UrlContentRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        url: row.get("url"),
        display: DisplayMode::parse(&row.get::<String, _>("display")).map_err(AppError::from)?,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn folder_from_row(row: &sqlx::postgres::PgRow) -> FolderContentRecord {
    FolderContentRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        intro: row.get("intro"),
        show_expanded: row.get("show_expanded"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

async fn load_book(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<BookContentRecord, AppError> {
    let row = sqlx::query(
        "select activity_id, org_id, intro, numbering, custom_titles, created_at, updated_at \
         from roodle_book where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_book", error))?
    .ok_or_else(|| {
        AppError::internal(tr(Lang::En, "course.missing_roodle_book_row_for_activity"))
    })?;
    let chapters = sqlx::query(
        "select id, book_activity_id as activity_id, org_id, title, content, position \
         from roodle_book_chapter where org_id = $1 and book_activity_id = $2 \
         order by position asc, id asc",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("list roodle_book_chapter", error))?;
    let chapters = chapters
        .iter()
        .map(|row| BookChapterRecord {
            id: row.get("id"),
            activity_id: ActivityId::new(row.get("activity_id")),
            org_id: OrgId::new(row.get("org_id")),
            title: row.get("title"),
            content: row.get("content"),
            position: row.get("position"),
        })
        .collect();
    Ok(BookContentRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        intro: row.get("intro"),
        numbering: BookNumbering::parse(&row.get::<String, _>("numbering"))
            .map_err(AppError::from)?,
        custom_titles: row.get("custom_titles"),
        chapters,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Handler built-in `page` (bảng `roodle_page`).
pub struct PageHandler;
impl ActivityKindHandler for PageHandler {
    fn kind(&self) -> &'static str {
        ActivityKind::PAGE
    }
    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError> {
        match content {
            ActivityContentInput::Page(input) => validate_page_content(input),
            other => Err(DomainError::invalid_value(
                "content",
                other.kind().to_owned(),
            )),
        }
    }
    fn insert<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Page {
                content,
                format,
                display,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_page"),
                )));
            };
            sqlx::query(
                "insert into roodle_page (activity_id, org_id, content, format, display) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(activity_id.get())
            .bind(org_id.get())
            .bind(content)
            .bind(format.as_str())
            .bind(display.as_str())
            .execute(conn)
            .await
            .map_err(|error| map_db_error("insert roodle_page", error))?;
            Ok(())
        })
    }
    fn update<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Page {
                content,
                format,
                display,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_page"),
                )));
            };
            let affected = sqlx::query(
                "update roodle_page set content = $3, format = $4, display = $5, \
                    revision = revision + 1 \
                 where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .bind(content)
            .bind(format.as_str())
            .bind(display.as_str())
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("update roodle_page", error))?
            .rows_affected();
            if affected == 0 {
                return Err(AppError::NotFound);
            }
            Ok(())
        })
    }
    fn load<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent> {
        Box::pin(async move {
            let row = sqlx::query(
                "select activity_id, org_id, content, format, display, revision, \
                    created_at, updated_at \
                 from roodle_page where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| map_db_error("find roodle_page", error))?
            .ok_or_else(|| {
                AppError::internal(tr(Lang::En, "course.missing_roodle_page_row_for_activity"))
            })?;
            Ok(ActivityContent::Page(page_from_row(&row)?))
        })
    }
}

/// Handler built-in `url` (bảng `roodle_url`).
pub struct UrlHandler;
impl ActivityKindHandler for UrlHandler {
    fn kind(&self) -> &'static str {
        ActivityKind::URL
    }
    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError> {
        match content {
            ActivityContentInput::Url(input) => validate_url_content(input),
            other => Err(DomainError::invalid_value(
                "content",
                other.kind().to_owned(),
            )),
        }
    }
    fn insert<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Url { url, display } = content else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_url"),
                )));
            };
            sqlx::query(
                "insert into roodle_url (activity_id, org_id, url, display) \
                 values ($1, $2, $3, $4)",
            )
            .bind(activity_id.get())
            .bind(org_id.get())
            .bind(url)
            .bind(display.as_str())
            .execute(conn)
            .await
            .map_err(|error| map_db_error("insert roodle_url", error))?;
            Ok(())
        })
    }
    fn update<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Url { url, display } = content else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_url"),
                )));
            };
            let affected = sqlx::query(
                "update roodle_url set url = $3, display = $4 \
                 where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .bind(url)
            .bind(display.as_str())
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("update roodle_url", error))?
            .rows_affected();
            if affected == 0 {
                return Err(AppError::NotFound);
            }
            Ok(())
        })
    }
    fn load<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent> {
        Box::pin(async move {
            let row = sqlx::query(
                "select activity_id, org_id, url, display, created_at, updated_at \
                 from roodle_url where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| map_db_error("find roodle_url", error))?
            .ok_or_else(|| {
                AppError::internal(tr(Lang::En, "course.missing_roodle_url_row_for_activity"))
            })?;
            Ok(ActivityContent::Url(url_from_row(&row)?))
        })
    }
}

/// Handler built-in `folder` (bảng `roodle_folder`).
pub struct FolderHandler;
impl ActivityKindHandler for FolderHandler {
    fn kind(&self) -> &'static str {
        ActivityKind::FOLDER
    }
    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError> {
        match content {
            ActivityContentInput::Folder(input) => validate_folder_content(input),
            other => Err(DomainError::invalid_value(
                "content",
                other.kind().to_owned(),
            )),
        }
    }
    fn insert<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Folder {
                intro,
                show_expanded,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_folder"),
                )));
            };
            sqlx::query(
                "insert into roodle_folder (activity_id, org_id, intro, show_expanded) \
                 values ($1, $2, $3, $4)",
            )
            .bind(activity_id.get())
            .bind(org_id.get())
            .bind(intro.as_deref())
            .bind(show_expanded)
            .execute(conn)
            .await
            .map_err(|error| map_db_error("insert roodle_folder", error))?;
            Ok(())
        })
    }
    fn update<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Folder {
                intro,
                show_expanded,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_folder"),
                )));
            };
            let affected = sqlx::query(
                "update roodle_folder set intro = $3, show_expanded = $4 \
                 where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .bind(intro.as_deref())
            .bind(show_expanded)
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("update roodle_folder", error))?
            .rows_affected();
            if affected == 0 {
                return Err(AppError::NotFound);
            }
            Ok(())
        })
    }
    fn load<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent> {
        Box::pin(async move {
            let row = sqlx::query(
                "select activity_id, org_id, intro, show_expanded, created_at, updated_at \
                 from roodle_folder where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| map_db_error("find roodle_folder", error))?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "course.missing_roodle_folder_row_for_activity",
                ))
            })?;
            Ok(ActivityContent::Folder(folder_from_row(&row)))
        })
    }
}

/// Handler built-in `book` (bảng `roodle_book` + `roodle_book_chapter`).
pub struct BookHandler;

impl BookHandler {
    async fn replace_chapters(
        conn: &mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        chapters: &[ValidatedBookChapter],
    ) -> Result<(), AppError> {
        sqlx::query("delete from roodle_book_chapter where org_id = $1 and book_activity_id = $2")
            .bind(org_id.get())
            .bind(activity_id.get())
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("delete roodle_book_chapter", error))?;
        for (idx, chapter) in chapters.iter().enumerate() {
            sqlx::query(
                "insert into roodle_book_chapter \
                    (org_id, book_activity_id, title, content, position) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .bind(&chapter.title)
            .bind(&chapter.content)
            .bind(idx as i32)
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("insert roodle_book_chapter", error))?;
        }
        Ok(())
    }
}

impl ActivityKindHandler for BookHandler {
    fn kind(&self) -> &'static str {
        ActivityKind::BOOK
    }
    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError> {
        match content {
            ActivityContentInput::Book(input) => validate_book_content(input),
            other => Err(DomainError::invalid_value(
                "content",
                other.kind().to_owned(),
            )),
        }
    }
    fn insert<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Book {
                intro,
                numbering,
                custom_titles,
                chapters,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_book"),
                )));
            };
            sqlx::query(
                "insert into roodle_book \
                    (activity_id, org_id, intro, numbering, custom_titles) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(activity_id.get())
            .bind(org_id.get())
            .bind(intro.as_deref())
            .bind(numbering.as_str())
            .bind(custom_titles)
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("insert roodle_book", error))?;
            Self::replace_chapters(&mut *conn, org_id, activity_id, chapters).await
        })
    }
    fn update<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
        content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            let ValidatedContent::Book {
                intro,
                numbering,
                custom_titles,
                chapters,
            } = content
            else {
                return Err(AppError::from(DomainError::invalid_value(
                    "content",
                    tr(Lang::En, "course.not_a_book"),
                )));
            };
            let affected = sqlx::query(
                "update roodle_book set intro = $3, numbering = $4, custom_titles = $5 \
                 where org_id = $1 and activity_id = $2",
            )
            .bind(org_id.get())
            .bind(activity_id.get())
            .bind(intro.as_deref())
            .bind(numbering.as_str())
            .bind(custom_titles)
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("update roodle_book", error))?
            .rows_affected();
            if affected == 0 {
                return Err(AppError::NotFound);
            }
            Self::replace_chapters(&mut *conn, org_id, activity_id, chapters).await
        })
    }
    fn load<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent> {
        Box::pin(async move {
            let book = load_book(&mut *conn, org_id, activity_id).await?;
            Ok(ActivityContent::Book(book))
        })
    }
}

/// Registry handler của activity kind (compile-time, không plugin động).
#[derive(Clone)]
pub struct ActivityRegistry {
    handlers: Arc<HashMap<String, Arc<dyn ActivityKindHandler>>>,
}

impl Default for ActivityRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl ActivityRegistry {
    /// Registry rỗng.
    pub fn empty() -> Self {
        Self {
            handlers: Arc::new(HashMap::new()),
        }
    }

    /// Registry với 4 handler built-in: page, url, folder, book.
    pub fn with_builtins() -> Self {
        let mut registry = Self::empty();
        registry.register(Arc::new(PageHandler));
        registry.register(Arc::new(UrlHandler));
        registry.register(Arc::new(FolderHandler));
        registry.register(Arc::new(BookHandler));
        registry
    }

    /// Đăng ký (hoặc thay thế) handler cho kind của nó. Trả `self` để chain.
    pub fn register(&mut self, handler: Arc<dyn ActivityKindHandler>) -> &mut Self {
        let mut map = (*self.handlers).clone();
        map.insert(handler.kind().to_owned(), handler);
        self.handlers = Arc::new(map);
        self
    }

    /// Lấy handler theo kind.
    pub fn handler(&self, kind: &str) -> Option<Arc<dyn ActivityKindHandler>> {
        self.handlers.get(kind).cloned()
    }

    /// Kind đã đăng ký.
    pub fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.handlers.keys().cloned().collect();
        kinds.sort();
        kinds
    }

    /// Có hỗ trợ kind hay không.
    pub fn supports(&self, kind: &str) -> bool {
        self.handlers.contains_key(kind)
    }
}

const ACTIVITY_COLUMNS: &str = "id, org_id, course_id, section_id, kind, title, visible, \
    \"position\", completion_mode, availability, status, created_at, updated_at, \
    deleted_at, version";

fn activity_from_row(row: &sqlx::postgres::PgRow) -> Result<ActivityRecord, AppError> {
    let kind = ActivityKind::parse(&row.get::<String, _>("kind")).map_err(AppError::from)?;
    let completion_mode =
        CompletionMode::parse(&row.get::<String, _>("completion_mode")).map_err(AppError::from)?;
    let status = ActivityStatus::parse(&row.get::<String, _>("status")).map_err(AppError::from)?;
    Ok(ActivityRecord {
        id: ActivityId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        section_id: row.get::<Option<i64>, _>("section_id").map(SectionRef::new),
        kind,
        title: row.get("title"),
        visible: row.get("visible"),
        position: row.get("position"),
        completion_mode,
        availability: row.get("availability"),
        status,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        deleted_at: row.get("deleted_at"),
        version: row.get("version"),
    })
}

async fn find_activity_row(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: ActivityId,
) -> Result<Option<ActivityRecord>, AppError> {
    let sql = format!(
        "select {ACTIVITY_COLUMNS} from roodle_activity \
         where org_id = $1 and id = $2 and deleted_at is null"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_activity", error))?;
    row.as_ref().map(activity_from_row).transpose()
}

/// Lỗi DB nội bộ của service activity (chi tiết chỉ để log).
fn err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

struct ActivityServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    registry: ActivityRegistry,
}

/// Service activity: registry + CRUD + move + xóa mềm, authorize trong service.
#[derive(Clone)]
pub struct ActivityService {
    inner: Arc<ActivityServiceInner>,
}

impl ActivityService {
    /// Service với đồng hồ hệ thống và registry built-in.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock_and_registry(
            pool,
            Arc::new(SystemClock),
            ActivityRegistry::with_builtins(),
        )
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self::with_clock_and_registry(pool, clock, ActivityRegistry::with_builtins())
    }

    /// Service với registry tùy chọn (compile-time extension đăng ký kind mới).
    pub fn with_registry(pool: PgPool, registry: ActivityRegistry) -> Self {
        Self::with_clock_and_registry(pool, Arc::new(SystemClock), registry)
    }

    /// Service đầy đủ tham số.
    pub fn with_clock_and_registry(
        pool: PgPool,
        clock: Arc<dyn Clock>,
        registry: ActivityRegistry,
    ) -> Self {
        Self {
            inner: Arc::new(ActivityServiceInner {
                pool,
                clock,
                registry,
            }),
        }
    }

    /// Registry đang dùng.
    pub fn registry(&self) -> &ActivityRegistry {
        &self.inner.registry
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
            .map_err(|error| err("activity.authorize.acquire", error))?;
        let category_id: Option<i64> = sqlx::query_scalar(
            "select category_id from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| err("activity.authorize.course", error))?;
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
        .map_err(|error| err("activity.authorize.grants", error))?;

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

    async fn resolve_activity_course(
        &self,
        conn: &mut PgConnection,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<ActivityRecord, AppError> {
        find_activity_row(&mut *conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Tạo activity + dòng con theo kind trong cùng transaction.
    pub async fn create_activity(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        input: CreateActivityInput,
    ) -> Result<ActivityDetail, AppError> {
        self.authorize_course(ctx, Capability::ContentManage, course_id)
            .await?;
        let valid = validate_create_activity(&input).map_err(AppError::from)?;
        let handler = self
            .inner
            .registry
            .handler(valid.kind.as_str())
            .ok_or_else(|| {
                AppError::from(DomainError::invalid_value(
                    "kind",
                    tr_fmt(
                        Lang::En,
                        "course.no_handler_registered_for_arg0",
                        &[("arg0", (valid.kind).to_string())],
                    ),
                ))
            })?;
        let content = handler.validate(&input.content).map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| err("begin create_activity", error))?;
        let course_status: Option<String> = sqlx::query_scalar(
            "select status::text from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| err("create_activity.course", error))?;
        let Some(course_status) = course_status else {
            return Err(AppError::NotFound);
        };
        ensure_course_editable(
            roodle_core::CourseStatus::parse(&course_status).map_err(AppError::from)?,
        )
        .map_err(AppError::from)?;

        if let Some(section_id) = valid.section_id {
            let exists: Option<i64> = sqlx::query_scalar(
                "select id from roodle_course_section \
                 where org_id = $1 and course_id = $2 and id = $3",
            )
            .bind(ctx.org_id.get())
            .bind(course_id.get())
            .bind(section_id.get())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| err("create_activity.section", error))?;
            if exists.is_none() {
                return Err(AppError::NotFound);
            }
        }

        let position = match valid.position {
            Some(value) => value,
            None => {
                let max_pos: Option<i32> = sqlx::query_scalar(
                    "select max(\"position\") from roodle_activity \
                     where org_id = $1 and course_id = $2 and deleted_at is null",
                )
                .bind(ctx.org_id.get())
                .bind(course_id.get())
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| err("create_activity.max_pos", error))?;
                max_pos.unwrap_or(-1) + 1
            }
        };

        let activity_id: i64 = sqlx::query_scalar(
            "insert into roodle_activity \
               (org_id, course_id, section_id, kind, title, visible, \"position\", \
                completion_mode, availability, status) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'draft') returning id",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .bind(valid.section_id.map(SectionRef::get))
        .bind(valid.kind.as_str())
        .bind(&valid.title)
        .bind(valid.visible)
        .bind(position)
        .bind(valid.completion_mode.as_str())
        .bind(&valid.availability)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("insert roodle_activity", error))?;
        let activity_id = ActivityId::new(activity_id);

        handler
            .insert(&mut *tx, ctx.org_id, activity_id, &content)
            .await?;

        let activity = find_activity_row(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "course.created_activity_could_not_be_read_back",
                ))
            })?;
        let loaded = handler.load(&mut *tx, ctx.org_id, activity_id).await?;
        tx.commit()
            .await
            .map_err(|error| err("commit create_activity", error))?;
        Ok(ActivityDetail {
            activity,
            content: loaded,
        })
    }

    /// Đọc activity kèm nội dung riêng theo kind.
    pub async fn get_activity(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<ActivityDetail, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.get.acquire", error))?;
        let activity = self
            .resolve_activity_course(&mut conn, ctx, activity_id)
            .await?;
        drop(conn);
        self.authorize_course(ctx, Capability::ContentRead, activity.course_id)
            .await?;
        let handler = self
            .inner
            .registry
            .handler(activity.kind.as_str())
            .ok_or_else(|| {
                AppError::from(DomainError::invalid_value(
                    "kind",
                    tr_fmt(
                        Lang::En,
                        "course.no_handler_registered_for_arg0",
                        &[("arg0", (activity.kind).to_string())],
                    ),
                ))
            })?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.get.content.acquire", error))?;
        let content = handler.load(&mut conn, ctx.org_id, activity_id).await?;
        Ok(ActivityDetail { activity, content })
    }

    /// Liệt kê activity của khóa học (keyset `id > cursor`, order `position, id`).
    pub async fn list_activities(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        filter: ActivityListFilter,
    ) -> Result<CursorPage<ActivityRecord>, AppError> {
        self.authorize_course(ctx, Capability::ContentRead, course_id)
            .await?;
        let limit = clamp_cursor_limit(filter.limit);
        let sql = format!(
            "select {ACTIVITY_COLUMNS} from roodle_activity \
             where org_id = $1 and course_id = $2 and deleted_at is null \
               and ($3::bigint is null or section_id = $3) \
               and ($4::text is null or kind = $4) \
               and ($5::bigint is null or id > $5) \
             order by \"position\" asc, id asc limit $6"
        );
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.list.acquire", error))?;
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(course_id.get())
            .bind(filter.section_id.map(SectionRef::get))
            .bind(filter.kind.as_ref().map(ActivityKind::as_str))
            .bind(filter.cursor)
            .bind(i64::from(limit) + 1)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("list roodle_activity", error))?;
        let records: Vec<ActivityRecord> = rows
            .iter()
            .map(activity_from_row)
            .collect::<Result<_, _>>()?;
        Ok(CursorPage::from_rows(records, limit, |row| row.id.get()))
    }

    /// Sửa activity có optimistic lock; `content` nếu có cập nhật bảng con.
    pub async fn update_activity(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        expected_version: i32,
        input: UpdateActivityInput,
    ) -> Result<ActivityDetail, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        let (title, position, availability) =
            validate_update_activity(&input).map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.update.acquire", error))?;
        let current = self
            .resolve_activity_course(&mut conn, ctx, activity_id)
            .await?;
        drop(conn);
        self.authorize_course(ctx, Capability::ContentManage, current.course_id)
            .await?;

        let handler = self
            .inner
            .registry
            .handler(current.kind.as_str())
            .ok_or_else(|| {
                AppError::from(DomainError::invalid_value(
                    "kind",
                    tr_fmt(
                        Lang::En,
                        "course.no_handler_registered_for_arg0",
                        &[("arg0", (current.kind).to_string())],
                    ),
                ))
            })?;
        let validated_content = match &input.content {
            Some(content) => {
                if content.kind() != current.kind.as_str() {
                    return Err(AppError::from(DomainError::invalid_value(
                        "content",
                        tr_fmt(
                            Lang::En,
                            "common.content_arg0_does_not_match_kind_arg1",
                            &[
                                ("arg0", (content.kind()).to_string()),
                                ("arg1", (current.kind).to_string()),
                            ],
                        ),
                    )));
                }
                Some(handler.validate(content).map_err(AppError::from)?)
            }
            None => None,
        };

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| err("begin update_activity", error))?;
        let course_status: String = sqlx::query_scalar(
            "select status::text from roodle_course where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(current.course_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| err("update_activity.course", error))?;
        ensure_course_editable(
            roodle_core::CourseStatus::parse(&course_status).map_err(AppError::from)?,
        )
        .map_err(AppError::from)?;

        if let Some(Some(section_id)) = input.section_id {
            let exists: Option<i64> = sqlx::query_scalar(
                "select id from roodle_course_section \
                 where org_id = $1 and course_id = $2 and id = $3",
            )
            .bind(ctx.org_id.get())
            .bind(current.course_id.get())
            .bind(section_id.get())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| err("update_activity.section", error))?;
            if exists.is_none() {
                return Err(AppError::NotFound);
            }
        }

        let (set_section, section_value) = match input.section_id {
            Some(value) => (true, value.map(SectionRef::get)),
            None => (false, None),
        };
        let (set_availability, availability_value) = match availability {
            Some(value) => (true, Some(value)),
            None => (false, None),
        };
        let completion_str = input.completion_mode.map(CompletionMode::as_str);
        let sql = format!(
            "update roodle_activity set \
               title = coalesce($4, title), \
               visible = coalesce($5, visible), \
               \"position\" = coalesce($6, \"position\"), \
               section_id = case when $7 then $8 else section_id end, \
               completion_mode = coalesce($9, completion_mode), \
               availability = case when $10 then $11 else availability end, \
               version = version + 1 \
             where org_id = $1 and id = $2 and version = $3 and deleted_at is null \
             returning {ACTIVITY_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(activity_id.get())
            .bind(expected_version)
            .bind(title.as_deref())
            .bind(input.visible)
            .bind(position)
            .bind(set_section)
            .bind(section_value)
            .bind(completion_str)
            .bind(set_availability)
            .bind(availability_value)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_activity", error))?;
        let Some(row) = row else {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "common.version_conflict_expected_expected_version",
                &[("expected_version", (expected_version).to_string())],
            )));
        };
        let activity = activity_from_row(&row)?;

        if let Some(content) = &validated_content {
            handler
                .update(&mut *tx, ctx.org_id, activity_id, content)
                .await?;
        }
        let loaded = handler.load(&mut *tx, ctx.org_id, activity_id).await?;
        tx.commit()
            .await
            .map_err(|error| err("commit update_activity", error))?;
        Ok(ActivityDetail {
            activity,
            content: loaded,
        })
    }

    /// Move activity sang section/vị trí mới có optimistic lock.
    pub async fn move_activity(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        expected_version: i32,
        input: MoveActivityInput,
    ) -> Result<ActivityRecord, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        if let Some(section) = input.section_id {
            if section.get() <= 0 {
                return Err(AppError::from(DomainError::invalid_value(
                    "section_id",
                    section.to_string(),
                )));
            }
        }
        if let Some(position) = input.position {
            if position < 0 {
                return Err(AppError::from(DomainError::invalid_value(
                    "position",
                    position.to_string(),
                )));
            }
        }
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.move.acquire", error))?;
        let current = self
            .resolve_activity_course(&mut conn, ctx, activity_id)
            .await?;
        drop(conn);
        self.authorize_course(ctx, Capability::ContentManage, current.course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| err("begin move_activity", error))?;
        if let Some(section_id) = input.section_id {
            let exists: Option<i64> = sqlx::query_scalar(
                "select id from roodle_course_section \
                 where org_id = $1 and course_id = $2 and id = $3",
            )
            .bind(ctx.org_id.get())
            .bind(current.course_id.get())
            .bind(section_id.get())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| err("move_activity.section", error))?;
            if exists.is_none() {
                return Err(AppError::NotFound);
            }
        }
        let position = match input.position {
            Some(value) => value,
            None => {
                let max_pos: Option<i32> = sqlx::query_scalar(
                    "select max(\"position\") from roodle_activity \
                     where org_id = $1 and course_id = $2 and deleted_at is null",
                )
                .bind(ctx.org_id.get())
                .bind(current.course_id.get())
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| err("move_activity.max_pos", error))?;
                max_pos.unwrap_or(-1) + 1
            }
        };
        let sql = format!(
            "update roodle_activity set section_id = $4, \"position\" = $5, \
                version = version + 1 \
             where org_id = $1 and id = $2 and version = $3 and deleted_at is null \
             returning {ACTIVITY_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(activity_id.get())
            .bind(expected_version)
            .bind(input.section_id.map(SectionRef::get))
            .bind(position)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("move roodle_activity", error))?;
        let Some(row) = row else {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "common.version_conflict_expected_expected_version",
                &[("expected_version", (expected_version).to_string())],
            )));
        };
        let record = activity_from_row(&row)?;
        tx.commit()
            .await
            .map_err(|error| err("commit move_activity", error))?;
        Ok(record)
    }

    /// Xóa mềm activity (`deleted_at`) có optimistic lock; dòng con giữ nguyên.
    pub async fn delete_activity(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        expected_version: i32,
    ) -> Result<ActivityRecord, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| err("activity.delete.acquire", error))?;
        let current = self
            .resolve_activity_course(&mut conn, ctx, activity_id)
            .await?;
        drop(conn);
        self.authorize_course(ctx, Capability::ContentManage, current.course_id)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| err("begin delete_activity", error))?;
        let course_status: String = sqlx::query_scalar(
            "select status::text from roodle_course where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(current.course_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| err("delete_activity.course", error))?;
        ensure_course_editable(
            roodle_core::CourseStatus::parse(&course_status).map_err(AppError::from)?,
        )
        .map_err(AppError::from)?;
        let sql = format!(
            "update roodle_activity set deleted_at = $4, version = version + 1 \
             where org_id = $1 and id = $2 and version = $3 and deleted_at is null \
             returning {ACTIVITY_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(activity_id.get())
            .bind(expected_version)
            .bind(self.now())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("delete roodle_activity", error))?;
        let Some(row) = row else {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "common.version_conflict_expected_expected_version",
                &[("expected_version", (expected_version).to_string())],
            )));
        };
        let record = activity_from_row(&row)?;
        tx.commit()
            .await
            .map_err(|error| err("commit delete_activity", error))?;
        Ok(record)
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn kind_parse_and_builtin_registry() {
        for kind in BUILTIN_KINDS {
            let parsed = ActivityKind::parse(kind).unwrap();
            assert_eq!(parsed.as_str(), kind);
        }
        assert!(ActivityKind::parse("Page").is_err());
        assert!(ActivityKind::parse("bad kind").is_err());
        assert!(ActivityKind::parse("1page").is_err());
        let registry = ActivityRegistry::with_builtins();
        assert_eq!(
            registry.kinds(),
            vec![
                "book".to_string(),
                "folder".to_string(),
                "page".to_string(),
                "url".to_string()
            ]
        );
        assert!(registry.supports("page"));
        assert!(!registry.supports("quiz"));
    }

    #[test]
    fn validation_of_content_variants() {
        assert!(validate_page_content(&PageContentInput {
            content: "  ".into(),
            format: PageFormat::Html,
            display: DisplayMode::Open,
        })
        .is_err());
        assert!(validate_url_content(&UrlContentInput {
            url: "ftp://x".into(),
            display: DisplayMode::Open,
        })
        .is_err());
        assert!(validate_url_content(&UrlContentInput {
            url: "https://example.test/a b".into(),
            display: DisplayMode::Open,
        })
        .is_err());
        assert!(validate_url_content(&UrlContentInput {
            url: "https://example.test/a".into(),
            display: DisplayMode::Popup,
        })
        .is_ok());
        assert!(validate_book_content(&BookContentInput {
            intro: None,
            numbering: BookNumbering::None,
            custom_titles: false,
            chapters: vec![],
        })
        .is_err());
        assert!(validate_folder_content(&FolderContentInput {
            intro: Some("  ".into()),
            show_expanded: true,
        })
        .is_ok());
    }

    #[test]
    fn create_activity_rejects_kind_mismatch_and_bad_availability() {
        let mut input = CreateActivityInput {
            section_id: None,
            kind: ActivityKind::page(),
            title: "Trang 1".into(),
            visible: None,
            position: None,
            completion_mode: CompletionMode::None,
            availability: serde_json::json!({"grade_min": 5}),
            content: ActivityContentInput::Url(UrlContentInput {
                url: "https://example.test".into(),
                display: DisplayMode::Open,
            }),
        };
        assert!(validate_create_activity(&input).is_err());
        input.content = ActivityContentInput::Page(PageContentInput {
            content: "noi dung".into(),
            format: PageFormat::Html,
            display: DisplayMode::Open,
        });
        input.availability = serde_json::json!([1, 2]);
        assert!(validate_create_activity(&input).is_err());
        input.availability = serde_json::json!({});
        assert!(validate_create_activity(&input).is_ok());
    }

    #[test]
    fn completion_mode_round_trip() {
        for (mode, code) in [
            (CompletionMode::None, "none"),
            (CompletionMode::Manual, "manual"),
            (CompletionMode::Automatic, "automatic"),
            (CompletionMode::Pass, "pass"),
        ] {
            assert_eq!(mode.as_str(), code);
            assert_eq!(CompletionMode::parse(code).unwrap(), mode);
        }
        assert!(CompletionMode::parse("bogus").is_err());
    }
}
