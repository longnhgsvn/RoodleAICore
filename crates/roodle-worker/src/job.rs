//! Hàng đợi `roodle_job`: enqueue, claim `FOR UPDATE SKIP LOCKED`, heartbeat,
//! hoàn tất, retry/backoff, dead-letter và thu hồi job hết lease.
//!
//! Bước roadmap `job-worker-binary` (P5, order 44).
//!
//! ## Trạng thái job
//!
//! ```text
//! queued/failed --claim--> running (attempts + 1, locked_at, locked_by)
//! running --complete_job--> succeeded (locked_at/locked_by NULL)
//! running --fail_job, attempts < max_attempts--> failed (next_attempt_at = now + backoff)
//! running --fail_job, attempts >= max_attempts--> dead (giữ dòng, dead-letter)
//! running --lease hết hạn (reclaim_stale_jobs)--> failed hoặc dead (tuỳ attempts)
//! ```
//!
//! ## Không xử lý trùng giữa hai worker
//!
//! `claim_next_job` dùng `SELECT ... FOR UPDATE SKIP LOCKED` trong một câu
//! `UPDATE ... FROM (candidate)` nguyên tử: mỗi dòng `roodle_job` chỉ được một
//! worker claim tại một thời điểm; worker thứ hai bỏ qua dòng đang bị khoá và
//! lấy dòng kế tiếp. `complete_job`/`fail_job` có điều kiện `locked_by = worker`
//! và `status = 'running'` để worker đã mất lease không ghi đè kết quả.
//!
//! ## HTTP handler không spawn job nền
//!
//! Handler HTTP chỉ gọi [`enqueue_job`] / [`enqueue_job_tx`] để ghi một dòng
//! `roodle_job` (có thể kèm transaction nghiệp vụ) rồi trả về; việc thực thi do
//! binary `roodle-worker` chạy riêng đảm nhiệm.

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgPool};

/// Số ký tự tối đa của `roodle_job.error` ghi vào DB.
const MAX_ERROR_CHARS: usize = 500;

/// Trạng thái chuẩn của `roodle_job.status` (khớp CHECK ở migration 0001).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Dead,
}

impl JobStatus {
    /// Giá trị text lưu DB.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Dead => "dead",
        }
    }

    /// Parse text trong DB; `None` nếu không khớp CHECK.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "dead" => Some(Self::Dead),
            _ => None,
        }
    }
}

/// Lỗi của crate `roodle-worker` (tầng DB/hàng đợi).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
    #[error("database error during {operation}: {detail}")]
    Database {
        operation: &'static str,
        detail: String,
    },
    #[error("invalid job: {0}")]
    InvalidJob(String),
    #[error("invalid worker configuration: {0}")]
    Config(String),
}

impl WorkerError {
    fn db(operation: &'static str, error: sqlx::Error) -> Self {
        Self::Database {
            operation,
            detail: error.to_string(),
        }
    }
}

/// Kết quả của crate `roodle-worker`.
pub type WorkerResult<T> = Result<T, WorkerError>;

/// Một dòng `roodle_job` (cột khớp `migrations_core/0001_init.sql` + 0010).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct Job {
    pub id: i64,
    pub org_id: i64,
    pub kind: String,
    pub payload: Value,
    pub status: String,
    pub run_at: DateTime<Utc>,
    pub next_attempt_at: DateTime<Utc>,
    pub attempts: i32,
    pub max_attempts: i32,
    pub locked_at: Option<DateTime<Utc>>,
    pub locked_by: Option<String>,
    pub idempotency_key: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Job {
    /// Trạng thái dạng enum.
    pub fn status_enum(&self) -> Option<JobStatus> {
        JobStatus::parse(&self.status)
    }

    /// Job đã dead-letter.
    pub fn is_dead(&self) -> bool {
        self.status == JobStatus::Dead.as_str()
    }

    /// Job đã thành công.
    pub fn is_succeeded(&self) -> bool {
        self.status == JobStatus::Succeeded.as_str()
    }
}

