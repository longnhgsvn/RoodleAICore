// Test tich hop worker nen (roadmap `job-worker-binary`, P5 order 44,
// deliverable `tests/job_worker.rs`).
//
// File nay la nguon chinh; crate `roodle-worker` nhung qua
// `crates/roodle-worker/tests/job_worker.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-worker --test job_worker \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// 1. Worker claim job, retry theo backoff va dead-letter dung attempt/error/lock.
// 2. Hai worker chay dong thoi khong xu ly trung cung job (FOR UPDATE SKIP LOCKED).
// 3. Heartbeat gia han lease; reclaim stale lease -> failed/dead dung luot.
// 4. Semaphore + spawn_blocking gioi han so job CPU nang chay dong thoi.
// 5. Graceful shutdown: job dang chay hoan tat, job moi khong bi claim.
// 6. Enqueue idempotent theo (org_id, idempotency_key) + cung transaction;
//    HTTP handler chi ghi roodle_job, khong phu thuoc/spawn worker hay systemd-run.
// 7. Job khong co handler di theo retry/dead-letter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roodle_worker::{
    claim_next_job, complete_job, enqueue_job, enqueue_job_tx, heartbeat_job, reclaim_stale_jobs,
    Job, JobHandler, JobRegistry, JobStatus, JobWorker, NewJob, WorkerConfig,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "job_worker: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(12)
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
    println!("job_worker: using database={db_name}");
    Some(pool)
}

fn db_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Chay migration (idempotent) de co migration 0010 (`next_attempt_at`), roi
/// don sach `roodle_job` cua DB test (chi DB lab roodle_test).
async fn prepare_db(pool: &PgPool) {
    roodle_db::migrations::run(pool)
        .await
        .expect("migrator run phai thanh cong");
    sqlx::query("delete from roodle_job")
        .execute(pool)
        .await
        .expect("don sach roodle_job test");
}

async fn seed_org(pool: &PgPool, slug: &str) -> i64 {
    sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
        .bind(format!("{slug}-{}", std::process::id()))
        .bind(format!("Org {slug}"))
        .fetch_one(pool)
        .await
        .expect("insert org")
}

fn test_config(worker_id: &str, concurrency: usize) -> WorkerConfig {
    WorkerConfig {
        worker_id: worker_id.to_string(),
        concurrency,
        lease_seconds: 30,
        poll_interval: Duration::from_millis(20),
        retry_backoff_seconds: 60,
        reclaim_interval: Duration::from_secs(30),
    }
}

