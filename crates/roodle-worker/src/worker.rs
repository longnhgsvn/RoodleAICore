//! Vòng lặp worker: registry handler, semaphore giới hạn song song,
//! heartbeat định kỳ, `spawn_blocking` cho tác vụ nặng và graceful shutdown.
//!
//! Bước roadmap `job-worker-binary` (P5, order 44).

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::job::{
    claim_next_job, complete_job, fail_job, heartbeat_job, reclaim_stale_jobs, Job, WorkerError,
    WorkerResult,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Handler xử lý một job. Phải idempotent vì giao ít nhất một lần (at-least-once).
#[async_trait]
pub trait JobHandler: Send + Sync {
    /// Xử lý job; trả `Err(message)` để worker ghi lỗi và retry/dead-letter.
    async fn handle(&self, job: &Job) -> Result<(), String>;
}

/// Handler chạy tác vụ CPU nặng trong `tokio::task::spawn_blocking` để không
/// chặn runtime tokio. Số task đồng thời vẫn bị giới hạn bởi semaphore của
/// [`JobWorker`].
pub struct BlockingHandler<F> {
    func: Arc<F>,
}

impl<F> BlockingHandler<F>
where
    F: Fn(&Job) -> Result<(), String> + Send + Sync + 'static,
{
    /// Bọc hàm chạy trên blocking pool.
    pub fn new(func: F) -> Self {
        Self {
            func: Arc::new(func),
        }
    }
}

#[async_trait]
impl<F> JobHandler for BlockingHandler<F>
where
    F: Fn(&Job) -> Result<(), String> + Send + Sync + 'static,
{
    async fn handle(&self, job: &Job) -> Result<(), String> {
        let func = Arc::clone(&self.func);
        let job = job.clone();
        match tokio::task::spawn_blocking(move || func(&job)).await {
            Ok(result) => result,
            Err(error) => Err(tr_fmt(
                Lang::En,
                "worker.cannot_run_heavy_task_spawn_blocking_error",
                &[("error", (error).to_string())],
            )),
        }
    }
}

/// Bảng ánh xạ `kind` → handler. `kind` không có handler sẽ thất bại và đi
/// theo retry/dead-letter như lỗi xử lý khác.
#[derive(Clone, Default)]
pub struct JobRegistry {
    handlers: HashMap<String, Arc<dyn JobHandler>>,
}

impl JobRegistry {
    /// Registry rỗng.
    pub fn new() -> Self {
        Self::default()
    }

    /// Đăng ký handler cho một `kind`.
    pub fn register(&mut self, kind: impl Into<String>, handler: Arc<dyn JobHandler>) {
        self.handlers.insert(kind.into(), handler);
    }

    /// Đăng ký handler CPU nặng (chạy qua `spawn_blocking`).
    pub fn register_blocking<F>(&mut self, kind: impl Into<String>, func: F)
    where
        F: Fn(&Job) -> Result<(), String> + Send + Sync + 'static,
    {
        self.register(kind, Arc::new(BlockingHandler::new(func)));
    }

    /// Lấy handler theo `kind`.
    pub fn get(&self, kind: &str) -> Option<Arc<dyn JobHandler>> {
        self.handlers.get(kind).cloned()
    }

    /// Danh sách `kind` đã đăng ký (để log lúc khởi động).
    pub fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.handlers.keys().cloned().collect();
        kinds.sort();
        kinds
    }
}

/// Cấu hình worker.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Định danh worker ghi vào `roodle_job.locked_by` (duy nhất mỗi process).
    pub worker_id: String,
    /// Số job xử lý đồng thời tối đa (semaphore).
    pub concurrency: usize,
    /// Thời gian lease (giây); job không heartbeat quá thời gian này bị thu hồi.
    pub lease_seconds: i64,
    /// Chu kỳ poll khi hàng đợi rỗng.
    pub poll_interval: Duration,
    /// Backoff cơ bản (giây) khi job thất bại còn lượt.
    pub retry_backoff_seconds: i64,
    /// Chu kỳ quét job có lease hết hạn.
    pub reclaim_interval: Duration,
}