/// Dữ liệu tạo job mới. Handler HTTP chỉ cần dựng struct này và gọi
/// [`enqueue_job`]/[`enqueue_job_tx`].
#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    pub org_id: i64,
    pub kind: String,
    pub payload: Value,
    pub run_at: Option<DateTime<Utc>>,
    pub max_attempts: i32,
    pub idempotency_key: Option<String>,
}

impl NewJob {
    /// Tạo job với `max_attempts = 5`, payload `{}` nếu cần.
    pub fn new(org_id: i64, kind: impl Into<String>, payload: Value) -> Self {
        Self {
            org_id,
            kind: kind.into(),
            payload,
            run_at: None,
            max_attempts: 5,
            idempotency_key: None,
        }
    }

    /// Đặt số lần thử tối đa.
    pub fn with_max_attempts(mut self, max_attempts: i32) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Đặt khoá idempotency theo org (`UNIQUE (org_id, idempotency_key)`).
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Đặt thời điểm chạy `run_at` (thông tin; worker dùng `next_attempt_at`).
    pub fn with_run_at(mut self, run_at: DateTime<Utc>) -> Self {
        self.run_at = Some(run_at);
        self
    }

    /// Kiểm tra dữ liệu đầu vào trước khi chạm DB (khớp CHECK của schema).
    pub fn validate(&self) -> WorkerResult<()> {
        if !valid_kind(&self.kind) {
            return Err(WorkerError::InvalidJob(tr_fmt(
                Lang::En,
                "worker.kind_arg0_must_match_a_z_a_z0_9_0_63",
                &[("arg0", (self.kind).to_string())],
            )));
        }
        if !self.payload.is_object() {
            return Err(WorkerError::InvalidJob(
                tr(Lang::En, "worker.payload_must_be_a_json_object").to_string(),
            ));
        }
        if self.max_attempts <= 0 {
            return Err(WorkerError::InvalidJob(
                tr(Lang::En, "worker.max_attempts_must_be_0").to_string(),
            ));
        }
        if let Some(key) = &self.idempotency_key {
            if key.trim().is_empty() {
                return Err(WorkerError::InvalidJob(
                    tr(Lang::En, "worker.idempotency_key_must_not_be_empty").to_string(),
                ));
            }
        }
        Ok(())
    }
}

fn valid_kind(kind: &str) -> bool {
    let mut chars = kind.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    let mut len = 1usize;
    for c in chars {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' || c == '-') {
            return false;
        }
        len += 1;
        if len > 64 {
            return false;
        }
    }
    true
}

/// Cắt thông báo lỗi còn tối đa `MAX_ERROR_CHARS` ký tự (an toàn UTF-8).
pub fn truncate_error(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.chars().count() <= MAX_ERROR_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_ERROR_CHARS - 1).collect();
    out.push('…');
    out
}

/// Ghi job mới trong transaction đang mở của caller (`&mut *tx`).
///
/// Idempotent theo `(org_id, idempotency_key)`: nếu đã có job cùng khoá trong
/// org, trả lại dòng hiện có thay vì tạo job trùng.
pub async fn enqueue_job_tx(conn: &mut PgConnection, new: &NewJob) -> WorkerResult<Job> {
    new.validate()?;
    let run_at = new.run_at.unwrap_or_else(Utc::now);
    let row = sqlx::query_as::<_, Job>(
        "INSERT INTO roodle_job \
             (org_id, kind, payload, run_at, next_attempt_at, max_attempts, idempotency_key) \
         VALUES ($1, $2, $3, $4, $4, $5, $6) \
         ON CONFLICT (org_id, idempotency_key) DO UPDATE \
             SET updated_at = roodle_job.updated_at \
         RETURNING *",
    )
    .bind(new.org_id)
    .bind(&new.kind)
    .bind(&new.payload)
    .bind(run_at)
    .bind(new.max_attempts)
    .bind(&new.idempotency_key)
    .fetch_one(conn)
    .await
    .map_err(|e| WorkerError::db("insert roodle_job", e))?;
    Ok(row)
}

