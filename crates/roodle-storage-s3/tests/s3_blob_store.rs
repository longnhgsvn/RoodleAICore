//! Test adapter S3: mock S3 HTTP server (put/get/delete/stage/commit/abort),
//! chống lộ secret, và test MinIO thật khi có biến môi trường.
//!
//! MinIO (tùy chọn, bỏ qua nếu không cấu hình):
//! ```bash
//! ROODLE_S3_TEST_ENDPOINT=http://127.0.0.1:9000 ROODLE_S3_TEST_BUCKET=roodle-lab \
//! ROODLE_S3_TEST_ACCESS_KEY=... ROODLE_S3_TEST_SECRET_KEY=... \
//!   ./scripts/cargo.sh test -p roodle-storage-s3 --test s3_blob_store -- --nocapture
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use roodle_storage::blob::{bytes_stream, read_stream, BlobStore};
use roodle_storage::error::StorageError;
use roodle_storage_s3::{S3BlobStore, S3Config, S3Credentials};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    authorization: String,
    content_sha256: Option<String>,
    host: Option<String>,
}

#[derive(Default)]
struct MockState {
    objects: HashMap<String, Vec<u8>>,
    requests: Vec<RecordedRequest>,
}

struct MockS3 {
    endpoint: String,
    state: Arc<Mutex<MockState>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MockS3 {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let shared = state.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let state = shared.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, state).await;
                        });
                    }
                }
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            state,
            shutdown: Some(tx),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl Drop for MockS3 {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    if method == "HEAD" {
        body.clear();
    } else {
        while body.len() < content_length {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_length);
    }
    Some((method, path, headers, body))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    body: &[u8],
    content_length_override: Option<usize>,
) -> std::io::Result<()> {
    let len = content_length_override.unwrap_or(body.len());
    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    let Some((method, path, headers, body)) = read_http_request(&mut stream).await else {
        return Ok(());
    };
    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    let content_sha256 = headers.get("x-amz-content-sha256").cloned();

    // Mock kiểm tra tối thiểu chữ ký đã gửi: có SigV4 + access key + header hash.
    let auth_ok = authorization.starts_with("AWS4-HMAC-SHA256 Credential=test-access-key/")
        && authorization.contains("SignedHeaders=")
        && authorization.contains("Signature=")
        && headers.contains_key("x-amz-date")
        && content_sha256.is_some();
    if !auth_ok {
        write_response(&mut stream, "403 Forbidden", b"missing sigv4", None).await?;
        return Ok(());
    }
    if method == "PUT" {
        let expected = roodle_storage_s3::sha256_hex(&body);
        if content_sha256.as_deref() != Some(expected.as_str()) {
            write_response(&mut stream, "400 Bad Request", b"hash mismatch", None).await?;
            return Ok(());
        }
    }

    let response = {
        let mut guard = state.lock().unwrap();
        guard.requests.push(RecordedRequest {
            method: method.clone(),
            path: path.clone(),
            authorization,
            content_sha256,
            host: headers.get("host").cloned(),
        });

        match method.as_str() {
            "PUT" => {
                guard.objects.insert(path.clone(), body);
                ("200 OK".to_string(), Vec::new())
            }
            "GET" => match guard.objects.get(&path) {
                Some(data) => ("200 OK".to_string(), data.clone()),
                None => ("404 Not Found".to_string(), Vec::new()),
            },
            "HEAD" => match guard.objects.get(&path) {
                Some(data) => ("200 OK".to_string(), data.clone()),
                None => ("404 Not Found".to_string(), Vec::new()),
            },
            "DELETE" => {
                guard.objects.remove(&path);
                ("204 No Content".to_string(), Vec::new())
            }
            _ => ("405 Method Not Allowed".to_string(), Vec::new()),
        }
    };

    match method.as_str() {
        "HEAD" => {
            // HEAD không gửi body nhưng Content-Length là kích thước đối tượng.
            write_response(&mut stream, &response.0, &[], Some(response.1.len())).await?;
        }
        _ => write_response(&mut stream, &response.0, &response.1, None).await?,
    }
    Ok(())
}

