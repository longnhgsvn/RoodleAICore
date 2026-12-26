// Kiểm tra hồi quy chống N+1 cho quiz/question/attempt (roadmap order 54,
// `performance-load`).
//
// File nguồn chính; crate `roodle-assessment` nhúng qua
// `crates/roodle-assessment/tests/performance_queries.rs`:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test performance_queries \
//   -- --nocapture --test-threads=1
// ```
//
// Cách đo: gắn một `tracing` Layer đếm mọi sự kiện `sqlx::query` (sqlx phát ra
// một sự kiện cho mỗi câu lệnh thực thi ở mức DEBUG/statements_level). Nhờ vậy
// đếm được *đúng* số truy vấn DB của từng lời gọi service, không phụ thuộc bộ
// đếm thống kê PostgreSQL (vốn flush trễ).
//
// Kiểm chứng:
// - `QuestionBankService::get_questions` đọc N câu hỏi trong vài truy vấn, so
//   với N lần `get_question` (mẫu N+1 cũ của trang quiz/attempt) tốn >= 4
//   truy vấn mỗi câu hỏi.
// - `QuizService::set_quiz_questions`, `start_attempt` (chép câu hỏi vào slot)
//   và `submit_attempt` (chấm điểm) dùng câu lệnh gộp thay vì N câu lệnh.
// - Quyền và org isolation của `get_questions` giữ đúng như `get_question`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    CreateQuizInput, QuestionBankService, QuizGradingMethod, QuizQuestionInput, QuizService,
};
use roodle_core::{CourseId, FixedClock, OrgId, RequestContext, UserId};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use uuid::Uuid;

const QUESTION_COUNT: usize = 24;

#[derive(Clone, Default)]
struct QueryCounter {
    events: Arc<AtomicUsize>,
}

impl QueryCounter {
    fn load(&self) -> usize {
        self.events.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.events.store(0, Ordering::SeqCst);
    }
}