/// Ghi job mới bằng một connection ngắn từ pool. HTTP handler chỉ gọi hàm này
/// (hoặc [`enqueue_job_tx`]) rồi trả về; không spawn task nền trong request.
pub async fn enqueue_job(pool: &PgPool, new: &NewJob) -> WorkerResult<Job> {
    new.validate()?;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| WorkerError::db("acquire connection", e))?;
    enqueue_job_tx(&mut conn, new).await
}

/// Đánh dấu dead-letter các job đã hết `max_attempts` nhưng còn ở trạng thái
/// chờ (phòng dữ liệu cũ/ghi tay). Trả số dòng bị đánh dấu.
pub async fn mark_exhausted_jobs_dead(pool: &PgPool) -> WorkerResult<u64> {
    let result = sqlx::query(
        "UPDATE roodle_job \
            SET status = 'dead', \
                error = COALESCE(error, 'het max_attempts'), \
                locked_at = NULL, \
                locked_by = NULL, \
                updated_at = now() \
          WHERE status IN ('queued', 'failed') \
            AND attempts >= max_attempts",
    )
    .execute(pool)
    .await
    .map_err(|e| WorkerError::db("mark exhausted jobs dead", e))?;
    Ok(result.rows_affected())
}

/// Claim job kế tiếp bằng `FOR UPDATE SKIP LOCKED`.
///
/// Điều kiện: `status IN ('queued','failed')`, `next_attempt_at <= now()`,
/// `attempts < max_attempts`. Claim nguyên tử: tăng `attempts`, đặt
/// `status='running'`, `locked_at = now()`, `locked_by = worker_id`. Trả `None`
/// nếu không có job nào sẵn sàng (hoặc worker khác đang giữ tất cả).
pub async fn claim_next_job(
    pool: &PgPool,
    worker_id: &str,
    _lease_seconds: i64,
) -> WorkerResult<Option<Job>> {
    if worker_id.trim().is_empty() {
        return Err(WorkerError::Config(
            tr(Lang::En, "worker.worker_id_must_not_be_empty").to_string(),
        ));
    }
    // Dọn job đã hết lượt thử nhưng còn treo ở trạng thái chờ.
    mark_exhausted_jobs_dead(pool).await?;

    let row = sqlx::query_as::<_, Job>(
        "WITH candidate AS ( \
             SELECT id \
               FROM roodle_job \
              WHERE status IN ('queued', 'failed') \
                AND next_attempt_at <= now() \
                AND attempts < max_attempts \
              ORDER BY next_attempt_at, id \
              FOR UPDATE SKIP LOCKED \
              LIMIT 1 \
         ) \
         UPDATE roodle_job AS j \
            SET status = 'running', \
                attempts = j.attempts + 1, \
                locked_at = now(), \
                locked_by = $1, \
                updated_at = now() \
           FROM candidate \
          WHERE j.id = candidate.id \
         RETURNING j.*",
    )
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| WorkerError::db("claim roodle_job", e))?;
    Ok(row)
}

/// Gia hạn lease (heartbeat): dời `locked_at = now()` cho job đang do worker
/// này giữ. Trả `true` nếu còn giữ lease, `false` nếu lease đã mất (worker khác
/// đã reclaim hoặc job đã xong).
pub async fn heartbeat_job(pool: &PgPool, job_id: i64, worker_id: &str) -> WorkerResult<bool> {
    let result = sqlx::query(
        "UPDATE roodle_job \
            SET locked_at = now(), updated_at = now() \
          WHERE id = $1 AND locked_by = $2 AND status = 'running'",
    )
    .bind(job_id)
    .bind(worker_id)
    .execute(pool)
    .await
    .map_err(|e| WorkerError::db("heartbeat roodle_job", e))?;
    Ok(result.rows_affected() == 1)
}

/// Đánh dấu job thành công. Chỉ worker đang giữ lease mới cập nhật được.
pub async fn complete_job(
    pool: &PgPool,
    job_id: i64,
    worker_id: &str,
) -> WorkerResult<Option<Job>> {
    let row = sqlx::query_as::<_, Job>(
        "UPDATE roodle_job \
            SET status = 'succeeded', \
                error = NULL, \
                locked_at = NULL, \
                locked_by = NULL, \
                updated_at = now() \
          WHERE id = $1 AND locked_by = $2 AND status = 'running' \
         RETURNING *",
    )
    .bind(job_id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| WorkerError::db("complete roodle_job", e))?;
    Ok(row)
}

