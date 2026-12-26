// Test tich hop storage file rieng tu (roadmap `content-files`, P3 order 31,
// deliverable `tests/content_files.rs`).
//
// Chay:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-storage --test content_files \
//     -- --nocapture --test-threads=1
//
// Kiem chung:
// - Upload/download file rieng tu dung quyen (uploader, content.read course,
//   content.manage course); stream byte khop; sha256/size/MIME/roodle_file.
// - User khong co quyen nhan 403 (Forbidden), khac org nhan 404 (NotFound),
//   khong tai duoc file.
// - Path traversal bi chan (BlobStore validate key, ten goc chi de hien thi,
//   storage_key khong lay tu input).
// - File qua size bi tu choi (413 PayloadTooLarge), MIME la bi tu choi (415).
// - scan_status hook: scanner clean/infected/failed, download chan khi chua sach.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use roodle_core::{
    AppError, CourseId, FileId, OrgId, RequestContext, UserId,
};
use roodle_storage::{
    bytes_stream, read_stream, BlobStore, FileService, LocalBlobStore, ScanRequest, ScanStatus,
    StorageError, UploadConfig, UploadFileInput, VirusScanner,
};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "content_files: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await
        .expect("khong ket noi duoc ROODLE_DB_TEST_URL");
    let db_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(&pool)
        .await
        .expect("khong doc duoc current_database()");
    assert!(
        is_allowed_test_database(&db_name),
        "REFUSE: DB '{db_name}' khong nam trong allowlist test"
    );
    println!("content_files: using database={db_name}");
    Some(pool)
}

async fn fresh_schema(pool: &PgPool) {
    sqlx::query("drop schema if exists public cascade")
        .execute(pool)
        .await
        .expect("drop schema public");
    sqlx::query("create schema public")
        .execute(pool)
        .await
        .expect("create schema public");
    roodle_db::migrations::run(pool)
        .await
        .expect("migrator run tren fresh DB phai thanh cong");
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    manager_a: UserId,
    reader_a: UserId,
    outsider_a: UserId,
    manager_b: UserId,
    course_a: CourseId,
    course_b: CourseId,
}

async fn seed(pool: &PgPool) -> Fixture {
    let org_a = OrgId::new(
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('org-a','Org A') returning id")
            .fetch_one(pool)
            .await
            .unwrap(),
    );
    let org_b = OrgId::new(
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('org-b','Org B') returning id")
            .fetch_one(pool)
            .await
            .unwrap(),
    );

    async fn make_user(pool: &PgPool, org: OrgId, username: &str) -> UserId {
        UserId::new(
            sqlx::query_scalar(
                "insert into roodle_user (org_id, username, email, display_name) \
                 values ($1, $2, $3, $2) returning id",
            )
            .bind(org.get())
            .bind(username)
            .bind(format!("{username}@lab.test"))
            .fetch_one(pool)
            .await
            .unwrap(),
        )
    }
    async fn make_role(pool: &PgPool, org: OrgId, shortname: &str, caps: &[&str]) -> i64 {
        let id: i64 = sqlx::query_scalar(
            "insert into roodle_role (org_id, shortname, name, archetype) \
             values ($1, $2, $2, 'custom') returning id",
        )
        .bind(org.get())
        .bind(shortname)
        .fetch_one(pool)
        .await
        .unwrap();
        for cap in caps {
            sqlx::query("insert into roodle_role_capability (role_id, capability) values ($1, $2)")
                .bind(id)
                .bind(cap)
                .execute(pool)
                .await
                .unwrap();
        }
        id
    }
    async fn grant(
        pool: &PgPool,
        org: OrgId,
        user: UserId,
        role: i64,
        scope_type: &str,
        scope_id: i64,
    ) {
        sqlx::query(
            "insert into roodle_user_role (org_id, user_id, role_id, scope_type, scope_id) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(org.get())
        .bind(user.get())
        .bind(role)
        .bind(scope_type)
        .bind(scope_id)
        .execute(pool)
        .await
        .unwrap();
    }
    async fn make_course(pool: &PgPool, org: OrgId, slug: &str, code: &str) -> CourseId {
        let cat: i64 = sqlx::query_scalar(
            "insert into roodle_category (org_id, name, slug) values ($1,$1,$2) returning id",
        )
        .bind(org.get())
        .bind(slug)
        .fetch_one(pool)
        .await
        .unwrap();
        CourseId::new(
            sqlx::query_scalar(
                "insert into roodle_course (org_id, category_id, code, title, status) \
                 values ($1, $2, $3, $3, 'draft') returning id",
            )
            .bind(org.get())
            .bind(cat)
            .bind(code)
            .fetch_one(pool)
            .await
            .unwrap(),
        )
    }

    let course_a = make_course(pool, org_a, "cat-a", "C-A").await;
    let course_b = make_course(pool, org_b, "cat-b", "C-B").await;

    let manager_a = make_user(pool, org_a, "manager_a").await;
    let reader_a = make_user(pool, org_a, "reader_a").await;
    let outsider_a = make_user(pool, org_a, "outsider_a").await;
    let manager_b = make_user(pool, org_b, "manager_b").await;

    let role_manager = make_role(pool, org_a, "manager_files", &["content.read", "content.manage"]).await;
    let role_reader = make_role(pool, org_a, "reader_files", &["content.read"]).await;
    let role_manager_b =
        make_role(pool, org_b, "manager_files", &["content.read", "content.manage"]).await;

    // manager_a/reader_a co quyen o scope course; outsider_a khong co role.
    grant(pool, org_a, manager_a, role_manager, "course", course_a.get()).await;
    grant(pool, org_a, reader_a, role_reader, "course", course_a.get()).await;
    grant(pool, org_b, manager_b, role_manager_b, "course", course_b.get()).await;

    Fixture {
        org_a,
        org_b,
        manager_a,
        reader_a,
        outsider_a,
        manager_b,
        course_a,
        course_b,
    }
}

fn temp_storage_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("roodle-storage-test-{}", Uuid::new_v4()))
}

