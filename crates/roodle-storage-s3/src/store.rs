//! Adapter S3 cho port [`roodle_storage::BlobStore`] (SigV4, không dùng SDK nặng).
//!
//! - `stage` ghi stream ra tệp tạm, tính SHA-256, chặn `max_bytes`, sniff prefix.
//! - `commit` PUT tệp tạm lên S3 theo khóa đích (khóa do `FileService` sinh và
//!   được validate lại ở đây + `roodle_storage::validate_key`).
//! - `put/get/delete/exists` gọi PUT/GET/DELETE/HEAD object.
//! - Mọi URL/thông báo lỗi không chứa credential; credential chỉ nằm trong
//!   header `Authorization` (SigV4) và không được log.

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::Utc;
use roodle_storage::blob::{BlobMeta, BlobStore, BlobStream, StagedBlob, SNIFF_LEN};
use roodle_storage::error::StorageError;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::config::S3Config;
use crate::sign::{sha256_hex, sign_request, SignInput};
use roodle_core::i18n::{tr, tr_fmt, Lang};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Adapter S3 object storage triển khai `BlobStore`.
#[derive(Clone)]
pub struct S3BlobStore {
    config: S3Config,
    client: reqwest::Client,
    stage_dir: PathBuf,
}

impl std::fmt::Debug for S3BlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3BlobStore")
            .field("config", &self.config)
            .field("stage_dir", &self.stage_dir)
            .finish_non_exhaustive()
    }
}

struct Target {
    url: String,
    host: String,
    canonical_uri: String,
}

impl S3BlobStore {
    /// Tạo adapter từ cấu hình đã validate; tạo sẵn thư mục tạm.
    pub async fn new(config: S3Config) -> Result<Self, StorageError> {
        let client = reqwest::Client::builder().build().map_err(|e| {
            StorageError::Io(tr_fmt(
                Lang::En,
                "storage_s3.initializing_s3_http_client_e",
                &[("e", (e).to_string())],
            ))
        })?;
        let stage_dir = match config.stage_dir() {
            Some(dir) => PathBuf::from(dir),
            None => std::env::temp_dir().join("roodle-storage-s3-stage"),
        };
        tokio::fs::create_dir_all(&stage_dir)
            .await
            .map_err(|e| StorageError::Io(format!("create_dir_all {stage_dir:?}: {e}")))?;
        Ok(Self {
            config,
            client,
            stage_dir,
        })
    }

    /// Tạo adapter từ biến môi trường `ROODLE_STORAGE_S3_*`.
    pub async fn from_env() -> Result<Self, StorageError> {
        let config = S3Config::from_env()?;
        Self::new(config).await
    }

    /// Cấu hình đang dùng (`Debug` đã che credential).
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Thư mục tệp tạm.
    pub fn stage_dir(&self) -> &std::path::Path {
        &self.stage_dir
    }

    fn target(&self, key: &str) -> Result<Target, StorageError> {
        roodle_storage::validate_key(key)?;
        let object_key = match self.config.prefix() {
            Some(prefix) => format!("{prefix}/{key}"),
            None => key.to_string(),
        };
        let (scheme, rest) = self.config.endpoint().split_once("://").ok_or_else(|| {
            StorageError::Io(tr(Lang::En, "storage_s3.invalid_s3_endpoint").to_string())
        })?;
        if self.config.path_style() {
            let host = rest.to_string();
            let canonical_uri = format!("/{}/{}", self.config.bucket(), object_key);
            let url = format!("{scheme}://{host}{canonical_uri}");
            Ok(Target {
                url,
                host,
                canonical_uri,
            })
        } else {
            let (host_authority, base_path) = match rest.split_once('/') {
                Some((authority, path)) => (authority, format!("/{}", path.trim_matches('/'))),
                None => (rest, String::new()),
            };
            let host = format!("{}.{}", self.config.bucket(), host_authority);
            let base_path = if base_path == "/" {
                String::new()
            } else {
                base_path
            };
            let canonical_uri = format!("{base_path}/{object_key}");
            let url = format!("{scheme}://{host}{canonical_uri}");
            Ok(Target {
                url,
                host,
                canonical_uri,
            })
        }
    }

    fn signed_headers(
        &self,
        method: &str,
        target: &Target,
        payload_hash: &str,
    ) -> Vec<(String, String)> {
        let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let base = vec![("host".to_string(), target.host.clone())];
        let input = SignInput {
            method,
            canonical_uri: &target.canonical_uri,
            canonical_query: "",
            headers: &base,
            payload_hash,
            region: self.config.region(),
            amz_date: &amz_date,
        };
        let signed = sign_request(&input, self.config.credentials());
        let mut result = vec![
            ("x-amz-date".to_string(), signed.amz_date),
            ("x-amz-content-sha256".to_string(), signed.content_sha256),
            ("authorization".to_string(), signed.authorization),
        ];
        result.push(("host".to_string(), target.host.clone()));
        if let Some(token) = &self.config.credentials().session_token {
            result.push(("x-amz-security-token".to_string(), token.clone()));
        }
        result
    }

