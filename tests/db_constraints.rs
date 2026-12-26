// Test constraint, FK, race condition co ban va query plan index cho schema core
// `roodle_*` (roadmap step `db-constraints-and-indexes`, order 23).
//
// File nay la nguon chinh (deliverable `tests/db_constraints.rs`); crate
// `roodle-db` nhung no qua `crates/roodle-db/tests/db_constraints.rs` de cargo
// chay duoc:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-db --test db_constraints -- --nocapture --test-threads=1
// ```
//
// Cach chay / an toan:
// - Can `ROODLE_DB_TEST_URL` tro DB test sach; khong set thi test in `SKIP` va
//   tra ve (de `cargo test --workspace` khong fail tren may khong co Postgres).
// - Test reset `schema public` cua DB dich (DROP/CREATE) roi chay
//   `roodle_db::migrations::run` (0001 + 0002).
// - Chi chap nhan DB ten `roodle_test`, `roodle_test*` hoac ten chua `test`;
//   any database name that does not contain `test` is rejected.
// - Moi test trong file chay tuan tu trong mot ham duy nhat (test-threads=1).

use roodle_db::migrations;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "db_constraints: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql hoac DB test trong CI)"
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
        "REFUSE: DB '{db_name}' khong nam trong allowlist test \
         (database name must contain 'test')"
    );

    println!("db_constraints: using database={db_name}");
    Some(pool)
}

/// Test thuan (khong can DB): migration 0002 chi them index (additive), khong
/// sua/xoa doi tuong cua 0001, khong chua `mdl_` / khong tham chieu Moodle.
#[test]
fn migration_0002_is_additive_and_contains_expected_indexes() {
    let sql = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../migrations_core/0002_constraints_and_indexes.sql"
    ));
    let lower = sql.to_ascii_lowercase();
    assert!(
        !lower.contains("mdl_"),
        "migration core khong duoc chua 'mdl_'"
    );
    for forbidden in [
        "drop index",
        "drop table",
        "drop constraint",
        "alter table",
        "create table",
        "truncate",
        "delete from",
    ] {
        assert!(
            !lower.contains(forbidden),
            "0002 phai additive, khong duoc chua '{forbidden}'"
        );
    }
    for idx in [
        "roodle_quiz_question_quiz_pos_idx",
        "roodle_assignment_org_grade_item_idx",
        "roodle_quiz_org_grade_item_idx",
        "roodle_enrollment_course_enrolled_idx",
        "roodle_quiz_attempt_org_status_started_idx",
        "roodle_calendar_event_org_start_kind_idx",
        "roodle_quiz_attempt_event_org_user_idx",
        "roodle_grade_history_org_changed_idx",
    ] {
        assert!(
            sql.contains(idx),
            "0002 thieu index mong doi: {idx}"
        );
    }
}

fn assert_db_error<T: std::fmt::Debug>(
    res: Result<T, sqlx::Error>,
    code: &str,
    constraint: &str,
    ctx: &str,
) {
    match res {
        Ok(v) => panic!(
            "{ctx}: mong doi loi SQLSTATE {code} (constraint {constraint}) nhung thanh cong: {v:?}"
        ),
        Err(sqlx::Error::Database(e)) => {
            assert_eq!(
                e.code().as_deref(),
                Some(code),
                "{ctx}: SQLSTATE sai (constraint that: {:?}): {e}",
                e.constraint()
            );
            assert_eq!(
                e.constraint(),
                Some(constraint),
                "{ctx}: ten constraint sai: {e}"
            );
        }
        Err(e) => panic!("{ctx}: mong doi loi DB SQLSTATE {code}, gap: {e:?}"),
    }
}

fn expect_ok<T: std::fmt::Debug>(res: Result<T, sqlx::Error>, ctx: &str) -> T {
    match res {
        Ok(v) => v,
        Err(e) => panic!("{ctx}: mong doi thanh cong nhung loi: {e:?}"),
    }
}

// ---------------------------------------------------------------------------
// Helper seed du lieu nen
// ---------------------------------------------------------------------------

async fn new_org(pool: &PgPool, slug: &str) -> i64 {
    sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
        .bind(slug)
        .bind(format!("Org {slug}"))
        .fetch_one(pool)
        .await
        .expect("insert roodle_org")
}

async fn new_user(pool: &PgPool, org_id: i64, username: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(username)
    .bind(format!("{username}@test.local"))
    .bind(username)
    .fetch_one(pool)
    .await
    .expect("insert roodle_user")
}

async fn new_category(pool: &PgPool, org_id: i64, slug: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, $2, $3) returning id",
    )
    .bind(org_id)
    .bind(format!("Cat {slug}"))
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert roodle_category")
}