fn ctx_for(org: OrgId, user: Option<UserId>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, user, Utc::now())
}

async fn file_row_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_file")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn dir_entry_count(dir: &Path) -> usize {
    let mut entries = tokio::fs::read_dir(dir).await.unwrap();
    let mut count = 0;
    while entries.next_entry().await.unwrap().is_some() {
        count += 1;
    }
    count
}

fn text_config(max_bytes: u64) -> UploadConfig {
    UploadConfig::new(
        max_bytes,
        [
            "text/plain",
            "application/pdf",
            "application/octet-stream",
            "image/png",
        ],
    )
}

#[tokio::test]
async fn upload_download_private_file_with_course_permissions() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;

    let storage_dir = temp_storage_dir();
    let local = Arc::new(LocalBlobStore::new(&storage_dir).await.unwrap());
    // Kiem tra trait object-safe: dung qua Arc<dyn BlobStore>.
    let blob: Arc<dyn BlobStore> = local.clone();
    let service =
        FileService::new(pool.clone(), blob.clone(), text_config(4096)).expect("config hop le");

    let mgr_ctx = ctx_for(fx.org_a, Some(fx.manager_a));
    let reader_ctx = ctx_for(fx.org_a, Some(fx.reader_a));
    let outsider_ctx = ctx_for(fx.org_a, Some(fx.outsider_a));
    let other_org_ctx = ctx_for(fx.org_b, Some(fx.manager_b));
    let anon_ctx = ctx_for(fx.org_a, None);

    let content = b"xin chao roodle core LMS".to_vec();
    let expected_sha = hex::encode(Sha256::digest(&content));

    let record = service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                // Ten doc hai, co duong dan -> chi con ten hien thi.
                original_name: "../../../etc/passwd".to_string(),
                mime: "text/plain".to_string(),
                stream: bytes_stream(content.clone()),
            },
        )
        .await
        .expect("manager upload duoc");
    assert_eq!(record.sha256, expected_sha);
    assert_eq!(record.size_bytes, content.len() as i64);
    assert_eq!(record.mime, "text/plain");
    assert_eq!(record.original_name, "passwd");
    assert_eq!(record.course_id, Some(fx.course_a));
    assert_eq!(record.uploaded_by, Some(fx.manager_a));
    assert_eq!(record.scan_status, ScanStatus::Skipped);
    assert!(record.storage_key.starts_with(&format!("{}/", fx.org_a.get())));
    assert!(!record.storage_key.contains(".."));
    assert!(!record.storage_key.contains("passwd"));
    assert!(record.storage_key.contains(&expected_sha));
    assert_eq!(file_row_count(&pool).await, 1);
    assert!(blob.exists(&record.storage_key).await.unwrap());
    assert!(storage_dir.join(&record.storage_key).is_file());
    // Khong co file nao bi ghi ra ngoai storage_dir do ten doc hai.
    assert!(!storage_dir.parent().unwrap().join("passwd").exists());

    // --- Download: uploader + co content.read course ---
    let mut download = service
        .download(&mgr_ctx, record.id)
        .await
        .expect("uploader tai duoc");
    assert_eq!(download.file.id, record.id);
    let bytes = read_stream(&mut download.stream, 4096).await.unwrap();
    assert_eq!(bytes, content);

    let mut download = service
        .download(&reader_ctx, record.id)
        .await
        .expect("reader co content.read tai duoc");
    let bytes = read_stream(&mut download.stream, 4096).await.unwrap();
    assert_eq!(bytes, content);

    // --- User khong co quyen -> 403, khong mo duoc stream ---
    let denied = service
        .download(&outsider_ctx, record.id)
        .await
        .expect_err("outsider phai bi chan");
    assert!(matches!(denied, AppError::Forbidden { .. }), "{denied:?}");
    assert_eq!(denied.http_status(), 403);
    let denied_meta = service.get_file(&outsider_ctx, record.id).await.unwrap_err();
    assert_eq!(denied_meta.http_status(), 403);

    // --- Khac org -> 404 (khong lo file ton tai) ---
    let other = service
        .download(&other_org_ctx, record.id)
        .await
        .expect_err("khac org phai 404");
    assert!(matches!(other, AppError::NotFound), "{other:?}");
    assert_eq!(other.http_status(), 404);

    // --- An danh -> 401 ---
    let anon = service
        .upload(
            &anon_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "a.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"x".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(anon.http_status(), 401);
    let anon_download = service.download(&anon_ctx, record.id).await.unwrap_err();
    assert_eq!(anon_download.http_status(), 401);

    // --- Upload khong co content.manage -> 403; khac org -> 404 ---
    let no_manage = service
        .upload(
            &reader_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "a.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"x".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(no_manage.http_status(), 403);

    let wrong_org_course = service
        .upload(
            &other_org_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "a.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"x".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_org_course.http_status(), 404);

    // outsider upload -> 403
    let outsider_upload = service
        .upload(
            &outsider_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "a.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"x".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(outsider_upload.http_status(), 403);

    // --- Xoa blob vat ly -> download 404 (khong stream duoc) ---
    blob.delete(&record.storage_key).await.unwrap();
    let missing = service.download(&mgr_ctx, record.id).await.unwrap_err();
    assert_eq!(missing.http_status(), 404);

    println!("content_files: upload/download rieng tu + quyen course/file + 401/403/404 OK");
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&storage_dir).await;
}

#[tokio::test]
async fn path_traversal_blocked_and_upload_limits_enforced() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let mgr_ctx = ctx_for(fx.org_a, Some(fx.manager_a));

    let storage_dir = temp_storage_dir();
    let local = Arc::new(LocalBlobStore::new(&storage_dir).await.unwrap());
    let blob: Arc<dyn BlobStore> = local.clone();

    // --- BlobStore tu chan path traversal / khoa tuyet doi ---
    for bad in [
        "../escape",
        "../../etc/passwd",
        "a/../../b",
        "/etc/passwd",
        "a\\b",
        "a//b",
        "a/./b",
    ] {
        let put_err = blob.put(bad, b"x").await.unwrap_err();
        assert!(
            matches!(put_err, StorageError::InvalidKey(_)),
            "put {bad:?}: {put_err:?}"
        );
        let get_err = match blob.get(bad).await {
            Ok(_) => panic!("get {bad:?} phai bi chan"),
            Err(error) => error,
        };
        assert!(
            matches!(get_err, StorageError::InvalidKey(_)),
            "get {bad:?}: {get_err:?}"
        );
        let del_err = blob.delete(bad).await.unwrap_err();
        assert!(matches!(del_err, StorageError::InvalidKey(_)));
    }
    assert!(!storage_dir.parent().unwrap().join("escape").exists());
    assert_eq!(dir_entry_count(local.tmp_dir()).await, 0);

    // --- File qua size bi tu choi: 413, khong de lai temp/DB ---
    let small = FileService::new(pool.clone(), blob.clone(), text_config(16)).unwrap();
    let too_big = small
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "big.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(vec![b'a'; 17]),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(too_big, AppError::PayloadTooLarge), "{too_big:?}");
    assert_eq!(too_big.http_status(), 413);
    assert_eq!(file_row_count(&pool).await, 0);
    assert_eq!(dir_entry_count(local.tmp_dir()).await, 0);

    // Dung limit thi duoc.
    let ok = small
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "ok.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(vec![b'a'; 16]),
            },
        )
        .await
        .unwrap();
    assert_eq!(ok.size_bytes, 16);
    assert_eq!(file_row_count(&pool).await, 1);

    // --- MIME khong nam trong allowlist -> 415 ---
    let service =
        FileService::new(pool.clone(), blob.clone(), text_config(4096)).unwrap();
    let bad_mime = service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "run.exe".into(),
                mime: "application/x-msdownload".into(),
                stream: bytes_stream(b"MZ".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_mime, AppError::UnsupportedMediaType));
    assert_eq!(bad_mime.http_status(), 415);

    // Khai bao text/plain nhung noi dung PDF (magic bytes) -> lech MIME 415.
    let mismatch = service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "fake.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"%PDF-1.7 fake".to_vec()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(mismatch, AppError::UnsupportedMediaType));

    // Khai bao application/octet-stream voi noi dung PDF -> luu mime sniffed.
    let sniffed = service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "doc.pdf".into(),
                mime: "application/octet-stream".into(),
                stream: bytes_stream(b"%PDF-1.7 content".to_vec()),
            },
        )
        .await
        .unwrap();
    assert_eq!(sniffed.mime, "application/pdf");

    // Ten goc doc hai khong thanh duong dan; ".." thanh "upload".
    let weird = service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "..".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"weird name".to_vec()),
            },
        )
        .await
        .unwrap();
    assert_eq!(weird.original_name, "upload");
    assert!(!weird.storage_key.contains(".."));
    assert_eq!(dir_entry_count(local.tmp_dir()).await, 0);

    println!("content_files: path traversal bi chan, size 413, MIME 415 OK");
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&storage_dir).await;
}