impl WorkerConfig {
    /// Cấu hình mặc định an toàn cho lab: 4 job song song, lease 60s, poll 500ms,
    /// backoff 10s, quét lease mỗi 5s.
    pub fn new(worker_id: impl Into<String>) -> Self {
        Self {
            worker_id: worker_id.into(),
            concurrency: 4,
            lease_seconds: 60,
            poll_interval: Duration::from_millis(500),
            retry_backoff_seconds: 10,
            reclaim_interval: Duration::from_secs(5),
        }
    }

    /// Chu kỳ heartbeat = lease / 3 (tối thiểu 50ms).
    pub fn heartbeat_interval(&self) -> Duration {
        let lease_ms = (self.lease_seconds.max(1) as u64).saturating_mul(1000);
        Duration::from_millis((lease_ms / 3).max(50))
    }

    /// Kiểm tra cấu hình hợp lệ.
    pub fn validate(&self) -> WorkerResult<()> {
        if self.worker_id.trim().is_empty() {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.worker_id_must_not_be_empty").to_string(),
            ));
        }
        if self.concurrency == 0 {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.concurrency_must_be_1").to_string(),
            ));
        }
        if self.lease_seconds < 1 {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.lease_seconds_must_be_1").to_string(),
            ));
        }
        if self.poll_interval.is_zero() {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.poll_interval_must_be_0").to_string(),
            ));
        }
        if self.retry_backoff_seconds < 0 {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.retry_backoff_seconds_must_be_0").to_string(),
            ));
        }
        if self.reclaim_interval.is_zero() {
            return Err(WorkerError::Config(
                tr(Lang::En, "worker.reclaim_interval_must_be_0").to_string(),
            ));
        }
        Ok(())
    }
}

/// Kết quả một lượt xử lý job (để cộng thống kê).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    Succeeded,
    Failed,
    Dead,
    LostLease,
    TaskError,
}

/// Thống kê một phiên worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerStats {
    pub claimed: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub dead: u64,
    pub reclaimed: u64,
    pub lost_leases: u64,
    pub task_errors: u64,
}

impl WorkerStats {
    fn record(&mut self, outcome: Result<JobOutcome, tokio::task::JoinError>) {
        match outcome {
            Ok(JobOutcome::Succeeded) => self.succeeded += 1,
            Ok(JobOutcome::Failed) => self.failed += 1,
            Ok(JobOutcome::Dead) => self.dead += 1,
            Ok(JobOutcome::LostLease) => self.lost_leases += 1,
            Ok(JobOutcome::TaskError) => self.task_errors += 1,
            Err(error) => {
                self.task_errors += 1;
                tracing::error!(error = %error, "{}", tr(Lang::En, "worker.job_handler_task_terminated_abnormally"));
            }
        }
    }
}

/// Worker đọc `roodle_job` bằng `FOR UPDATE SKIP LOCKED`.
#[derive(Clone)]
pub struct JobWorker {
    pool: PgPool,
    registry: Arc<JobRegistry>,
    config: WorkerConfig,
}

impl JobWorker {
    /// Tạo worker; validate cấu hình.
    pub fn new(pool: PgPool, registry: JobRegistry, config: WorkerConfig) -> WorkerResult<Self> {
        config.validate()?;
        Ok(Self {
            pool,
            registry: Arc::new(registry),
            config,
        })
    }

    /// Cấu hình hiện tại.
    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    /// Chạy cho tới khi hàng đợi hết job claim được và không còn job đang chạy
    /// (dùng cho test và `roodle-worker --once`).
    pub async fn run_until_idle(&self) -> WorkerStats {
        let config = Arc::new(self.config.clone());
        let registry = Arc::clone(&self.registry);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(config.concurrency));
        let mut tasks: JoinSet<JobOutcome> = JoinSet::new();
        let mut stats = WorkerStats::default();

