//! Binary `roodle-worker` — worker nền của core LMS Roodle (P5, order 44).
//!
//! Chạy riêng bằng systemd/container: đọc `roodle_job` bằng
//! `FOR UPDATE SKIP LOCKED`, heartbeat lease, retry/backoff, dead-letter,
//! `spawn_blocking` + semaphore cho tác vụ nặng, graceful shutdown khi nhận
//! SIGINT/SIGTERM. **Không** mở cổng HTTP và **không** gọi `systemd-run`.
//!
//! Cờ:
//! - `--env-file <path>`: nạp biến môi trường từ file.
//! - `--migrate-only`: chỉ chạy migration (`roodle_db::migrations::run`) rồi thoát.
//! - `--once`: xử lý hết job claim được + dispatch outbox đến hạn rồi thoát
//!   (dùng cho lab/CI).
//! - `--worker-id <id>`, `--concurrency <n>`, `--lease-seconds <n>`,
//!   `--poll-ms <n>`, `--retry-backoff-seconds <n>`.
//! - `--outbox-batch-size <n>`, `--outbox-max-attempts <n>`,
//!   `--outbox-backoff-seconds <n>`, `--outbox-poll-ms <n>`.
//!
//! Biến môi trường: `DATABASE_URL` (bắt buộc), `AUTO_MIGRATE=1`,
//! `DATABASE_MAX_CONNECTIONS` (mặc định 5), `ROODLE_WORKER_ID`,
//! `ROODLE_WORKER_CONCURRENCY`, `ROODLE_WORKER_LEASE_SECONDS`,
//! `ROODLE_WORKER_POLL_MS`, `ROODLE_WORKER_RETRY_BACKOFF_SECONDS`.
//! Outbox dispatcher (`roodle_jobs::OutboxDispatcher`) chạy cùng tiến trình,
//! gửi webhook ký HMAC và retry/backoff; tắt bằng `ROODLE_OUTBOX_DISPATCH=0`.
//! Cấu hình: `ROODLE_OUTBOX_BATCH_SIZE` (20), `ROODLE_OUTBOX_MAX_ATTEMPTS` (8),
//! `ROODLE_OUTBOX_BACKOFF_SECONDS` (30), `ROODLE_OUTBOX_POLL_MS` (1000).

use std::time::Duration;

use anyhow::Context;
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_jobs::{DispatcherConfig, OutboxDispatcher, ReqwestTransport};
use roodle_worker::{heartbeat_worker, JobRegistry, JobWorker, WorkerConfig};
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const USAGE: &str = "roodle-worker [--env-file <path>] [--migrate-only] [--once] \
[--worker-id <id>] [--concurrency <n>] [--lease-seconds <n>] [--poll-ms <n>] \
[--retry-backoff-seconds <n>] [--outbox-batch-size <n>] \
[--outbox-max-attempts <n>] [--outbox-backoff-seconds <n>] \
[--outbox-poll-ms <n>]";

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|pos| args.get(pos + 1).cloned())
}

fn arg_u64(args: &[String], flag: &str) -> anyhow::Result<Option<u64>> {
    match arg_value(args, flag) {
        Some(raw) => raw
            .parse::<u64>()
            .with_context(|| {
                tr_fmt(
                    Lang::En,
                    "worker.value_flag_must_be_a_positive_integer_raw",
                    &[("flag", (flag).to_string()), ("raw", (raw).to_string())],
                )
            })
            .map(Some),
        None => Ok(None),
    }
}