/// Đánh dấu job thất bại: còn lượt thì `failed` + `next_attempt_at = now + backoff`,
/// hết `max_attempts` thì `dead` (dead-letter, giữ dòng). Chỉ worker đang giữ
/// lease mới cập nhật được.
pub async fn fail_job(
    pool: &PgPool,
    job_id: i64,
    worker_id: &str,
    error: &str,
    retry_backoff_seconds: i64,
) -> WorkerResult<Option<Job>> {
    let backoff = retry_backoff_seconds.max(0);
    let error = truncate_error(error);
    let row = sqlx::query_as::<_, Job>(
        "UPDATE roodle_job \
            SET status = CASE WHEN attempts >= max_attempts THEN 'dead' ELSE 'failed' END, \
                error = $3, \
                locked_at = NULL, \
                locked_by = NULL, \
                next_attempt_at = CASE \
                    WHEN attempts >= max_attempts THEN now() \
                    ELSE now() + ($4::bigint * interval '1 second') \
                END, \
                updated_at = now() \
          WHERE id = $1 AND locked_by = $2 AND status = 'running' \
         RETURNING *",
    )
    .bind(job_id)
    .bind(worker_id)
    .bind(&error)
    .bind(backoff)
    .fetch_optional(pool)
    .await
    .map_err(|e| WorkerError::db("fail roodle_job", e))?;
    Ok(row)
}

/// Thu hồi job đang `running` có lease hết hạn (`locked_at` cũ hơn
/// `lease_seconds`) — dùng khi worker chết không heartbeat. Job còn lượt →
/// `failed` + `next_attempt_at = now()`; hết lượt → `dead`. Trả danh sách job
/// vừa được thu hồi.
pub async fn reclaim_stale_jobs(pool: &PgPool, lease_seconds: i64) -> WorkerResult<Vec<Job>> {
    let lease = lease_seconds.max(1);
    let rows = sqlx::query_as::<_, Job>(
        "WITH stale AS ( \
             SELECT id \
               FROM roodle_job \
              WHERE status = 'running' \
                AND locked_at < now() - ($1::bigint * interval '1 second') \
              FOR UPDATE SKIP LOCKED \
         ) \
         UPDATE roodle_job AS j \
            SET status = CASE WHEN j.attempts >= j.max_attempts THEN 'dead' ELSE 'failed' END, \
                error = 'lease het han: worker khong gui heartbeat', \
                locked_at = NULL, \
                locked_by = NULL, \
                next_attempt_at = now(), \
                updated_at = now() \
           FROM stale \
          WHERE j.id = stale.id \
         RETURNING j.*",
    )
    .bind(lease)
    .fetch_all(pool)
    .await
    .map_err(|e| WorkerError::db("reclaim stale roodle_job", e))?;
    Ok(rows)
}

/// Upsert heartbeat của tiến trình worker vào `roodle_worker_heartbeat`.
///
/// `roodle-worker` gọi định kỳ (`ROODLE_WORKER_HEARTBEAT_SECONDS`, mặc định 5s)
/// để `/readyz` biết worker còn sống. `started_at` giữ lần đầu, `heartbeat_at`
/// cập nhật mỗi lần gọi.
pub async fn heartbeat_worker(
    pool: &PgPool,
    worker_id: &str,
    concurrency: i32,
) -> WorkerResult<()> {
    sqlx::query(
        "INSERT INTO roodle_worker_heartbeat (worker_id, concurrency, started_at, heartbeat_at) \
         VALUES ($1, $2, now(), now()) \
         ON CONFLICT (worker_id) DO UPDATE \
            SET concurrency = EXCLUDED.concurrency, \
                heartbeat_at = now()",
    )
    .bind(worker_id)
    .bind(concurrency.max(1))
    .execute(pool)
    .await
    .map_err(|e| WorkerError::db("heartbeat roodle_worker_heartbeat", e))?;
    Ok(())
}
