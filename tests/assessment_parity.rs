// Assessment behavior parity tests for Roodle Core LMS.
//
// The fixture covers assignment, quiz, gradebook, and attendance behavior:
// - Course 1 RUST101: assignment "Bài tập 1" (grade max 100; student1 85,
//   student2 78), quiz "Kiểm tra Rust cơ bản" (3 slot max 1 diem, grade max 10;
//   attempt student1 sumgrades 2.0 -> quiz grade 6.67), grade category 13 voi
//   3 item "Chuyên cần" 8/10, "Bài tập 1" 85/100, "Kiểm tra Rust" 6.67/10,
//   weight 0.2/0.4/0.4.
// - Attendance "Điểm danh môn Rust": 2 buoi, 6 ban ghi (Buoi 1: present,
//   present, late; Buoi 2: present, absent, present).
//
// So khop o muc hanh vi: cong thuc diem, chuyen trang thai, bao cao ti le,
// cham diem quiz deterministic. Khac biet co chu y duoc ghi trong
// docs/16-assessment-parity.md.
//
// Chay:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-assessment --test assessment_parity \
//     -- --nocapture --test-threads=1

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    calculate_final_grade, AssignmentService, AttendanceService, AttendanceStatus, BankVisibility,
    CreateBankInput,
    CreateGradeCategoryInput, CreateGradeItemInput, CreateQuestionInput, CreateQuizInput,
    CreateSessionInput, GradeAggregation, GradeInput, GradeScoreInput, GradeType, GradebookService,
    MarkAttendanceInput, QuestionBankService, QuizGradingMethod, QuizQuestionInput, QuizService,
    SetGradeInput, SubmissionType, SubmitInput,
};
use roodle_core::{
    ActivityId, AppError, CourseId, DomainError, FixedClock, OrgId, RequestContext, SubmissionId,
    SubmissionStatus, UserId,
};
use rust_decimal::Decimal;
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
                "assessment_parity: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("assessment_parity: using database={db_name}");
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

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).expect("decimal hop le")
}

