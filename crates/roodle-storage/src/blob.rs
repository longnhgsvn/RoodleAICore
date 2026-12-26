//! Port `BlobStore` object-safe và adapter local filesystem.
//!
//! Thiết kế (PHAN-TICH mục 12.8, ADR 0001 D5):
//! - `BlobStore` là trait object-safe (`Arc<dyn BlobStore>`) cho nơi có nhiều
//!   implementation thật (local fs, S3 sau này).
//! - Khóa blob do service sinh từ org + sha256 + nonce, KHÔNG lấy từ tên tệp
//!   hay đường dẫn người dùng nhập. Adapter vẫn tự validate khóa để chặn path
//!   traversal nhiều lớp.
//! - Upload stream ra tệp tạm, tính sha256, đếm byte, chặn vượt `max_bytes`,
//!   đọc prefix để sniff MIME, sau đó `commit` rename nguyên tử vào khóa đích.
//! - Không có `ServeDir`/static phục vụ thư mục này; mọi lần tải đi qua
//!   `FileService` kiểm quyền rồi stream.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::error::StorageError;
use roodle_core::i18n::{tr_fmt, Lang};

/// Luồng đọc blob (dùng chung cho upload stream và download stream).
pub type BlobStream = Pin<Box<dyn AsyncRead + Send>>;

/// Kích thước prefix tối đa giữ lại để sniff MIME.
pub const SNIFF_LEN: usize = 512;

/// Kết quả một blob đã ghi vào kho.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobMeta {
    /// Khóa blob trong kho.
    pub key: String,
    /// Kích thước byte.
    pub size_bytes: u64,
    /// SHA-256 hex lowercase.
    pub sha256: String,
}

/// Blob đã ghi ra tệp tạm, chờ `commit` hoặc `abort`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedBlob {
    /// Mã tệp tạm nội bộ (UUID), không phải input người dùng.
    pub token: String,
    /// SHA-256 hex lowercase của toàn bộ stream.
    pub sha256: String,
    /// Số byte đã đọc.
    pub size_bytes: u64,
    /// Prefix đầu tệp (tối đa [`SNIFF_LEN`] byte) để sniff MIME.
    pub sniff: Vec<u8>,
    /// MIME do tầng gọi khai báo (lưu kèm để đối chiếu khi commit).
    pub declared_mime: String,
}

/// Port lưu trữ blob object-safe.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Stream dữ liệu vào tệp tạm, tính sha256 và chặn vượt `max_bytes`.
    async fn stage(&self, stream: BlobStream, max_bytes: u64) -> Result<StagedBlob, StorageError>;

    /// Chuyển tệp tạm sang khóa đích (nguyên tử trên cùng filesystem).
    async fn commit(&self, staged: StagedBlob, key: &str) -> Result<BlobMeta, StorageError>;

    /// Xóa tệp tạm (idempotent).
    async fn abort(&self, staged: StagedBlob);

    /// Ghi nhanh mảng byte vào khóa đích (dùng cho seed/test, vẫn validate khóa).
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, StorageError>;

    /// Mở luồng đọc blob.
    async fn get(&self, key: &str) -> Result<BlobStream, StorageError>;

    /// Xóa blob theo khóa (idempotent).
    async fn delete(&self, key: &str) -> Result<(), StorageError>;

    /// Kiểm tra blob tồn tại.
    async fn exists(&self, key: &str) -> Result<bool, StorageError>;
}

/// Adapter lưu blob trên filesystem local dưới `storage_dir`.
#[derive(Clone, Debug)]
pub struct LocalBlobStore {
    root: PathBuf,
    tmp_dir: PathBuf,
}