async fn new_course(pool: &PgPool, org_id: i64, category_id: i64, code: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(category_id)
    .bind(code)
    .bind(format!("Course {code}"))
    .fetch_one(pool)
    .await
    .expect("insert roodle_course")
}

async fn new_section(pool: &PgPool, org_id: i64, course_id: i64, title: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_course_section (org_id, course_id, title) \
         values ($1, $2, $3) returning id",
    )
    .bind(org_id)
    .bind(course_id)
    .bind(title)
    .fetch_one(pool)
    .await
    .expect("insert roodle_course_section")
}

async fn new_activity(
    pool: &PgPool,
    org_id: i64,
    course_id: i64,
    kind: &str,
    title: &str,
) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_activity (org_id, course_id, kind, title) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(course_id)
    .bind(kind)
    .bind(title)
    .fetch_one(pool)
    .await
    .expect("insert roodle_activity")
}

async fn new_grade_item(
    pool: &PgPool,
    org_id: i64,
    course_id: i64,
    activity_id: Option<i64>,
    name: &str,
) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_grade_item (org_id, course_id, activity_id, name) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(course_id)
    .bind(activity_id)
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("insert roodle_grade_item")
}

async fn new_quiz(pool: &PgPool, org_id: i64, activity_id: i64) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_quiz (activity_id, org_id) values ($1, $2) returning activity_id",
    )
    .bind(activity_id)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .expect("insert roodle_quiz")
}

// ---------------------------------------------------------------------------
// Race condition: 2 transaction cung chen 1 khoa unique -> dung 1 thang.
// ---------------------------------------------------------------------------

type RaceErr = (String, Option<String>);

async fn race_insert_same_key(
    pool: &PgPool,
    label: &'static str,
    sql: &'static str,
    bind_a: i64,
    bind_b: i64,
    bind_c: i64,
) -> Vec<Result<(), RaceErr>> {
    let mut handles = Vec::new();
    for _ in 0..2 {
        let pool = pool.clone();
        handles.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("begin tx");
            let res = sqlx::query(sql)
                .bind(bind_a)
                .bind(bind_b)
                .bind(bind_c)
                .execute(&mut *tx)
                .await;
            match res {
                Ok(_) => {
                    // Giu row lock/unique index mot chut de task kia that su cho,
                    // roi moi commit -> mo phong 2 request dong thoi.
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    tx.commit().await.expect("commit tx");
                    Ok(())
                }
                Err(sqlx::Error::Database(e)) => {
                    let code = e.code().map(|c| c.to_string()).unwrap_or_default();
                    let constraint = e.constraint().map(|c| c.to_string());
                    let _ = tx.rollback().await;
                    Err((code, constraint))
                }
                Err(e) => panic!("{label}: loi khong phai DB: {e:?}"),
            }
        }));
    }
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.expect("join race task"));
    }
    out
}

fn assert_one_winner(
    results: Vec<Result<(), RaceErr>>,
    code: &str,
    constraint: &str,
    label: &str,
) {
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let errs: Vec<&RaceErr> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(
        ok_count, 1,
        "{label}: phai dung 1 request thang, ket qua: {results:?}"
    );
    assert_eq!(errs.len(), 1, "{label}: phai dung 1 request loi");
    assert_eq!(errs[0].0, code, "{label}: SQLSTATE cua request thua sai");
    assert_eq!(
        errs[0].1.as_deref(),
        Some(constraint),
        "{label}: constraint chan request thua sai"
    );
}

// ---------------------------------------------------------------------------
// EXPLAIN helper
// ---------------------------------------------------------------------------

async fn explain_plan(pool: &PgPool, sql: &str) -> String {
    let rows: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN (COSTS OFF) {sql}"))
        .fetch_all(pool)
        .await
        .expect("EXPLAIN query");
    rows.join("\n")
}

fn assert_plan_uses_index(plan: &str, expected_any: &[&str], ctx: &str) {
    assert!(
        !plan.contains("Seq Scan"),
        "{ctx}: plan dung Seq Scan (khong hop ly):\n{plan}"
    );
    assert!(
        expected_any.iter().any(|idx| plan.contains(idx)),
        "{ctx}: plan khong dung index mong doi {expected_any:?}:\n{plan}"
    );
}

const PLAN_SEED: &str = r#"
INSERT INTO roodle_org (slug, name)
SELECT 'plan-org-' || i, 'Plan ' || i FROM generate_series(1, 12) i;

