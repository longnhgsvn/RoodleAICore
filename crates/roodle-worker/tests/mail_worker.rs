// Test tich hop worker gui mail qua port `Mailer` (roadmap
// `notification-calendar`, P5 order 45).
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-worker --test mail_worker \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Job `mail.send` (payload mail_id) duoc worker claim, gui qua LogMailer,
//   cap nhat roodle_mail_message status=sent + ghi roodle_mail_log khong secret.
// - Job `mail.queue.process` claim va gui nhieu mail dang cho.
// - Worker khong gui lai mail da sent (idempotent theo trang thai hang doi).

use std::sync::Arc;
use std::time::Duration;

use roodle_core::OrgId;
use roodle_engagement::mail::{
    enqueue_mail, list_mail_log, LogMailer, MailDelivery, NewMail, MAIL_PROVIDER_LOG,
};
use roodle_worker::{
    enqueue_job, register_mail_handlers, JobRegistry, JobStatus, JobWorker, NewJob, WorkerConfig,
    JOB_MAIL_QUEUE_PROCESS, JOB_MAIL_SEND,
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

fn is_allowed_test_database(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "mail_worker: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(8)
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
    println!("mail_worker: using database={db_name}");
    Some(pool)
}

async fn prepare_db(pool: &PgPool) {
    roodle_db::migrations::run(pool)
        .await
        .expect("migrator run phai thanh cong");
    sqlx::query("delete from roodle_mail_log")
        .execute(pool)
        .await
        .expect("don sach roodle_mail_log");
    sqlx::query("delete from roodle_mail_message")
        .execute(pool)
        .await
        .expect("don sach roodle_mail_message");
    sqlx::query("delete from roodle_job")
        .execute(pool)
        .await
        .expect("don sach roodle_job");
}

async fn seed_org(pool: &PgPool) -> i64 {
    let slug = format!("mail-worker-{}", std::process::id());
    sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
        .bind(&slug)
        .bind("Org mail worker")
        .fetch_one(pool)
        .await
        .expect("insert org")
}

fn worker_registry(pool: &PgPool, mailer: Arc<LogMailer>) -> JobRegistry {
    let mut registry = JobRegistry::new();
    let dyn_mailer: Arc<dyn roodle_engagement::mail::Mailer> = mailer;
    register_mail_handlers(&mut registry, pool.clone(), dyn_mailer);
    registry
}

fn fast_config(worker_id: &str) -> WorkerConfig {
    WorkerConfig {
        worker_id: worker_id.to_string(),
        concurrency: 2,
        lease_seconds: 30,
        poll_interval: Duration::from_millis(20),
        retry_backoff_seconds: 1,
        reclaim_interval: Duration::from_secs(30),
    }
}

#[tokio::test]
async fn worker_mail_send_job_and_queue_process() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    prepare_db(&pool).await;
    let org_id = seed_org(&pool).await;

    // Mail 1: gui qua job `mail.send` theo mail_id.
    let mail1 = enqueue_mail(
        &pool,
        &NewMail::new(
            OrgId::new(org_id),
            "local-1@lab.test",
            "Mail qua job token=SECRET_SUBJECT",
            "body password=BODY_SECRET",
        ),
    )
    .await
    .expect("enqueue mail1");

    let job = enqueue_job(
        &pool,
        &NewJob::new(org_id, JOB_MAIL_SEND, json!({"mail_id": mail1.id})),
    )
    .await
    .expect("enqueue job mail.send");

    let mailer = Arc::new(LogMailer::new());
    let registry = worker_registry(&pool, Arc::clone(&mailer));
    let worker = JobWorker::new(pool.clone(), registry, fast_config("mail-worker-test"))
        .expect("tao worker");
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.succeeded, 1, "job mail.send phai thanh cong");
    assert_eq!(stats.failed, 0);
    assert_eq!(mailer.sent_count(), 1);
    assert_eq!(mailer.sent()[0].to_domain, "lab.test");

    let job_status: String = sqlx::query_scalar("select status from roodle_job where id = $1")
        .bind(job.id)
        .fetch_one(&pool)
        .await
        .expect("doc job");
    assert_eq!(job_status, JobStatus::Succeeded.as_str());

    let mail_status: String =
        sqlx::query_scalar("select status from roodle_mail_message where id = $1")
            .bind(mail1.id)
            .fetch_one(&pool)
            .await
            .expect("doc mail");
    assert_eq!(mail_status, "sent");

    let logs = list_mail_log(&pool, OrgId::new(org_id), 10)
        .await
        .expect("list log");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].provider, MAIL_PROVIDER_LOG);
    assert_eq!(logs[0].outcome, "sent");
    assert_eq!(logs[0].to_domain, "lab.test");
    let log_json = serde_json::to_string(&logs[0]).expect("json log");
    assert!(!log_json.contains("SECRET_SUBJECT"));
    assert!(!log_json.contains("BODY_SECRET"));
    assert!(!log_json.contains("local-1"));
    assert!(logs[0].subject.contains("***"));

    // Job mail.send chay lai cho mail da gui -> Skipped, khong gui lai.
    let replay = enqueue_job(
        &pool,
        &NewJob::new(org_id, JOB_MAIL_SEND, json!({"mail_id": mail1.id}))
            .with_idempotency_key("mail-send-replay-1"),
    )
    .await
    .expect("enqueue replay job");
    let registry = worker_registry(&pool, Arc::clone(&mailer));
    let worker = JobWorker::new(pool.clone(), registry, fast_config("mail-worker-test"))
        .expect("tao worker");
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.succeeded, 1);
    assert_eq!(mailer.sent_count(), 1, "khong duoc gui lai mail da sent");
    let replay_status: String = sqlx::query_scalar("select status from roodle_job where id = $1")
        .bind(replay.id)
        .fetch_one(&pool)
        .await
        .expect("doc replay job");
    assert_eq!(replay_status, JobStatus::Succeeded.as_str());
    // Double check qua port truc tiep.
    let delivery = roodle_engagement::mail::deliver_mail_by_id(
        &pool,
        mailer.as_ref(),
        mail1.id,
        "mail-worker-test",
    )
    .await
    .expect("deliver lai");
    assert!(matches!(delivery, MailDelivery::Skipped));

    // Mail 2 + 3: gui qua job `mail.queue.process` (batch).
    for (idx, subject) in ["Mail batch 2", "Mail batch 3"].iter().enumerate() {
        let mut mail = NewMail::new(
            OrgId::new(org_id),
            format!("batch-{idx}@lab.test"),
            *subject,
            "Noi dung batch",
        );
        mail.idempotency_key = Some(format!("batch-{idx}"));
        enqueue_mail(&pool, &mail)
            .await
            .expect("enqueue batch mail");
    }
    enqueue_job(
        &pool,
        &NewJob::new(org_id, JOB_MAIL_QUEUE_PROCESS, json!({"limit": 10}))
            .with_idempotency_key("mail-queue-process-1"),
    )
    .await
    .expect("enqueue queue job");

    let registry = worker_registry(&pool, Arc::clone(&mailer));
    let worker = JobWorker::new(pool.clone(), registry, fast_config("mail-worker-test"))
        .expect("tao worker");
    let stats = worker.run_until_idle().await;
    assert_eq!(stats.succeeded, 1);
    assert_eq!(mailer.sent_count(), 3, "mail1 + 2 mail batch");

    let remaining: i64 = sqlx::query_scalar(
        "select count(*) from roodle_mail_message where status in ('queued', 'failed', 'sending')",
    )
    .fetch_one(&pool)
    .await
    .expect("dem mail cho");
    assert_eq!(remaining, 0);

    println!("worker_mail_send_job_and_queue_process: OK");
}