async fn fetch_job(pool: &PgPool, id: i64) -> Job {
    sqlx::query_as::<_, Job>("select * from roodle_job where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("doc roodle_job")
}

async fn make_due_now(pool: &PgPool, id: i64) {
    sqlx::query(
        "update roodle_job set next_attempt_at = now() - interval '1 second' where id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("dat next_attempt_at qua khu");
}

// ===========================================================================
// 1. Claim, retry, dead-letter, success
// ===========================================================================

#[tokio::test]
async fn claim_retry_dead_letter_and_success() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-retry").await;

    let failing = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.fail", serde_json::json!({"n": 1}))
            .with_max_attempts(3)
            .with_idempotency_key("retry-1"),
    )
    .await
    .expect("enqueue job fail");
    let completing = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.ok", serde_json::json!({"n": 2}))
            .with_max_attempts(1)
            .with_idempotency_key("ok-1"),
    )
    .await
    .expect("enqueue job ok");
    assert_eq!(failing.status, "queued");
    assert_eq!(failing.attempts, 0);

    let mut registry = JobRegistry::new();
    registry.register_blocking("test.fail", |job| {
        Err(format!("bộ xử lý fail lần {}", job.attempts))
    });
    registry.register_blocking("test.ok", |_job| Ok(()));
    let worker = JobWorker::new(pool.clone(), registry.clone(), test_config("w-retry", 2))
        .expect("tao worker");

    // Lan 1: job ok thanh cong, job fail retry (attempts=1, failed, hen lai 60s).
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.claimed, 2, "lan 1 phai claim 2 job: {stats:?}");
    assert_eq!(stats.succeeded, 1, "1 job ok: {stats:?}");
    assert_eq!(stats.failed, 1, "1 job fail: {stats:?}");
    assert_eq!(stats.dead, 0);

    let ok_row = fetch_job(&pool, completing.id).await;
    assert_eq!(ok_row.status, "succeeded");
    assert_eq!(ok_row.attempts, 1);
    assert_eq!(ok_row.locked_at, None);
    assert_eq!(ok_row.locked_by, None);
    assert_eq!(ok_row.error, None);

    let fail_row = fetch_job(&pool, failing.id).await;
    assert_eq!(fail_row.status, "failed");
    assert_eq!(fail_row.attempts, 1);
    assert_eq!(fail_row.locked_at, None);
    assert_eq!(fail_row.locked_by, None);
    assert_eq!(fail_row.error.as_deref(), Some("bộ xử lý fail lần 1"));
    assert!(
        fail_row.next_attempt_at > chrono::Utc::now() + chrono::Duration::seconds(30),
        "phai hen lai theo backoff 60s, next_attempt_at={}",
        fail_row.next_attempt_at
    );

    // Chua toi hen -> khong claim lai.
    let idle = worker.run_until_idle().await;
    assert_eq!(
        idle.claimed, 0,
        "job dang backoff khong duoc claim: {idle:?}"
    );

    // Lan 2: cho job den han -> attempts=2, van failed.
    make_due_now(&pool, failing.id).await;
    let stats2 = worker.run_until_idle().await;
    assert_eq!(stats2.claimed, 1);
    assert_eq!(stats2.failed, 1);
    let fail_row2 = fetch_job(&pool, failing.id).await;
    assert_eq!(fail_row2.status, "failed");
    assert_eq!(fail_row2.attempts, 2);
    assert_eq!(fail_row2.error.as_deref(), Some("bộ xử lý fail lần 2"));

    // Lan 3: cham max_attempts=3 -> dead-letter, giu dong, khong claim nua.
    make_due_now(&pool, failing.id).await;
    let stats3 = worker.run_until_idle().await;
    assert_eq!(stats3.claimed, 1);
    assert_eq!(stats3.dead, 1, "lan 3 phai dead-letter: {stats3:?}");
    assert_eq!(stats3.failed, 0);

    let dead_row = fetch_job(&pool, failing.id).await;
    assert_eq!(dead_row.status, JobStatus::Dead.as_str());
    assert!(dead_row.is_dead());
    assert_eq!(dead_row.attempts, 3);
    assert_eq!(dead_row.max_attempts, 3);
    assert_eq!(dead_row.locked_at, None);
    assert_eq!(dead_row.locked_by, None);
    assert_eq!(dead_row.error.as_deref(), Some("bộ xử lý fail lần 3"));

    make_due_now(&pool, failing.id).await;
    let stats4 = worker.run_until_idle().await;
    assert_eq!(
        stats4.claimed, 0,
        "job dead khong bao gio duoc claim lai: {stats4:?}"
    );

    println!(
        "job_worker: claim/retry/dead-letter PASS (ok job succeeded attempts=1; \
         fail job attempts 1->2->3, failed->failed->dead, error dung theo lan, \
         backoff 60s khong claim som, job dead khong claim lai)"
    );
}

// ===========================================================================
// 2. Hai worker khong xu ly trung cung job
// ===========================================================================

#[derive(Clone)]
struct CountingHandler {
    processed: Arc<Mutex<HashMap<i64, usize>>>,
    total: Arc<AtomicUsize>,
}

#[async_trait]
impl JobHandler for CountingHandler {
    async fn handle(&self, job: &Job) -> Result<(), String> {
        *self
            .processed
            .lock()
            .expect("lock processed")
            .entry(job.id)
            .or_insert(0) += 1;
        self.total.fetch_add(1, Ordering::SeqCst);
        // Giu job du lau de hai worker overlap viec claim.
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok(())
    }
}