    async fn put_object(&self, key: &str, bytes: Vec<u8>) -> Result<BlobMeta, StorageError> {
        let target = self.target(key)?;
        let payload_hash = sha256_hex(&bytes);
        let signed = self.signed_headers("PUT", &target, &payload_hash);
        let mut request = self.client.put(&target.url).body(bytes.clone());
        for (name, value) in signed {
            request = request.header(&name, &value);
        }
        let response = request
            .send()
            .await
            .map_err(|e| StorageError::Io(format!("S3 PUT {key}: {e}")))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            return Err(StorageError::Io(format!("S3 PUT {key}: HTTP {status}")));
        }
        Ok(BlobMeta {
            key: key.to_string(),
            size_bytes: bytes.len() as u64,
            sha256: payload_hash,
        })
    }

    async fn send_signed(
        &self,
        method: reqwest::Method,
        key: &str,
        payload_hash: &str,
    ) -> Result<reqwest::Response, StorageError> {
        let target = self.target(key)?;
        let signed = self.signed_headers(method.as_str(), &target, payload_hash);
        let mut request = self.client.request(method.clone(), &target.url);
        for (name, value) in signed {
            request = request.header(&name, &value);
        }
        request
            .send()
            .await
            .map_err(|e| StorageError::Io(format!("S3 {} {key}: {e}", method.as_str())))
    }

    fn validate_token(&self, token: &str) -> Result<PathBuf, StorageError> {
        if token.len() != 32 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(StorageError::InvalidKey(tr_fmt(
                Lang::En,
                "common.temporary_token_token",
                &[("token", (token).to_string())],
            )));
        }
        Ok(self.stage_dir.join(format!("{token}.part")))
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn stage(
        &self,
        mut stream: BlobStream,
        max_bytes: u64,
    ) -> Result<StagedBlob, StorageError> {
        let token = Uuid::new_v4().simple().to_string();
        let path = self.stage_dir.join(format!("{token}.part"));
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await
            .map_err(|e| StorageError::Io(format!("open tmp stage: {e}")))?;
        let mut hasher = Sha256::new();
        let mut sniff = Vec::with_capacity(SNIFF_LEN);
        let mut total: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(StorageError::Io(format!("read upload stream: {error}")));
                }
            };
            let next = total.saturating_add(n as u64);
            if next > max_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(&path).await;
                return Err(StorageError::TooLarge { limit: max_bytes });
            }
            if sniff.len() < SNIFF_LEN {
                let take = (SNIFF_LEN - sniff.len()).min(n);
                sniff.extend_from_slice(&buf[..take]);
            }
            hasher.update(&buf[..n]);
            if let Err(error) = file.write_all(&buf[..n]).await {
                drop(file);
                let _ = tokio::fs::remove_file(&path).await;
                return Err(StorageError::Io(format!("write tmp stage: {error}")));
            }
            total = next;
        }
        if let Err(error) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(StorageError::Io(format!("flush tmp stage: {error}")));
        }
        Ok(StagedBlob {
            token,
            sha256: hex::encode(hasher.finalize()),
            size_bytes: total,
            sniff,
            declared_mime: String::new(),
        })
    }

    async fn commit(&self, staged: StagedBlob, key: &str) -> Result<BlobMeta, StorageError> {
        let path = self.validate_token(&staged.token)?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| StorageError::Io(format!("read tmp stage: {e}")))?;
        let meta = self.put_object(key, bytes).await;
        let _ = tokio::fs::remove_file(&path).await;
        let meta = meta?;
        Ok(BlobMeta {
            key: meta.key,
            size_bytes: staged.size_bytes,
            sha256: staged.sha256,
        })
    }

    async fn abort(&self, staged: StagedBlob) {
        if let Ok(path) = self.validate_token(&staged.token) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }

    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, StorageError> {
        self.put_object(key, bytes.to_vec()).await
    }

    async fn get(&self, key: &str) -> Result<BlobStream, StorageError> {
        let response = self
            .send_signed(reqwest::Method::GET, key, EMPTY_SHA256)
            .await?;
        let status = response.status();
        if status.as_u16() == 404 {
            return Err(StorageError::NotFound(key.to_string()));
        }
        if !status.is_success() {
            return Err(StorageError::Io(format!(
                "S3 GET {key}: HTTP {}",
                status.as_u16()
            )));
        }
        let bytes = response.bytes().await.map_err(|e| {
            StorageError::Io(tr_fmt(
                Lang::En,
                "storage_s3.s3_get_key_reading_body_e",
                &[("key", (key).to_string()), ("e", (e).to_string())],
            ))
        })?;
        Ok(roodle_storage::blob::bytes_stream(bytes.to_vec()))
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let response = self
            .send_signed(reqwest::Method::DELETE, key, EMPTY_SHA256)
            .await?;
        let status = response.status();
        if status.is_success() || status.as_u16() == 404 {
            Ok(())
        } else {
            Err(StorageError::Io(format!(
                "S3 DELETE {key}: HTTP {}",
                status.as_u16()
            )))
        }
    }

    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        let response = self
            .send_signed(reqwest::Method::HEAD, key, EMPTY_SHA256)
            .await?;
        let status = response.status();
        if status.is_success() {
            Ok(true)
        } else if status.as_u16() == 404 {
            Ok(false)
        } else {
            Err(StorageError::Io(format!(
                "S3 HEAD {key}: HTTP {}",
                status.as_u16()
            )))
        }
    }
}