        match reclaim_stale_jobs(&self.pool, config.lease_seconds).await {
            Ok(jobs) if !jobs.is_empty() => {
                stats.reclaimed += jobs.len() as u64;
                tracing::warn!(
                    count = jobs.len(),
                    "{}",
                    tr(Lang::En, "worker.reclaimed_job_with_expired_lease")
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(error = %error, "{}", tr(Lang::En, "worker.failed_to_reclaim_expired_job_lease"))
            }
        }

        loop {
            while let Some(outcome) = tasks.try_join_next() {
                stats.record(outcome);
            }
            let permit = match Arc::clone(&semaphore).acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => break,
            };
            match claim_next_job(&self.pool, &config.worker_id, config.lease_seconds).await {
                Ok(Some(job)) => {
                    stats.claimed += 1;
                    let pool = self.pool.clone();
                    let registry = Arc::clone(&registry);
                    let config = Arc::clone(&config);
                    tasks.spawn(async move {
                        let _permit = permit;
                        execute_job(pool, registry, config, job).await
                    });
                }
                Ok(None) => {
                    drop(permit);
                    if tasks.is_empty() {
                        break;
                    }
                    if let Some(outcome) = tasks.join_next().await {
                        stats.record(outcome);
                    }
                }
                Err(error) => {
                    drop(permit);
                    tracing::error!(error = %error, "{}", tr(Lang::En, "worker.failed_to_claim_job"));
                    break;
                }
            }
        }

        while let Some(outcome) = tasks.join_next().await {
            stats.record(outcome);
        }
        stats
    }

    /// Chạy vòng lặp worker cho tới khi `shutdown` resolve.
    ///
    /// Graceful shutdown: ngừng claim job mới, cho các job đang chạy hoàn tất
    /// (heartbeat vẫn tiếp tục trong lúc xử lý), rồi mới trả về thống kê.
    pub async fn run_until<F>(&self, shutdown: F) -> WorkerStats
    where
        F: Future<Output = ()> + Send,
    {
        let config = Arc::new(self.config.clone());
        let registry = Arc::clone(&self.registry);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(config.concurrency));
        let mut tasks: JoinSet<JobOutcome> = JoinSet::new();
        let mut stats = WorkerStats::default();
        let mut shutdown = Box::pin(shutdown);
        let mut last_reclaim: Option<tokio::time::Instant> = None;

        loop {
            while let Some(outcome) = tasks.try_join_next() {
                stats.record(outcome);
            }

            let need_reclaim = last_reclaim
                .map(|at| at.elapsed() >= config.reclaim_interval)
                .unwrap_or(true);
            if need_reclaim {
                match reclaim_stale_jobs(&self.pool, config.lease_seconds).await {
                    Ok(jobs) if !jobs.is_empty() => {
                        stats.reclaimed += jobs.len() as u64;
                        tracing::warn!(
                            count = jobs.len(),
                            "{}",
                            tr(Lang::En, "worker.reclaimed_job_with_expired_lease")
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(error = %error, "{}", tr(Lang::En, "worker.failed_to_reclaim_expired_job_lease"))
                    }
                }
                last_reclaim = Some(tokio::time::Instant::now());
            }

            let permit = tokio::select! {
                biased;
                _ = &mut shutdown => break,
                permit = Arc::clone(&semaphore).acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => break,
                },
            };

            match claim_next_job(&self.pool, &config.worker_id, config.lease_seconds).await {
                Ok(Some(job)) => {
                    stats.claimed += 1;
                    let pool = self.pool.clone();
                    let registry = Arc::clone(&registry);
                    let config = Arc::clone(&config);
                    tasks.spawn(async move {
                        let _permit = permit;
                        execute_job(pool, registry, config, job).await
                    });
                }
                Ok(None) => {
                    drop(permit);
                    tokio::select! {
                        biased;
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(config.poll_interval) => {}
                    }
                }
                Err(error) => {
                    drop(permit);
                    tracing::error!(error = %error, "{}", tr(Lang::En, "worker.failed_to_claim_job"));
                    tokio::select! {
                        biased;
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(config.poll_interval) => {}
                    }
                }
            }
        }

        tracing::info!(
            worker_id = %config.worker_id,
            in_flight = tasks.len(),
            "{}", tr(Lang::En, "worker.stopped_claiming_new_jobs_waiting_for_running_jobs_to_finish")
        );
        while let Some(outcome) = tasks.join_next().await {
            stats.record(outcome);
        }
        stats
    }
}

