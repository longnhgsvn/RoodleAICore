//! `roodle-worker` — binary worker nền của core LMS (MIT, schema `roodle_*`).
//!
//! Bước roadmap `job-worker-binary` (P5, order 44):
//! - [`job`]: hàng đợi `roodle_job` — enqueue idempotent theo
//!   `(org_id, idempotency_key)`, claim bằng `FOR UPDATE SKIP LOCKED`, heartbeat
//!   lease (`locked_at`/`locked_by`), hoàn tất, retry/backoff, dead-letter và thu
//!   hồi job có lease hết hạn.
//! - [`worker`]: vòng lặp worker `JobWorker` — giới hạn song song bằng
//!   `tokio::sync::Semaphore`, chạy tác vụ CPU nặng qua
//!   `tokio::task::spawn_blocking` ([`BlockingHandler`]), heartbeat định kỳ và
//!   graceful shutdown (ngừng claim, chờ job đang chạy xong).
//!
//! Quy tắc bảo mật/vận hành:
//! - HTTP handler **không** được spawn job nền hay gọi `systemd-run`; handler chỉ
//!   ghi dòng `roodle_job` ([`enqueue_job`]/[`enqueue_job_tx`]) rồi trả về.
//!   Binary `roodle-worker` chạy riêng bằng systemd/container.
//! - Worker không mở cổng HTTP và không phụ thuộc `axum`/`askama`.

pub mod job;
pub mod mail;
pub mod worker;

pub use job::{
    claim_next_job, complete_job, enqueue_job, enqueue_job_tx, fail_job, heartbeat_job,
    heartbeat_worker, reclaim_stale_jobs, Job, JobStatus, NewJob, WorkerError, WorkerResult,
};
pub use mail::{
    register_mail_handlers, MailQueueProcessHandler, MailSendHandler, DEFAULT_MAIL_BATCH_LIMIT,
    JOB_MAIL_QUEUE_PROCESS, JOB_MAIL_SEND,
};
pub use worker::{
    BlockingHandler, JobHandler, JobOutcome, JobRegistry, JobWorker, WorkerConfig, WorkerStats,
};
