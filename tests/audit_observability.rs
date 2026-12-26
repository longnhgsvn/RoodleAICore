// Test tich hop audit append-only + readiness + redaction (roadmap
// `audit-observability`, P5 order 47, deliverable `crates/roodle-reporting/src/audit.rs`).
//
// File nay la nguon chinh; crate `roodle-reporting` nhung qua
// `crates/roodle-reporting/tests/audit_observability.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-reporting --test audit_observability \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// 1. record_audit ghi dung org/actor/action/entity/before/after/request_id,
//    che secret/PII trong before/after/user_agent.
// 2. Audit la append-only: UPDATE/DELETE/TRUNCATE bi trigger DB chan, khong
//    dong nao bi sua/xoa; khong co API sua/xoa trong module (chi INSERT/read).
// 3. Audit ghi cung transaction: rollback mat ca business row + audit.
// 4. Readiness: DB song/chet, worker heartbeat song/het han -> ready true/false.
// 5. Redaction: log/span khong chua password, token, cookie, JWT, email, phone.

use std::sync::OnceLock;
use std::time::Duration;

use roodle_core::{redact_text, OrgId, UserId};
use roodle_reporting::audit::{
    fetch_audit_logs, record_audit, AuditQuery, NewAuditEntry,
};
use roodle_reporting::health::{check_database, check_readiness, check_worker};
use serde_json::json;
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
                "audit_observability: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("audit_observability: using database={db_name}");
    Some(pool)
}

fn db_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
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

async fn seed_org_user(pool: &PgPool, slug: &str) -> (OrgId, UserId) {
    let org_id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
            .bind(slug)
            .bind(format!("Org {slug}"))
            .fetch_one(pool)
            .await
            .expect("insert org");
    let user_id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(format!("{slug}_admin"))
    .bind(format!("admin@{slug}.example.edu"))
    .bind("Admin Test")
    .fetch_one(pool)
    .await
    .expect("insert user");
    (OrgId::new(org_id), UserId::new(user_id))
}