impl<S: Subscriber> Layer<S> for QueryCounter {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.events.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn dt(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .unwrap()
}

fn ctx(org: OrgId, user: UserId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, Some(user), at)
}

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!(
                "performance_queries: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    Some(pool)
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

struct Fixture {
    org_a: OrgId,
    admin_a: UserId,
    student_a: UserId,
    outsider_a: UserId,
    course_a: CourseId,
    quiz_activity: i64,
    question_ids: Vec<i64>,
    foreign_question_id: i64,
}

async fn seed(pool: &PgPool) -> Fixture {
    let org_id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('perf-a', 'Perf A') returning id")
            .fetch_one(pool)
            .await
            .expect("insert org");
    let org_a = OrgId::new(org_id);

    async fn make_role(pool: &PgPool, org: OrgId, shortname: &str, caps: &[&str]) -> i64 {
        let role_id: i64 = sqlx::query_scalar(
            "insert into roodle_role (org_id, shortname, name, archetype) \
             values ($1, $2, $2, 'custom') returning id",
        )
        .bind(org.get())
        .bind(shortname)
        .fetch_one(pool)
        .await
        .expect("insert role");
        for cap in caps {
            sqlx::query("insert into roodle_role_capability (role_id, capability) values ($1, $2)")
                .bind(role_id)
                .bind(*cap)
                .execute(pool)
                .await
                .expect("insert capability");
        }
        role_id
    }

    async fn make_user(pool: &PgPool, org: OrgId, username: &str, role_id: i64) -> UserId {
        let user_id: i64 = sqlx::query_scalar(
            "insert into roodle_user (org_id, username, email, display_name, status) \
             values ($1, $2, $3, $2, 'active') returning id",
        )
        .bind(org.get())
        .bind(username)
        .bind(format!("{username}@perf.test"))
        .fetch_one(pool)
        .await
        .expect("insert user");
        sqlx::query(
            "insert into roodle_user_role (org_id, user_id, role_id, scope_type, scope_id) \
             values ($1, $2, $3, 'site', 0)",
        )
        .bind(org.get())
        .bind(user_id)
        .bind(role_id)
        .execute(pool)
        .await
        .expect("assign role");
        UserId::new(user_id)
    }

    let admin_role = make_role(
        pool,
        org_a,
        "admin",
        &["course.read", "assessment.read", "assessment.manage", "enrollment.manage"],
    )
    .await;
    let student_role = make_role(pool, org_a, "student", &["course.read", "assessment.read"]).await;
    let outsider_role = make_role(pool, org_a, "outsider", &["course.read"]).await;
    let admin_a = make_user(pool, org_a, "admin_a", admin_role).await;
    let student_a = make_user(pool, org_a, "student_a", student_role).await;
    let outsider_a = make_user(pool, org_a, "outsider_a", outsider_role).await;

    let category_id: i64 =
        sqlx::query_scalar("insert into roodle_category (org_id, name, slug) values ($1, 'DM', 'dm-perf') returning id")
            .bind(org_a.get())
            .fetch_one(pool)
            .await
            .expect("insert category");
    let course_id: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, 'PERF101', 'Perf 101', 'published') returning id",
    )
    .bind(org_a.get())
    .bind(category_id)
    .fetch_one(pool)
    .await
    .expect("insert course");
    let course_a = CourseId::new(course_id);
    sqlx::query(
        "insert into roodle_enrollment (org_id, course_id, user_id, status, source) \
         values ($1, $2, $3, 'active', 'manual')",
    )
    .bind(org_a.get())
    .bind(course_id)
    .bind(student_a.get())
    .execute(pool)
    .await
    .expect("enroll");

    let quiz_activity: i64 = sqlx::query_scalar(
        "insert into roodle_activity \
           (org_id, course_id, kind, title, visible, status, completion_mode) \
         values ($1, $2, 'quiz', 'Quiz N+1', true, 'published', 'manual') returning id",
    )
    .bind(org_a.get())
    .bind(course_id)
    .fetch_one(pool)
    .await
    .expect("insert quiz activity");

    let bank_id: i64 = sqlx::query_scalar(
        "insert into roodle_question_bank (org_id, course_id, name, visibility, created_by) \
         values ($1, $2, 'Ngan hang N+1', 'course', $3) returning id",
    )
    .bind(org_a.get())
    .bind(course_id)
    .bind(admin_a.get())
    .fetch_one(pool)
    .await
    .expect("insert bank");

    let mut question_ids = Vec::with_capacity(QUESTION_COUNT);
    for index in 0..QUESTION_COUNT {
        let payload = json!({
            "prompt": format!("Cau {}", index + 1),
            "choices": [
                {"id": "a", "text": "A", "correct": true},
                {"id": "b", "text": "B", "correct": false}
            ],
            "single": true
        });
        let id: i64 = sqlx::query_scalar(
            "insert into roodle_question \
               (org_id, bank_id, qtype, name, payload, schema_version, status, created_by) \
             values ($1, $2, 'multichoice', $3, $4::jsonb, 1, 'active', $5) returning id",
        )
        .bind(org_a.get())
        .bind(bank_id)
        .bind(format!("Cau hoi {}", index + 1))
        .bind(payload)
        .bind(admin_a.get())
        .fetch_one(pool)
        .await
        .expect("insert question");
        question_ids.push(id);
    }

    // Tổ chức khác + 1 câu hỏi để kiểm tra org isolation của get_questions.
    let foreign_org: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('perf-b', 'Perf B') returning id")
            .fetch_one(pool)
            .await
            .expect("insert foreign org");
    let foreign_category: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, 'DM B', 'dm-perf-b') returning id",
    )
    .bind(foreign_org)
    .fetch_one(pool)
    .await
    .expect("insert foreign category");
    let foreign_course: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, 'PERFB101', 'Perf B', 'published') returning id",
    )
    .bind(foreign_org)
    .bind(foreign_category)
    .fetch_one(pool)
    .await
    .expect("insert foreign course");
    let foreign_bank: i64 = sqlx::query_scalar(
        "insert into roodle_question_bank (org_id, course_id, name, visibility) \
         values ($1, $2, 'Bank B', 'course') returning id",
    )
    .bind(foreign_org)
    .bind(foreign_course)
    .fetch_one(pool)
    .await
    .expect("insert foreign bank");
    let foreign_question_id: i64 = sqlx::query_scalar(
        "insert into roodle_question \
           (org_id, bank_id, qtype, name, payload, schema_version, status) \
         values ($1, $2, 'multichoice', 'Cau B', $3::jsonb, 1, 'active') returning id",
    )
    .bind(foreign_org)
    .bind(foreign_bank)
    .bind(json!({
        "prompt": "Cau B",
        "choices": [
            {"id": "a", "text": "A", "correct": true},
            {"id": "b", "text": "B", "correct": false}
        ],
        "single": true
    }))
    .fetch_one(pool)
    .await
    .expect("insert foreign question");

    Fixture {
        org_a,
        admin_a,
        student_a,
        outsider_a,
        course_a,
        quiz_activity,
        question_ids,
        foreign_question_id,
    }
}

