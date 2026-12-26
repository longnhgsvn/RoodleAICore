// Test quiz + attempt state machine + chấm điểm + hết giờ
// (roadmap `quiz-attempt-state-machine`, P4 order 40, deliverable
// `tests/quiz_attempt.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/quiz_attempt.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test quiz_attempt \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Property test cham diem deterministic cho 4 qtype: diem trong
//   [0, max_marks], dung response => full marks, cung input => cung output.
// - State machine attempt: in_progress -> submitted -> graded,
//   in_progress -> abandoned; chuyen sai tra InvalidTransition (409);
//   max_attempts va unique (quiz_id, user_id, attempt_no).
// - Nop dong thoi: chi 1 request submit thanh cong, 1 request 409; chi 1 event
//   attempt.submitted trong DB.
// - Het gio: submit qua deadline ghi submitted_at = deadline, event
//   attempt.timeout_submitted; worker sweep_expired_attempts chuyen in_progress
//   qua han sang submitted -> graded; abandoned khong bi worker cham.
// - Event audit append-only roodle_quiz_attempt_event + roodle_audit_log.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use roodle_assessment::qbank::{
    MultichoiceOption, MultichoicePayload, NumericalPayload, QuestionPayload, ShortAnswerPayload,
    TrueFalsePayload,
};
use roodle_assessment::{
    correct_response, ensure_attempt_transition, grade_question, validate_quiz_config,
    validate_quiz_questions, AttemptStatus, CreateQuizInput, QuestionBankService, QuizGradingMethod,
    QuizQuestionInput, QuizService,
};
use roodle_core::{
    ActivityId, AppError, CourseId, DomainError, FixedClock, OrgId, RequestContext, UserId,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

// ===========================================================================
// Property test chấm điểm (không cần DB)
// ===========================================================================

fn arb_marks() -> impl Strategy<Value = Decimal> {
    (1i64..=1000).prop_map(|value| Decimal::new(value, 2))
}

fn arb_decimal_small() -> impl Strategy<Value = Decimal> {
    (-500i64..=500).prop_map(|value| Decimal::new(value, 2))
}

fn arb_payload() -> impl Strategy<Value = QuestionPayload> {
    let multichoice = (
        prop::collection::vec(any::<bool>(), 2..6usize),
        any::<bool>(),
    )
        .prop_filter("can it nhat 1 dap an dung", |(flags, _)| {
            flags.iter().any(|flag| *flag)
        })
        .prop_map(|(flags, _single_hint)| {
            let ids = ["a", "b", "c", "d", "e"];
            let choices: Vec<MultichoiceOption> = flags
                .iter()
                .enumerate()
                .map(|(index, correct)| MultichoiceOption {
                    id: ids[index].to_string(),
                    text: format!("Lua chon {}", ids[index]),
                    correct: *correct,
                })
                .collect();
            let correct_count = choices.iter().filter(|choice| choice.correct).count();
            QuestionPayload::Multichoice(MultichoicePayload {
                prompt: "Cau hoi".to_string(),
                choices,
                single: correct_count == 1,
            })
        });

    let truefalse = any::<bool>().prop_map(|correct| {
        QuestionPayload::TrueFalse(TrueFalsePayload {
            prompt: "Dung hay sai".to_string(),
            correct,
        })
    });

    let shortanswer = (
        prop::collection::vec("[a-z]{1,6}", 1..4usize),
        any::<bool>(),
    )
        .prop_map(|(answers, case_sensitive)| {
            let mut unique: Vec<String> = Vec::new();
            for answer in answers {
                let key = if case_sensitive {
                    answer.clone()
                } else {
                    answer.to_lowercase()
                };
                if !unique.iter().any(|existing| {
                    if case_sensitive {
                        *existing == key
                    } else {
                        existing.to_lowercase() == key
                    }
                }) {
                    unique.push(answer);
                }
            }
            QuestionPayload::ShortAnswer(ShortAnswerPayload {
                prompt: "Tra loi ngan".to_string(),
                accepted_answers: unique,
                case_sensitive,
            })
        });

    let numerical = (
        arb_decimal_small(),
        (0i64..=500).prop_map(|value| Decimal::new(value, 2)),
    )
        .prop_map(|(answer, tolerance)| {
            QuestionPayload::Numerical(NumericalPayload {
                prompt: "Tra loi so".to_string(),
                answer,
                tolerance,
                unit: None,
            })
        });

    prop_oneof![multichoice, truefalse, shortanswer, numerical]
}

fn arb_json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-1000i64..1000).prop_map(|value| json!(value)),
        "[a-z]{0,5}".prop_map(|text| json!(text)),
    ];
    leaf.prop_recursive(3, 16, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::vec(("[a-z_]{1,8}", inner), 0..3)
                .prop_map(|items| Value::Object(items.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn grading_property_bounded_deterministic_and_full_on_correct(
        payload in arb_payload(),
        marks in arb_marks(),
        response in prop::option::of(arb_json_value()),
    ) {
        let score = grade_question(&payload, response.as_ref(), marks);
        prop_assert!(score >= Decimal::ZERO, "diem am: {score}");
        prop_assert!(score <= marks, "diem vuot max: {score} > {marks}");
        // Deterministic: goi lai cung input => cung output.
        let again = grade_question(&payload, response.as_ref(), marks);
        prop_assert_eq!(score, again);
        // max_marks <= 0 => 0.
        prop_assert_eq!(grade_question(&payload, response.as_ref(), Decimal::ZERO), Decimal::ZERO);
        // Response dung chuan => full marks.
        let correct = correct_response(&payload);
        prop_assert_eq!(grade_question(&payload, Some(&correct), marks), marks);
    }
}

proptest! {
    #[test]
    fn grading_property_wrong_answers_score_zero(
        payload in arb_payload(),
        marks in arb_marks(),
    ) {
        let wrong = match &payload {
            QuestionPayload::Multichoice(payload) => {
                let ids: Vec<String> = payload
                    .choices
                    .iter()
                    .filter(|choice| !choice.correct)
                    .map(|choice| choice.id.clone())
                    .collect();
                if ids.is_empty() {
                    json!({ "selected": ["zzz"] })
                } else {
                    json!({ "selected": ids })
                }
            }
            QuestionPayload::TrueFalse(payload) => json!({ "answer": !payload.correct }),
            QuestionPayload::ShortAnswer(_) => json!({ "answer": "zzz-khong-dung-zzz" }),
            QuestionPayload::Numerical(payload) => {
                let answer = payload.answer + payload.tolerance + Decimal::ONE;
                json!({ "answer": answer.to_string() })
            }
            _ => json!({}),
        };
        prop_assert_eq!(grade_question(&payload, Some(&wrong), marks), Decimal::ZERO);
        // Thieu response / response sai dang => 0.
        prop_assert_eq!(grade_question(&payload, None, marks), Decimal::ZERO);
        prop_assert_eq!(grade_question(&payload, Some(&json!("nope")), marks), Decimal::ZERO);
        prop_assert_eq!(grade_question(&payload, Some(&json!({})), marks), Decimal::ZERO);
    }
}

#[test]
fn grading_unit_rules_for_each_qtype() {
    let marks = Decimal::new(25, 1); // 2.5

    let mc = QuestionPayload::Multichoice(MultichoicePayload {
        prompt: "Chon".to_string(),
        choices: vec![
            MultichoiceOption {
                id: "a".to_string(),
                text: "A".to_string(),
                correct: true,
            },
            MultichoiceOption {
                id: "b".to_string(),
                text: "B".to_string(),
                correct: false,
            },
        ],
        single: true,
    });
    assert_eq!(
        grade_question(&mc, Some(&json!({"selected": ["a"]})), marks),
        marks
    );
    assert_eq!(
        grade_question(&mc, Some(&json!({"selected": "a"})), marks),
        marks
    );
    assert_eq!(
        grade_question(&mc, Some(&json!({"selected": ["a", "b"]})), marks),
        Decimal::ZERO
    );
    assert_eq!(
        grade_question(&mc, Some(&json!({"selected": ["b"]})), marks),
        Decimal::ZERO
    );

    let tf = QuestionPayload::TrueFalse(TrueFalsePayload {
        prompt: "Dung?".to_string(),
        correct: true,
    });
    assert_eq!(
        grade_question(&tf, Some(&json!({"answer": true})), marks),
        marks
    );
    assert_eq!(
        grade_question(&tf, Some(&json!({"answer": "true"})), marks),
        Decimal::ZERO
    );

    let sa = QuestionPayload::ShortAnswer(ShortAnswerPayload {
        prompt: "Thu do?".to_string(),
        accepted_answers: vec!["Paris".to_string()],
        case_sensitive: false,
    });
    assert_eq!(
        grade_question(&sa, Some(&json!({"answer": "  paris  "})), marks),
        marks
    );
    assert_eq!(
        grade_question(&sa, Some(&json!({"answer": "London"})), marks),
        Decimal::ZERO
    );

    let num = QuestionPayload::Numerical(NumericalPayload {
        prompt: "So?".to_string(),
        answer: Decimal::new(35, 1), // 3.5
        tolerance: Decimal::new(1, 1), // 0.1
        unit: None,
    });
    assert_eq!(
        grade_question(&num, Some(&json!({"answer": "3.6"})), marks),
        marks
    );
    assert_eq!(
        grade_question(&num, Some(&json!({"answer": 3.5})), marks),
        marks
    );
    assert_eq!(
        grade_question(&num, Some(&json!({"answer": "3.7"})), marks),
        Decimal::ZERO
    );
    assert_eq!(
        grade_question(&num, Some(&json!({"answer": "abc"})), marks),
        Decimal::ZERO
    );
    println!("quiz_attempt: grading deterministic cho 4 qtype OK");
}

#[test]
fn attempt_state_machine_transitions() {
    assert!(ensure_attempt_transition(AttemptStatus::InProgress, AttemptStatus::Submitted).is_ok());
    assert!(ensure_attempt_transition(AttemptStatus::InProgress, AttemptStatus::Abandoned).is_ok());
    assert!(ensure_attempt_transition(AttemptStatus::Submitted, AttemptStatus::Graded).is_ok());

    let invalid = [
        (AttemptStatus::InProgress, AttemptStatus::Graded),
        (AttemptStatus::Submitted, AttemptStatus::Submitted),
        (AttemptStatus::Submitted, AttemptStatus::Abandoned),
        (AttemptStatus::Graded, AttemptStatus::Submitted),
        (AttemptStatus::Graded, AttemptStatus::Graded),
        (AttemptStatus::Abandoned, AttemptStatus::Submitted),
        (AttemptStatus::Abandoned, AttemptStatus::Graded),
    ];
    for (from, to) in invalid {
        let error = ensure_attempt_transition(from, to).expect_err("phai tu choi");
        assert!(
            matches!(error, DomainError::InvalidTransition { .. }),
            "{from:?}->{to:?}: {error:?}"
        );
        assert_eq!(error.http_status(), 409);
    }
    for status in AttemptStatus::ALL {
        assert_eq!(AttemptStatus::parse(status.as_str()).unwrap(), *status);
    }
    println!("quiz_attempt: state machine transitions OK");
}

#[test]
fn quiz_config_and_question_validation() {
    let activity_id = ActivityId::new(1);
    let base = CreateQuizInput {
        activity_id,
        time_limit_secs: Some(600),
        max_attempts: 2,
        grading_method: QuizGradingMethod::Highest,
        shuffle_answers: false,
        shuffle_questions: true,
        grade_item_id: None,
        settings: Some(json!({"pass_grade": 5})),
    };
    let valid = validate_quiz_config(&base).expect("config hop le");
    assert_eq!(valid.time_limit_secs, Some(600));
    assert_eq!(valid.settings["pass_grade"], 5);

    let mut bad_time = base.clone();
    bad_time.time_limit_secs = Some(0);
    assert!(matches!(
        validate_quiz_config(&bad_time),
        Err(DomainError::InvalidValue { field: "time_limit_secs", .. })
    ));
    let mut bad_attempts = base.clone();
    bad_attempts.max_attempts = -1;
    assert!(matches!(
        validate_quiz_config(&bad_attempts),
        Err(DomainError::InvalidValue { field: "max_attempts", .. })
    ));
    let mut bad_settings = base.clone();
    bad_settings.settings = Some(json!([1, 2]));
    assert!(matches!(
        validate_quiz_config(&bad_settings),
        Err(DomainError::InvalidValue { field: "settings", .. })
    ));

    let questions = vec![
        QuizQuestionInput {
            question_id: 10,
            position: 0,
            max_marks: Decimal::new(2, 0),
        },
        QuizQuestionInput {
            question_id: 11,
            position: 1,
            max_marks: Decimal::new(15, 1),
        },
    ];
    assert_eq!(validate_quiz_questions(&questions).unwrap().len(), 2);
    let dup = vec![questions[0].clone(), questions[0].clone()];
    assert!(matches!(
        validate_quiz_questions(&dup),
        Err(DomainError::InvalidValue { field: "question_id", .. })
    ));
    let zero_marks = vec![QuizQuestionInput {
        question_id: 10,
        position: 0,
        max_marks: Decimal::ZERO,
    }];
    assert!(matches!(
        validate_quiz_questions(&zero_marks),
        Err(DomainError::InvalidValue { field: "max_marks", .. })
    ));
}

// ===========================================================================
// Hạ tầng test DB
// ===========================================================================

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "quiz_attempt: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(14)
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
    println!("quiz_attempt: using database={db_name}");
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

fn dt(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .unwrap()
}

fn ctx(org: OrgId, user: UserId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, Some(user), at)
}

fn service_at(pool: &PgPool, at: DateTime<Utc>) -> QuizService {
    QuizService::with_clock(pool.clone(), Arc::new(FixedClock::new(at)))
}

fn qbank_at(pool: &PgPool, at: DateTime<Utc>) -> QuestionBankService {
    QuestionBankService::with_clock(pool.clone(), Arc::new(FixedClock::new(at)))
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    student_a: UserId,
    student_b: UserId,
    outsider_a: UserId,
    course_a: CourseId,
    course_b: CourseId,
    quiz_activity_a: ActivityId,
    quiz_activity_b: ActivityId,
    assignment_activity_a: ActivityId,
    question_ids: Vec<i64>,
}

async fn make_org(pool: &PgPool, slug: &str) -> OrgId {
    let id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ($1, $2) returning id")
            .bind(slug)
            .bind(format!("Org {slug}"))
            .fetch_one(pool)
            .await
            .expect("insert org");
    OrgId::new(id)
}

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
    .bind(format!("{username}@lab.test"))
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

async fn make_course(pool: &PgPool, org: OrgId, code: &str) -> CourseId {
    let category_id: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, $2, $3) returning id",
    )
    .bind(org.get())
    .bind(format!("Danh muc {code}"))
    .bind(format!("dm-{}", code.to_ascii_lowercase()))
    .fetch_one(pool)
    .await
    .expect("insert category");
    let course_id: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, $3, $3, 'published') returning id",
    )
    .bind(org.get())
    .bind(category_id)
    .bind(code)
    .fetch_one(pool)
    .await
    .expect("insert course");
    CourseId::new(course_id)
}