fn env_u64(name: &str) -> anyhow::Result<Option<u64>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u64>()
            .with_context(|| {
                tr_fmt(
                    Lang::En,
                    "worker.variable_name_must_be_a_positive_integer_raw",
                    &[("name", (name).to_string()), ("raw", (raw).to_string())],
                )
            })
            .map(Some),
        _ => Ok(None),
    }
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "roodle_worker=info,sqlx=warn".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if let Some(path) = arg_value(&args, "--env-file") {
        dotenvy::from_path(&path).with_context(|| {
            tr_fmt(
                Lang::En,
                "common.cannot_load_environment_variables_from_path",
                &[("path", (path).to_string())],
            )
        })?;
    }

    let database_url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .context(tr(
            Lang::En,
            "worker.missing_database_url_set_in_env_or_env_file",
        ))?;
    let max_connections = env_u64("DATABASE_MAX_CONNECTIONS")?.unwrap_or(5).max(1) as u32;
    let auto_migrate = matches!(
        std::env::var("AUTO_MIGRATE").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    );
    let migrate_only = args.iter().any(|arg| arg == "--migrate-only");
    let once = args.iter().any(|arg| arg == "--once");

    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .connect(&database_url)
        .await
        .context(tr(Lang::En, "worker.cannot_connect_to_the_database"))?;

    if auto_migrate || migrate_only {
        roodle_db::migrations::run(&pool)
            .await
            .context(tr(Lang::En, "common.core_migration_failed"))?;
        tracing::info!("{}", tr(Lang::En, "worker.core_migrations_completed"));
    }
    if migrate_only {
        println!("{}", tr(Lang::En, "worker.migration_complete_migrate_only"));
        return Ok(());
    }

    let worker_id = arg_value(&args, "--worker-id")
        .or_else(|| std::env::var("ROODLE_WORKER_ID").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "worker".to_string());
            format!("{host}-{}", std::process::id())
        });
    let mut config = WorkerConfig::new(worker_id);
    if let Some(value) = arg_u64(&args, "--concurrency")?.or(env_u64("ROODLE_WORKER_CONCURRENCY")?)
    {
        config.concurrency = value.max(1) as usize;
    }
    if let Some(value) =
        arg_u64(&args, "--lease-seconds")?.or(env_u64("ROODLE_WORKER_LEASE_SECONDS")?)
    {
        config.lease_seconds = value.max(1) as i64;
    }
    if let Some(value) = arg_u64(&args, "--poll-ms")?.or(env_u64("ROODLE_WORKER_POLL_MS")?) {
        config.poll_interval = Duration::from_millis(value.max(1));
    }
    if let Some(value) = arg_u64(&args, "--retry-backoff-seconds")?
        .or(env_u64("ROODLE_WORKER_RETRY_BACKOFF_SECONDS")?)
    {
        config.retry_backoff_seconds = value as i64;
    }

    let mut registry = JobRegistry::new();
    // Handler gửi mail qua cổng `Mailer` (lab dùng LogMailer: không mạng, log
    // đã lược secret). Production thay bằng adapter SMTP/SES cùng trait.
    let mailer: std::sync::Arc<dyn roodle_engagement::mail::Mailer> =
        std::sync::Arc::new(roodle_engagement::mail::LogMailer::new());
    roodle_worker::register_mail_handlers(&mut registry, pool.clone(), mailer);
    // Handler mẫu cho smoke test lab.
    registry.register_blocking("noop", |job| {
        tracing::info!(job_id = job.id, org_id = job.org_id, "noop job");
        Ok(())
    });

    let kinds = registry.kinds();
    let worker = JobWorker::new(pool.clone(), registry, config)?;
    tracing::info!(
        worker_id = %worker.config().worker_id,
        concurrency = worker.config().concurrency,
        lease_seconds = worker.config().lease_seconds,
        kinds = ?kinds,
        "{}", tr(Lang::En, "worker.roodle_worker_starting")
    );

    // Heartbeat tiến trình cho `/readyz` (bảng roodle_worker_heartbeat).
    let hb_worker_id = worker.config().worker_id.clone();
    let hb_concurrency = worker.config().concurrency as i32;
    let hb_interval_secs = env_u64("ROODLE_WORKER_HEARTBEAT_SECONDS")?
        .unwrap_or(5)
        .max(1);
    if let Err(error) = heartbeat_worker(&pool, &hb_worker_id, hb_concurrency).await {
        tracing::warn!(error = %error, "{}", tr(Lang::En, "worker.cannot_write_initial_worker_heartbeat"));
    }
    let hb_pool = pool.clone();
    let hb_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(hb_interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(error) = heartbeat_worker(&hb_pool, &hb_worker_id, hb_concurrency).await {
                tracing::warn!(error = %error, "{}", tr(Lang::En, "worker.cannot_write_worker_heartbeat"));
            }
        }
    });

    // Dispatcher outbox -> webhook: chạy cùng tiến trình worker, claim bằng
    // SKIP LOCKED, ký HMAC, retry/backoff, dead-letter; không mở cổng HTTP.
    let outbox_disabled = matches!(
        std::env::var("ROODLE_OUTBOX_DISPATCH").ok().as_deref(),
        Some("0") | Some("false") | Some("FALSE") | Some("no")
    );
    let mut outbox_dispatch: Option<(OutboxDispatcher, Duration)> = if outbox_disabled {
        tracing::info!(
            "{}",
            tr(
                Lang::En,
                "worker.roodle_outbox_dispatch_0_outbox_dispatcher_disabled"
            )
        );
        None
    } else {
        let batch_size = arg_u64(&args, "--outbox-batch-size")?
            .or(env_u64("ROODLE_OUTBOX_BATCH_SIZE")?)
            .unwrap_or(20)
            .max(1) as i64;
        let max_attempts = arg_u64(&args, "--outbox-max-attempts")?
            .or(env_u64("ROODLE_OUTBOX_MAX_ATTEMPTS")?)
            .unwrap_or(8)
            .max(1) as i32;
        let backoff = arg_u64(&args, "--outbox-backoff-seconds")?
            .or(env_u64("ROODLE_OUTBOX_BACKOFF_SECONDS")?)
            .unwrap_or(30) as i64;
        let poll_ms = arg_u64(&args, "--outbox-poll-ms")?
            .or(env_u64("ROODLE_OUTBOX_POLL_MS")?)
            .unwrap_or(1000)
            .max(1);
        let dispatch_config = DispatcherConfig {
            batch_size,
            lease_seconds: 120,
            max_attempts,
            backoff_base_seconds: backoff,
            backoff_max_seconds: backoff.max(3600),
            signature_tolerance_seconds: 300,
        };
        let transport = std::sync::Arc::new(ReqwestTransport::new(10)?);
        let dispatcher = OutboxDispatcher::new(pool.clone(), transport, dispatch_config)?;
        tracing::info!(
            batch_size,
            max_attempts,
            backoff_seconds = backoff,
            poll_ms,
            "{}",
            tr(Lang::En, "worker.outbox_dispatcher_enabled")
        );
        Some((dispatcher, Duration::from_millis(poll_ms)))
    };

    let stats = if once {
        let stats = worker.run_until_idle().await;
        if let Some((dispatcher, _)) = &outbox_dispatch {
            for _ in 0..100 {
                let report = dispatcher.dispatch_once().await?;
                if report.claimed == 0 {
                    break;
                }
                tracing::info!(
                    claimed = report.claimed,
                    processed = report.processed,
                    retried = report.retried,
                    dead_lettered = report.dead_lettered,
                    deliveries_succeeded = report.deliveries_succeeded,
                    deliveries_failed = report.deliveries_failed,
                    deliveries_dead = report.deliveries_dead,
                    "outbox dispatch (--once)"
                );
            }
        }
        stats
    } else {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (outbox_stop_tx, outbox_stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            wait_for_shutdown().await;
            let _ = outbox_stop_tx.send(true);
            let _ = shutdown_tx.send(());
        });
        let outbox_task = outbox_dispatch.take().map(|(dispatcher, poll)| {
            tokio::spawn(run_outbox_loop(dispatcher, poll, outbox_stop_rx))
        });
        let stats = worker
            .run_until(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        if let Some(task) = outbox_task {
            let _ = task.await;
        }
        stats
    };
    hb_task.abort();

    tr_fmt(
        Lang::En,
        "worker.roodle_worker_stopped_claimed_arg0_succeeded_arg1_failed_arg2_dead_arg",
        &[
            ("arg0", (stats.claimed).to_string()),
            ("arg1", (stats.succeeded).to_string()),
            ("arg2", (stats.failed).to_string()),
            ("arg3", (stats.dead).to_string()),
            ("arg4", (stats.reclaimed).to_string()),
            ("arg5", (stats.lost_leases).to_string()),
            ("arg6", (stats.task_errors).to_string()),
        ],
    );
    Ok(())
}

/// Vòng lặp dispatcher outbox: chạy theo nhịp `poll`, dừng êm khi nhận tín
/// hiệu shutdown (dispatch_once đang chạy sẽ hoàn tất trước khi thoát).
async fn run_outbox_loop(
    dispatcher: OutboxDispatcher,
    poll: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(poll) => {}
        }
        if *stop.borrow() {
            break;
        }
        match dispatcher.dispatch_once().await {
            Ok(report) if report.claimed > 0 => tracing::info!(
                claimed = report.claimed,
                processed = report.processed,
                retried = report.retried,
                dead_lettered = report.dead_lettered,
                deliveries_succeeded = report.deliveries_succeeded,
                deliveries_failed = report.deliveries_failed,
                deliveries_dead = report.deliveries_dead,
                "outbox dispatch"
            ),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %error, "{}", tr(Lang::En, "worker.outbox_dispatch_error"))
            }
        }
    }
    tracing::info!("{}", tr(Lang::En, "worker.outbox_dispatcher_stopped"));
}