#[tokio::test]
async fn two_workers_do_not_process_same_job() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-two-workers").await;

    const JOB_COUNT: usize = 8;
    let mut ids = Vec::new();
    for i in 0..JOB_COUNT {
        let job = enqueue_job(
            &pool,
            &NewJob::new(org_id, "test.overlap", serde_json::json!({"index": i}))
                .with_max_attempts(1)
                .with_idempotency_key(format!("overlap-{i}")),
        )
        .await
        .expect("enqueue overlap job");
        ids.push(job.id);
    }

    let processed = Arc::new(Mutex::new(HashMap::new()));
    let total = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(CountingHandler {
        processed: Arc::clone(&processed),
        total: Arc::clone(&total),
    });
    let mut registry = JobRegistry::new();
    registry.register("test.overlap", handler);

    let worker_a =
        JobWorker::new(pool.clone(), registry.clone(), test_config("w-a", 2)).expect("worker a");
    let worker_b = JobWorker::new(pool.clone(), registry, test_config("w-b", 2)).expect("worker b");

    // Chay dong thoi: ca hai cung claim tu roodle_job.
    let (stats_a, stats_b) = tokio::join!(worker_a.run_until_idle(), worker_b.run_until_idle());
    assert_eq!(
        stats_a.claimed + stats_b.claimed,
        JOB_COUNT as u64,
        "tong claim={stats_a:?}/{stats_b:?}"
    );
    assert_eq!(stats_a.succeeded + stats_b.succeeded, JOB_COUNT as u64);
    assert_eq!(stats_a.lost_leases + stats_b.lost_leases, 0);
    assert_eq!(stats_a.claimed, stats_a.succeeded);
    assert_eq!(stats_b.claimed, stats_b.succeeded);

    let counts = processed.lock().expect("lock processed").clone();
    assert_eq!(
        counts.len(),
        JOB_COUNT,
        "phai xu ly du {JOB_COUNT} job: {counts:?}"
    );
    for id in &ids {
        assert_eq!(
            counts.get(id).copied(),
            Some(1),
            "job {id} phai xu ly dung 1 lan, gap {counts:?}"
        );
    }
    assert_eq!(total.load(Ordering::SeqCst), JOB_COUNT);

    for id in &ids {
        let row = fetch_job(&pool, *id).await;
        assert_eq!(row.status, "succeeded");
        assert_eq!(row.attempts, 1, "moi job chi claim dung 1 lan");
        assert_eq!(row.locked_by, None);
    }

    println!(
        "job_worker: hai worker khong xu ly trung job PASS ({JOB_COUNT} job, \
         {JOB_COUNT} lan xu ly, 0 trung; w-a claim={} w-b claim={})",
        stats_a.claimed, stats_b.claimed
    );
}

// ===========================================================================
// 3. Heartbeat va reclaim stale lease
// ===========================================================================