async fn make_activity(
    pool: &PgPool,
    org: OrgId,
    course: CourseId,
    kind: &str,
    status: &str,
    visible: bool,
) -> ActivityId {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_activity \
           (org_id, course_id, kind, title, visible, status, completion_mode) \
         values ($1, $2, $3, $4, $5, $6, 'manual') returning id",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(kind)
    .bind(format!("Hoat dong {kind}"))
    .bind(visible)
    .bind(status)
    .fetch_one(pool)
    .await
    .expect("insert activity");
    ActivityId::new(id)
}

async fn enroll(pool: &PgPool, org: OrgId, course: CourseId, user: UserId) {
    sqlx::query(
        "insert into roodle_enrollment (org_id, course_id, user_id, status, source) \
         values ($1, $2, $3, 'active', 'manual')",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(user.get())
    .execute(pool)
    .await
    .expect("insert enrollment");
}

/// Tạo 4 câu hỏi (mỗi qtype 1 câu) qua QuestionBankService.
async fn make_questions(
    pool: &PgPool,
    org: OrgId,
    course: CourseId,
    admin: UserId,
    at: DateTime<Utc>,
) -> Vec<i64> {
    let qbank = qbank_at(pool, at);
    let admin_ctx = ctx(org, admin, at);
    let bank = qbank
        .create_bank(
            &admin_ctx,
            roodle_assessment::CreateBankInput {
                course_id: Some(course),
                name: "Ngan hang quiz".to_string(),
                visibility: roodle_assessment::BankVisibility::Course,
            },
        )
        .await
        .expect("tao bank");

    let payloads = [
        (
            "multichoice",
            json!({
                "prompt": "Chon dap an dung",
                "choices": [
                    {"id": "a", "text": "A", "correct": true},
                    {"id": "b", "text": "B", "correct": false},
                    {"id": "c", "text": "C", "correct": false}
                ],
                "single": true
            }),
        ),
        (
            "truefalse",
            json!({"prompt": "1 + 1 = 2?", "correct": true}),
        ),
        (
            "shortanswer",
            json!({"prompt": "Thu do?", "accepted_answers": ["Paris"], "case_sensitive": false}),
        ),
        (
            "numerical",
            json!({"prompt": "3.5?", "answer": "3.5", "tolerance": "0.1"}),
        ),
    ];
    let mut ids = Vec::new();
    for (index, (qtype, payload)) in payloads.into_iter().enumerate() {
        let question = qbank
            .create_question(
                &admin_ctx,
                roodle_assessment::CreateQuestionInput {
                    bank_id: bank.id,
                    qtype: qtype.to_string(),
                    name: format!("Cau {index}"),
                    payload,
                    schema_version: Some(1),
                    status: None,
                },
            )
            .await
            .expect("tao question");
        ids.push(question.id);
    }
    ids
}

async fn seed(pool: &PgPool, at: DateTime<Utc>) -> Fixture {
    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;
    let admin_caps = [
        "course.read",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
    ];
    let student_caps = ["course.read", "assessment.read"];
    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role_a = make_role(pool, org_a, "student", &student_caps).await;
    let outsider_role_a = make_role(pool, org_a, "outsider", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", student_role_a).await;
    let student_b = make_user(pool, org_a, "student_b", student_role_a).await;
    let outsider_a = make_user(pool, org_a, "outsider_a", outsider_role_a).await;

    let course_a = make_course(pool, org_a, "QUZ101").await;
    let course_b = make_course(pool, org_b, "QUZ201").await;
    enroll(pool, org_a, course_a, student_a).await;
    enroll(pool, org_a, course_a, student_b).await;

    let quiz_activity_a = make_activity(pool, org_a, course_a, "quiz", "published", true).await;
    let quiz_activity_b = make_activity(pool, org_b, course_b, "quiz", "published", true).await;
    let assignment_activity_a =
        make_activity(pool, org_a, course_a, "assignment", "published", true).await;

    let question_ids = make_questions(pool, org_a, course_a, admin_a, at).await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        student_b,
        outsider_a,
        course_a,
        course_b,
        quiz_activity_a,
        quiz_activity_b,
        assignment_activity_a,
        question_ids,
    }
}

/// Tạo quiz 4 câu: marks [2, 1, 2, 1] (tong 6), khong gioi han thoi gian.
async fn setup_quiz(
    service: &QuizService,
    fx: &Fixture,
    at: DateTime<Utc>,
    time_limit_secs: Option<i32>,
    max_attempts: i32,
) -> ActivityId {
    let admin = ctx(fx.org_a, fx.admin_a, at);
    service
        .create_quiz(
            &admin,
            CreateQuizInput {
                activity_id: fx.quiz_activity_a,
                time_limit_secs,
                max_attempts,
                grading_method: QuizGradingMethod::Highest,
                shuffle_answers: false,
                shuffle_questions: false,
                grade_item_id: None,
                settings: Some(json!({"pass_grade": 4})),
            },
        )
        .await
        .expect("tao quiz");
    let marks = [
        Decimal::new(2, 0),
        Decimal::new(1, 0),
        Decimal::new(2, 0),
        Decimal::new(1, 0),
    ];
    let inputs: Vec<QuizQuestionInput> = fx
        .question_ids
        .iter()
        .enumerate()
        .map(|(index, question_id)| QuizQuestionInput {
            question_id: *question_id,
            position: index as i32,
            max_marks: marks[index],
        })
        .collect();
    service
        .set_quiz_questions(&admin, fx.quiz_activity_a, &inputs)
        .await
        .expect("gan cau hoi");
    fx.quiz_activity_a
}

/// Trả lời tất cả slot: cau 1,2,3 dung; cau 4 sai (5 thay vi 3.5) => 5/6.
async fn answer_all_but_numerical(
    service: &QuizService,
    learner: &RequestContext,
    attempt_id: i64,
) {
    service
        .save_response(learner, attempt_id, 1, Some(json!({"selected": ["a"]})))
        .await
        .expect("tra loi cau 1");
    service
        .save_response(learner, attempt_id, 2, Some(json!({"answer": true})))
        .await
        .expect("tra loi cau 2");
    service
        .save_response(learner, attempt_id, 3, Some(json!({"answer": " paris "})))
        .await
        .expect("tra loi cau 3");
    service
        .save_response(learner, attempt_id, 4, Some(json!({"answer": "5"})))
        .await
        .expect("tra loi cau 4");
}

async fn answer_all_correct(service: &QuizService, learner: &RequestContext, attempt_id: i64) {
    service
        .save_response(learner, attempt_id, 1, Some(json!({"selected": ["a"]})))
        .await
        .expect("tra loi cau 1");
    service
        .save_response(learner, attempt_id, 2, Some(json!({"answer": true})))
        .await
        .expect("tra loi cau 2");
    service
        .save_response(learner, attempt_id, 3, Some(json!({"answer": "PARIS"})))
        .await
        .expect("tra loi cau 3");
    service
        .save_response(learner, attempt_id, 4, Some(json!({"answer": "3.55"})))
        .await
        .expect("tra loi cau 4");
}

// ===========================================================================
// Test DB: vong doi attempt, cham diem, event, audit, phan quyen
// ===========================================================================

#[tokio::test]
async fn attempt_lifecycle_grading_events_and_permissions() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 10, 8, 0, 0);
    let fx = seed(&pool, now).await;
    let service = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);

    // --- Bang quiz ton tai tren fresh DB ---
    for table in [
        "roodle_quiz",
        "roodle_quiz_question",
        "roodle_quiz_attempt",
        "roodle_quiz_attempt_question",
        "roodle_quiz_attempt_event",
    ] {
        let reg: Option<String> = sqlx::query_scalar("select to_regclass($1)::text")
            .bind(format!("public.{table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(reg.is_some(), "thieu bang {table}");
    }

    // --- Tao quiz: activity khong phai quiz bi tu choi ---
    let wrong_kind = service
        .create_quiz(
            &admin,
            CreateQuizInput {
                activity_id: fx.assignment_activity_a,
                time_limit_secs: None,
                max_attempts: 1,
                grading_method: QuizGradingMethod::Highest,
                shuffle_answers: false,
                shuffle_questions: false,
                grade_item_id: None,
                settings: None,
            },
        )
        .await;
    assert!(
        matches!(
            wrong_kind,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "activity.kind",
                ..
            }))
        ),
        "{wrong_kind:?}"
    );

    setup_quiz(&service, &fx, now, None, 2).await;

    // Tao quiz trung PK activity_id -> 409
    let duplicate = service
        .create_quiz(
            &admin,
            CreateQuizInput {
                activity_id: fx.quiz_activity_a,
                time_limit_secs: None,
                max_attempts: 2,
                grading_method: QuizGradingMethod::Highest,
                shuffle_answers: false,
                shuffle_questions: false,
                grade_item_id: None,
                settings: None,
            },
        )
        .await;
    assert!(matches!(duplicate, Err(AppError::Conflict { .. })), "{duplicate:?}");
    let quiz = service
        .get_quiz(&admin, fx.quiz_activity_a)
        .await
        .expect("doc quiz");
    assert_eq!(quiz.max_attempts, 2);
    assert_eq!(quiz.grading_method, QuizGradingMethod::Highest);
    assert_eq!(quiz.course_id, fx.course_a);
    assert_ne!(quiz.course_id, fx.course_b);
    let questions = service
        .list_quiz_questions(&admin, fx.quiz_activity_a)
        .await
        .expect("list questions");
    assert_eq!(questions.len(), 4);
    assert_eq!(questions[0].question_id, fx.question_ids[0]);
    assert_eq!(questions[3].max_marks, Decimal::new(1, 0));

    // --- Bat dau attempt ---
    let learner = ctx(fx.org_a, fx.student_a, now);
    let attempt = service
        .start_attempt(&learner, fx.quiz_activity_a)
        .await
        .expect("start attempt");
    assert_eq!(attempt.attempt_no, 1);
    assert_eq!(attempt.status, AttemptStatus::InProgress);
    assert_eq!(attempt.started_at, now);
    assert_eq!(attempt.submitted_at, None);
    assert_eq!(attempt.graded_at, None);
    assert_eq!(attempt.total_score, None);
    let slots = service
        .list_attempt_questions(&learner, attempt.id)
        .await
        .expect("list attempt questions");
    assert_eq!(slots.len(), 4);
    assert!(slots.iter().all(|slot| slot.score.is_none() && slot.response.is_none()));
    assert_eq!(slots[0].question_id, fx.question_ids[0]);
    assert!(slots.iter().all(|slot| !slot.qtype.as_str().is_empty()));

    // Slot khong ton tai -> 404
    let bad_slot = service
        .save_response(&learner, attempt.id, 99, Some(json!({"answer": 1})))
        .await;
    assert!(matches!(bad_slot, Err(AppError::NotFound)), "{bad_slot:?}");

    answer_all_but_numerical(&service, &learner, attempt.id).await;

    // --- Nop bai ---
    let submitted = service
        .submit_attempt(&learner, attempt.id)
        .await
        .expect("submit attempt");
    assert_eq!(submitted.status, AttemptStatus::Submitted);
    assert_eq!(submitted.submitted_at, Some(now));
    assert_eq!(submitted.graded_at, None);
    // version: 1 (start) + 4 lan save_response + 1 lan submit = 6
    assert_eq!(submitted.version, 6);

    // Nop lai / sua cau tra loi sau khi nop -> 409
    let resubmit = service.submit_attempt(&learner, attempt.id).await;
    assert!(
        matches!(
            resubmit,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "{resubmit:?}"
    );
    assert_eq!(resubmit.unwrap_err().http_status(), 409);
    let late_edit = service
        .save_response(&learner, attempt.id, 1, Some(json!({"selected": ["b"]})))
        .await;
    assert!(
        matches!(
            late_edit,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "{late_edit:?}"
    );

    // --- Cham diem deterministic ---
    let graded = service
        .grade_attempt(&learner, attempt.id)
        .await
        .expect("grade attempt");
    assert_eq!(graded.status, AttemptStatus::Graded);
    assert_eq!(graded.graded_at, Some(now));
    assert_eq!(graded.total_score, Some(Decimal::new(5, 0)));
    let graded_slots = service
        .list_attempt_questions(&learner, attempt.id)
        .await
        .expect("slots sau cham");
    let scores: Vec<Decimal> = graded_slots
        .iter()
        .map(|slot| slot.score.expect("da cham"))
        .collect();
    assert_eq!(
        scores,
        vec![
            Decimal::new(2, 0),
            Decimal::new(1, 0),
            Decimal::new(2, 0),
            Decimal::ZERO
        ]
    );
    assert!(graded_slots.iter().all(|slot| slot.graded_at == Some(now)));
    // Cham lai -> 409
    let regrade = service.grade_attempt(&learner, attempt.id).await;
    assert!(
        matches!(
            regrade,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "{regrade:?}"
    );

    // --- Event audit append-only ---
    let events = service
        .list_attempt_events(&learner, attempt.id)
        .await
        .expect("list events");
    let event_types: Vec<&str> = events.iter().map(|event| event.event_type.as_str()).collect();
    assert_eq!(
        event_types,
        vec!["attempt.started", "attempt.submitted", "attempt.graded"]
    );
    assert_eq!(
        events[2].payload["total_score"],
        json!("5"),
        "payload graded phai co total_score"
    );
    assert_eq!(events[2].payload["max_score"], json!("6"));
    let audit_rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_audit_log \
         where org_id = $1 and entity_type = 'quiz_attempt' and entity_id = $2",
    )
    .bind(fx.org_a.get())
    .bind(attempt.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit_rows, 3, "start + submit + grade = 3 audit");

    // --- Attempt 2: abandon dung state ---
    let attempt2 = service
        .start_attempt(&learner, fx.quiz_activity_a)
        .await
        .expect("start attempt 2");
    assert_eq!(attempt2.attempt_no, 2);
    let abandoned = service
        .abandon_attempt(&learner, attempt2.id)
        .await
        .expect("abandon attempt 2");
    assert_eq!(abandoned.status, AttemptStatus::Abandoned);
    assert_eq!(abandoned.submitted_at, Some(now));
    assert_eq!(abandoned.graded_at, None);
    assert_eq!(abandoned.total_score, None);
    let submit_abandoned = service.submit_attempt(&learner, attempt2.id).await;
    assert!(
        matches!(
            submit_abandoned,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "{submit_abandoned:?}"
    );
    let grade_abandoned = service.grade_attempt(&learner, attempt2.id).await;
    assert!(
        matches!(
            grade_abandoned,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "{grade_abandoned:?}"
    );
    let audit_rows_2: i64 = sqlx::query_scalar(
        "select count(*) from roodle_audit_log \
         where org_id = $1 and entity_type = 'quiz_attempt' and entity_id = $2",
    )
    .bind(fx.org_a.get())
    .bind(attempt2.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit_rows_2, 2, "start + abandon = 2 audit");

    // --- max_attempts = 2: attempt 3 bi tu choi ---
    let third = service.start_attempt(&learner, fx.quiz_activity_a).await;
    assert!(
        matches!(
            third,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "quiz.max_attempts",
                ..
            }))
        ),
        "{third:?}"
    );

    // --- Phan quyen ---
    let anon = RequestContext::new(Uuid::new_v4(), fx.org_a, None, now);
    assert_eq!(
        service
            .start_attempt(&anon, fx.quiz_activity_a)
            .await
            .unwrap_err()
            .http_status(),
        401
    );
    let outsider = ctx(fx.org_a, fx.outsider_a, now);
    let not_enrolled = service.start_attempt(&outsider, fx.quiz_activity_a).await;
    assert!(matches!(not_enrolled, Err(AppError::Forbidden { .. })), "{not_enrolled:?}");
    // Nguoi khac khong doc duoc attempt khi khong co quyen
    let peek = service.get_attempt(&outsider, attempt.id).await;
    assert!(matches!(peek, Err(AppError::Forbidden { .. })), "{peek:?}");
    // Khac org -> 404
    let other_org = ctx(fx.org_b, fx.admin_b, now);
    let cross = service.get_quiz(&other_org, fx.quiz_activity_a).await;
    assert!(matches!(cross, Err(AppError::NotFound)), "{cross:?}");
    let cross_attempt = service.get_attempt(&other_org, attempt.id).await;
    assert!(matches!(cross_attempt, Err(AppError::NotFound)), "{cross_attempt:?}");
    // Quiz cua org B chua duoc tao -> NotFound khi org B doc/bat dau
    let cross_b = service.get_quiz(&other_org, fx.quiz_activity_b).await;
    assert!(matches!(cross_b, Err(AppError::NotFound)), "{cross_b:?}");
    let cross_start = service.start_attempt(&other_org, fx.quiz_activity_b).await;
    assert!(matches!(cross_start, Err(AppError::NotFound)), "{cross_start:?}");
    // Giao vien co grade.manage cham duoc bai cua hoc vien
    let attempt_b = service
        .start_attempt(&ctx(fx.org_a, fx.student_b, now), fx.quiz_activity_a)
        .await
        .expect("start student B");
    let learner_b = ctx(fx.org_a, fx.student_b, now);
    answer_all_correct(&service, &learner_b, attempt_b.id).await;
    service
        .submit_attempt(&learner_b, attempt_b.id)
        .await
        .expect("submit student B");
    let teacher_graded = service
        .grade_attempt(&admin, attempt_b.id)
        .await
        .expect("admin cham bai");
    assert_eq!(teacher_graded.total_score, Some(Decimal::new(6, 0)));

    println!(
        "quiz_attempt: vong doi attempt, cham diem 5/6 va 6/6, event, audit, state machine, phan quyen OK"
    );
    pool.close().await;
}