INSERT INTO roodle_category (org_id, name, slug)
SELECT o.id, 'Cat', 'cat' FROM roodle_org o WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_user (org_id, username, email, display_name)
SELECT o.id, 'puser' || j, 'p' || j || '@org' || o.id || '.test', 'P ' || j
FROM roodle_org o CROSS JOIN generate_series(1, 100) j
WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_course (org_id, category_id, code, title, status)
SELECT o.id, c.id, 'PC' || j, 'PCourse ' || j,
       CASE WHEN j % 3 = 0 THEN 'published' ELSE 'draft' END
FROM roodle_org o
JOIN roodle_category c ON c.org_id = o.id
CROSS JOIN generate_series(1, 80) j
WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_course_section (org_id, course_id, title, position)
SELECT c.org_id, c.id, 'S1', 0
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id
WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_enrollment (org_id, course_id, user_id, status)
SELECT c.org_id, c.id, pick.id, 'active'
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id AND o.slug LIKE 'plan-org-%'
JOIN LATERAL (
    SELECT usr.id FROM roodle_user usr WHERE usr.org_id = c.org_id ORDER BY usr.id LIMIT 8
) pick ON TRUE;

INSERT INTO roodle_activity (org_id, course_id, section_id, kind, title, position, status)
SELECT c.org_id, c.id, s.id, 'assign', 'PA ' || k, k, 'published'
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id AND o.slug LIKE 'plan-org-%'
JOIN roodle_course_section s ON s.course_id = c.id
CROSS JOIN generate_series(0, 4) k;

INSERT INTO roodle_activity (org_id, course_id, section_id, kind, title, position, status)
SELECT c.org_id, c.id, s.id, 'quiz', 'PQ ' || c.id, 5, 'published'
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id AND o.slug LIKE 'plan-org-%'
JOIN roodle_course_section s ON s.course_id = c.id;

INSERT INTO roodle_grade_category (org_id, course_id, name)
SELECT c.org_id, c.id, 'Default'
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id
WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_grade_item (org_id, course_id, category_id, activity_id, name)
SELECT c.org_id, c.id, gc.id, a.id, 'PI ' || c.id
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id AND o.slug LIKE 'plan-org-%'
JOIN roodle_grade_category gc ON gc.course_id = c.id
JOIN roodle_activity a ON a.course_id = c.id AND a.position = 0 AND a.kind = 'assign';

INSERT INTO roodle_grade (org_id, grade_item_id, user_id, raw_score, final_score)
SELECT gi.org_id, gi.id, pick.id, 50, 50
FROM roodle_grade_item gi
JOIN roodle_org o ON o.id = gi.org_id AND o.slug LIKE 'plan-org-%'
JOIN LATERAL (
    SELECT usr.id FROM roodle_user usr WHERE usr.org_id = gi.org_id ORDER BY usr.id LIMIT 25
) pick ON TRUE;

INSERT INTO roodle_question_bank (org_id, course_id, name)
SELECT c.org_id, c.id, 'Bank ' || c.id
FROM roodle_course c
JOIN roodle_org o ON o.id = c.org_id
WHERE o.slug LIKE 'plan-org-%';

INSERT INTO roodle_question (org_id, bank_id, qtype, name, payload)
SELECT qb.org_id, qb.id, 'essay', 'Q ' || qb.id || '-' || j, '{}'::jsonb
FROM roodle_question_bank qb
JOIN roodle_org o ON o.id = qb.org_id AND o.slug LIKE 'plan-org-%'
CROSS JOIN generate_series(1, 10) j;

INSERT INTO roodle_quiz (activity_id, org_id)
SELECT a.id, a.org_id
FROM roodle_activity a
JOIN roodle_org o ON o.id = a.org_id
WHERE o.slug LIKE 'plan-org-%' AND a.kind = 'quiz';

INSERT INTO roodle_quiz_question (quiz_id, question_id, org_id, position, max_marks)
SELECT qz.activity_id, q.id, qz.org_id,
       row_number() OVER (PARTITION BY qz.activity_id ORDER BY q.id), 1
FROM roodle_quiz qz
JOIN roodle_activity a ON a.id = qz.activity_id
JOIN roodle_org o ON o.id = qz.org_id AND o.slug LIKE 'plan-org-%'
JOIN roodle_question_bank qb ON qb.course_id = a.course_id
JOIN roodle_question q ON q.bank_id = qb.id;

INSERT INTO roodle_notification (org_id, user_id, kind)
SELECT o.id, pick.id, 'test'
FROM roodle_org o
JOIN LATERAL (
    SELECT usr.id FROM roodle_user usr WHERE usr.org_id = o.id ORDER BY usr.id LIMIT 30
) pick ON TRUE
CROSS JOIN generate_series(1, 20) j
WHERE o.slug LIKE 'plan-org-%';