impl LocalBlobStore {
    /// Tạo kho tại `storage_dir`, tạo sẵn `storage_dir/tmp`.
    pub async fn new(storage_dir: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let root = storage_dir.into();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| StorageError::Io(format!("create_dir_all {root:?}: {e}")))?;
        let root = tokio::fs::canonicalize(&root)
            .await
            .map_err(|e| StorageError::Io(format!("canonicalize {root:?}: {e}")))?;
        let tmp_dir = root.join("tmp");
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .map_err(|e| StorageError::Io(format!("create_dir_all {tmp_dir:?}: {e}")))?;
        Ok(Self { root, tmp_dir })
    }

    /// Thư mục gốc (đã canonicalize).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Thư mục tệp tạm.
    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// Validate khóa và trả đường dẫn tuyệt đối trong `root`.
    ///
    /// Khóa hợp lệ: tương đối, các đoạn ngăn bởi `/`, mỗi đoạn chỉ gồm
    /// `[A-Za-z0-9._-]`, không rỗng, không `.`/`..`, không `\`, không NUL,
    /// tổng dài 1..=256.
    pub fn resolve_key(&self, key: &str) -> Result<PathBuf, StorageError> {
        validate_key(key)?;
        let candidate = self.root.join(key);
        // Phòng thủ chiều sâu: mọi thành phần phải là Normal và nằm dưới root.
        if !candidate.starts_with(&self.root) {
            return Err(StorageError::InvalidKey(key.to_string()));
        }
        for component in Path::new(key).components() {
            if !matches!(component, std::path::Component::Normal(_)) {
                return Err(StorageError::InvalidKey(key.to_string()));
            }
        }
        Ok(candidate)
    }

    fn validate_token(&self, token: &str) -> Result<PathBuf, StorageError> {
        if token.len() != 32 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(StorageError::InvalidKey(tr_fmt(
                Lang::En,
                "common.temporary_token_token",
                &[("token", (token).to_string())],
            )));
        }
        Ok(self.tmp_dir.join(format!("{token}.part")))
    }

    async fn write_temp(
        &self,
        stream: &mut BlobStream,
        max_bytes: u64,
    ) -> Result<(String, String, u64, Vec<u8>), StorageError> {
        let token = Uuid::new_v4().simple().to_string();
        let tmp_path = self.tmp_dir.join(format!("{token}.part"));
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .await
            .map_err(|e| StorageError::Io(format!("open tmp {tmp_path:?}: {e}")))?;
        let mut hasher = Sha256::new();
        let mut sniff = Vec::with_capacity(SNIFF_LEN);
        let mut total: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(StorageError::Io(format!("read upload stream: {error}")));
                }
            };
            let next = total.saturating_add(n as u64);
            if next > max_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(StorageError::TooLarge { limit: max_bytes });
            }
            if sniff.len() < SNIFF_LEN {
                let take = (SNIFF_LEN - sniff.len()).min(n);
                sniff.extend_from_slice(&buf[..take]);
            }
            hasher.update(&buf[..n]);
            if let Err(error) = file.write_all(&buf[..n]).await {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(StorageError::Io(format!("write tmp: {error}")));
            }
            total = next;
        }
        if let Err(error) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(StorageError::Io(format!("flush tmp: {error}")));
        }
        let sha256 = hex::encode(hasher.finalize());
        Ok((token, sha256, total, sniff))
    }

    async fn write_atomic(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, StorageError> {
        let dest = self.resolve_key(key)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| StorageError::Io(format!("create_dir_all {parent:?}: {e}")))?;
        }
        let token = Uuid::new_v4().simple().to_string();
        let tmp = self.tmp_dir.join(format!("{token}.part"));
        {
            let mut file = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp)
                .await
                .map_err(|e| StorageError::Io(format!("open tmp {tmp:?}: {e}")))?;
            file.write_all(bytes)
                .await
                .map_err(|e| StorageError::Io(format!("write tmp {tmp:?}: {e}")))?;
            file.flush()
                .await
                .map_err(|e| StorageError::Io(format!("flush tmp {tmp:?}: {e}")))?;
        }
        if let Err(error) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(StorageError::Io(format!("rename tmp->dest: {error}")));
        }
        let sha256 = hex::encode(Sha256::digest(bytes));
        Ok(BlobMeta {
            key: key.to_string(),
            size_bytes: bytes.len() as u64,
            sha256,
        })
    }

    async fn remove_if_exists(path: &Path) -> Result<(), StorageError> {
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorageError::Io(format!("remove {path:?}: {error}"))),
        }
    }
}