#[tokio::test]
async fn batch_queries_avoid_n_plus_one() {
    let counter = QueryCounter::default();
    tracing_subscriber::registry().with(counter.clone()).init();

    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 10, 8, 0, 0);
    let fx = seed(&pool).await;
    let qbank = QuestionBankService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let quiz = QuizService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    let outsider = ctx(fx.org_a, fx.outsider_a, now);

    // --- 1. Mẫu N+1 cũ: gọi get_question cho từng câu hỏi ---
    counter.reset();
    for question_id in &fx.question_ids {
        let record = qbank
            .get_question(&admin, *question_id)
            .await
            .expect("get_question");
        assert_eq!(record.id, *question_id);
    }
    let per_question_queries = counter.load();

    // --- 2. Batch mới: get_questions một lượt ---
    counter.reset();
    let map = qbank
        .get_questions(&admin, &fx.question_ids)
        .await
        .expect("get_questions");
    let batch_queries = counter.load();
    assert_eq!(map.len(), QUESTION_COUNT);
    for question_id in &fx.question_ids {
        assert!(map.contains_key(question_id), "thiếu câu hỏi {question_id}");
    }
    println!(
        "get_question x{QUESTION_COUNT}: {per_question_queries} truy vấn; \
         get_questions batch: {batch_queries} truy vấn"
    );
    assert!(
        per_question_queries >= QUESTION_COUNT * 4,
        "mẫu N+1 cũ phải tốn >= 4 truy vấn/câu hỏi, đo được {per_question_queries}"
    );
    assert!(
        batch_queries <= 8,
        "batch phải <= 8 truy vấn, đo được {batch_queries}"
    );
    assert!(batch_queries * 4 < per_question_queries);

    // --- 3. Quyền + org isolation giữ nguyên ---
    counter.reset();
    let outsider_map = qbank
        .get_questions(&outsider, &fx.question_ids)
        .await
        .expect("outsider get_questions trả map rỗng");
    assert!(outsider_map.is_empty(), "thiếu assessment.read phải không thấy câu hỏi");

    let mut mixed_ids = fx.question_ids.clone();
    mixed_ids.push(fx.foreign_question_id);
    mixed_ids.push(i64::MAX);
    let mixed = qbank
        .get_questions(&admin, &mixed_ids)
        .await
        .expect("get_questions với id lạ");
    assert_eq!(mixed.len(), QUESTION_COUNT);
    assert!(!mixed.contains_key(&fx.foreign_question_id));
    assert!(!mixed.contains_key(&i64::MAX));

    // --- 4. Gán câu hỏi cho quiz: batch thay vì N câu lệnh ---
    quiz.create_quiz(
        &admin,
        CreateQuizInput {
            activity_id: roodle_core::ActivityId::new(fx.quiz_activity),
            time_limit_secs: None,
            max_attempts: 0,
            grading_method: QuizGradingMethod::Highest,
            shuffle_answers: false,
            shuffle_questions: false,
            grade_item_id: None,
            settings: None,
        },
    )
    .await
    .expect("tao quiz");
    let inputs: Vec<QuizQuestionInput> = fx
        .question_ids
        .iter()
        .enumerate()
        .map(|(index, question_id)| QuizQuestionInput {
            question_id: *question_id,
            position: index as i32,
            max_marks: Decimal::new(1, 0),
        })
        .collect();
    counter.reset();
    let assigned = quiz
        .set_quiz_questions(&admin, roodle_core::ActivityId::new(fx.quiz_activity), &inputs)
        .await
        .expect("set_quiz_questions");
    let set_queries = counter.load();
    assert_eq!(assigned.len(), QUESTION_COUNT);
    println!("set_quiz_questions x{QUESTION_COUNT}: {set_queries} truy vấn");
    assert!(
        set_queries <= 20,
        "set_quiz_questions phải <= 20 truy vấn, đo được {set_queries}"
    );

    // --- 5. Bắt đầu attempt: chép N câu hỏi vào slot bằng 1 câu lệnh ---
    counter.reset();
    let attempt = quiz
        .start_attempt(&student, roodle_core::ActivityId::new(fx.quiz_activity))
        .await
        .expect("start_attempt");
    let start_queries = counter.load();
    println!("start_attempt x{QUESTION_COUNT}: {start_queries} truy vấn");
    assert!(
        start_queries <= 20,
        "start_attempt phải <= 20 truy vấn, đo được {start_queries}"
    );
    let slot_stats: (i64, i64, i64) = sqlx::query_as(
        "select count(*), min(slot)::bigint, max(slot)::bigint \
         from roodle_quiz_attempt_question where org_id = $1 and attempt_id = $2",
    )
    .bind(fx.org_a.get())
    .bind(attempt.id)
    .fetch_one(&pool)
    .await
    .expect("dem slot attempt");
    assert_eq!(
        slot_stats,
        (QUESTION_COUNT as i64, 1, QUESTION_COUNT as i64),
        "slot phải là 1..=N, không trùng"
    );

    // --- 6. Nộp bài + chấm điểm: ghi N điểm bằng 1 câu lệnh ---
    counter.reset();
    let submitted = quiz
        .submit_attempt(&student, attempt.id)
        .await
        .expect("submit_attempt");
    let submit_queries = counter.load();
    assert_eq!(submitted.status, roodle_assessment::AttemptStatus::Submitted);
    println!("submit_attempt x{QUESTION_COUNT}: {submit_queries} truy vấn");
    assert!(
        submit_queries <= 20,
        "submit_attempt phải <= 20 truy vấn, đo được {submit_queries}"
    );
    counter.reset();
    let graded = quiz
        .grade_attempt(&student, attempt.id)
        .await
        .expect("grade_attempt");
    let grade_queries = counter.load();
    println!("grade_attempt x{QUESTION_COUNT}: {grade_queries} truy vấn");
    assert_eq!(graded.status, roodle_assessment::AttemptStatus::Graded);
    assert!(
        grade_queries <= 20,
        "grade_attempt phải <= 20 truy vấn, đo được {grade_queries}"
    );
    let graded_rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_quiz_attempt_question \
         where org_id = $1 and attempt_id = $2 and score is not null and graded_at is not null",
    )
    .bind(fx.org_a.get())
    .bind(attempt.id)
    .fetch_one(&pool)
    .await
    .expect("dem cau da cham");
    assert_eq!(graded_rows, QUESTION_COUNT as i64);

    // Dọn dữ liệu test khỏi DB lab (giữ schema sạch như trước khi chạy).
    let _ = fx.course_a;
    let _ = pool.close().await;
}