#[tokio::test]
async fn heartbeat_and_reclaim_stale_lease() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-heartbeat").await;

    let job = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.hb", serde_json::json!({}))
            .with_max_attempts(2)
            .with_idempotency_key("hb-1"),
    )
    .await
    .expect("enqueue hb job");

    // Claim dat running + locked_by + locked_at.
    let claimed = claim_next_job(&pool, "w-hb", 30)
        .await
        .expect("claim")
        .expect("phai claim duoc job");
    assert_eq!(claimed.id, job.id);
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.attempts, 1);
    assert_eq!(claimed.locked_by.as_deref(), Some("w-hb"));
    assert!(claimed.locked_at.is_some());
    assert_eq!(
        claim_next_job(&pool, "w-other", 30)
            .await
            .expect("claim lan 2"),
        None,
        "job dang running khong duoc claim boi worker khac"
    );

    // Lam lease cu 120s (worker chet khong heartbeat).
    sqlx::query("update roodle_job set locked_at = now() - interval '120 seconds' where id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .expect("lam cu locked_at");

    // Heartbeat cua chu lease gia han locked_at = now(); worker sai khong duoc.
    assert!(
        heartbeat_job(&pool, job.id, "w-hb")
            .await
            .expect("heartbeat"),
        "heartbeat dung chu lease phai thanh cong"
    );
    assert!(
        !heartbeat_job(&pool, job.id, "w-other")
            .await
            .expect("heartbeat sai worker"),
        "worker khac khong duoc heartbeat"
    );
    let after_hb = fetch_job(&pool, job.id).await;
    let locked_at = after_hb.locked_at.expect("locked_at sau heartbeat");
    assert!(
        locked_at > chrono::Utc::now() - chrono::Duration::seconds(5),
        "heartbeat phai dua locked_at ve gan now(), locked_at={locked_at}"
    );

    // Lease con moi -> reclaim khong thu hoi.
    let reclaimed_fresh = reclaim_stale_jobs(&pool, 30).await.expect("reclaim fresh");
    assert!(
        reclaimed_fresh.is_empty(),
        "lease con moi khong duoc thu hoi: {reclaimed_fresh:?}"
    );

    // Gia lap worker chet: lease cu 120s -> reclaim -> failed, con luot (attempts=1 < 2).
    sqlx::query("update roodle_job set locked_at = now() - interval '120 seconds' where id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .expect("lam cu locked_at lan 2");
    let reclaimed = reclaim_stale_jobs(&pool, 30).await.expect("reclaim stale");
    assert_eq!(reclaimed.len(), 1, "phai thu hoi 1 job: {reclaimed:?}");
    assert_eq!(reclaimed[0].id, job.id);
    let row = fetch_job(&pool, job.id).await;
    assert_eq!(row.status, "failed");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.locked_at, None);
    assert_eq!(row.locked_by, None);
    assert!(
        row.error
            .as_deref()
            .unwrap_or_default()
            .contains("lease het han"),
        "error phai ghi lease het han: {:?}",
        row.error
    );
    assert!(row.next_attempt_at <= chrono::Utc::now() + chrono::Duration::seconds(2));

    // Worker moi claim lai -> attempts=2 (cham max_attempts).
    let reclaimed_claim = claim_next_job(&pool, "w-hb-2", 30)
        .await
        .expect("claim lai")
        .expect("phai claim lai duoc job failed");
    assert_eq!(reclaimed_claim.attempts, 2);
    assert_eq!(reclaimed_claim.locked_by.as_deref(), Some("w-hb-2"));

    // Worker moi cung chet -> reclaim lan 2 -> het luot -> dead.
    sqlx::query("update roodle_job set locked_at = now() - interval '120 seconds' where id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .expect("lam cu locked_at lan 3");
    let reclaimed_dead = reclaim_stale_jobs(&pool, 30).await.expect("reclaim dead");
    assert_eq!(reclaimed_dead.len(), 1);
    let dead_row = fetch_job(&pool, job.id).await;
    assert_eq!(dead_row.status, "dead");
    assert_eq!(dead_row.attempts, 2);
    assert_eq!(dead_row.locked_at, None);
    assert_eq!(dead_row.locked_by, None);

    println!(
        "job_worker: heartbeat + reclaim stale lease PASS (claim running locked_by=w-hb; \
         worker khac khong claim duoc; heartbeat gia han locked_at, sai worker bi tu choi; \
         lease cu 120s -> failed attempts=1 -> claim lai attempts=2 -> lease cu -> dead)"
    );
}

// ===========================================================================
// 4. Semaphore + spawn_blocking gioi han job CPU nang
// ===========================================================================

#[tokio::test]
async fn blocking_handler_semaphore_bounds_concurrency() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-semaphore").await;

    const JOB_COUNT: usize = 6;
    for i in 0..JOB_COUNT {
        enqueue_job(
            &pool,
            &NewJob::new(org_id, "test.cpu", serde_json::json!({"i": i}))
                .with_max_attempts(1)
                .with_idempotency_key(format!("cpu-{i}")),
        )
        .await
        .expect("enqueue cpu job");
    }

    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let current_for_handler = Arc::clone(&current);
    let max_for_handler = Arc::clone(&max_seen);
    let finished_for_handler = Arc::clone(&finished);

    let mut registry = JobRegistry::new();
    registry.register_blocking("test.cpu", move |_job| {
        let now = current_for_handler.fetch_add(1, Ordering::SeqCst) + 1;
        max_for_handler.fetch_max(now, Ordering::SeqCst);
        // Gia lap tinh toan nang tren blocking pool (khong block runtime tokio).
        std::thread::sleep(Duration::from_millis(80));
        current_for_handler.fetch_sub(1, Ordering::SeqCst);
        finished_for_handler.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });

    let worker =
        JobWorker::new(pool.clone(), registry, test_config("w-cpu", 2)).expect("worker cpu");
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.claimed, JOB_COUNT as u64);
    assert_eq!(stats.succeeded, JOB_COUNT as u64);
    assert_eq!(finished.load(Ordering::SeqCst), JOB_COUNT);
    assert_eq!(current.load(Ordering::SeqCst), 0);
    let observed = max_seen.load(Ordering::SeqCst);
    assert!(
        observed <= 2,
        "semaphore concurrency=2: so job blocking dong thoi phai <= 2, quan sat {observed}"
    );
    assert!(observed >= 1, "phai co it nhat 1 job chay");

    println!(
        "job_worker: spawn_blocking + semaphore PASS ({JOB_COUNT} job CPU nang, \
         concurrency toi da quan sat = {observed} <= 2, tat ca succeeded)"
    );
}

