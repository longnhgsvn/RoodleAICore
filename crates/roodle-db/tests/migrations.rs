//! Test fresh DB cho runner migration `roodle-db` (roadmap step `sqlx-migrations-tooling`).
//!
//! Cách chạy:
//! - Có `ROODLE_DB_TEST_URL` trỏ tới DB test sạch (ví dụ
//!   `postgresql:///roodle_test?host=/var/run/postgresql` hoặc Postgres container CI):
//!   test reset `schema public`, chạy `roodle_db::migrations::run`, kiểm tra schema.
//! - Không có biến môi trường: test in `SKIP` và trả về (để `cargo test --workspace`
//!   không fail trên máy không có Postgres). CI job `migration-fresh-db` luôn set biến.
//!
//! Safety: tests only accept a database name containing `test` (for example
//! `roodle_test` or `roodle_test_migrations`).

use roodle_db::migrations::{self, MIGRATOR};
use sha2::{Digest, Sha384};
use sqlx::migrate::{MigrateError, Migrator};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::borrow::Cow;

/// Danh mục 54 bảng nghiệp vụ theo `docs/13-core-schema.md` mục 3 +
/// `migrations_core/0003_cohort.sql` (cohort, cohort_member) +
/// `migrations_core/0005_activity_content.sql` (page, url, folder, book,
/// book_chapter) + `migrations_core/0007_rubric_grading.sql` (rubric,
/// rubric_criterion, rubric_level, rubric_grade, feedback) +
/// `migrations_core/0008_question_version_history.sql` (question_version) +
/// `migrations_core/0011_mail_queue.sql` (mail_message, mail_log) +
/// `migrations_core/0012_audit_observability.sql` (worker_heartbeat).
/// Thêm bảng mới = thêm migration `000N_*.sql` mới + cập nhật danh mục này.
const EXPECTED_CORE_TABLES: [&str; 54] = [
    "roodle_activity",
    "roodle_api_token",
    "roodle_assignment",
    "roodle_attendance_record",
    "roodle_attendance_session",
    "roodle_audit_log",
    "roodle_book",
    "roodle_book_chapter",
    "roodle_calendar_event",
    "roodle_category",
    "roodle_cohort",
    "roodle_cohort_member",
    "roodle_completion",
    "roodle_course",
    "roodle_course_section",
    "roodle_enrollment",
    "roodle_feedback",
    "roodle_file",
    "roodle_folder",
    "roodle_grade",
    "roodle_grade_category",
    "roodle_grade_history",
    "roodle_grade_item",
    "roodle_job",
    "roodle_mail_log",
    "roodle_mail_message",
    "roodle_notification",
    "roodle_org",
    "roodle_outbox",
    "roodle_page",
    "roodle_question",
    "roodle_question_bank",
    "roodle_question_version",
    "roodle_quiz",
    "roodle_quiz_attempt",
    "roodle_quiz_attempt_event",
    "roodle_quiz_attempt_question",
    "roodle_quiz_question",
    "roodle_role",
    "roodle_role_capability",
    "roodle_rubric",
    "roodle_rubric_criterion",
    "roodle_rubric_grade",
    "roodle_rubric_level",
    "roodle_session",
    "roodle_setting",
    "roodle_submission",
    "roodle_submission_file",
    "roodle_url",
    "roodle_user",
    "roodle_user_role",
    "roodle_webhook_delivery",
    "roodle_webhook_endpoint",
    "roodle_worker_heartbeat",
];

/// Bảng metadata của sqlx (không phải bảng nghiệp vụ `roodle_*`).
const SQLX_MIGRATION_TABLE: &str = "_sqlx_migrations";

fn is_allowed_test_database(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "migration_tests: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql hoac DB test trong CI)"
            );
            return None;
        }
    };

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("khong ket noi duoc ROODLE_DB_TEST_URL");

    let db_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(&pool)
        .await
        .expect("khong doc duoc current_database()");

    assert!(
        is_allowed_test_database(&db_name),
        "REFUSE: DB '{db_name}' is not a test database (name must contain 'test')"
    );

    println!("migration_tests: using database={db_name}");
    Some(pool)
}