struct FakeScanner {
    result: Result<ScanStatus, StorageError>,
}

#[async_trait]
impl VirusScanner for FakeScanner {
    async fn scan(&self, _request: ScanRequest) -> Result<ScanStatus, StorageError> {
        self.result.clone()
    }
}

#[tokio::test]
async fn scan_status_hook_blocks_infected_and_failed_download() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let mgr_ctx = ctx_for(fx.org_a, Some(fx.manager_a));

    let storage_dir = temp_storage_dir();
    let blob: Arc<dyn BlobStore> = Arc::new(LocalBlobStore::new(&storage_dir).await.unwrap());

    // Scanner bao clean -> download duoc.
    let clean_service = FileService::new(pool.clone(), blob.clone(), text_config(1024))
        .unwrap()
        .with_scanner(Arc::new(FakeScanner {
            result: Ok(ScanStatus::Clean),
        }));
    let clean = clean_service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "clean.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"clean content".to_vec()),
            },
        )
        .await
        .unwrap();
    assert_eq!(clean.scan_status, ScanStatus::Clean);
    assert!(clean_service.download(&mgr_ctx, clean.id).await.is_ok());

    // Scanner bao infected -> luu infected, download bi 403 (ke ca uploader).
    let infected_service = FileService::new(pool.clone(), blob.clone(), text_config(1024))
        .unwrap()
        .with_scanner(Arc::new(FakeScanner {
            result: Ok(ScanStatus::Infected),
        }));
    let infected = infected_service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "virus.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"eicar test string".to_vec()),
            },
        )
        .await
        .unwrap();
    assert_eq!(infected.scan_status, ScanStatus::Infected);
    let blocked = infected_service
        .download(&mgr_ctx, infected.id)
        .await
        .expect_err("file infected phai bi chan");
    assert_eq!(blocked.http_status(), 403);

    // Scanner loi -> failed, download bi 403; worker mo lai clean thi download duoc.
    let failed_service = FileService::new(pool.clone(), blob.clone(), text_config(1024))
        .unwrap()
        .with_scanner(Arc::new(FakeScanner {
            result: Err(StorageError::Io("scanner down".into())),
        }));
    let failed = failed_service
        .upload(
            &mgr_ctx,
            UploadFileInput {
                course_id: Some(fx.course_a),
                original_name: "unknown.txt".into(),
                mime: "text/plain".into(),
                stream: bytes_stream(b"pending scan".to_vec()),
            },
        )
        .await
        .unwrap();
    assert_eq!(failed.scan_status, ScanStatus::Failed);
    assert_eq!(
        failed_service.download(&mgr_ctx, failed.id).await.unwrap_err().http_status(),
        403
    );

    // Hook cap nhat scan_status (worker quet xong).
    let updated = failed_service
        .update_scan_status(fx.org_a, failed.id, ScanStatus::Clean)
        .await
        .unwrap();
    assert_eq!(updated.scan_status, ScanStatus::Clean);
    assert!(failed_service.download(&mgr_ctx, failed.id).await.is_ok());

    // Scan status trong DB khop.
    let db_status: String = sqlx::query_scalar("select scan_status from roodle_file where id = $1")
        .bind(infected.id.get())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(db_status, "infected");
    // FileId type giu nguyen.
    let _: FileId = infected.id;

    println!("content_files: scan_status hook clean/infected/failed OK");
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&storage_dir).await;
    let _ = fx.course_b;
}