/// Validate khóa blob (dùng chung, không phụ thuộc filesystem).
pub fn validate_key(key: &str) -> Result<(), StorageError> {
    if key.is_empty() || key.len() > 256 {
        return Err(StorageError::InvalidKey(key.to_string()));
    }
    if key.starts_with('/') || key.contains('\\') || key.contains('\0') {
        return Err(StorageError::InvalidKey(key.to_string()));
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StorageError::InvalidKey(key.to_string()));
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(StorageError::InvalidKey(key.to_string()));
        }
    }
    Ok(())
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn stage(
        &self,
        mut stream: BlobStream,
        max_bytes: u64,
    ) -> Result<StagedBlob, StorageError> {
        let (token, sha256, size_bytes, sniff) = self.write_temp(&mut stream, max_bytes).await?;
        Ok(StagedBlob {
            token,
            sha256,
            size_bytes,
            sniff,
            declared_mime: String::new(),
        })
    }

    async fn commit(&self, staged: StagedBlob, key: &str) -> Result<BlobMeta, StorageError> {
        let tmp_path = self.validate_token(&staged.token)?;
        let dest = self.resolve_key(key)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| StorageError::Io(format!("create_dir_all {parent:?}: {e}")))?;
        }
        if let Err(error) = tokio::fs::rename(&tmp_path, &dest).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(StorageError::Io(format!("rename staged->dest: {error}")));
        }
        Ok(BlobMeta {
            key: key.to_string(),
            size_bytes: staged.size_bytes,
            sha256: staged.sha256,
        })
    }

    async fn abort(&self, staged: StagedBlob) {
        if let Ok(tmp_path) = self.validate_token(&staged.token) {
            let _ = tokio::fs::remove_file(tmp_path).await;
        }
    }

    async fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobMeta, StorageError> {
        self.write_atomic(key, bytes).await
    }

    async fn get(&self, key: &str) -> Result<BlobStream, StorageError> {
        let path = self.resolve_key(key)?;
        match tokio::fs::File::open(&path).await {
            Ok(file) => Ok(Box::pin(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(StorageError::NotFound(key.to_string()))
            }
            Err(error) => Err(StorageError::Io(format!("open {path:?}: {error}"))),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let path = self.resolve_key(key)?;
        Self::remove_if_exists(&path).await
    }

    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        let path = self.resolve_key(key)?;
        match tokio::fs::metadata(&path).await {
            Ok(meta) => Ok(meta.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(StorageError::Io(format!("stat {path:?}: {error}"))),
        }
    }
}

/// Tạo `BlobStream` từ mảng byte (tiện cho test và seed).
pub fn bytes_stream(bytes: impl Into<Vec<u8>>) -> BlobStream {
    Box::pin(std::io::Cursor::new(bytes.into()))
}

/// Đọc toàn bộ `BlobStream` thành `Vec<u8>` (có giới hạn an toàn).
pub async fn read_stream(stream: &mut BlobStream, max_bytes: u64) -> Result<Vec<u8>, StorageError> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| StorageError::Io(format!("read stream: {e}")))?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_bytes as usize {
            return Err(StorageError::TooLarge { limit: max_bytes });
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation_blocks_traversal_and_absolute() {
        for good in ["1/ab/abcd", "org/file.txt", "a/b_c-d.e"] {
            assert!(validate_key(good).is_ok(), "phai hop le: {good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../../b",
            "a\\b",
            "a//b",
            "a/./b",
            "a/b\0c",
            "a/b c",
            "a/b%2e%2e",
        ] {
            assert!(
                matches!(validate_key(bad), Err(StorageError::InvalidKey(_))),
                "phai bi chan: {bad:?}"
            );
        }
    }
}
