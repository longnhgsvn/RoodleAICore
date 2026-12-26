//! Handler gửi mail cho `roodle-worker`: nối `roodle_job` với cổng `Mailer`
//! của `roodle-engagement`.
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! Job kind:
//! - `mail.send`: payload `{ "mail_id": <i64> }` — gửi đúng một mail trong
//!   `roodle_mail_message` qua `Mailer`, ghi `roodle_mail_log` (không secret).
//! - `mail.queue.process`: payload `{ "limit": <usize> }` (tuỳ chọn, mặc định
//!   20) — claim tối đa `limit` mail đang chờ và gửi.
//!
//! HTTP handler không gửi mail trực tiếp: chỉ enqueue `roodle_mail_message`
//! và (nếu cần) enqueue job `mail.send`; worker chạy riêng tiêu thụ job.

use std::sync::Arc;

use async_trait::async_trait;
use roodle_engagement::mail::{deliver_mail_by_id, process_queue_batch, MailDelivery, Mailer};
use sqlx::PgPool;

use crate::job::Job;
use crate::worker::{JobHandler, JobRegistry};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Job kind gửi một mail theo `mail_id`.
pub const JOB_MAIL_SEND: &str = "mail.send";
/// Job kind xử lý batch hàng đợi mail.
pub const JOB_MAIL_QUEUE_PROCESS: &str = "mail.queue.process";

/// Số mail tối đa mỗi batch `mail.queue.process` khi payload không ghi `limit`.
pub const DEFAULT_MAIL_BATCH_LIMIT: usize = 20;

fn worker_id_of(job: &Job) -> String {
    job.locked_by
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("worker-{}", std::process::id()))
}

/// Handler job `mail.send`.
pub struct MailSendHandler {
    pool: PgPool,
    mailer: Arc<dyn Mailer>,
}

impl MailSendHandler {
    /// Tạo handler từ pool và cổng `Mailer` được tiêm.
    pub fn new(pool: PgPool, mailer: Arc<dyn Mailer>) -> Self {
        Self { pool, mailer }
    }
}

#[async_trait]
impl JobHandler for MailSendHandler {
    async fn handle(&self, job: &Job) -> Result<(), String> {
        let mail_id = job
            .payload
            .get("mail_id")
            .and_then(|value| value.as_i64())
            .ok_or_else(|| {
                tr(Lang::En, "worker.mail_send_payload_is_missing_mail_id").to_string()
            })?;
        if mail_id <= 0 {
            return Err(tr(Lang::En, "worker.mail_send_payload_mail_id_must_be_0").to_string());
        }
        let worker_id = worker_id_of(job);
        let delivery = deliver_mail_by_id(&self.pool, self.mailer.as_ref(), mail_id, &worker_id)
            .await
            .map_err(|error| {
                tr_fmt(
                    Lang::En,
                    "worker.mail_send_infrastructure_error_error",
                    &[("error", (error).to_string())],
                )
            })?;
        match delivery {
            MailDelivery::Sent(row) => {
                tracing::info!(
                    job_id = job.id,
                    mail_id = row.id,
                    "{}",
                    tr(Lang::En, "worker.mail_send_sent")
                );
                Ok(())
            }
            MailDelivery::Skipped => {
                tracing::info!(
                    job_id = job.id,
                    mail_id,
                    "{}",
                    tr(
                        Lang::En,
                        "worker.mail_send_skipped_mail_already_sent_no_longer_pending"
                    )
                );
                Ok(())
            }
            MailDelivery::Retry(row) => {
                // Mail còn lượt: hàng đợi tự hẹn lại theo backoff; job coi như
                // đã xử lý lượt này để không nhân đôi retry với job queue.
                tracing::warn!(
                    job_id = job.id,
                    mail_id = row.id,
                    attempts = row.attempts,
                    "{}",
                    tr(
                        Lang::En,
                        "worker.mail_send_temporary_error_mail_will_retry_with_backoff"
                    )
                );
                Ok(())
            }
            MailDelivery::Dead(row) => Err(tr_fmt(
                Lang::En,
                "worker.mail_arg0_dead_lettered_after_arg1_attempts",
                &[
                    ("arg0", (row.id).to_string()),
                    ("arg1", (row.attempts).to_string()),
                ],
            )),
        }
    }
}

/// Handler job `mail.queue.process`: claim và gửi tối đa `limit` mail chờ.
pub struct MailQueueProcessHandler {
    pool: PgPool,
    mailer: Arc<dyn Mailer>,
}

impl MailQueueProcessHandler {
    /// Tạo handler từ pool và cổng `Mailer`.
    pub fn new(pool: PgPool, mailer: Arc<dyn Mailer>) -> Self {
        Self { pool, mailer }
    }
}

#[async_trait]
impl JobHandler for MailQueueProcessHandler {
    async fn handle(&self, job: &Job) -> Result<(), String> {
        let limit = job
            .payload
            .get("limit")
            .and_then(|value| value.as_u64())
            .map(|raw| raw.clamp(1, 100) as usize)
            .unwrap_or(DEFAULT_MAIL_BATCH_LIMIT);
        let worker_id = worker_id_of(job);
        let report = process_queue_batch(&self.pool, self.mailer.as_ref(), &worker_id, limit)
            .await
            .map_err(|error| {
                tr_fmt(
                    Lang::En,
                    "worker.mail_queue_process_infrastructure_error_error",
                    &[("error", (error).to_string())],
                )
            })?;
        tracing::info!(
            job_id = job.id,
            sent = report.sent,
            retry = report.retry,
            dead = report.dead,
            "mail.queue.process xong batch"
        );
        Ok(())
    }
}

/// Đăng ký handler mail vào registry của worker.
pub fn register_mail_handlers(registry: &mut JobRegistry, pool: PgPool, mailer: Arc<dyn Mailer>) {
    registry.register(
        JOB_MAIL_SEND,
        Arc::new(MailSendHandler::new(pool.clone(), Arc::clone(&mailer))),
    );
    registry.register(
        JOB_MAIL_QUEUE_PROCESS,
        Arc::new(MailQueueProcessHandler::new(pool, mailer)),
    );
}