// ===========================================================================
// 5. Graceful shutdown
// ===========================================================================

struct GateHandler {
    started: Arc<tokio::sync::Notify>,
    completed: Arc<AtomicUsize>,
    delay: Duration,
}

#[async_trait]
impl JobHandler for GateHandler {
    async fn handle(&self, _job: &Job) -> Result<(), String> {
        self.started.notify_one();
        tokio::time::sleep(self.delay).await;
        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn graceful_shutdown_finishes_inflight_and_stops_claiming() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-shutdown").await;

    let first = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.gate", serde_json::json!({"n": 1}))
            .with_max_attempts(1)
            .with_idempotency_key("gate-1"),
    )
    .await
    .expect("enqueue job 1");
    let second = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.gate", serde_json::json!({"n": 2}))
            .with_max_attempts(1)
            .with_idempotency_key("gate-2"),
    )
    .await
    .expect("enqueue job 2");

    let started = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(GateHandler {
        started: Arc::clone(&started),
        completed: Arc::clone(&completed),
        delay: Duration::from_millis(250),
    });
    let mut registry = JobRegistry::new();
    registry.register("test.gate", handler);

    // concurrency=1 -> job 1 chiem slot, job 2 cho.
    let mut config = test_config("w-shutdown", 1);
    config.poll_interval = Duration::from_millis(10);
    let worker = JobWorker::new(pool.clone(), registry, config).expect("worker shutdown");
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        worker
            .run_until(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("handler phai bat dau trong 5s");
    // Gui tin hieu shutdown khi job 1 dang chay.
    let shutdown_at = Instant::now();
    let _ = shutdown_tx.send(());

    let stats = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("worker phai thoat trong 5s")
        .expect("join worker");
    let elapsed = shutdown_at.elapsed();
    assert!(
        elapsed >= Duration::from_millis(150),
        "graceful shutdown phai cho job dang chay xong (elapsed={elapsed:?})"
    );
    assert_eq!(stats.succeeded, 1, "job dang chay phai hoan tat: {stats:?}");
    assert_eq!(
        stats.claimed, 1,
        "khong duoc claim job moi sau shutdown: {stats:?}"
    );
    assert_eq!(completed.load(Ordering::SeqCst), 1);

    let row1 = fetch_job(&pool, first.id).await;
    assert_eq!(row1.status, "succeeded");
    assert_eq!(row1.attempts, 1);
    let row2 = fetch_job(&pool, second.id).await;
    assert_eq!(
        row2.status, "queued",
        "job thu 2 phai con nguyen trong hang doi"
    );
    assert_eq!(row2.attempts, 0);
    assert_eq!(row2.locked_by, None);

    println!(
        "job_worker: graceful shutdown PASS (job dang chay hoan tat sau {elapsed:?}, \
         job thu 2 van queued attempts=0)"
    );
}

// ===========================================================================
// 6. Enqueue idempotent + cung transaction
// ===========================================================================