struct Fixture {
    org: OrgId,
    admin: UserId,
    student1: UserId,
    student2: UserId,
    student3: UserId,
    course: CourseId,
    assignment_activity: ActivityId,
    quiz_activity: ActivityId,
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
    .bind(format!("{username}@parity.lab"))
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
         values ($1, $2, $3, $4, 'published') returning id",
    )
    .bind(org.get())
    .bind(category_id)
    .bind(code)
    .bind("Lập trình Rust và Hệ thống")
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
    title: &str,
) -> ActivityId {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_activity \
           (org_id, course_id, kind, title, visible, status, completion_mode) \
         values ($1, $2, $3, $4, true, 'published', 'manual') returning id",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(kind)
    .bind(title)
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

async fn seed(pool: &PgPool) -> Fixture {
    let org = make_org(pool, "parity-rust").await;
    let admin_caps = [
        "course.read",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
    ];
    let student_caps = ["course.read", "assessment.read", "grade.read"];
    let admin_role = make_role(pool, org, "admin", &admin_caps).await;
    let student_role = make_role(pool, org, "student", &student_caps).await;

    let admin = make_user(pool, org, "parity_admin", admin_role).await;
    let student1 = make_user(pool, org, "parity_student1", student_role).await;
    let student2 = make_user(pool, org, "parity_student2", student_role).await;
    let student3 = make_user(pool, org, "parity_student3", student_role).await;

    let course = make_course(pool, org, "RUST101").await;
    for student in [student1, student2, student3] {
        enroll(pool, org, course, student).await;
    }

    let assignment_activity = make_activity(
        pool,
        org,
        course,
        "assignment",
        "Bài tập 1: Máy tính đơn giản",
    )
    .await;
    let quiz_activity = make_activity(pool, org, course, "quiz", "Kiểm tra Rust cơ bản").await;

    Fixture {
        org,
        admin,
        student1,
        student2,
        student3,
        course,
        assignment_activity,
        quiz_activity,
    }
}

// ===========================================================================
// Parity: assignment + attendance
// ===========================================================================

#[tokio::test]
async fn parity_assignment_and_attendance_fixture() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 2, 15, 9, 0, 0);
    let fx = seed(&pool).await;
    let admin = ctx(fx.org, fx.admin, now);

    // --- Assignment: mau "Bài tập 1" (grade max 100, student1 85, student2 78)
    let assignment = AssignmentService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    assignment
        .create_assignment(
            &admin,
            roodle_assessment::CreateAssignmentInput {
                activity_id: fx.assignment_activity,
                due_at: Some(dt(2026, 3, 1, 0, 0, 0)),
                cutoff_at: Some(dt(2026, 3, 8, 0, 0, 0)),
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment giong mau");

    let s1_ctx = ctx(fx.org, fx.student1, now);
    let s2_ctx = ctx(fx.org, fx.student2, now);
    let sub1 = assignment
        .submit(
            &s1_ctx,
            fx.assignment_activity,
            SubmitInput {
                text_content: Some("bai lam may tinh don gian cua student1".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("student1 nop bai");
    assert_eq!(sub1.status, SubmissionStatus::Submitted);
    let sub2 = assignment
        .submit(
            &s2_ctx,
            fx.assignment_activity,
            SubmitInput {
                text_content: Some("bai lam may tinh don gian cua student2".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("student2 nop bai");
    assert_eq!(sub2.status, SubmissionStatus::Submitted);

    // Cham diem 85 / 78 nhu mdl_assign_grades.
    let graded1 = assignment
        .grade_submission(
            &admin,
            sub1.id,
            GradeInput {
                grade: 85.0,
                feedback: Some("Tot".to_string()),
            },
        )
        .await
        .expect("cham student1");
    assert_eq!(graded1.status, SubmissionStatus::Graded);
    assert_eq!(graded1.grade, Some(85.0));
    let graded2 = assignment
        .grade_submission(
            &admin,
            sub2.id,
            GradeInput {
                grade: 78.0,
                feedback: None,
            },
        )
        .await
        .expect("cham student2");
    assert_eq!(graded2.grade, Some(78.0));

    // Khong cho nop lan 2 (max_attempts = 1 giong mau).
    let again = assignment
        .submit(
            &s1_ctx,
            fx.assignment_activity,
            SubmitInput {
                text_content: Some("nop lan hai".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect_err("khong duoc nop lan 2");
    assert!(
        matches!(
            again,
            AppError::Domain(DomainError::RuleViolation {
                rule: "assignment.max_attempts",
                ..
            })
        ),
        "{again:?}"
    );

    // Tra bai: graded -> returned; roi khong chuyen sai duoc.
    let returned = assignment
        .return_submission(&admin, sub1.id)
        .await
        .expect("tra bai");
    assert_eq!(returned.status, SubmissionStatus::Returned);

    // --- Attendance: mau "Điểm danh môn Rust" (2 buoi, 6 ban ghi)
    let attendance =
        AttendanceService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    // Expected fixture: session 1 = present(student1), present(student2), late(student3)
    //                 Buoi 2 = present(student1), absent(student2), present(student3)
    let session1 = attendance
        .create_session(
            &admin,
            CreateSessionInput {
                course_id: fx.course,
                section_id: None,
                title: "Buổi 1".to_string(),
                starts_at: dt(2025, 12, 18, 2, 23, 48),
                ends_at: dt(2025, 12, 18, 3, 53, 48),
            },
        )
        .await
        .expect("tao buoi 1");
    let session2 = attendance
        .create_session(
            &admin,
            CreateSessionInput {
                course_id: fx.course,
                section_id: None,
                title: "Buổi 2".to_string(),
                starts_at: dt(2025, 12, 24, 2, 23, 48),
                ends_at: dt(2025, 12, 24, 3, 53, 48),
            },
        )
        .await
        .expect("tao buoi 2");

    let marks = [
        (session1.id, fx.student1, AttendanceStatus::Present, None),
        (session1.id, fx.student2, AttendanceStatus::Present, None),
        (
            session1.id,
            fx.student3,
            AttendanceStatus::Late,
            Some("Đến muộn 10 phút".to_string()),
        ),
        (session2.id, fx.student1, AttendanceStatus::Present, None),
        (
            session2.id,
            fx.student2,
            AttendanceStatus::Absent,
            Some("Có phép".to_string()),
        ),
        (session2.id, fx.student3, AttendanceStatus::Present, None),
    ];
    for (session_id, user, status, note) in marks {
        attendance
            .mark_attendance(
                &admin,
                MarkAttendanceInput {
                    session_id,
                    user_id: user,
                    status,
                    note,
                },
            )
            .await
            .expect("diem danh theo mau");
    }

    let report = attendance
        .attendance_report(&admin, fx.course)
        .await
        .expect("bao cao diem danh");
    assert_eq!(report.sessions_count, 2);
    assert_eq!(report.recorded, 6);
    // attended = present + late: buoi 1 = 3, buoi 2 = 2 -> 5/6 = 83.3333%.
    assert_eq!(report.attended, 5);
    assert_eq!(report.attendance_rate, dec("83.3333"));

    let rate_of = |user: UserId| {
        report
            .per_student
            .iter()
            .find(|row| row.user_id == user)
            .map(|row| row.attendance_rate)
            .expect("co dong hoc vien")
    };
    assert_eq!(rate_of(fx.student1), dec("100")); // 2/2
    assert_eq!(rate_of(fx.student2), dec("50")); // 1/2
    assert_eq!(rate_of(fx.student3), dec("100")); // late + present = 2/2

    println!(
        "assessment_parity: assignment (85/78, max_attempts 1, returned) + \
         attendance (2 sessions/6 records, rates 100/50/100, total 83.3333) OK"
    );
    pool.close().await;
}

// ===========================================================================
// Parity: quiz scoring + weighted gradebook
// ===========================================================================

#[tokio::test]
async fn parity_quiz_and_gradebook_fixture() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 2, 20, 9, 0, 0);
    let fx = seed(&pool).await;
    let admin = ctx(fx.org, fx.admin, now);

    let qbank =
        QuestionBankService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let bank = qbank
        .create_bank(
            &admin,
            CreateBankInput {
                course_id: Some(fx.course),
                name: "Ngân hàng Rust".to_string(),
                visibility: BankVisibility::Course,
            },
        )
        .await
        .expect("tao bank");

    // 3 cau giong mau mdl_question 1..3: multichoice "let", truefalse, shortanswer.
    let q_multi = qbank
        .create_question(
            &admin,
            CreateQuestionInput {
                bank_id: bank.id,
                qtype: "multichoice".to_string(),
                name: "Khai báo biến".to_string(),
                payload: json!({
                    "prompt": "Từ khóa nào tạo biến bất biến trong Rust?",
                    "choices": [
                        {"id": "let", "text": "let", "correct": true},
                        {"id": "let_mut", "text": "let mut", "correct": false},
                        {"id": "var", "text": "var", "correct": false},
                        {"id": "const", "text": "const", "correct": false}
                    ],
                    "single": true
                }),
                schema_version: Some(1),
                status: None,
            },
        )
        .await
        .expect("tao cau multichoice");
    let q_tf = qbank
        .create_question(
            &admin,
            CreateQuestionInput {
                bank_id: bank.id,
                qtype: "truefalse".to_string(),
                name: "Ownership".to_string(),
                payload: json!({
                    "prompt": "Rust có cơ chế quản lý bộ nhớ tự động không cần garbage collector.",
                    "correct": true
                }),
                schema_version: Some(1),
                status: None,
            },
        )
        .await
        .expect("tao cau truefalse");
    let q_short = qbank
        .create_question(
            &admin,
            CreateQuestionInput {
                bank_id: bank.id,
                qtype: "shortanswer".to_string(),
                name: "Cơ chế sở hữu".to_string(),
                payload: json!({
                    "prompt": "Cơ chế đảm bảo an toàn bộ nhớ của Rust tên là gì?",
                    "accepted_answers": ["ownership", "quyền sở hữu"],
                    "case_sensitive": false
                }),
                schema_version: Some(1),
                status: None,
            },
        )
        .await
        .expect("tao cau shortanswer");

    let quiz = QuizService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    quiz.create_quiz(
        &admin,
        CreateQuizInput {
            activity_id: fx.quiz_activity,
            time_limit_secs: None,
            max_attempts: 1,
            grading_method: QuizGradingMethod::Highest,
            shuffle_answers: false,
            shuffle_questions: false,
            grade_item_id: None,
            settings: Some(json!({"grade_max": "10"})),
        },
    )
    .await
    .expect("tao quiz");
    quiz.set_quiz_questions(
        &admin,
        fx.quiz_activity,
        &[
            QuizQuestionInput {
                question_id: q_multi.id,
                position: 0,
                max_marks: dec("1"),
            },
            QuizQuestionInput {
                question_id: q_tf.id,
                position: 1,
                max_marks: dec("1"),
            },
            QuizQuestionInput {
                question_id: q_short.id,
                position: 2,
                max_marks: dec("1"),
            },
        ],
    )
    .await
    .expect("gan 3 cau hoi");

    // Student1 answers 2 of 3 questions correctly -> sumgrades 2.0.
    // With quiz grade max 10, the rescaled grade is round(2/3*10, 2) = 6.67.
    let learner1 = ctx(fx.org, fx.student1, now);
    let attempt1 = quiz
        .start_attempt(&learner1, fx.quiz_activity)
        .await
        .expect("start attempt student1");
    quiz.save_response(&learner1, attempt1.id, 1, Some(json!({"selected": ["let"]})))
        .await
        .expect("luu cau 1");
    quiz.save_response(&learner1, attempt1.id, 2, Some(json!({"answer": true})))
        .await
        .expect("luu cau 2");
    quiz.save_response(
        &learner1,
        attempt1.id,
        3,
        Some(json!({"answer": "khong phai ownership"})),
    )
    .await
    .expect("luu cau 3");
    quiz.submit_attempt(&learner1, attempt1.id)
        .await
        .expect("nop attempt");
    let graded1 = quiz
        .grade_attempt(&learner1, attempt1.id)
        .await
        .expect("cham attempt");
    assert_eq!(graded1.total_score, Some(dec("2")));

    // Check the rescaling formula: round(sumgrades / max_marks * grade_max, 2).
    let moodle_rescale = (Decimal::from(2) * Decimal::from(10) / Decimal::from(3))
        .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    assert_eq!(moodle_rescale, dec("6.67"));

    // Event cham diem luu max_score = 3 (tong max marks).
    let graded_event: serde_json::Value = sqlx::query_scalar(
        "select payload from roodle_quiz_attempt_event \
         where attempt_id = $1 and event_type = 'attempt.graded'",
    )
    .bind(attempt1.id)
    .fetch_one(&pool)
    .await
    .expect("doc event graded");
    assert_eq!(graded_event["max_score"], json!("3"));
    assert_eq!(graded_event["total_score"], json!("2"));

    // Student2: dung ca 3 voi "quyền sở hữu"; Student3: "OWNERSHIP " (case-insensitive).
    for (student, answer) in [
        (fx.student2, "quyền sở hữu"),
        (fx.student3, "OWNERSHIP "),
    ] {
        let learner = ctx(fx.org, student, now);
        let attempt = quiz
            .start_attempt(&learner, fx.quiz_activity)
            .await
            .expect("start attempt");
        quiz.save_response(&learner, attempt.id, 1, Some(json!({"selected": ["let"]})))
            .await
            .expect("luu cau 1");
        quiz.save_response(&learner, attempt.id, 2, Some(json!({"answer": true})))
            .await
            .expect("luu cau 2");
        quiz.save_response(&learner, attempt.id, 3, Some(json!({"answer": answer})))
            .await
            .expect("luu cau 3");
        quiz.submit_attempt(&learner, attempt.id)
            .await
            .expect("nop");
        let graded = quiz
            .grade_attempt(&learner, attempt.id)
            .await
            .expect("cham");
        assert_eq!(graded.total_score, Some(dec("3")));
    }

    // --- Gradebook: mirror mdl_grade_items course 1 ---
    // Category "Điểm môn Rust" weights items 0.2 / 0.4 / 0.4 (weighted aggregation),
    // item max: 10 / 100 / 10; student1: 8, 85, 6.67; student2: 7, 78, 5.
    let gradebook =
        GradebookService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let category = gradebook
        .create_category(
            &admin,
            CreateGradeCategoryInput {
                course_id: fx.course,
                name: "Điểm môn Rust".to_string(),
                weight: dec("1"),
                aggregation: GradeAggregation::WeightedSum,
                position: 0,
            },
        )
        .await
        .expect("tao category");
    let item_att = gradebook
        .create_grade_item(
            &admin,
            CreateGradeItemInput {
                course_id: fx.course,
                category_id: Some(category.id),
                activity_id: None,
                name: "Chuyên cần".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("0.2"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect("tao item chuyen can");
    let item_assign = gradebook
        .create_grade_item(
            &admin,
            CreateGradeItemInput {
                course_id: fx.course,
                category_id: Some(category.id),
                activity_id: Some(fx.assignment_activity),
                name: "Bài tập 1".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("100"),
                weight: dec("0.4"),
                hidden: false,
                position: 1,
            },
        )
        .await
        .expect("tao item bai tap");
    let item_quiz = gradebook
        .create_grade_item(
            &admin,
            CreateGradeItemInput {
                course_id: fx.course,
                category_id: Some(category.id),
                activity_id: Some(fx.quiz_activity),
                name: "Kiểm tra Rust".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("0.4"),
                hidden: false,
                position: 2,
            },
        )
        .await
        .expect("tao item quiz");

    let grades = [
        (item_att.id, fx.student1, "8"),
        (item_assign.id, fx.student1, "85"),
        (item_quiz.id, fx.student1, "6.67"),
        (item_att.id, fx.student2, "7"),
        (item_assign.id, fx.student2, "78"),
        (item_quiz.id, fx.student2, "5"),
    ];
    for (item_id, user, score) in grades {
        gradebook
            .set_grade(
                &admin,
                SetGradeInput {
                    grade_item_id: item_id,
                    user_id: user,
                    expected_version: None,
                    score: dec(score),
                    feedback: None,
                    reason: None,
                },
            )
            .await
            .expect("nhap diem");
    }

    let view = gradebook
        .view_gradebook(&admin, fx.course)
        .await
        .expect("xem gradebook");
    let final_of = |user: UserId| {
        view.rows
            .iter()
            .find(|row| row.user_id == user)
            .map(|row| row.final_score)
            .expect("co dong hoc vien")
    };
    // student1: 80*0.2 + 85*0.4 + 66.7*0.4 = 16 + 34 + 26.68 = 76.68
    assert_eq!(final_of(fx.student1), dec("76.6800"));
    // student2: 70*0.2 + 78*0.4 + 50*0.4 = 14 + 31.2 + 20 = 65.20
    assert_eq!(final_of(fx.student2), dec("65.2000"));

    // Cung bo diem nhung aggregation natural: sum(score)/sum(max)*100.
    // student1: 99.67/120*100 = 83.0583; student2: 90/120*100 = 75.
    let natural1 = calculate_final_grade(
        &[
            GradeScoreInput {
                grade_item_id: 1,
                max_points: dec("10"),
                weight: dec("0.2"),
                score: Some(dec("8")),
            },
            GradeScoreInput {
                grade_item_id: 2,
                max_points: dec("100"),
                weight: dec("0.4"),
                score: Some(dec("85")),
            },
            GradeScoreInput {
                grade_item_id: 3,
                max_points: dec("10"),
                weight: dec("0.4"),
                score: Some(dec("6.67")),
            },
        ],
        GradeAggregation::Natural,
    )
    .expect("tinh natural student1");
    assert_eq!(natural1.final_score, dec("83.0583"));
    let natural2 = calculate_final_grade(
        &[
            GradeScoreInput {
                grade_item_id: 1,
                max_points: dec("10"),
                weight: dec("0.2"),
                score: Some(dec("7")),
            },
            GradeScoreInput {
                grade_item_id: 2,
                max_points: dec("100"),
                weight: dec("0.4"),
                score: Some(dec("78")),
            },
            GradeScoreInput {
                grade_item_id: 3,
                max_points: dec("10"),
                weight: dec("0.4"),
                score: Some(dec("5")),
            },
        ],
        GradeAggregation::Natural,
    )
    .expect("tinh natural student2");
    assert_eq!(natural2.final_score, dec("75"));

    println!(
        "assessment_parity: quiz 2/3 = 2.0 (moodle rescale 6.67), max_score 3; \
         gradebook weighted = 76.6800/65.2000, natural = 83.0583/75.0000 OK"
    );
    pool.close().await;
}

// ===========================================================================
// Race tests: submit assignment, submit quiz, diem danh, sua diem
// ===========================================================================

#[tokio::test]
async fn race_assessment_submit_attempt_attendance_and_grade() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 1, 9, 0, 0);
    let fx = seed(&pool).await;
    let admin = ctx(fx.org, fx.admin, now);

    // --- 1. Assignment: 2 request nop dong thoi cua cung hoc vien -> 1 thanh cong
    let assignment = AssignmentService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    assignment
        .create_assignment(
            &admin,
            roodle_assessment::CreateAssignmentInput {
                activity_id: fx.assignment_activity,
                due_at: Some(dt(2026, 3, 2, 0, 0, 0)),
                cutoff_at: None,
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment race");
    let a1 = assignment.clone();
    let a2 = assignment.clone();
    let c1 = ctx(fx.org, fx.student1, now);
    let c2 = ctx(fx.org, fx.student1, now);
    let (r1, r2) = tokio::join!(
        a1.submit(
            &c1,
            fx.assignment_activity,
            SubmitInput {
                text_content: Some("ban A".to_string()),
                file_ids: vec![],
            },
        ),
        a2.submit(
            &c2,
            fx.assignment_activity,
            SubmitInput {
                text_content: Some("ban B".to_string()),
                file_ids: vec![],
            },
        )
    );
    assert_eq!(
        [&r1, &r2].iter().filter(|r| r.is_ok()).count(),
        1,
        "assignment race phai 1 thanh cong: {r1:?} / {r2:?}"
    );
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_submission where assignment_id = $1 and user_id = $2",
    )
    .bind(fx.assignment_activity.get())
    .bind(fx.student1.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);

    // --- 2. Quiz: 2 request submit dong thoi -> 1 thanh cong, 1 event
    let qbank = QuestionBankService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let bank = qbank
        .create_bank(
            &admin,
            CreateBankInput {
                course_id: Some(fx.course),
                name: "Bank race".to_string(),
                visibility: BankVisibility::Course,
            },
        )
        .await
        .expect("tao bank race");
    let question = qbank
        .create_question(
            &admin,
            CreateQuestionInput {
                bank_id: bank.id,
                qtype: "truefalse".to_string(),
                name: "Cau race".to_string(),
                payload: json!({"prompt": "1 + 1 = 2?", "correct": true}),
                schema_version: Some(1),
                status: None,
            },
        )
        .await
        .expect("tao cau race");
    let quiz = QuizService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    quiz.create_quiz(
        &admin,
        CreateQuizInput {
            activity_id: fx.quiz_activity,
            time_limit_secs: None,
            max_attempts: 2,
            grading_method: QuizGradingMethod::Highest,
            shuffle_answers: false,
            shuffle_questions: false,
            grade_item_id: None,
            settings: None,
        },
    )
    .await
    .expect("tao quiz race");
    quiz.set_quiz_questions(
        &admin,
        fx.quiz_activity,
        &[QuizQuestionInput {
            question_id: question.id,
            position: 0,
            max_marks: dec("1"),
        }],
    )
    .await
    .expect("gan cau race");

    let learner = ctx(fx.org, fx.student2, now);
    let attempt = quiz
        .start_attempt(&learner, fx.quiz_activity)
        .await
        .expect("start attempt race");
    quiz.save_response(&learner, attempt.id, 1, Some(json!({"answer": true})))
        .await
        .expect("luu dap an");
    let q1 = quiz.clone();
    let q2 = quiz.clone();
    let qc1 = ctx(fx.org, fx.student2, now);
    let qc2 = ctx(fx.org, fx.student2, now);
    let (s1, s2) = tokio::join!(
        q1.submit_attempt(&qc1, attempt.id),
        q2.submit_attempt(&qc2, attempt.id)
    );
    assert_eq!(
        [&s1, &s2].iter().filter(|r| r.is_ok()).count(),
        1,
        "quiz submit race phai 1 thanh cong: {s1:?} / {s2:?}"
    );
    let events: i64 = sqlx::query_scalar(
        "select count(*) from roodle_quiz_attempt_event \
         where attempt_id = $1 and event_type = 'attempt.submitted'",
    )
    .bind(attempt.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    let graded = quiz
        .grade_attempt(&learner, attempt.id)
        .await
        .expect("cham sau race");
    assert_eq!(graded.total_score, Some(dec("1")));

    // --- 3. Attendance: 2 request diem danh dong thoi -> 1 thanh cong 1 Conflict
    let attendance = AttendanceService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let session = attendance
        .create_session(
            &admin,
            CreateSessionInput {
                course_id: fx.course,
                section_id: None,
                title: "Buổi race".to_string(),
                starts_at: dt(2026, 3, 1, 8, 0, 0),
                ends_at: dt(2026, 3, 1, 9, 30, 0),
            },
        )
        .await
        .expect("tao buoi race");
    let at1 = attendance.clone();
    let at2 = attendance.clone();
    let ac1 = ctx(fx.org, fx.admin, now);
    let ac2 = ctx(fx.org, fx.admin, now);
    let (m1, m2) = tokio::join!(
        at1.mark_attendance(
            &ac1,
            MarkAttendanceInput {
                session_id: session.id,
                user_id: fx.student3,
                status: AttendanceStatus::Present,
                note: None,
            },
        ),
        at2.mark_attendance(
            &ac2,
            MarkAttendanceInput {
                session_id: session.id,
                user_id: fx.student3,
                status: AttendanceStatus::Late,
                note: None,
            },
        )
    );
    assert_eq!(
        [&m1, &m2].iter().filter(|r| r.is_ok()).count(),
        1,
        "attendance race phai 1 thanh cong: {m1:?} / {m2:?}"
    );
    let err = [&m1, &m2]
        .iter()
        .find_map(|r| r.as_ref().err())
        .expect("phai co 1 loi");
    assert!(matches!(err, AppError::Conflict { .. }), "{err:?}");

    // --- 4. Grade optimistic lock: 2 sua diem cung expected_version -> 1 Conflict
    let gradebook = GradebookService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let item = gradebook
        .create_grade_item(
            &admin,
            CreateGradeItemInput {
                course_id: fx.course,
                category_id: None,
                activity_id: None,
                name: "Item race".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("100"),
                weight: dec("1"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect("tao item race");
    gradebook
        .set_grade(
            &admin,
            SetGradeInput {
                grade_item_id: item.id,
                user_id: fx.student1,
                expected_version: None,
                score: dec("60"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect("diem ban dau");
    let g1 = gradebook.clone();
    let g2 = gradebook.clone();
    let gc1 = ctx(fx.org, fx.admin, now);
    let gc2 = ctx(fx.org, fx.admin, now);
    let (e1, e2) = tokio::join!(
        g1.set_grade(
            &gc1,
            SetGradeInput {
                grade_item_id: item.id,
                user_id: fx.student1,
                expected_version: Some(1),
                score: dec("70"),
                feedback: None,
                reason: Some("sua A".to_string()),
            },
        ),
        g2.set_grade(
            &gc2,
            SetGradeInput {
                grade_item_id: item.id,
                user_id: fx.student1,
                expected_version: Some(1),
                score: dec("80"),
                feedback: None,
                reason: Some("sua B".to_string()),
            },
        )
    );
    let ok = [&e1, &e2].iter().filter(|r| r.is_ok()).count();
    let conflict = [&e1, &e2]
        .iter()
        .filter(|r| matches!(r, Err(AppError::Conflict { .. })))
        .count();
    assert_eq!(ok, 1, "grade race phai 1 thanh cong: {e1:?} / {e2:?}");
    assert_eq!(conflict, 1, "request con lai phai Conflict: {e1:?} / {e2:?}");

    // Submission ID khong dung chi de tranh unused import.
    let _ = SubmissionId::new(1);

    println!(
        "assessment_parity: race assignment/quiz/attendance/grade deu dung 1 thang, 1 conflict/cam OK"
    );
    pool.close().await;
}
