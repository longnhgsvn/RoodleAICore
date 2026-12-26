//! Domain thuần của miền nội dung: kiểu dữ liệu, validate, record.
//!
//! Không dùng hạ tầng (không DB, không web). Quy tắc phản chiếu CHECK trong
//! `migrations_core/0005_activity_content.sql` để lỗi trả về trước transaction.

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{ActivityId, DomainError, OrgId};
use serde::{Deserialize, Serialize};

/// Định dạng nội dung trang.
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
    /// Mã ổn định trong DB/JSON.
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

/// Cách hiển thị page/url.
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

/// Kiểu đánh số chương sách.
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

fn optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Input page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInput {
    /// Nội dung.
    pub content: String,
    /// Định dạng.
    pub format: PageFormat,
    /// Hiển thị.
    pub display: DisplayMode,
}

/// Page đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedPage {
    /// Nội dung đã trim.
    pub content: String,
    /// Định dạng.
    pub format: PageFormat,
    /// Hiển thị.
    pub display: DisplayMode,
}

/// Validate page.
pub fn validate_page(input: &PageInput) -> Result<ValidatedPage, DomainError> {
    let content = input.content.trim();
    if content.is_empty() {
        return Err(DomainError::invalid_value(
            "page.content",
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    Ok(ValidatedPage {
        content: content.to_owned(),
        format: input.format,
        display: input.display,
    })
}

/// Input url.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlInput {
    /// URL.
    pub url: String,
    /// Hiển thị.
    pub display: DisplayMode,
}

/// URL đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedUrl {
    /// URL đã trim.
    pub url: String,
    /// Hiển thị.
    pub display: DisplayMode,
}

/// Kiểm URL http/https không khoảng trắng.
pub fn valid_http_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty() && !rest.chars().any(char::is_whitespace)
}

/// Validate url.
pub fn validate_url(input: &UrlInput) -> Result<ValidatedUrl, DomainError> {
    let url = input.url.trim();
    if !valid_http_url(url) {
        return Err(DomainError::invalid_value("url.url", input.url.clone()));
    }
    Ok(ValidatedUrl {
        url: url.to_owned(),
        display: input.display,
    })
}

/// Input folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderInput {
    /// Mô tả.
    pub intro: Option<String>,
    /// Mở rộng mặc định.
    pub show_expanded: bool,
}

/// Folder đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedFolder {
    /// Mô tả đã trim.
    pub intro: Option<String>,
    /// Mở rộng mặc định.
    pub show_expanded: bool,
}

/// Validate folder.
pub fn validate_folder(input: &FolderInput) -> Result<ValidatedFolder, DomainError> {
    Ok(ValidatedFolder {
        intro: optional_text(input.intro.as_deref()),
        show_expanded: input.show_expanded,
    })
}

/// Input một chương.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookChapterInput {
    /// Tiêu đề.
    pub title: String,
    /// Nội dung.
    pub content: String,
}

/// Input book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookInput {
    /// Mô tả.
    pub intro: Option<String>,
    /// Đánh số.
    pub numbering: BookNumbering,
    /// Tên chương tùy chỉnh.
    pub custom_titles: bool,
    /// Danh sách chương.
    pub chapters: Vec<BookChapterInput>,
}

/// Chương đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedBookChapter {
    /// Tiêu đề.
    pub title: String,
    /// Nội dung.
    pub content: String,
}

/// Book đã validate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedBook {
    /// Mô tả.
    pub intro: Option<String>,
    /// Đánh số.
    pub numbering: BookNumbering,
    /// Tên chương tùy chỉnh.
    pub custom_titles: bool,
    /// Chương.
    pub chapters: Vec<ValidatedBookChapter>,
}

/// Validate book.
pub fn validate_book(input: &BookInput) -> Result<ValidatedBook, DomainError> {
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
    Ok(ValidatedBook {
        intro: optional_text(input.intro.as_deref()),
        numbering: input.numbering,
        custom_titles: input.custom_titles,
        chapters,
    })
}

/// Bản ghi page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRecord {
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
    /// Revision.
    pub revision: i32,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Bản ghi url.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlRecord {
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

/// Bản ghi folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderRecord {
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

/// Chương sách.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookChapterRecord {
    /// ID chương.
    pub id: i64,
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Tiêu đề.
    pub title: String,
    /// Nội dung.
    pub content: String,
    /// Vị trí.
    pub position: i32,
}

/// Bản ghi book + chương.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookRecord {
    /// Activity sở hữu.
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Mô tả.
    pub intro: Option<String>,
    /// Đánh số.
    pub numbering: BookNumbering,
    /// Tên chương tùy chỉnh.
    pub custom_titles: bool,
    /// Chương.
    pub chapters: Vec<BookChapterRecord>,
    /// Tạo lúc.
    pub created_at: DateTime<Utc>,
    /// Cập nhật lúc.
    pub updated_at: DateTime<Utc>,
}

/// Nội dung theo loại trả từ miền content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContentPayload {
    /// Page.
    Page(PageRecord),
    /// Url.
    Url(UrlRecord),
    /// Folder.
    Folder(FolderRecord),
    /// Book.
    Book(BookRecord),
}

/// Input cập nhật nội dung chi tiết theo loại.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateContentInput {
    /// Page.
    Page(PageInput),
    /// Url.
    Url(UrlInput),
    /// Folder.
    Folder(FolderInput),
    /// Book.
    Book(BookInput),
}

impl UpdateContentInput {
    /// Kind tương ứng.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Page(_) => "page",
            Self::Url(_) => "url",
            Self::Folder(_) => "folder",
            Self::Book(_) => "book",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_content_rules() {
        assert!(validate_page(&PageInput {
            content: "  ".into(),
            format: PageFormat::Html,
            display: DisplayMode::Open,
        })
        .is_err());
        assert!(validate_url(&UrlInput {
            url: "http://example.test/a b".into(),
            display: DisplayMode::Open,
        })
        .is_err());
        assert!(validate_url(&UrlInput {
            url: "http://example.test".into(),
            display: DisplayMode::Embed,
        })
        .is_ok());
        assert!(validate_book(&BookInput {
            intro: None,
            numbering: BookNumbering::Numbers,
            custom_titles: true,
            chapters: vec![],
        })
        .is_err());
        let book = validate_book(&BookInput {
            intro: Some("  mo ta ".into()),
            numbering: BookNumbering::Bullets,
            custom_titles: false,
            chapters: vec![BookChapterInput {
                title: " Chuong 1 ".into(),
                content: " Noi dung ".into(),
            }],
        })
        .unwrap();
        assert_eq!(book.intro.as_deref(), Some("mo ta"));
        assert_eq!(book.chapters[0].title, "Chuong 1");
    }
}