/// Test thuần (không cần DB): migration nhúng compile-time khớp file trên đĩa và
/// đúng quy ước (version 1, description "init", không có `mdl_`, checksum SHA-384).
#[test]
fn embedded_migration_matches_migrations_core_file() {
    let versions = migrations::embedded_versions();
    assert!(
        versions.iter().any(|(v, d)| *v == 1 && *d == "init"),
        "phai co migration 0001_init, hien co: {versions:?}"
    );

    let init = migrations::embedded_migrations()
        .iter()
        .find(|m| m.version == 1)
        .expect("thieu migration version 1");

    let on_disk = include_str!("../../../migrations_core/0001_init.sql");
    assert_eq!(
        init.sql.as_ref(),
        on_disk,
        "SQL nhung compile-time phai khop migrations_core/0001_init.sql"
    );
    assert_eq!(
        init.checksum.len(),
        48,
        "checksum phai la SHA-384 (48 byte)"
    );
    assert!(
        !init.sql.to_ascii_lowercase().contains("mdl_"),
        "migration core khong duoc chua 'mdl_'"
    );
    assert!(
        !on_disk.contains("0001_moodle_schema"),
        "migration core khong duoc tham chieu migration Moodle"
    );
    assert_eq!(
        migrations::MIGRATIONS_DIR,
        "migrations_core",
        "thu muc migration core co dinh"
    );
    assert_eq!(migrations::embedded_migrations().len(), versions.len());
}