#[tokio::test]
async fn enqueue_idempotent_and_transactional() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-enqueue").await;

    let new = NewJob::new(org_id, "test.enqueue", serde_json::json!({"x": 1}))
        .with_max_attempts(2)
        .with_idempotency_key("same-key");
    let first = enqueue_job(&pool, &new).await.expect("enqueue lan 1");
    let second = enqueue_job(&pool, &new).await.expect("enqueue lan 2");
    assert_eq!(
        first.id, second.id,
        "cung (org_id, idempotency_key) phai tra cung job"
    );
    let count: i64 = sqlx::query_scalar(
        "select count(*) from roodle_job where org_id = $1 and idempotency_key = 'same-key'",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("dem job idempotent");
    assert_eq!(count, 1);

    // Enqueue trong transaction bi rollback -> khong co job.
    let tx_new = NewJob::new(org_id, "test.enqueue", serde_json::json!({"x": 2}))
        .with_max_attempts(1)
        .with_idempotency_key("tx-rollback");
    let mut tx = pool.begin().await.expect("begin");
    enqueue_job_tx(&mut tx, &tx_new)
        .await
        .expect("enqueue trong tx");
    tx.rollback().await.expect("rollback");
    let rolled: i64 = sqlx::query_scalar(
        "select count(*) from roodle_job where org_id = $1 and idempotency_key = 'tx-rollback'",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("dem job rollback");
    assert_eq!(rolled, 0, "rollback phai xoa ca job");

    // Enqueue trong transaction commit -> job ton tai, status queued, chua chay.
    let tx_commit_new = NewJob::new(org_id, "test.enqueue", serde_json::json!({"x": 3}))
        .with_max_attempts(1)
        .with_idempotency_key("tx-commit");
    let mut tx = pool.begin().await.expect("begin 2");
    enqueue_job_tx(&mut tx, &tx_commit_new)
        .await
        .expect("enqueue trong tx 2");
    tx.commit().await.expect("commit");
    let committed: Job = sqlx::query_as(
        "select * from roodle_job where org_id = $1 and idempotency_key = 'tx-commit'",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("doc job commit");
    assert_eq!(committed.status, JobStatus::Queued.as_str());
    assert_eq!(committed.attempts, 0);
    assert_eq!(committed.locked_at, None);
    assert_eq!(committed.locked_by, None);

    // Validate dau vao (khong cham DB).
    let bad_kind = NewJob::new(org_id, "Bad Kind", serde_json::json!({}));
    assert!(bad_kind.validate().is_err());
    let bad_payload = NewJob::new(org_id, "test.enqueue", serde_json::json!([1, 2]));
    assert!(bad_payload.validate().is_err());

    println!(
        "job_worker: enqueue idempotent + transaction PASS (cung key -> 1 dong, \
         rollback xoa job, commit giu job queued attempts=0)"
    );
}

// ===========================================================================
// 7. Job khong co handler -> retry/dead-letter
// ===========================================================================

#[tokio::test]
async fn unknown_kind_goes_to_dead_letter() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-unknown").await;

    let job = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.khong-co-handler", serde_json::json!({}))
            .with_max_attempts(1)
            .with_idempotency_key("unknown-1"),
    )
    .await
    .expect("enqueue job unknown");

    let registry = JobRegistry::new();
    let worker =
        JobWorker::new(pool.clone(), registry, test_config("w-unknown", 1)).expect("worker");
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.claimed, 1);
    assert_eq!(
        stats.dead, 1,
        "job khong co handler phai dead-letter: {stats:?}"
    );

    let row = fetch_job(&pool, job.id).await;
    assert_eq!(row.status, "dead");
    assert_eq!(row.attempts, 1);
    assert!(
        row.error
            .as_deref()
            .unwrap_or_default()
            .contains("handler cho kind"),
        "error phai neu thieu handler: {:?}",
        row.error
    );
    assert_eq!(row.locked_at, None);
    assert_eq!(row.locked_by, None);

    println!(
        "job_worker: unknown kind -> dead-letter PASS (error={:?})",
        row.error
    );
}

// ===========================================================================
// 8. HTTP handler khong spawn job nen truc tiep
// ===========================================================================

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name == ".git" {
                continue;
            }
            collect_files(&path, out);
        } else {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "rs" || ext == "toml" {
                out.push(path);
            }
        }
    }
}