// ===========================================================================
// Test DB: nop dong thoi chi 1 attempt duoc submit
// ===========================================================================

#[tokio::test]
async fn concurrent_submit_only_one_wins() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 11, 9, 0, 0);
    let fx = seed(&pool, now).await;
    let service = service_at(&pool, now);
    setup_quiz(&service, &fx, now, None, 0).await;

    let learner = ctx(fx.org_a, fx.student_a, now);
    let attempt = service
        .start_attempt(&learner, fx.quiz_activity_a)
        .await
        .expect("start attempt");
    answer_all_correct(&service, &learner, attempt.id).await;

    // Hai request nop dong thoi cung attempt.
    let s1 = service.clone();
    let s2 = service.clone();
    let c1 = ctx(fx.org_a, fx.student_a, now);
    let c2 = ctx(fx.org_a, fx.student_a, now);
    let (r1, r2) = tokio::join!(
        s1.submit_attempt(&c1, attempt.id),
        s2.submit_attempt(&c2, attempt.id)
    );
    let ok_count = [&r1, &r2].iter().filter(|result| result.is_ok()).count();
    assert_eq!(
        ok_count, 1,
        "chi 1 request duoc submit: r1={r1:?} r2={r2:?}"
    );
    let error = [&r1, &r2]
        .iter()
        .find_map(|result| result.as_ref().err())
        .expect("phai co 1 request loi");
    assert_eq!(error.http_status(), 409, "request thua phai 409: {error:?}");

    let row_status: String =
        sqlx::query_scalar("select status from roodle_quiz_attempt where id = $1")
            .bind(attempt.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row_status, "submitted");
    let submitted_events: i64 = sqlx::query_scalar(
        "select count(*) from roodle_quiz_attempt_event \
         where attempt_id = $1 and event_type = 'attempt.submitted'",
    )
    .bind(attempt.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(submitted_events, 1, "chi 1 event submit duoc ghi");

    // Cham diem sau race van dung.
    let graded = service
        .grade_attempt(&learner, attempt.id)
        .await
        .expect("grade sau race");
    assert_eq!(graded.status, AttemptStatus::Graded);
    assert_eq!(graded.total_score, Some(Decimal::new(6, 0)));

    // Hai request start dong thoi khong tao trung attempt_no (unique DB/Conflict).
    let s3 = service.clone();
    let s4 = service.clone();
    let c3 = ctx(fx.org_a, fx.student_b, now);
    let c4 = ctx(fx.org_a, fx.student_b, now);
    let (a1, a2) = tokio::join!(
        s3.start_attempt(&c3, fx.quiz_activity_a),
        s4.start_attempt(&c4, fx.quiz_activity_a)
    );
    let started_ok = [&a1, &a2].iter().filter(|result| result.is_ok()).count();
    assert!(started_ok >= 1, "it nhat 1 start thanh cong: {a1:?} / {a2:?}");
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_quiz_attempt where quiz_id = $1 and user_id = $2",
    )
    .bind(fx.quiz_activity_a.get())
    .bind(fx.student_b.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(rows <= 2, "khong duoc tao qua so request: {rows}");
    let distinct_no: i64 = sqlx::query_scalar(
        "select count(distinct attempt_no) from roodle_quiz_attempt \
         where quiz_id = $1 and user_id = $2",
    )
    .bind(fx.quiz_activity_a.get())
    .bind(fx.student_b.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(distinct_no, rows, "attempt_no khong trung");

    println!("quiz_attempt: nop dong thoi chi 1 submit thanh cong (409 cho request thua) OK");
    pool.close().await;
}

// ===========================================================================
// Test DB: het gio / timeout / abandoned
// ===========================================================================

#[tokio::test]
async fn timeout_and_abandoned_states() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let t0 = dt(2026, 3, 12, 7, 0, 0);
    let fx = seed(&pool, t0).await;
    let service_t0 = service_at(&pool, t0);
    setup_quiz(&service_t0, &fx, t0, Some(60), 0).await;

    let learner_t0 = ctx(fx.org_a, fx.student_a, t0);
    let attempt = service_t0
        .start_attempt(&learner_t0, fx.quiz_activity_a)
        .await
        .expect("start attempt 1");
    answer_all_correct(&service_t0, &learner_t0, attempt.id).await;

    // Qua deadline: khong luu duoc cau tra loi nua.
    let t_late = t0 + chrono::Duration::seconds(61);
    let service_late = service_at(&pool, t_late);
    let learner_late = ctx(fx.org_a, fx.student_a, t_late);
    let too_late = service_late
        .save_response(&learner_late, attempt.id, 1, Some(json!({"selected": ["b"]})))
        .await;
    assert!(
        matches!(
            too_late,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "quiz.time_limit",
                ..
            }))
        ),
        "{too_late:?}"
    );

    // Worker sweep: attempt qua han -> submitted (tai deadline) -> graded.
    let swept = service_late
        .sweep_expired_attempts(fx.org_a, 10)
        .await
        .expect("sweep expired");
    assert_eq!(swept.len(), 1, "phai cham dung 1 attempt qua han");
    let record = &swept[0];
    assert_eq!(record.id, attempt.id);
    assert_eq!(record.status, AttemptStatus::Graded);
    assert_eq!(record.submitted_at, Some(t0 + chrono::Duration::seconds(60)));
    assert_eq!(record.graded_at, Some(t_late));
    assert_eq!(record.total_score, Some(Decimal::new(6, 0)));

    let events = service_late
        .list_attempt_events(&learner_late, attempt.id)
        .await
        .expect("events attempt 1");
    let types: Vec<&str> = events.iter().map(|event| event.event_type.as_str()).collect();
    assert_eq!(
        types,
        vec![
            "attempt.started",
            "attempt.timeout_submitted",
            "attempt.graded"
        ]
    );
    assert_eq!(events[1].payload["auto"], json!(true));
    assert_eq!(
        events[2].payload["auto"],
        json!(true),
        "graded do worker phai auto=true"
    );

    // Sweep lan 2 khong xu ly lai attempt da graded.
    let swept_again = service_late
        .sweep_expired_attempts(fx.org_a, 10)
        .await
        .expect("sweep lan 2");
    assert!(swept_again.is_empty(), "khong duoc cham lai: {swept_again:?}");

    // --- Nop muon (submit sau deadline) -> submitted_at = deadline ---
    let attempt2 = service_t0
        .start_attempt(&learner_t0, fx.quiz_activity_a)
        .await
        .expect("start attempt 2");
    let submit_late = service_late
        .submit_attempt(&learner_late, attempt2.id)
        .await
        .expect("submit qua deadline");
    assert_eq!(submit_late.status, AttemptStatus::Submitted);
    assert_eq!(
        submit_late.submitted_at,
        Some(t0 + chrono::Duration::seconds(60)),
        "submitted_at phai la deadline khi nop muon"
    );
    let events2 = service_late
        .list_attempt_events(&learner_late, attempt2.id)
        .await
        .expect("events attempt 2");
    assert_eq!(events2.last().unwrap().event_type, "attempt.timeout_submitted");
    assert_eq!(events2.last().unwrap().payload["auto"], json!(true));
    // Sau do cham binh thuong.
    let graded2 = service_late
        .grade_attempt(&learner_late, attempt2.id)
        .await
        .expect("grade attempt 2");
    assert_eq!(graded2.status, AttemptStatus::Graded);
    assert_eq!(graded2.total_score, Some(Decimal::ZERO), "khong tra loi => 0");

    // --- Abandoned: khong bi worker cham ---
    let attempt3 = service_t0
        .start_attempt(&learner_t0, fx.quiz_activity_a)
        .await
        .expect("start attempt 3");
    let t_mid = t0 + chrono::Duration::seconds(10);
    let service_mid = service_at(&pool, t_mid);
    let learner_mid = ctx(fx.org_a, fx.student_a, t_mid);
    let abandoned = service_mid
        .abandon_attempt(&learner_mid, attempt3.id)
        .await
        .expect("abandon attempt 3");
    assert_eq!(abandoned.status, AttemptStatus::Abandoned);
    assert_eq!(abandoned.submitted_at, Some(t_mid));
    assert_eq!(abandoned.graded_at, None);
    assert_eq!(abandoned.total_score, None);
    let events3 = service_mid
        .list_attempt_events(&learner_mid, attempt3.id)
        .await
        .expect("events attempt 3");
    assert_eq!(
        events3.last().unwrap().event_type,
        "attempt.abandoned"
    );
    // Worker sweep sau do khong dong toi attempt abandoned.
    let swept_after_abandon = service_late
        .sweep_expired_attempts(fx.org_a, 10)
        .await
        .expect("sweep sau abandon");
    assert!(
        swept_after_abandon.is_empty(),
        "abandoned khong duoc worker cham: {swept_after_abandon:?}"
    );
    let still = service_late
        .get_attempt(&learner_late, attempt3.id)
        .await
        .expect("doc lai attempt 3");
    assert_eq!(still.status, AttemptStatus::Abandoned);
    assert_eq!(still.graded_at, None);

    // --- Attempt bo trong qua han: worker cham 0 diem ---
    let attempt4 = service_t0
        .start_attempt(&learner_t0, fx.quiz_activity_a)
        .await
        .expect("start attempt 4");
    let swept4 = service_late
        .sweep_expired_attempts(fx.org_a, 10)
        .await
        .expect("sweep attempt 4");
    assert_eq!(swept4.len(), 1);
    assert_eq!(swept4[0].id, attempt4.id);
    assert_eq!(swept4[0].status, AttemptStatus::Graded);
    assert_eq!(swept4[0].total_score, Some(Decimal::ZERO));

    println!(
        "quiz_attempt: het gio (sweep -> graded, submit muon -> timeout_submitted) va abandoned dung state OK"
    );
    pool.close().await;
}

#[test]
fn common_helpers_sanity() {
    // Giu import FromStr duoc dung (parse enum) va tranh canh bao unused.
    assert_eq!(
        AttemptStatus::from_str("in_progress").unwrap(),
        AttemptStatus::InProgress
    );
    assert_eq!(
        QuizGradingMethod::from_str("highest").unwrap(),
        QuizGradingMethod::Highest
    );
    let payload = QuestionPayload::TrueFalse(TrueFalsePayload {
        prompt: "x".to_string(),
        correct: false,
    });
    assert_eq!(grade_question(&payload, Some(&correct_response(&payload)), Decimal::ONE), Decimal::ONE);
}