/// Fresh DB: reset `schema public`, chạy migrator nhúng, đối chiếu schema doc.
#[tokio::test]
async fn fresh_db_migration_applies_full_core_schema() {
    let Some(pool) = connect_test_db().await else {
        return;
    };

    // --- 1. Fresh DB: xoa sach schema public -------------------------------
    sqlx::raw_sql("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("khong reset duoc schema public");

    let before: i64 =
        sqlx::query_scalar("select count(*) from pg_tables where schemaname = 'public'")
            .fetch_one(&pool)
            .await
            .expect("dem bang truoc migration");
    assert_eq!(before, 0, "fresh DB phai 0 bang truoc khi migrate");

    // --- 2. Chay runner migration nhung compile-time ------------------------
    migrations::run(&pool)
        .await
        .expect("migrator run tren fresh DB phai thanh cong");

    // --- 3. Danh mục bảng: dung 51 bang roodle_* + _sqlx_migrations ---------
    let tables: Vec<String> = sqlx::query_scalar(
        "select tablename from pg_tables where schemaname = 'public' order by tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("liet ke bang sau migration");

    assert!(
        tables.iter().any(|t| t == SQLX_MIGRATION_TABLE),
        "thieu bang metadata {SQLX_MIGRATION_TABLE}"
    );

    let business: Vec<String> = tables
        .iter()
        .filter(|t| t.as_str() != SQLX_MIGRATION_TABLE)
        .cloned()
        .collect();

    let expected: Vec<String> = EXPECTED_CORE_TABLES.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        business, expected,
        "fresh DB phai co dung 54 bang roodle_* (0001..0012)"
    );

    let mdl_tables: i64 = sqlx::query_scalar(
        "select count(*) from pg_tables where schemaname = 'public' and tablename like 'mdl_%'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem bang mdl_");
    assert_eq!(mdl_tables, 0, "khong duoc co bang mdl_* trong core");

    // --- 4. Migration da ghi nhan trong _sqlx_migrations --------------------
    let applied = sqlx::query(
        "select version, description, success, checksum from _sqlx_migrations order by version",
    )
    .fetch_all(&pool)
    .await
    .expect("doc _sqlx_migrations");
    assert_eq!(
        applied.len(),
        12,
        "fresh DB phai apply dung 12 migration (0001 init + 0002 constraints_and_indexes + 0003 cohort + 0004 enrollment_withdrawn_sync + 0005 activity_content + 0006 file_course + 0007 rubric_grading + 0008 question_version_history + 0009 outbox_webhook + 0010 job_worker + 0011 mail_queue + 0012 audit_observability)"
    );
    for row in &applied {
        assert!(row.get::<bool, _>("success"));
        let version = row.get::<i64, _>("version");
        let stored_checksum: Vec<u8> = row.get("checksum");
        let embedded = migrations::embedded_migrations()
            .iter()
            .find(|m| m.version == version)
            .expect("thieu migration nhung compile-time");
        assert_eq!(
            stored_checksum.as_slice(),
            embedded.checksum.as_ref(),
            "checksum luu DB phai khop checksum nhung compile-time"
        );
    }
    assert_eq!(applied[0].get::<i64, _>("version"), 1);
    assert_eq!(applied[0].get::<String, _>("description"), "init");
    assert_eq!(applied[1].get::<i64, _>("version"), 2);
    assert_eq!(
        applied[1].get::<String, _>("description"),
        "constraints and indexes"
    );
    assert_eq!(applied[2].get::<i64, _>("version"), 3);
    assert_eq!(applied[2].get::<String, _>("description"), "cohort");
    assert_eq!(applied[3].get::<i64, _>("version"), 4);
    assert_eq!(
        applied[3].get::<String, _>("description"),
        "enrollment withdrawn sync"
    );
    assert_eq!(applied[4].get::<i64, _>("version"), 5);
    assert_eq!(
        applied[4].get::<String, _>("description"),
        "activity content"
    );
    assert_eq!(applied[5].get::<i64, _>("version"), 6);
    assert_eq!(applied[5].get::<String, _>("description"), "file course");
    assert_eq!(applied[6].get::<i64, _>("version"), 7);
    assert_eq!(applied[6].get::<String, _>("description"), "rubric grading");
    assert_eq!(applied[7].get::<i64, _>("version"), 8);
    assert_eq!(
        applied[7].get::<String, _>("description"),
        "question version history"
    );
    assert_eq!(applied[8].get::<i64, _>("version"), 9);
    assert_eq!(applied[8].get::<String, _>("description"), "outbox webhook");
    assert_eq!(applied[9].get::<i64, _>("version"), 10);
    assert_eq!(applied[9].get::<String, _>("description"), "job worker");
    assert_eq!(applied[10].get::<i64, _>("version"), 11);
    assert_eq!(applied[10].get::<String, _>("description"), "mail queue");
    assert_eq!(applied[11].get::<i64, _>("version"), 12);
    assert_eq!(
        applied[11].get::<String, _>("description"),
        "audit observability"
    );

    // --- 5. Thong ke doi tuong khop docs/13-core-schema.md muc 6 -------------
    // Chi tinh doi tuong tren 53 bang nghiep vu `roodle_*` (bo qua _sqlx_migrations).
    let pks: i64 = sqlx::query_scalar(
        "select count(*) from pg_constraint c \
         join pg_namespace n on n.oid = c.connamespace \
         join pg_class r on r.oid = c.conrelid \
         where n.nspname = 'public' and c.contype = 'p' and r.relname like 'roodle_%'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem PK");
    let fks: i64 = sqlx::query_scalar(
        "select count(*) from pg_constraint c join pg_namespace n on n.oid = c.connamespace \
         where n.nspname = 'public' and c.contype = 'f'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem FK");
    let checks: i64 = sqlx::query_scalar(
        "select count(*) from pg_constraint c join pg_namespace n on n.oid = c.connamespace \
         where n.nspname = 'public' and c.contype = 'c'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem CHECK");
    let uniques: i64 = sqlx::query_scalar(
        "select count(*) from pg_constraint c join pg_namespace n on n.oid = c.connamespace \
         where n.nspname = 'public' and c.contype = 'u'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem UNIQUE");
    let indexes: i64 = sqlx::query_scalar(
        "select count(*) from pg_indexes where schemaname = 'public' and tablename like 'roodle_%'",
    )
    .fetch_one(&pool)
    .await
    .expect("dem index");
    let triggers: i64 = sqlx::query_scalar(
        "select count(*) from pg_trigger t join pg_class r on r.oid = t.tgrelid \
         join pg_namespace n on n.oid = r.relnamespace \
         where n.nspname = 'public' and not t.tgisinternal",
    )
    .fetch_one(&pool)
    .await
    .expect("dem trigger");

    assert_eq!(
        (pks, fks, checks, uniques, indexes, triggers),
        (54, 100, 180, 51, 201, 34),
        "thong ke constraint/index/trigger phai khop docs/13-core-schema.md muc 6; \
         neu them migration moi hay cap nhat so lieu nay theo docs"
    );

    // Moi bang nghiep vu (tru roodle_org, roodle_role_capability) co cot org_id.
    let no_org_all: Vec<String> = sqlx::query_scalar(
        "select t.tablename from pg_tables t \
         where t.schemaname = 'public' \
           and not exists (select 1 from information_schema.columns c \
                           where c.table_schema = 'public' \
                             and c.table_name = t.tablename \
                             and c.column_name = 'org_id') \
         order by t.tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("kiem tra cot org_id");
    let no_org: Vec<String> = no_org_all
        .into_iter()
        .filter(|t| t != SQLX_MIGRATION_TABLE)
        .collect();
    assert_eq!(
        no_org,
        vec![
            "roodle_org".to_string(),
            "roodle_role_capability".to_string(),
            "roodle_worker_heartbeat".to_string()
        ],
        "chi roodle_org, roodle_role_capability va bang he thong roodle_worker_heartbeat duoc thieu org_id"
    );

    // Fresh migration khong tao du lieu nghiep vu.
    let rows: i64 = sqlx::query_scalar(
        "select (select count(*) from roodle_org) + (select count(*) from roodle_user) \
         + (select count(*) from roodle_course)",
    )
    .fetch_one(&pool)
    .await
    .expect("dem dong nghiep vu");
    assert_eq!(rows, 0, "fresh migration khong duoc tao du lieu nghiep vu");

    // --- 6. Idempotent: chay lai khong loi, khong apply lai -----------------
    migrations::run(&pool)
        .await
        .expect("chay migrator lan 2 phai idempotent (Ok)");
    let applied_after: i64 = sqlx::query_scalar("select count(*) from _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .expect("dem _sqlx_migrations sau lan 2");
    assert_eq!(applied_after, 12, "lan 2 khong duoc ghi them migration");

    // --- 7. Runner tu choi neu migration da phat hanh bi sua ----------------
    // Mo phong sua file 0001_init.sql sau khi da phat hanh: giu nguyen version
    // nhung SQL va checksum doi -> sqlx phai tra MigrateError::VersionMismatch.
    let mut tampered_migrations = MIGRATOR.migrations.to_vec();
    let tampered_sql = format!(
        "{}\n-- sua migration da phat hanh (test)\n",
        tampered_migrations[0].sql
    );
    tampered_migrations[0].checksum = Cow::Owned(Sha384::digest(tampered_sql.as_bytes()).to_vec());
    tampered_migrations[0].sql = Cow::Owned(tampered_sql);
    let tampered = Migrator {
        migrations: Cow::Owned(tampered_migrations),
        ..Migrator::DEFAULT
    };
    let err = tampered
        .run(&pool)
        .await
        .expect_err("sua migration da phat hanh phai bi runner tu choi");
    assert!(
        matches!(err, MigrateError::VersionMismatch(1)),
        "phai la VersionMismatch(1), gap: {err:?}"
    );
    println!("migration_tests: immutable migration guard ok (VersionMismatch khi sua 0001)");

    println!(
        "migration_tests: fresh schema verified tables=54 pks={pks} fks={fks} \
         checks={checks} uniques={uniques} indexes={indexes} triggers={triggers} \
         applied_versions=12 idempotent=ok"
    );
    pool.close().await;
}
