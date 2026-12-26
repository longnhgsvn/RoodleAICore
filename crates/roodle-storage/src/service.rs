//! `FileService`: upload stream → kho blob local → `roodle_file`, download có
//! kiểm quyền course/file rồi trả stream (không phục vụ thư mục public).
//!
//! Ma trận quyền:
//! - Upload vào khóa học: cần `content.manage` scope site/category/course
//!   (org phải khớp; course org khác trả 404).
//! - Upload file cấp org (không gắn khóa học): cần `content.manage` scope site.
//! - Download: uploader tải được file của mình; người khác cần `content.read`
//!   theo course (nếu file gắn course) hoặc scope site (file cấp org).
//! - File đang `pending`/`infected`/`failed` không được tải xuống (403).

#![allow(clippy::explicit_auto_deref)]

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, CourseId, FileId, InfraError, OrgId, RequestContext, SystemClock,
    UserId,
};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::blob::{BlobStore, BlobStream};
use crate::config::{normalize_mime, sanitize_original_name, sniff_mime, ScanStatus, UploadConfig};
use crate::error::StorageError;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Thông tin đưa cho virus scanner hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanRequest {
    /// Khóa blob trong kho.
    pub storage_key: String,
    /// SHA-256 hex.
    pub sha256: String,
    /// Kích thước byte.
    pub size_bytes: u64,
    /// MIME cuối cùng.
    pub mime: String,
    /// Tên hiển thị đã làm sạch.
    pub original_name: String,
}

/// Port quét virus (object-safe). Composition root cài adapter ClamAV/khác;
/// chưa cấu hình thì upload ghi `scan_status = 'skipped'`.
#[async_trait]
pub trait VirusScanner: Send + Sync {
    /// Quét blob và trả trạng thái.
    async fn scan(&self, request: ScanRequest) -> Result<ScanStatus, StorageError>;
}

/// Bản ghi `roodle_file`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileRecord {
    /// ID file.
    pub id: FileId,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khoá học gắn kèm (nếu có).
    pub course_id: Option<CourseId>,
    /// Khóa blob trong kho (không phải đường dẫn tuyệt đối).
    pub storage_key: String,
    /// SHA-256 hex.
    pub sha256: String,
    /// Kích thước byte.
    pub size_bytes: i64,
    /// MIME đã chuẩn hóa.
    pub mime: String,
    /// Tên gốc đã làm sạch (chỉ để hiển thị).
    pub original_name: String,
    /// Trạng thái quét virus.
    pub scan_status: ScanStatus,
    /// Người upload.
    pub uploaded_by: Option<UserId>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm soft delete.
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Input upload một file.
pub struct UploadFileInput {
    /// Khóa học gắn kèm (None = file cấp org).
    pub course_id: Option<CourseId>,
    /// Tên tệp gốc do người dùng gửi (chỉ dùng để hiển thị).
    pub original_name: String,
    /// MIME khai báo.
    pub mime: String,
    /// Luồng dữ liệu.
    pub stream: BlobStream,
}

/// Kết quả download: metadata + luồng đọc để route stream ra HTTP.
pub struct DownloadFile {
    /// Metadata file.
    pub file: FileRecord,
    /// Luồng đọc blob.
    pub stream: BlobStream,
}

impl std::fmt::Debug for DownloadFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadFile")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

struct FileServiceInner {
    pool: PgPool,
    blob: Arc<dyn BlobStore>,
    clock: Arc<dyn Clock>,
    config: UploadConfig,
    scanner: Option<Arc<dyn VirusScanner>>,
}

impl Clone for FileServiceInner {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            blob: self.blob.clone(),
            clock: self.clock.clone(),
            config: self.config.clone(),
            scanner: self.scanner.clone(),
        }
    }
}

/// Service upload/download file riêng tư có kiểm quyền.
#[derive(Clone)]
pub struct FileService {
    inner: Arc<FileServiceInner>,
}

impl FileService {
    /// Tạo service từ pool, blob store và cấu hình upload (cấu hình phải hợp lệ).
    pub fn new(
        pool: PgPool,
        blob: Arc<dyn BlobStore>,
        config: UploadConfig,
    ) -> Result<Self, AppError> {
        config.validate().map_err(AppError::from)?;
        Ok(Self {
            inner: Arc::new(FileServiceInner {
                pool,
                blob,
                clock: Arc::new(SystemClock),
                config,
                scanner: None,
            }),
        })
    }