ANALYZE;
"#;

// ---------------------------------------------------------------------------
// Test chinh (DB thuc)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn db_constraints_indexes_and_races_verified() {
    let Some(pool) = connect_test_db().await else {
        return;
    };

    // --- 0. Fresh DB + runner migration (0001 + 0002) -----------------------
    sqlx::raw_sql("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("khong reset duoc schema public");
    migrations::run(&pool)
        .await
        .expect("migrator run tren fresh DB phai thanh cong");
    let applied: Vec<(i64, String)> =
        sqlx::query_as("select version, description from _sqlx_migrations order by version")
            .fetch_all(&pool)
            .await
            .expect("doc _sqlx_migrations");
    assert_eq!(
        applied,
        vec![
            (1, "init".to_string()),
            (2, "constraints and indexes".to_string()),
            (3, "cohort".to_string()),
            (4, "enrollment withdrawn sync".to_string()),
            (5, "activity content".to_string()),
            (6, "file course".to_string()),
            (7, "rubric grading".to_string()),
            (8, "question version history".to_string()),
            (9, "outbox webhook".to_string()),
            (10, "job worker".to_string()),
            (11, "mail queue".to_string()),
            (12, "audit observability".to_string())
        ],
        "fresh DB phai apply du 12 migration 0001..0012"
    );

    // --- 1. Audit schema: org_id, FK, index bat dau bang org_id -------------
    let no_org: Vec<String> = sqlx::query_scalar(
        "select t.tablename from pg_tables t \
         where t.schemaname = 'public' and t.tablename like 'roodle_%' \
           and not exists (select 1 from information_schema.columns c \
                           where c.table_schema = 'public' \
                             and c.table_name = t.tablename \
                             and c.column_name = 'org_id') \
         order by t.tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("audit org_id");
    assert_eq!(
        no_org,
        vec![
            "roodle_org".to_string(),
            "roodle_role_capability".to_string(),
            "roodle_worker_heartbeat".to_string()
        ],
        "chi roodle_org, roodle_role_capability va bang he thong roodle_worker_heartbeat duoc thieu org_id"
    );

    let no_fk: Vec<String> = sqlx::query_scalar(
        "select t.tablename from pg_tables t \
         where t.schemaname = 'public' and t.tablename like 'roodle_%' \
           and not exists (select 1 from pg_constraint c \
                           where c.conrelid = t.tablename::regclass and c.contype = 'f') \
         order by t.tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("audit FK");
    assert_eq!(
        no_fk,
        vec!["roodle_org".to_string(), "roodle_worker_heartbeat".to_string()],
        "moi bang nghiep vu tru roodle_org/roodle_worker_heartbeat phai co FK trong yeu"
    );

    let no_org_index: Vec<String> = sqlx::query_scalar(
        "select t.tablename from pg_tables t \
         where t.schemaname = 'public' and t.tablename like 'roodle_%' \
           and exists (select 1 from information_schema.columns c \
                       where c.table_schema = 'public' and c.table_name = t.tablename \
                         and c.column_name = 'org_id') \
           and not exists (select 1 from pg_index i \
                           join pg_attribute a on a.attrelid = i.indrelid and a.attnum = i.indkey[0] \
                           where i.indrelid = t.tablename::regclass and a.attname = 'org_id') \
         order by t.tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("audit index org_id");
    assert!(
        no_org_index.is_empty(),
        "bang co org_id nhung thieu index bat dau bang org_id: {no_org_index:?}"
    );

    let key_indexes = [
        // constraint chong race (0001)
        "roodle_enrollment_course_user_key",
        "roodle_quiz_attempt_no_key",
        "roodle_grade_item_user_key",
        "roodle_grade_item_collect_activity_key",
        "roodle_submission_attempt_key",
        "roodle_job_org_idempotency_key",
        "roodle_user_org_lower_username_key",
        "roodle_user_org_lower_email_key",
        "roodle_category_org_parent_slug_key",
        "roodle_completion_pkey",
        "roodle_attendance_record_pkey",
        "roodle_user_role_pkey",
        "roodle_quiz_question_pkey",
        // index bo sung (0002)
        "roodle_quiz_question_quiz_pos_idx",
        "roodle_assignment_org_grade_item_idx",
        "roodle_quiz_org_grade_item_idx",
        "roodle_enrollment_course_enrolled_idx",
        "roodle_quiz_attempt_org_status_started_idx",
        "roodle_calendar_event_org_start_kind_idx",
        "roodle_quiz_attempt_event_org_user_idx",
        "roodle_grade_history_org_changed_idx",
    ];
    for name in key_indexes {
        let n: i64 = sqlx::query_scalar(
            "select count(*) from pg_indexes where schemaname = 'public' and indexname = $1",
        )
        .bind(name)
        .fetch_one(&pool)
        .await
        .expect("kiem tra index ton tai");
        assert_eq!(n, 1, "thieu index/unique constraint chong race: {name}");
    }
    println!(
        "db_constraints: schema audit ok (43 bang, chi roodle_org thieu FK, \
         moi bang co org_id deu co index bat dau org_id, {} index chong race ton tai)",
        key_indexes.len()
    );

    // --- 2. Seed du lieu nen cho test unique/FK ------------------------------
    let org_a = new_org(&pool, "org-a").await;
    let org_b = new_org(&pool, "org-b").await;
    let _teacher_a = new_user(&pool, org_a, "teacher_a").await;
    let s1 = new_user(&pool, org_a, "student_1").await;
    let s2 = new_user(&pool, org_a, "student_2").await;
    let s3 = new_user(&pool, org_a, "student_3").await;
    let sb = new_user(&pool, org_b, "student_b").await;
    let cat_a = new_category(&pool, org_a, "cat").await;
    let cat_b = new_category(&pool, org_b, "cat").await;
    let course_a = new_course(&pool, org_a, cat_a, "C1").await;
    let course_b = new_course(&pool, org_b, cat_b, "C1").await;
    let sec_b = new_section(&pool, org_b, course_b, "S1").await;
    let act_assign = new_activity(&pool, org_a, course_a, "assign", "Assignment 1").await;
    let act_quiz = new_activity(&pool, org_a, course_a, "quiz", "Quiz 1").await;
    let gi_a = new_grade_item(&pool, org_a, course_a, Some(act_assign), "Item 1").await;
    let quiz_a = new_quiz(&pool, org_a, act_quiz).await;
    expect_ok(
        sqlx::query("insert into roodle_assignment (activity_id, org_id) values ($1, $2)")
            .bind(act_assign)
            .bind(org_a)
            .execute(&pool)
            .await,
        "tao assignment hop le",
    );

    // --- 3. Vi pham UNIQUE (SQLSTATE 23505) ---------------------------------
    // 3.1 Enrollment trung (course_id, user_id)
    expect_ok(
        sqlx::query("insert into roodle_enrollment (org_id, course_id, user_id) values ($1,$2,$3)")
            .bind(org_a)
            .bind(course_a)
            .bind(s1)
            .execute(&pool)
            .await,
        "enrollment hop le dau tien",
    );
    assert_db_error(
        sqlx::query("insert into roodle_enrollment (org_id, course_id, user_id) values ($1,$2,$3)")
            .bind(org_a)
            .bind(course_a)
            .bind(s1)
            .execute(&pool)
            .await,
        "23505",
        "roodle_enrollment_course_user_key",
        "unique enrollment (course_id, user_id)",
    );

    // 3.2 Quiz attempt trung (quiz_id, user_id, attempt_no)
    expect_ok(
        sqlx::query(
            "insert into roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no) \
             values ($1,$2,$3,1)",
        )
        .bind(org_a)
        .bind(quiz_a)
        .bind(s1)
        .execute(&pool)
        .await,
        "quiz attempt hop le dau tien",
    );
    assert_db_error(
        sqlx::query(
            "insert into roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no) \
             values ($1,$2,$3,1)",
        )
        .bind(org_a)
        .bind(quiz_a)
        .bind(s1)
        .execute(&pool)
        .await,
        "23505",
        "roodle_quiz_attempt_no_key",
        "unique quiz attempt (quiz_id, user_id, attempt_no)",
    );

    // 3.3 Grade trung (grade_item_id, user_id)
    expect_ok(
        sqlx::query(
            "insert into roodle_grade (org_id, grade_item_id, user_id, raw_score) \
             values ($1,$2,$3,50)",
        )
        .bind(org_a)
        .bind(gi_a)
        .bind(s1)
        .execute(&pool)
        .await,
        "grade hop le dau tien",
    );
    assert_db_error(
        sqlx::query(
            "insert into roodle_grade (org_id, grade_item_id, user_id, raw_score) \
             values ($1,$2,$3,70)",
        )
        .bind(org_a)
        .bind(gi_a)
        .bind(s1)
        .execute(&pool)
        .await,
        "23505",
        "roodle_grade_item_user_key",
        "unique grade (grade_item_id, user_id)",
    );

    // 3.4 Grade item trung activity trong cung course (unique partial index)
    assert_db_error(
        sqlx::query(
            "insert into roodle_grade_item (org_id, course_id, activity_id, name) \
             values ($1,$2,$3,'Item trung')",
        )
        .bind(org_a)
        .bind(course_a)
        .bind(act_assign)
        .execute(&pool)
        .await,
        "23505",
        "roodle_grade_item_collect_activity_key",
        "unique grade item theo activity",
    );

    // 3.5 Submission trung (assignment_id, user_id, attempt_no)
    expect_ok(
        sqlx::query(
            "insert into roodle_submission (org_id, assignment_id, user_id, attempt_no) \
             values ($1,$2,$3,1)",
        )
        .bind(org_a)
        .bind(act_assign)
        .bind(s1)
        .execute(&pool)
        .await,
        "submission hop le dau tien",
    );
    assert_db_error(
        sqlx::query(
            "insert into roodle_submission (org_id, assignment_id, user_id, attempt_no) \
             values ($1,$2,$3,1)",
        )
        .bind(org_a)
        .bind(act_assign)
        .bind(s1)
        .execute(&pool)
        .await,
        "23505",
        "roodle_submission_attempt_key",
        "unique submission (assignment_id, user_id, attempt_no)",
    );

    // 3.6 Job idempotency key trung trong org
    expect_ok(
        sqlx::query(
            "insert into roodle_job (org_id, kind, idempotency_key) values ($1,'test_job','key-1')",
        )
        .bind(org_a)
        .execute(&pool)
        .await,
        "job hop le dau tien",
    );
    assert_db_error(
        sqlx::query(
            "insert into roodle_job (org_id, kind, idempotency_key) values ($1,'test_job','key-1')",
        )
        .bind(org_a)
        .execute(&pool)
        .await,
        "23505",
        "roodle_job_org_idempotency_key",
        "unique job idempotency key",
    );

    // 3.7 Username trung khac hoa thuong trong cung org (unique lower(username))
    let _case_user = new_user(&pool, org_a, "CaseUser").await;
    assert_db_error(
        sqlx::query(
            "insert into roodle_user (org_id, username, email, display_name) \
             values ($1,'caseuser','caseuser2@test.local','CaseUser 2')",
        )
        .bind(org_a)
        .execute(&pool)
        .await,
        "23505",
        "roodle_user_org_lower_username_key",
        "unique username khong phan biet hoa thuong",
    );

    // 3.8 Category trung slug o cap goc trong cung org
    assert_db_error(
        sqlx::query("insert into roodle_category (org_id, name, slug) values ($1,'Cat 2','cat')")
            .bind(org_a)
            .execute(&pool)
            .await,
        "23505",
        "roodle_category_org_parent_slug_key",
        "unique category slug cap goc",
    );

    // --- 4. Vi pham FK / CHECK (SQLSTATE 23503 / 23514) ---------------------
    // 4.1 FK cheo org: course org A dung category org B
    assert_db_error(
        sqlx::query(
            "insert into roodle_course (org_id, category_id, code, title) \
             values ($1,$2,'X1','Cross org')",
        )
        .bind(org_a)
        .bind(cat_b)
        .execute(&pool)
        .await,
        "23503",
        "roodle_course_category_fk",
        "FK cheo org course -> category",
    );
    // 4.2 FK cheo org: enrollment org A dung user org B
    assert_db_error(
        sqlx::query("insert into roodle_enrollment (org_id, course_id, user_id) values ($1,$2,$3)")
            .bind(org_a)
            .bind(course_a)
            .bind(sb)
            .execute(&pool)
            .await,
        "23503",
        "roodle_enrollment_user_fk",
        "FK cheo org enrollment -> user",
    );
    // 4.3 FK cheo org: activity course A dung section cua course B
    assert_db_error(
        sqlx::query(
            "insert into roodle_activity (org_id, course_id, section_id, kind, title) \
             values ($1,$2,$3,'assign','Cross section')",
        )
        .bind(org_a)
        .bind(course_a)
        .bind(sec_b)
        .execute(&pool)
        .await,
        "23503",
        "roodle_activity_section_fk",
        "FK cheo course activity -> section",
    );
    // 4.4 FK cheo org: grade org A dung user org B
    assert_db_error(
        sqlx::query("insert into roodle_grade (org_id, grade_item_id, user_id) values ($1,$2,$3)")
            .bind(org_a)
            .bind(gi_a)
            .bind(sb)
            .execute(&pool)
            .await,
        "23503",
        "roodle_grade_user_fk",
        "FK cheo org grade -> user",
    );
    // 4.5 FK org khong ton tai
    assert_db_error(
        sqlx::query(
            "insert into roodle_user (org_id, username, email, display_name) \
             values (999999,'ghost','ghost@test.local','Ghost')",
        )
        .execute(&pool)
        .await,
        "23503",
        "roodle_user_org_fk",
        "FK user -> org khong ton tai",
    );
    // 4.6 FK course khong ton tai
    assert_db_error(
        sqlx::query("insert into roodle_enrollment (org_id, course_id, user_id) values ($1,999999,$2)")
            .bind(org_a)
            .bind(s2)
            .execute(&pool)
            .await,
        "23503",
        "roodle_enrollment_course_fk",
        "FK enrollment -> course khong ton tai",
    );
    // 4.7 FK quiz attempt dung user org khac
    assert_db_error(
        sqlx::query(
            "insert into roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no) \
             values ($1,$2,$3,1)",
        )
        .bind(org_a)
        .bind(quiz_a)
        .bind(sb)
        .execute(&pool)
        .await,
        "23503",
        "roodle_quiz_attempt_user_fk",
        "FK cheo org quiz attempt -> user",
    );
    // 4.8 CHECK enrollment status
    assert_db_error(
        sqlx::query(
            "insert into roodle_enrollment (org_id, course_id, user_id, status) \
             values ($1,$2,$3,'bogus')",
        )
        .bind(org_a)
        .bind(course_a)
        .bind(s2)
        .execute(&pool)
        .await,
        "23514",
        "roodle_enrollment_status_check",
        "CHECK enrollment status",
    );
    // 4.9 CHECK grade diem am
    assert_db_error(
        sqlx::query(
            "insert into roodle_grade (org_id, grade_item_id, user_id, raw_score) \
             values ($1,$2,$3,-1)",
        )
        .bind(org_a)
        .bind(gi_a)
        .bind(s2)
        .execute(&pool)
        .await,
        "23514",
        "roodle_grade_raw_score_check",
        "CHECK grade raw_score >= 0",
    );
    println!("db_constraints: unique/FK/CHECK violations bi chan dung SQLSTATE (23505/23503/23514)");

    // --- 5. Race condition co ban: 2 request dong thoi chen cung khoa ---------
    let res = race_insert_same_key(
        &pool,
        "race enrollment",
        "insert into roodle_enrollment (org_id, course_id, user_id) values ($1,$2,$3)",
        org_a,
        course_a,
        s3,
    )
    .await;
    assert_one_winner(
        res,
        "23505",
        "roodle_enrollment_course_user_key",
        "race enroll trung",
    );
    let n: i64 = sqlx::query_scalar(
        "select count(*) from roodle_enrollment where course_id = $1 and user_id = $2",
    )
    .bind(course_a)
    .bind(s3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "race enrollment phai chi con dung 1 dong");

    let res = race_insert_same_key(
        &pool,
        "race quiz attempt",
        "insert into roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no) values ($1,$2,$3,1)",
        org_a,
        quiz_a,
        s3,
    )
    .await;
    assert_one_winner(
        res,
        "23505",
        "roodle_quiz_attempt_no_key",
        "race quiz attempt trung",
    );
    let n: i64 = sqlx::query_scalar(
        "select count(*) from roodle_quiz_attempt where quiz_id = $1 and user_id = $2 and attempt_no = 1",
    )
    .bind(quiz_a)
    .bind(s3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "race quiz attempt phai chi con dung 1 dong");

    let res = race_insert_same_key(
        &pool,
        "race grade",
        "insert into roodle_grade (org_id, grade_item_id, user_id) values ($1,$2,$3)",
        org_a,
        gi_a,
        s3,
    )
    .await;
    assert_one_winner(
        res,
        "23505",
        "roodle_grade_item_user_key",
        "race grade trung",
    );
    let n: i64 = sqlx::query_scalar(
        "select count(*) from roodle_grade where grade_item_id = $1 and user_id = $2",
    )
    .bind(gi_a)
    .bind(s3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "race grade phai chi con dung 1 dong");

    // Optimistic lock bang `version`: 2 update dong thoi cung version = 1 ->
    // chi 1 update thang (rows_affected = 1), update kia 0 dong.
    let (r1, r2) = tokio::join!(
        sqlx::query(
            "update roodle_course set title = 'race-a', version = version + 1 \
             where id = $1 and org_id = $2 and version = 1"
        )
        .bind(course_a)
        .bind(org_a)
        .execute(&pool),
        sqlx::query(
            "update roodle_course set title = 'race-b', version = version + 1 \
             where id = $1 and org_id = $2 and version = 1"
        )
        .bind(course_a)
        .bind(org_a)
        .execute(&pool)
    );
    let (n1, n2) = (
        expect_ok(r1, "optimistic update 1").rows_affected(),
        expect_ok(r2, "optimistic update 2").rows_affected(),
    );
    assert_eq!(
        n1 + n2,
        1,
        "optimistic lock: chi 1 update duoc thang (n1={n1}, n2={n2})"
    );
    let version: i32 = sqlx::query_scalar("select version from roodle_course where id = $1")
        .bind(course_a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, 2, "version phai tang dung 1 lan");
    println!(
        "db_constraints: race enrollment/quiz_attempt/grade: dung 1 thang 1 thua 23505; \
         optimistic lock version: n1+n2=1, version=2"
    );

    // --- 6. EXPLAIN cac truy van list chinh (du lieu du de planner chon index)
    sqlx::raw_sql(PLAN_SEED)
        .execute(&pool)
        .await
        .expect("seed du lieu cho EXPLAIN");

    let plan_org: i64 = sqlx::query_scalar("select id from roodle_org where slug = 'plan-org-1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let plan_course: i64 =
        sqlx::query_scalar("select id from roodle_course where org_id = $1 and code = 'PC1'")
            .bind(plan_org)
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_gi: i64 =
        sqlx::query_scalar("select id from roodle_grade_item where course_id = $1")
            .bind(plan_course)
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_user: i64 =
        sqlx::query_scalar("select id from roodle_user where org_id = $1 order by id limit 1")
            .bind(plan_org)
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_quiz: i64 = sqlx::query_scalar(
        "select id from roodle_activity where course_id = $1 and kind = 'quiz'",
    )
    .bind(plan_course)
    .fetch_one(&pool)
    .await
    .unwrap();

    let plans: Vec<(&str, String, Vec<&str>)> = vec![
        (
            "course list (org, chua xoa)",
            format!(
                "select id, code, title, status from roodle_course \
                 where org_id = {plan_org} and deleted_at is null order by id"
            ),
            vec!["roodle_course_org_id_key"],
        ),
        (
            "course list theo status",
            format!(
                "select id, code, title from roodle_course \
                 where org_id = {plan_org} and status = 'published' and deleted_at is null \
                 order by id"
            ),
            vec!["roodle_course_org_status_idx"],
        ),
        (
            "activity list theo course",
            format!(
                "select id, title, position from roodle_activity \
                 where org_id = {plan_org} and course_id = {plan_course} \
                   and deleted_at is null order by position, id"
            ),
            vec![
                "roodle_activity_course_pos_idx",
                "roodle_activity_course_kind_idx",
            ],
        ),
        (
            "grade list theo grade_item",
            format!(
                "select id, user_id, final_score from roodle_grade \
                 where org_id = {plan_org} and grade_item_id = {plan_gi} order by user_id"
            ),
            vec![
                "roodle_grade_org_item_idx",
                "roodle_grade_item_user_key",
            ],
        ),
        (
            "grade list theo user",
            format!(
                "select id, grade_item_id, final_score from roodle_grade \
                 where org_id = {plan_org} and user_id = {plan_user}"
            ),
            vec!["roodle_grade_org_user_idx"],
        ),
        (
            "enrollment roster (active, theo enrolled_at)",
            format!(
                "select id, user_id, status from roodle_enrollment \
                 where org_id = {plan_org} and course_id = {plan_course} \
                   and status = 'active' order by enrolled_at"
            ),
            vec![
                "roodle_enrollment_course_enrolled_idx",
                "roodle_enrollment_org_course_idx",
            ],
        ),
        (
            "quiz question list theo position",
            format!(
                "select question_id from roodle_quiz_question \
                 where org_id = {plan_org} and quiz_id = {plan_quiz} \
                 order by position, question_id"
            ),
            vec!["roodle_quiz_question_quiz_pos_idx"],
        ),
        (
            "notification chua doc cua user",
            format!(
                "select id from roodle_notification \
                 where org_id = {plan_org} and user_id = {plan_user} and read_at is null \
                 order by created_at desc limit 20"
            ),
            vec!["roodle_notification_org_user_unread_idx"],
        ),
    ];

    for (label, sql, expected_any) in &plans {
        let plan = explain_plan(&pool, sql).await;
        assert_plan_uses_index(&plan, expected_any, label);
        println!(
            "db_constraints: EXPLAIN {label} -> {}",
            plan.replace('\n', " | ")
        );
    }

    println!(
        "db_constraints: RESULT PASS - unique/FK/CHECK violations bi chan, \
         race basic (1 thang/1 thua), {} query plan dung index",
        plans.len()
    );
    pool.close().await;
}