fn test_store_config(
    endpoint: &str,
    stage_dir: &str,
    prefix: Option<&str>,
    path_style: bool,
) -> S3Config {
    S3Config::new(
        endpoint,
        "roodle-lab",
        "us-east-1",
        S3Credentials {
            access_key: "test-access-key".to_string(),
            secret_key: "test-secret-key-KHONG-LO".to_string(),
            session_token: None,
        },
        prefix.map(str::to_string),
        path_style,
        Some(stage_dir.to_string()),
    )
    .unwrap()
}

fn temp_stage_dir(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "roodle-storage-s3-test-{tag}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    dir.to_string_lossy().to_string()
}

#[tokio::test]
async fn mock_put_get_delete_roundtrip() {
    let mock = MockS3::start().await;
    let stage = temp_stage_dir("roundtrip");
    let store = S3BlobStore::new(test_store_config(
        &mock.endpoint,
        &stage,
        Some("roodle"),
        true,
    ))
    .await
    .unwrap();
    let key = "1/ab/sha-file";
    let content = b"noi dung bai giang S3 adapter".to_vec();

    let meta = store.put(key, &content).await.unwrap();
    assert_eq!(meta.key, key);
    assert_eq!(meta.size_bytes, content.len() as u64);
    assert_eq!(meta.sha256, roodle_storage_s3::sha256_hex(&content));
    assert!(store.exists(key).await.unwrap());

    let mut stream = store.get(key).await.unwrap();
    let downloaded = read_stream(&mut stream, 1024 * 1024).await.unwrap();
    assert_eq!(downloaded, content);

    store.delete(key).await.unwrap();
    assert!(!store.exists(key).await.unwrap());
    assert!(matches!(
        store.get(key).await,
        Err(StorageError::NotFound(_))
    ));
    // delete idempotent
    store.delete(key).await.unwrap();

    // Khóa được đưa lên đúng path-style bucket + prefix.
    let requests = mock.requests();
    assert!(requests
        .iter()
        .all(|req| req.path.starts_with("/roodle-lab/roodle/")));
    assert!(requests.iter().any(|req| req.method == "PUT"));
    assert!(requests.iter().any(|req| req.method == "GET"));
    assert!(requests.iter().any(|req| req.method == "DELETE"));
    assert!(requests
        .iter()
        .all(|req| req.host.as_deref() == mock.endpoint.strip_prefix("http://")));
    assert!(requests.iter().all(|req| req
        .authorization
        .starts_with("AWS4-HMAC-SHA256 Credential=test-access-key/")));
    assert!(requests.iter().any(|req| req.content_sha256.as_deref()
        == Some(roodle_storage_s3::sha256_hex(&content).as_str())));

    // Khóa không hợp lệ bị chặn trước khi gọi mạng.
    assert!(matches!(
        store.put("../escape", b"x").await,
        Err(StorageError::InvalidKey(_))
    ));
    assert!(matches!(
        store.get("/etc/passwd").await,
        Err(StorageError::InvalidKey(_))
    ));
    let _ = std::fs::remove_dir_all(&stage);
}

