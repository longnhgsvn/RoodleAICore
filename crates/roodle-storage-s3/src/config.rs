//! Cấu hình adapter S3 qua biến môi trường.
//!
//! Biến môi trường (không đặt credential vào repo/log):
//! - `ROODLE_STORAGE_S3_ENDPOINT` (bắt buộc, vd `https://s3.us-east-1.amazonaws.com`
//!   hoặc `http://127.0.0.1:9000` cho MinIO local)
//! - `ROODLE_STORAGE_S3_BUCKET` (bắt buộc)
//! - `ROODLE_STORAGE_S3_REGION` (mặc định `us-east-1`)
//! - `ROODLE_STORAGE_S3_ACCESS_KEY` (bắt buộc)
//! - `ROODLE_STORAGE_S3_SECRET_KEY` (bắt buộc)
//! - `ROODLE_STORAGE_S3_SESSION_TOKEN` (tùy chọn, STS)
//! - `ROODLE_STORAGE_S3_PREFIX` (tùy chọn, tiền tố khóa trong bucket)
//! - `ROODLE_STORAGE_S3_PATH_STYLE` (mặc định `true`; MinIO thường cần `true`)
//! - `ROODLE_STORAGE_S3_STAGE_DIR` (tùy chọn, thư mục tệp tạm khi upload)

use roodle_storage::error::StorageError;

use crate::sign::S3Credentials;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Cấu hình S3 đã validate. `Debug` không in credential.
#[derive(Clone)]
pub struct S3Config {
    /// Endpoint gốc (không có dấu `/` cuối).
    endpoint: String,
    /// Tên bucket.
    bucket: String,
    /// Region ký SigV4.
    region: String,
    /// Tiền tố khóa (rỗng nếu không dùng).
    prefix: Option<String>,
    /// Dùng path-style `endpoint/bucket/key` (mặc định, hợp MinIO) hay
    /// virtual-hosted `bucket.host/key`.
    path_style: bool,
    /// Credential ký request.
    credentials: S3Credentials,
    /// Thư mục tệp tạm cho `stage`/`commit`.
    stage_dir: Option<String>,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("path_style", &self.path_style)
            .field("credentials", &self.credentials)
            .field("stage_dir", &self.stage_dir)
            .finish()
    }
}

impl S3Config {
    /// Đọc cấu hình từ biến môi trường `ROODLE_STORAGE_S3_*`.
    pub fn from_env() -> Result<Self, StorageError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Đọc cấu hình từ hàm tra cứu bất kỳ (dùng cho test, không cần đặt env).
    pub fn from_lookup<F>(mut lookup: F) -> Result<Self, StorageError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let required = |lookup: &mut F, name: &str| -> Result<String, StorageError> {
            let value = lookup(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    StorageError::Io(tr_fmt(
                        Lang::En,
                        "storage_s3.missing_s3_configuration_name",
                        &[("name", (name).to_string())],
                    ))
                })?;
            Ok(value)
        };

        let endpoint_raw = required(&mut lookup, "ROODLE_STORAGE_S3_ENDPOINT")?;
        let bucket = required(&mut lookup, "ROODLE_STORAGE_S3_BUCKET")?;
        let region = lookup("ROODLE_STORAGE_S3_REGION")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "us-east-1".to_string());
        let access_key = required(&mut lookup, "ROODLE_STORAGE_S3_ACCESS_KEY")?;
        let secret_key = required(&mut lookup, "ROODLE_STORAGE_S3_SECRET_KEY")?;
        let session_token = lookup("ROODLE_STORAGE_S3_SESSION_TOKEN")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let prefix = lookup("ROODLE_STORAGE_S3_PREFIX")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let path_style =
            match lookup("ROODLE_STORAGE_S3_PATH_STYLE").map(|v| v.trim().to_ascii_lowercase()) {
                None => true,
                Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => true,
                Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => false,
                Some(other) => {
                    return Err(StorageError::Io(tr_fmt(
                        Lang::En,
                        "storage_s3.invalid_roodle_storage_s3_path_style_other",
                        &[("other", (other).to_string())],
                    )))
                }
            };
        let stage_dir = lookup("ROODLE_STORAGE_S3_STAGE_DIR")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Self::new(
            endpoint_raw,
            bucket,
            region,
            S3Credentials {
                access_key,
                secret_key,
                session_token,
            },
            prefix,
            path_style,
            stage_dir,
        )
    }

    /// Tạo và validate cấu hình. Thông báo lỗi không bao giờ chứa credential.
    pub fn new(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
        credentials: S3Credentials,
        prefix: Option<String>,
        path_style: bool,
        stage_dir: Option<String>,
    ) -> Result<Self, StorageError> {
        let endpoint = endpoint.into().trim().trim_end_matches('/').to_string();
        let endpoint_rest = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .ok_or_else(|| {
                StorageError::Io("S3 endpoint phải bắt đầu bằng http:// hoặc https://".to_string())
            })?;
        if endpoint_rest.is_empty() || endpoint_rest.contains('@') || endpoint_rest.contains('?') {
            return Err(StorageError::Io(
                tr(
                    Lang::En,
                    "storage_s3.invalid_s3_endpoint_no_credentials_query_in_url",
                )
                .to_string(),
            ));
        }
        let bucket = bucket.into().trim().to_string();
        validate_bucket(&bucket)?;
        let region = region.into().trim().to_string();
        if region.is_empty()
            || !region
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(StorageError::Io(
                tr(Lang::En, "storage_s3.invalid_s3_region").to_string(),
            ));
        }
        if credentials.access_key.is_empty() || credentials.secret_key.is_empty() {
            return Err(StorageError::Io(
                tr(
                    Lang::En,
                    "storage_s3.s3_credential_is_missing_access_key_or_secret_key",
                )
                .to_string(),
            ));
        }
        if let Some(prefix) = &prefix {
            let trimmed = prefix.trim_matches('/');
            if trimmed.is_empty() {
                return Ok(Self {
                    endpoint,
                    bucket,
                    region,
                    prefix: None,
                    path_style,
                    credentials,
                    stage_dir,
                });
            }
            roodle_storage::validate_key(trimmed).map_err(|_| {
                StorageError::Io(tr_fmt(
                    Lang::En,
                    "storage_s3.invalid_s3_prefix_trimmed",
                    &[("trimmed", (trimmed).to_string())],
                ))
            })?;
            return Ok(Self {
                endpoint,
                bucket,
                region,
                prefix: Some(trimmed.to_string()),
                path_style,
                credentials,
                stage_dir,
            });
        }
        Ok(Self {
            endpoint,
            bucket,
            region,
            prefix: None,
            path_style,
            credentials,
            stage_dir,
        })
    }

    /// Endpoint gốc (không credential).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Tên bucket.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Region SigV4.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Tiền tố khóa trong bucket (nếu có).
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// Có dùng path-style URL không.
    pub fn path_style(&self) -> bool {
        self.path_style
    }

    /// Thư mục tệp tạm cấu hình (nếu có).
    pub fn stage_dir(&self) -> Option<&str> {
        self.stage_dir.as_deref()
    }

    /// Credential (chỉ dùng nội bộ khi ký request).
    pub(crate) fn credentials(&self) -> &S3Credentials {
        &self.credentials
    }
}