#[tokio::test]
async fn audit_records_operation_and_blocks_mutation_in_db() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let (org_a, actor) = seed_org_user(&pool, "audit_a").await;
    let (org_b, _) = seed_org_user(&pool, "audit_b").await;
    let request_id = Uuid::new_v4();

    let entry = NewAuditEntry::new(
        org_a,
        Some(actor),
        "setting.update",
        "setting",
    )
    .with_entity_id(101)
    .with_before(json!({
        "name": "old",
        "email": "old.user@example.edu",
        "password": "hunter2",
        "api_token": "rl3_secret_token_value_0123456789"
    }))
    .with_after(json!({
        "name": "new",
        "email": "new.user@example.edu",
        "password": "hunter2-new",
        "cookie": "roodle_session=abcdef0123456789"
    }))
    .with_request_id(request_id)
    .with_ip("203.0.113.50")
    .with_user_agent("Mozilla/5.0 contact old.user@example.edu");

    let audit_id = {
        let mut tx = pool.begin().await.expect("begin");
        // Ghi nghiep vu + audit cung transaction.
        sqlx::query(
            "insert into roodle_setting (org_id, scope, key, value) \
             values ($1, 'site', 'audit_test', $2)",
        )
        .bind(org_a.get())
        .bind(json!({"enabled": true}))
        .execute(&mut *tx)
        .await
        .expect("insert setting");
        let id = record_audit(&mut tx, &entry).await.expect("record audit");
        tx.commit().await.expect("commit");
        id
    };

    // Doc dung org + loc; org khac khong thay.
    let entries = fetch_audit_logs(&pool, &AuditQuery::for_org(org_a))
        .await
        .expect("fetch audit");
    assert_eq!(entries.len(), 1);
    let row = &entries[0];
    assert_eq!(row.id, audit_id);
    assert_eq!(row.org_id, org_a.get());
    assert_eq!(row.actor_id, Some(actor.get()));
    assert_eq!(row.action, "setting.update");
    assert_eq!(row.entity_type, "setting");
    assert_eq!(row.entity_id, Some(101));
    assert_eq!(row.request_id, Some(request_id));
    assert_eq!(row.ip.as_deref(), Some("203.0.113.50"));
    let before = row.before.as_ref().expect("before");
    let after = row.after.as_ref().expect("after");
    assert_eq!(before["name"], "old");
    assert_eq!(before["password"], "[REDACTED]");
    assert_eq!(before["api_token"], "[REDACTED]");
    assert_eq!(after["password"], "[REDACTED]");
    assert_eq!(after["cookie"], "[REDACTED]");
    let serialized = format!("{before} {after} {}", row.user_agent.clone().unwrap_or_default());
    for secret in [
        "hunter2",
        "rl3_secret_token_value_0123456789",
        "old.user@example.edu",
        "new.user@example.edu",
        "abcdef0123456789",
    ] {
        assert!(!serialized.contains(secret), "audit con lo secret/PII: {secret}");
    }

    let other = fetch_audit_logs(&pool, &AuditQuery::for_org(org_b))
        .await
        .expect("fetch other org");
    assert!(other.is_empty(), "audit phai cach ly theo org");

    let filtered = fetch_audit_logs(
        &pool,
        &AuditQuery::for_org(org_a)
            .with_action("setting.update")
            .with_entity_type("setting")
            .with_entity_id(101)
            .with_actor_id(actor)
            .with_request_id(request_id)
            .with_limit(10),
    )
    .await
    .expect("fetch filtered");
    assert_eq!(filtered.len(), 1);

    // Append-only: UPDATE/DELETE/TRUNCATE bi chan va du lieu khong doi.
    let update_err = sqlx::query("update roodle_audit_log set action = 'tampered' where id = $1")
        .bind(audit_id)
        .execute(&pool)
        .await
        .expect_err("UPDATE roodle_audit_log phai bi trigger chan");
    assert!(
        update_err.to_string().contains("append-only"),
        "loi UPDATE phai neu append-only: {update_err}"
    );

    let delete_err = sqlx::query("delete from roodle_audit_log where id = $1")
        .bind(audit_id)
        .execute(&pool)
        .await
        .expect_err("DELETE roodle_audit_log phai bi trigger chan");
    assert!(
        delete_err.to_string().contains("append-only"),
        "loi DELETE phai neu append-only: {delete_err}"
    );

    let truncate_err = sqlx::query("truncate table roodle_audit_log")
        .execute(&pool)
        .await
        .expect_err("TRUNCATE roodle_audit_log phai bi trigger chan");
    assert!(
        truncate_err.to_string().contains("append-only"),
        "loi TRUNCATE phai neu append-only: {truncate_err}"
    );

    let still: (i64, String) =
        sqlx::query_as("select id, action from roodle_audit_log where id = $1")
            .bind(audit_id)
            .fetch_one(&pool)
            .await
            .expect("audit row phai con nguyen");
    assert_eq!(still, (audit_id, "setting.update".to_string()));

    // Khong co API xoa/sua trong module: chi tham chieu INSERT/SELECT.
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/audit.rs"
    ))
    .expect("doc audit.rs");
    let code_part = source.split("#[cfg(test)]").next().unwrap_or(&source);
    assert!(!code_part.to_lowercase().contains("update roodle_audit_log"));
    assert!(!code_part.to_lowercase().contains("delete from roodle_audit_log"));

    println!("audit_observability: audit append-only + org isolation + redaction OK");
    pool.close().await;
}

#[tokio::test]
async fn audit_rolls_back_with_business_transaction() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;
    let (org, actor) = seed_org_user(&pool, "audit_tx").await;

    {
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query(
            "insert into roodle_setting (org_id, scope, key, value) \
             values ($1, 'site', 'rollback_test', $2)",
        )
        .bind(org.get())
        .bind(json!({"enabled": false}))
        .execute(&mut *tx)
        .await
        .expect("insert setting");
        let entry = NewAuditEntry::new(org, Some(actor), "setting.create", "setting")
            .with_after(json!({"key": "rollback_test"}));
        record_audit(&mut tx, &entry).await.expect("record audit");
        tx.rollback().await.expect("rollback");
    }

    let settings: i64 =
        sqlx::query_scalar("select count(*) from roodle_setting where key = 'rollback_test'")
            .fetch_one(&pool)
            .await
            .expect("count setting");
    let audits: i64 = sqlx::query_scalar("select count(*) from roodle_audit_log")
        .fetch_one(&pool)
        .await
        .expect("count audit");
    assert_eq!(settings, 0, "rollback phai mat business row");
    assert_eq!(audits, 0, "rollback phai mat audit row");
    println!("audit_observability: audit rollback theo transaction OK");
    pool.close().await;
}