/// Bo comment dong (`// ...`) de chi soi code thuc thi, khong soi ghi chu.
fn code_only(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    text.lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn http_layer_does_not_spawn_jobs_or_reference_worker() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let crates_dir = workspace.join("crates");

    // 1) Khong crate nao ngoai roodle-worker phu thuoc/dung roodle_worker/JobWorker.
    let mut files = Vec::new();
    collect_files(&crates_dir, &mut files);
    let mut violations = Vec::new();
    for path in &files {
        if path.starts_with(crate_dir) {
            continue;
        }
        let rel = path.strip_prefix(&workspace).unwrap_or(path);
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            if text.contains("roodle-worker") || text.contains("roodle_worker") {
                violations.push(format!("{}: phu thuoc roodle-worker", rel.display()));
            }
            continue;
        }
        let code = code_only(path);
        // P5 order 47 (`audit-observability`): ten bang heartbeat
        // `roodle_worker_heartbeat` va metric `roodle_worker_up` la chuoi du
        // lieu/giam sat, KHONG phai tham chieu crate binary `roodle_worker`.
        // Bo hai ten nay truoc khi kiem tra de giu luat cam that su.
        let code = code
            .replace("roodle_worker_heartbeat", "")
            .replace("roodle_worker_up", "");
        for token in ["roodle_worker", "roodle-worker", "JobWorker", "enqueue_job"] {
            if code.contains(token) {
                violations.push(format!("{}: chua '{token}'", rel.display()));
            }
        }
        // HTTP/route/server crates must not call systemd-run to spawn jobs.
        let in_http_layer = rel.components().any(|c| {
            c.as_os_str()
                .to_str()
                .map(|s| s.starts_with("roodle-route-"))
                .unwrap_or(false)
        });
        if in_http_layer {
            if code.contains("roodle_job") {
                violations.push(format!(
                    "{}: HTTP layer doc/ghi roodle_job truc tiep",
                    rel.display()
                ));
            }
            if code.contains("systemd-run") {
                violations.push(format!("{}: goi systemd-run", rel.display()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "HTTP/server crate khong duoc spawn job nen truc tiep: {violations:#?}"
    );

    // 2) Ban than roodle-worker khong goi systemd-run/Command/process spawn.
    //    (HTTP handler chi enqueue roodle_job; worker rieng chiu trach nhiem chay.)
    let mut worker_files = Vec::new();
    collect_files(&crate_dir.join("src"), &mut worker_files);
    for path in &worker_files {
        let code = code_only(path);
        for token in [
            "systemd-run",
            "systemd_run",
            "std::process::Command",
            "Command::new",
            "tokio::process",
        ] {
            assert!(
                !code.contains(token),
                "{}: worker khong duoc goi '{token}' trong code",
                path.display()
            );
        }
    }

    // 3) Enqueue (duong HTTP handler dung) chi ghi roodle_job, khong tu chay job.
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-http").await;
    let job = enqueue_job(
        &pool,
        &NewJob::new(
            org_id,
            "test.http-enqueue",
            serde_json::json!({"from": "http"}),
        )
        .with_max_attempts(1)
        .with_idempotency_key("http-1"),
    )
    .await
    .expect("enqueue tu HTTP handler");
    let row = fetch_job(&pool, job.id).await;
    assert_eq!(row.status, "queued", "enqueue khong duoc tu chay job");
    assert_eq!(row.attempts, 0);
    assert_eq!(row.locked_at, None);
    assert_eq!(row.locked_by, None);

    println!(
        "job_worker: HTTP handler does not spawn background jobs PASS (no crate outside \
         worker uses roodle_worker/JobWorker/enqueue_job; HTTP layer does not access \
         roodle_job or call systemd-run; worker code has no process spawning; enqueue \
         leaves the job queued with attempts=0)"
    );
}

// ===========================================================================
// 9. complete_job chi worker giu lease
// ===========================================================================

#[tokio::test]
async fn complete_and_fail_require_lease_owner() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    prepare_db(&pool).await;
    let org_id = seed_org(&pool, "jw-lease-owner").await;

    let job = enqueue_job(
        &pool,
        &NewJob::new(org_id, "test.lease-owner", serde_json::json!({}))
            .with_max_attempts(2)
            .with_idempotency_key("lease-owner-1"),
    )
    .await
    .expect("enqueue");
    let claimed = claim_next_job(&pool, "owner", 30)
        .await
        .expect("claim")
        .expect("job");
    assert_eq!(claimed.id, job.id);

    assert!(
        complete_job(&pool, job.id, "ke-khac")
            .await
            .expect("complete sai worker")
            .is_none(),
        "worker khac khong duoc complete"
    );
    assert!(
        roodle_worker::fail_job(&pool, job.id, "ke-khac", "khong phai chu", 5)
            .await
            .expect("fail sai worker")
            .is_none(),
        "worker khac khong duoc fail"
    );
    let still = fetch_job(&pool, job.id).await;
    assert_eq!(still.status, "running");
    assert_eq!(still.locked_by.as_deref(), Some("owner"));

    let done = complete_job(&pool, job.id, "owner")
        .await
        .expect("complete dung chu")
        .expect("phai complete duoc");
    assert_eq!(done.status, "succeeded");
    assert_eq!(done.locked_at, None);
    assert_eq!(done.locked_by, None);

    println!(
        "job_worker: chi worker giu lease duoc complete/fail PASS \
         (worker khac -> None, job van running; chu lease -> succeeded)"
    );
}