fn validate_bucket(bucket: &str) -> Result<(), StorageError> {
    if !(1..=63).contains(&bucket.len()) {
        return Err(StorageError::Io(
            tr(Lang::En, "storage_s3.s3_bucket_must_be_1_63_characters").to_string(),
        ));
    }
    if !bucket
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
    {
        return Err(StorageError::Io(
            tr(
                Lang::En,
                "storage_s3.s3_bucket_may_only_contain_lowercase_letters_digits",
            )
            .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> S3Credentials {
        S3Credentials {
            access_key: "test-access-key".to_string(),
            secret_key: "test-secret-key-KHONG-LO".to_string(),
            session_token: None,
        }
    }

    #[test]
    fn from_lookup_reads_env_and_redacts_debug() {
        let vars = |name: &str| match name {
            "ROODLE_STORAGE_S3_ENDPOINT" => Some("http://127.0.0.1:9000/".to_string()),
            "ROODLE_STORAGE_S3_BUCKET" => Some("roodle-lab".to_string()),
            "ROODLE_STORAGE_S3_ACCESS_KEY" => Some("test-access-key".to_string()),
            "ROODLE_STORAGE_S3_SECRET_KEY" => Some("test-secret-key-KHONG-LO".to_string()),
            "ROODLE_STORAGE_S3_PREFIX" => Some("roodle/".to_string()),
            _ => None,
        };
        let config = S3Config::from_lookup(vars).unwrap();
        assert_eq!(config.endpoint(), "http://127.0.0.1:9000");
        assert_eq!(config.bucket(), "roodle-lab");
        assert_eq!(config.region(), "us-east-1");
        assert_eq!(config.prefix(), Some("roodle"));
        assert!(config.path_style());

        let text = format!("{config:?}");
        assert!(!text.contains("test-secret-key-KHONG-LO"), "{text}");
        assert!(!text.contains("test-access-key"), "{text}");
    }

    #[test]
    fn missing_env_errors_without_secret() {
        let err = S3Config::from_lookup(|_| None).unwrap_err().to_string();
        assert!(err.contains("ROODLE_STORAGE_S3_ENDPOINT"), "{err}");
    }

    #[test]
    fn rejects_bad_inputs() {
        let base = |endpoint: &str, bucket: &str| {
            S3Config::new(endpoint, bucket, "us-east-1", creds(), None, true, None)
        };
        assert!(base("ftp://host", "bucket").is_err());
        assert!(base("https://user:pass@host", "bucket").is_err());
        assert!(base("https://host", "Bad_Bucket").is_err());
        assert!(base("https://host", "good-bucket").is_ok());

        let empty_creds = S3Config::new(
            "https://host",
            "bucket",
            "us-east-1",
            S3Credentials {
                access_key: String::new(),
                secret_key: "x".to_string(),
                session_token: None,
            },
            None,
            true,
            None,
        );
        assert!(empty_creds.is_err());
    }
}