#[tokio::test]
async fn readiness_reports_db_and_worker_states() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    let _guard = db_lock().lock().await;
    fresh_schema(&pool).await;

    // DB song, chua co worker heartbeat -> not ready, worker false.
    let report = check_readiness(&pool, 60).await;
    assert!(report.database.ok, "database readiness check must pass");
    assert!(!report.worker.ok, "chua co heartbeat thi worker phai false");
    assert!(!report.ready);
    assert!(report.worker.active_workers == 0);

    // Worker song: heartbeat vua ghi -> ready.
    sqlx::query(
        "insert into roodle_worker_heartbeat (worker_id, concurrency, heartbeat_at) \
         values ('test-worker', 2, now())",
    )
    .execute(&pool)
    .await
    .expect("insert heartbeat");
    let worker = check_worker(&pool, 60).await;
    assert!(worker.ok, "worker co heartbeat moi phai ok: {worker:?}");
    assert_eq!(worker.active_workers, 1);
    let report = check_readiness(&pool, 60).await;
    assert!(report.ready, "DB + worker song thi ready");

    // Worker chet: heartbeat cu hon TTL -> not ready.
    sqlx::query(
        "update roodle_worker_heartbeat \
         set heartbeat_at = now() - interval '120 seconds' where worker_id = 'test-worker'",
    )
    .execute(&pool)
    .await
    .expect("update stale heartbeat");
    let worker = check_worker(&pool, 60).await;
    assert!(!worker.ok, "heartbeat qua TTL phai coi la worker chet");
    assert_eq!(worker.active_workers, 0);
    assert!(
        worker.last_heartbeat_age_seconds.unwrap_or_default() >= 119,
        "age phai >= 120s: {worker:?}"
    );
    let report = check_readiness(&pool, 60).await;
    assert!(!report.ready);
    assert!(report.database.ok);

    // DB chet: pool tro cong dong / DB khong ton tai -> database ok=false.
    let dead_pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(400))
        .connect_lazy("postgresql://user:supersecret@127.0.0.1:1/nope")
        .expect("lazy pool");
    let db = check_database(&dead_pool).await;
    assert!(!db.ok, "DB khong ket noi duoc phai ok=false");
    assert!(
        !db.detail.clone().unwrap_or_default().contains("supersecret"),
        "detail khong duoc lo mat khau: {db:?}"
    );
    let report = check_readiness(&dead_pool, 60).await;
    assert!(!report.ready);
    assert!(!report.database.ok);
    assert!(!report.worker.ok);

    println!("audit_observability: readiness DB/worker song/chet OK");
    pool.close().await;
    dead_pool.close().await;
}

#[test]
fn log_redaction_removes_secrets_and_pii() {
    let log_line = "POST /login?email=student@example.edu&token=rl3_abcdef0123456789 \
        Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig \
        password=hunter2 cookie=roodle_session=deadbeefcafebabe \
        phone +84912345678 db=postgresql://app:topsecret@db.local/roodle";
    let redacted = redact_text(log_line);
    for secret in [
        "student@example.edu",
        "rl3_abcdef0123456789",
        "eyJhbGciOiJIUzI1NiJ9",
        "hunter2",
        "deadbeefcafebabe",
        "84912345678",
        "topsecret",
    ] {
        assert!(!redacted.contains(secret), "log con secret/PII {secret}: {redacted}");
    }
    // JSON audit/log cung duoc che.
    let value = json!({
        "email": "student@example.edu",
        "password": "hunter2",
        "nested": {"session_token": "abc123secret"}
    });
    let cleaned = roodle_core::redact_json(&value).to_string();
    assert!(!cleaned.contains("student@example.edu"));
    assert!(!cleaned.contains("hunter2"));
    assert!(!cleaned.contains("abc123secret"));
}

#[test]
fn worker_heartbeat_table_has_expected_shape() {
    // Kiem tra nhanh (khong DB): test source/migration co trigger append-only
    // va bang heartbeat dung ten ma health.rs truy van.
    let migration = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../migrations_core/0012_audit_observability.sql"
    ))
    .expect("doc migration 0012");
    assert!(migration.contains("BEFORE UPDATE OR DELETE ON roodle_audit_log"));
    assert!(migration.contains("BEFORE TRUNCATE ON roodle_audit_log"));
    assert!(migration.contains("CREATE TABLE roodle_worker_heartbeat"));
}