    /// Thay `Clock` (test tất định).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        Arc::make_mut(&mut self.inner).clock = clock;
        self
    }

    /// Cài virus scanner hook.
    pub fn with_scanner(mut self, scanner: Arc<dyn VirusScanner>) -> Self {
        Arc::make_mut(&mut self.inner).scanner = Some(scanner);
        self
    }

    /// Cấu hình upload đang dùng.
    pub fn config(&self) -> &UploadConfig {
        &self.inner.config
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    async fn grants(
        &self,
        ctx: &RequestContext,
        actor: UserId,
        capability: Capability,
    ) -> Result<Vec<(String, i64)>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| db_err("file.authorize.acquire", error))?;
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
        .map_err(|error| db_err("file.authorize.grants", error))?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.get::<String, _>("scope_type"),
                    row.get::<i64, _>("scope_id"),
                )
            })
            .collect())
    }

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
            .map_err(|error| db_err("file.authorize.acquire", error))?;
        let category_id: Option<i64> = sqlx::query_scalar(
            "select category_id from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| db_err("file.authorize.course", error))?;
        drop(conn);
        let Some(category_id) = category_id else {
            return Err(AppError::NotFound);
        };
        let grants = self.grants(ctx, actor, capability).await?;
        let allowed = grants
            .iter()
            .any(|(scope_type, scope_id)| match scope_type.as_str() {
                "site" => true,
                "category" => *scope_id == category_id,
                "course" => *scope_id == course_id.get(),
                _ => false,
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

    async fn authorize_site(
        &self,
        ctx: &RequestContext,
        capability: Capability,
    ) -> Result<(), AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let grants = self.grants(ctx, actor, capability).await?;
        if grants.iter().any(|(scope_type, _)| scope_type == "site") {
            Ok(())
        } else {
            Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "storage.missing_site_scoped_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )))
        }
    }

    /// Upload một file: authorize → validate size/MIME → stage+hash → commit →
    /// scan hook → ghi `roodle_file` (cùng cleanup blob nếu ghi DB lỗi).
    pub async fn upload(
        &self,
        ctx: &RequestContext,
        input: UploadFileInput,
    ) -> Result<FileRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;

        // 1) Quyền trước khi đọc stream.
        match input.course_id {
            Some(course_id) => {
                self.authorize_course(ctx, Capability::ContentManage, course_id)
                    .await?;
            }
            None => {
                self.authorize_site(ctx, Capability::ContentManage).await?;
            }
        }

        // 2) Validate tên/MIME khai báo trước khi ghi tệp tạm.
        let original_name = sanitize_original_name(&input.original_name);
        let declared_mime = normalize_mime(&input.mime)?;
        if !self.inner.config.mime_allowed(&declared_mime) {
            return Err(AppError::UnsupportedMediaType);
        }

        // 3) Stream ra tệp tạm, tính sha256, chặn vượt giới hạn.
        let mut staged = self
            .inner
            .blob
            .stage(input.stream, self.inner.config.max_upload_bytes)
            .await
            .map_err(StorageError::into_app_error)?;

        // 4) Sniff MIME từ prefix; chặn khai báo lệch chữ ký mạnh.
        let final_mime = match sniff_mime(&staged.sniff) {
            Some(detected) => {
                let declared_norm = declared_mime.as_str();
                if declared_norm != detected && declared_norm != "application/octet-stream" {
                    self.inner.blob.abort(staged).await;
                    return Err(AppError::UnsupportedMediaType);
                }
                detected.to_string()
            }
            None => declared_mime,
        };
        if !self.inner.config.mime_allowed(&final_mime) {
            self.inner.blob.abort(staged).await;
            return Err(AppError::UnsupportedMediaType);
        }
        staged.declared_mime = final_mime.clone();

        // 5) Khóa blob sinh từ org + sha256 + nonce (không lấy từ tên người dùng).
        let key = format!(
            "{}/{}/{}-{}",
            ctx.org_id.get(),
            &staged.sha256[..2],
            staged.sha256,
            Uuid::new_v4().simple()
        );
        let size_bytes = staged.size_bytes;
        let sha256 = staged.sha256.clone();
        let meta = self
            .inner
            .blob
            .commit(staged, &key)
            .await
            .map_err(StorageError::into_app_error)?;
        debug_assert_eq!(meta.size_bytes, size_bytes);
        debug_assert_eq!(meta.sha256, sha256);

        // 6) Scan hook (chưa cấu hình → skipped).
        let scan_status = match &self.inner.scanner {
            Some(scanner) => {
                let request = ScanRequest {
                    storage_key: meta.key.clone(),
                    sha256: sha256.clone(),
                    size_bytes,
                    mime: final_mime.clone(),
                    original_name: original_name.clone(),
                };
                match scanner.scan(request).await {
                    Ok(status) => status,
                    Err(_) => ScanStatus::Failed,
                }
            }
            None => ScanStatus::Skipped,
        };

        // 7) Ghi roodle_file; rollback blob nếu DB lỗi.
        let size_i64 = i64::try_from(size_bytes).map_err(|_| AppError::PayloadTooLarge)?;
        let inserted = sqlx::query(
            "insert into roodle_file \
                (org_id, course_id, storage_key, sha256, size_bytes, mime, original_name, \
                 scan_status, uploaded_by) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             returning id, org_id, course_id, storage_key, sha256, size_bytes, mime, \
                       original_name, scan_status, uploaded_by, created_at, deleted_at",
        )
        .bind(ctx.org_id.get())
        .bind(input.course_id.map(|id| id.get()))
        .bind(&meta.key)
        .bind(&sha256)
        .bind(size_i64)
        .bind(&final_mime)
        .bind(&original_name)
        .bind(scan_status.as_str())
        .bind(actor.get())
        .fetch_one(&self.inner.pool)
        .await;
        let row = match inserted {
            Ok(row) => row,
            Err(error) => {
                let _ = self.inner.blob.delete(&meta.key).await;
                return Err(map_db_error("insert roodle_file", error));
            }
        };
        file_from_row(&row)
    }

    async fn load_record(
        &self,
        org_id: OrgId,
        file_id: FileId,
    ) -> Result<Option<FileRecord>, AppError> {
        let row = sqlx::query(
            "select id, org_id, course_id, storage_key, sha256, size_bytes, mime, \
                    original_name, scan_status, uploaded_by, created_at, deleted_at \
             from roodle_file where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(org_id.get())
        .bind(file_id.get())
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| map_db_error("find roodle_file", error))?;
        row.as_ref().map(file_from_row).transpose()
    }

    async fn authorize_download(
        &self,
        ctx: &RequestContext,
        record: &FileRecord,
    ) -> Result<(), AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if record.uploaded_by == Some(actor) {
            return Ok(());
        }
        match record.course_id {
            Some(course_id) => {
                self.authorize_course(ctx, Capability::ContentRead, course_id)
                    .await
            }
            None => self.authorize_site(ctx, Capability::ContentRead).await,
        }
    }

    /// Đọc metadata file sau khi kiểm quyền (không mở blob).
    pub async fn get_file(
        &self,
        ctx: &RequestContext,
        file_id: FileId,
    ) -> Result<FileRecord, AppError> {
        let record = self
            .load_record(ctx.org_id, file_id)
            .await?
            .ok_or(AppError::NotFound)?;
        self.authorize_download(ctx, &record).await?;
        Ok(record)
    }

    /// Tải file: kiểm org + quyền course/file + scan_status, rồi mở stream.
    pub async fn download(
        &self,
        ctx: &RequestContext,
        file_id: FileId,
    ) -> Result<DownloadFile, AppError> {
        let record = self
            .load_record(ctx.org_id, file_id)
            .await?
            .ok_or(AppError::NotFound)?;
        self.authorize_download(ctx, &record).await?;
        if !record.scan_status.allows_download() {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "storage.file_is_not_ready_or_not_clean_for_download",
            )));
        }
        let stream = self
            .inner
            .blob
            .get(&record.storage_key)
            .await
            .map_err(StorageError::into_app_error)?;
        Ok(DownloadFile {
            file: record,
            stream,
        })
    }

    /// Cập nhật `scan_status` (dùng cho worker/hook quét bất đồng bộ).
    pub async fn update_scan_status(
        &self,
        org_id: OrgId,
        file_id: FileId,
        status: ScanStatus,
    ) -> Result<FileRecord, AppError> {
        let rows = sqlx::query(
            "update roodle_file set scan_status = $3 \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(org_id.get())
        .bind(file_id.get())
        .bind(status.as_str())
        .execute(&self.inner.pool)
        .await
        .map_err(|error| map_db_error("update roodle_file.scan_status", error))?
        .rows_affected();
        if rows == 0 {
            return Err(AppError::NotFound);
        }
        self.load_record(org_id, file_id)
            .await?
            .ok_or(AppError::NotFound)
    }
}

fn file_from_row(row: &sqlx::postgres::PgRow) -> Result<FileRecord, AppError> {
    Ok(FileRecord {
        id: FileId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        course_id: row.get::<Option<i64>, _>("course_id").map(CourseId::new),
        storage_key: row.get("storage_key"),
        sha256: row.get("sha256"),
        size_bytes: row.get("size_bytes"),
        mime: row.get("mime"),
        original_name: row.get("original_name"),
        scan_status: ScanStatus::parse(&row.get::<String, _>("scan_status"))
            .map_err(AppError::from)?,
        uploaded_by: row.get::<Option<i64>, _>("uploaded_by").map(UserId::new),
        created_at: row.get("created_at"),
        deleted_at: row.get("deleted_at"),
    })
}

fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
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
    db_err(operation, error)
}