/// Chạy một job: heartbeat định kỳ, gọi handler, ghi kết quả vào DB.
async fn execute_job(
    pool: PgPool,
    registry: Arc<JobRegistry>,
    config: Arc<WorkerConfig>,
    job: Job,
) -> JobOutcome {
    let Some(handler) = registry.get(&job.kind) else {
        let message = tr_fmt(
            Lang::En,
            "worker.no_handler_for_kind_arg0",
            &[("arg0", (job.kind).to_string())],
        );
        tracing::error!(job_id = job.id, kind = %job.kind, error = %message, "khong co handler cho kind");
        return finish_failure(&pool, &config, job, message).await;
    };

    // Heartbeat: gia hạn lease định kỳ để worker khác không reclaim job đang chạy.
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let hb_pool = pool.clone();
    let hb_worker_id = config.worker_id.clone();
    let hb_job_id = job.id;
    let hb_interval = config.heartbeat_interval();
    let heartbeat = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(hb_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Bỏ tick đầu tiên (xảy ra ngay lập tức); claim vừa đặt locked_at = now().
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    match heartbeat_job(&hb_pool, hb_job_id, &hb_worker_id).await {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::warn!(job_id = hb_job_id, "{}", tr(Lang::En, "worker.lost_lease_during_heartbeat"));
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(job_id = hb_job_id, error = %error, "{}", tr(Lang::En, "worker.heartbeat_error"));
                        }
                    }
                }
            }
        }
    });

    let result = handler.handle(&job).await;
    let _ = stop_tx.send(true);
    let _ = heartbeat.await;

    match result {
        Ok(()) => match complete_job(&pool, job.id, &config.worker_id).await {
            Ok(Some(_)) => JobOutcome::Succeeded,
            Ok(None) => {
                tracing::warn!(
                    job_id = job.id,
                    "{}",
                    tr(Lang::En, "worker.lost_lease_before_completing_job")
                );
                JobOutcome::LostLease
            }
            Err(error) => {
                tracing::error!(job_id = job.id, error = %error, "{}", tr(Lang::En, "worker.failed_to_record_success_result"));
                JobOutcome::TaskError
            }
        },
        Err(message) => {
            tracing::warn!(job_id = job.id, kind = %job.kind, error = %message, "{}", tr(Lang::En, "worker.job_failed"));
            finish_failure(&pool, &config, job, message).await
        }
    }
}

async fn finish_failure(
    pool: &PgPool,
    config: &WorkerConfig,
    job: Job,
    message: String,
) -> JobOutcome {
    match fail_job(
        pool,
        job.id,
        &config.worker_id,
        &message,
        config.retry_backoff_seconds,
    )
    .await
    {
        Ok(Some(updated)) => {
            if updated.is_dead() {
                JobOutcome::Dead
            } else {
                JobOutcome::Failed
            }
        }
        Ok(None) => {
            tracing::warn!(
                job_id = job.id,
                "{}",
                tr(Lang::En, "worker.lost_lease_before_recording_job_failure")
            );
            JobOutcome::LostLease
        }
        Err(error) => {
            tracing::error!(job_id = job.id, error = %error, "{}", tr(Lang::En, "worker.failed_to_record_failed_status"));
            JobOutcome::TaskError
        }
    }
}