#[tokio::test]
async fn mock_stage_commit_abort_and_size_limit() {
    let mock = MockS3::start().await;
    let stage = temp_stage_dir("stage");
    let store = S3BlobStore::new(test_store_config(&mock.endpoint, &stage, None, true))
        .await
        .unwrap();
    let payload = b"%PDF-1.7 fake pdf bytes".to_vec();

    // vượt max_bytes -> TooLarge, không tạo object
    let too_big = store.stage(bytes_stream(payload.clone()), 4).await;
    assert!(matches!(too_big, Err(StorageError::TooLarge { limit: 4 })));

    // stage + commit
    let staged = store
        .stage(bytes_stream(payload.clone()), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(staged.size_bytes, payload.len() as u64);
    assert_eq!(staged.sha256, roodle_storage_s3::sha256_hex(&payload));
    assert_eq!(&staged.sniff[..5], b"%PDF-");
    // tệp tạm tồn tại trước commit
    let tmp_file = std::path::Path::new(&stage).join(format!("{}.part", staged.token));
    assert!(tmp_file.exists());
    let meta = store.commit(staged, "2/cd/staged-file").await.unwrap();
    assert_eq!(meta.size_bytes, payload.len() as u64);
    assert!(
        !tmp_file.exists(),
        "temporary file must be deleted after commit"
    );

    let mut stream = store.get("2/cd/staged-file").await.unwrap();
    assert_eq!(
        read_stream(&mut stream, 1024 * 1024).await.unwrap(),
        payload
    );

    // abort xóa tệp tạm, không tạo object
    let aborted = store
        .stage(bytes_stream(b"aborted".to_vec()), 1024)
        .await
        .unwrap();
    let aborted_tmp = std::path::Path::new(&stage).join(format!("{}.part", aborted.token));
    assert!(aborted_tmp.exists());
    let token = aborted.token.clone();
    store.abort(aborted).await;
    assert!(!aborted_tmp.exists());
    assert!(!store.exists(&format!("2/cd/{token}")).await.unwrap());
    let _ = std::fs::remove_dir_all(&stage);
}

#[tokio::test]
async fn virtual_host_style_builds_bucket_subdomain() {
    let mock = MockS3::start().await;
    let stage = temp_stage_dir("vhost");
    let store = S3BlobStore::new(test_store_config(&mock.endpoint, &stage, None, false))
        .await
        .unwrap();
    // Mock bind 127.0.0.1 nên bucket.127.0.0.1 không phân giải được;
    // chỉ kiểm tra lỗi mạng không chứa secret (path-style được kiểm ở test trên).
    let err = store.put("1/ab/file", b"x").await;
    assert!(err.is_err());
    let text = err.unwrap_err().to_string();
    assert!(!text.contains("test-secret-key-KHONG-LO"), "{text}");
    assert!(!text.contains("test-access-key"), "{text}");
    let _ = std::fs::remove_dir_all(&stage);
}

#[tokio::test]
async fn khong_lo_secret_trong_debug_va_loi() {
    let stage = temp_stage_dir("secret");
    // Endpoint đóng (port 1) -> lỗi mạng; thông báo không được chứa credential.
    let config = test_store_config("http://127.0.0.1:1", &stage, None, true);
    let store = S3BlobStore::new(config).await.unwrap();
    let debug_store = format!("{store:?}");
    let debug_config = format!("{:?}", store.config());
    assert!(
        !debug_store.contains("test-secret-key-KHONG-LO"),
        "{debug_store}"
    );
    assert!(!debug_store.contains("test-access-key"), "{debug_store}");
    assert!(
        !debug_config.contains("test-secret-key-KHONG-LO"),
        "{debug_config}"
    );
    assert!(!debug_config.contains("test-access-key"), "{debug_config}");

    let err = store
        .put("1/ab/file", b"data")
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains("test-secret-key-KHONG-LO"), "{err}");
    assert!(!err.contains("test-access-key"), "{err}");
    assert!(err.contains("S3 PUT"), "{err}");
    let _ = std::fs::remove_dir_all(&stage);
}

/// Chạy thật với MinIO nếu có biến môi trường; không có thì in SKIP (pass).
#[tokio::test]
async fn minio_roundtrip_if_configured() {
    let (Some(endpoint), Some(bucket), Some(access), Some(secret)) = (
        std::env::var("ROODLE_S3_TEST_ENDPOINT").ok(),
        std::env::var("ROODLE_S3_TEST_BUCKET").ok(),
        std::env::var("ROODLE_S3_TEST_ACCESS_KEY").ok(),
        std::env::var("ROODLE_S3_TEST_SECRET_KEY").ok(),
    ) else {
        eprintln!("SKIP minio_roundtrip_if_configured: ROODLE_S3_TEST_* is not configured");
        return;
    };
    let stage = temp_stage_dir("minio");
    let config = S3Config::new(
        endpoint,
        bucket,
        std::env::var("ROODLE_S3_TEST_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
        S3Credentials {
            access_key: access,
            secret_key: secret,
            session_token: None,
        },
        Some("roodle-test".to_string()),
        true,
        Some(stage.clone()),
    )
    .unwrap();
    let store = S3BlobStore::new(config).await.unwrap();
    let key = format!("it/{}", uuid::Uuid::new_v4().simple());
    let payload = b"minio roundtrip payload".to_vec();
    store.put(&key, &payload).await.unwrap();
    assert!(store.exists(&key).await.unwrap());
    let mut stream = store.get(&key).await.unwrap();
    assert_eq!(
        read_stream(&mut stream, 1024 * 1024).await.unwrap(),
        payload
    );
    store.delete(&key).await.unwrap();
    assert!(!store.exists(&key).await.unwrap());
    let _ = std::fs::remove_dir_all(&stage);
}
