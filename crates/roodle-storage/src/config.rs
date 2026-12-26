//! Cấu hình upload, trạng thái scan virus và helper MIME.
//!
//! Domain thuần (không DB/I/O) để test nhanh và dùng chung ở service/route.

use roodle_core::i18n::{tr, Lang};
use roodle_core::{AppError, DomainError};

/// Trạng thái quét virus của `roodle_file.scan_status`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    /// Chờ quét.
    Pending,
    /// Sạch.
    Clean,
    /// Nhiễm virus.
    Infected,
    /// Quét lỗi.
    Failed,
    /// Bỏ qua quét (không cấu hình scanner).
    Skipped,
}

impl ScanStatus {
    /// Mã ổn định trong DB/JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Clean => "clean",
            Self::Infected => "infected",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    /// Parse mã; sai trả `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "pending" => Ok(Self::Pending),
            "clean" => Ok(Self::Clean),
            "infected" => Ok(Self::Infected),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            other => Err(DomainError::invalid_value("scan_status", other)),
        }
    }

    /// File được phép tải xuống (đã sạch hoặc bỏ quét có chủ đích).
    pub const fn allows_download(self) -> bool {
        matches!(self, Self::Clean | Self::Skipped)
    }
}

/// Giới hạn upload theo cấu hình (`storage_dir` do `LocalBlobStore` giữ).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadConfig {
    /// Kích thước tối đa (byte) của một file upload.
    pub max_upload_bytes: u64,
    /// Danh sách MIME cho phép: `type/subtype`, `type/*` hoặc `*/*`.
    pub allowed_mime: Vec<String>,
}

impl UploadConfig {
    /// Tạo cấu hình với giới hạn byte và allowlist MIME.
    pub fn new(
        max_upload_bytes: u64,
        allowed_mime: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            max_upload_bytes,
            allowed_mime: allowed_mime
                .into_iter()
                .map(|value| value.into().trim().to_ascii_lowercase())
                .collect(),
        }
    }

    /// Mặc định lab: 25 MiB, các loại tài liệu/ảnh/zip thường dùng.
    pub fn default_lab() -> Self {
        Self {
            max_upload_bytes: 25 * 1024 * 1024,
            allowed_mime: [
                "text/plain",
                "text/html",
                "text/markdown",
                "text/csv",
                "application/json",
                "application/pdf",
                "application/zip",
                "application/octet-stream",
                "image/png",
                "image/jpeg",
                "image/gif",
                "image/webp",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        }
    }

    /// Kiểm tra cấu hình hợp lệ (giới hạn > 0, MIME pattern đúng dạng).
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.max_upload_bytes == 0 {
            return Err(DomainError::invalid_value("upload.max_bytes", "0"));
        }
        if self.allowed_mime.is_empty() {
            return Err(DomainError::invalid_value(
                "upload.allowed_mime",
                tr(Lang::En, "common.empty"),
            ));
        }
        for entry in &self.allowed_mime {
            if entry == "*/*" {
                continue;
            }
            let Some((major, minor)) = entry.split_once('/') else {
                return Err(DomainError::invalid_value("upload.allowed_mime", entry));
            };
            let major_ok = !major.is_empty()
                && major
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '*'));
            let minor_ok = minor == "*"
                || (!minor.is_empty()
                    && minor
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')));
            if !major_ok || !minor_ok || major == "*" && minor != "*" {
                return Err(DomainError::invalid_value("upload.allowed_mime", entry));
            }
        }
        Ok(())
    }

    /// MIME đã chuẩn hóa có nằm trong allowlist không.
    pub fn mime_allowed(&self, mime: &str) -> bool {
        let mime = mime.trim().to_ascii_lowercase();
        let Some((major, _)) = mime.split_once('/') else {
            return false;
        };
        self.allowed_mime
            .iter()
            .any(|pattern| pattern == "*/*" || pattern == &mime || pattern == &format!("{major}/*"))
    }
}

/// Chuẩn hóa và validate cú pháp MIME `type/subtype` (chữ thường).
pub fn normalize_mime(raw: &str) -> Result<String, AppError> {
    let mime = raw.trim().to_ascii_lowercase();
    let Some((major, minor)) = mime.split_once('/') else {
        return Err(AppError::UnsupportedMediaType);
    };
    let ok_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
    };
    if !ok_part(major) || !ok_part(minor) {
        return Err(AppError::UnsupportedMediaType);
    }
    Ok(mime)
}

/// Nhận diện MIME từ magic bytes; chỉ trả loại chữ ký mạnh (không đoán text).
pub fn sniff_mime(prefix: &[u8]) -> Option<&'static str> {
    if prefix.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if prefix.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if prefix.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if prefix.starts_with(b"GIF87a") || prefix.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if prefix.starts_with(&[b'P', b'K', 0x03, 0x04]) {
        return Some("application/zip");
    }
    None
}

/// Làm sạch tên tệp gốc để hiển thị: bỏ đường dẫn, ký tự điều khiển, giới hạn 255.
///
/// Không bao giờ dùng tên này làm đường dẫn vật lý.
pub fn sanitize_original_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c == '.' || c == ' ');
    let cleaned: String = base.chars().filter(|c| !c.is_control()).take(255).collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "upload".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_config_and_sniff() {
        let config = UploadConfig::new(1024, ["text/plain", "image/*"]);
        config.validate().unwrap();
        assert!(config.mime_allowed("TEXT/PLAIN"));
        assert!(config.mime_allowed("image/png"));
        assert!(!config.mime_allowed("application/pdf"));

        assert_eq!(sniff_mime(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(
            sniff_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Some("image/png")
        );
        assert_eq!(sniff_mime(b"hello world"), None);

        assert!(normalize_mime("text/plain").is_ok());
        assert!(normalize_mime("nope").is_err());
        assert!(normalize_mime("bad type/plain").is_err());
    }

    #[test]
    fn original_name_strips_path_components() {
        assert_eq!(sanitize_original_name("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_original_name("C:\\Windows\\secret.txt"),
            "secret.txt"
        );
        assert_eq!(sanitize_original_name("   "), "upload");
        assert_eq!(sanitize_original_name(".."), "upload");
        assert_eq!(sanitize_original_name("bai\tgiang.pdf"), "baigiang.pdf");
    }

    #[test]
    fn scan_status_allows_download_only_when_clean_or_skipped() {
        assert!(ScanStatus::Clean.allows_download());
        assert!(ScanStatus::Skipped.allows_download());
        assert!(!ScanStatus::Pending.allows_download());
        assert!(!ScanStatus::Infected.allows_download());
        assert!(!ScanStatus::Failed.allows_download());
        for status in [
            ScanStatus::Pending,
            ScanStatus::Clean,
            ScanStatus::Infected,
            ScanStatus::Failed,
            ScanStatus::Skipped,
        ] {
            assert_eq!(ScanStatus::parse(status.as_str()).unwrap(), status);
        }
    }
}
