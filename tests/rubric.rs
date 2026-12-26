// Test tich hop rubric, cham diem, feedback, lich su diem
// (roadmap `rubric-grading`, P4 order 36, deliverable `tests/rubric.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/rubric.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test rubric \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Tao rubric + criterion + level; cham diem theo rubric; diem tong hop ghi
//   `roodle_grade`, chi tiet theo tieu chi ghi `roodle_rubric_grade`, feedback
//   ghi `roodle_feedback`, lich su ghi `roodle_grade_history`.
// - Sua diem voi optimistic lock `expected_version`: dung version thi tang
//   version + ghi history; version cu -> 409 Conflict; 2 request sua dong thoi
//   cung version -> dung 1 thang, 1 nhan 409.
// - Diem tinh bang Decimal, lam tron 4 chu so thap phan (NUMERIC(10,4)),
//   khong dung f64.
// - Kiem quyen: hoc vien khong cham duoc (403), khac org 404, anon 401.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    AssignmentService, CreateAssignmentInput, CreateCriterionInput, CreateLevelInput,
    CreateRubricInput, CriterionScoreInput, RubricGradeInput, RubricService, SubmissionType,
    SubmitInput,
};
use roodle_core::{
    ActivityId, AppError, CourseId, FixedClock, OrgId, RequestContext, SubmissionId, UserId,
};
use rust_decimal::Decimal;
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
                "rubric: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("rubric: using database={db_name}");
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

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("decimal hop le")
}

fn dt(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .unwrap()
}

fn ctx(org: OrgId, user: UserId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, Some(user), at)
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    student_a: UserId,
    outsider_a: UserId,
    course_a: CourseId,
    course_b: CourseId,
    activity_a: ActivityId,
    grade_item_a: i64,
    activity_no_grade: ActivityId,
    submission_id: SubmissionId,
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

async fn make_grade_item(
    pool: &PgPool,
    org: OrgId,
    course: CourseId,
    activity: ActivityId,
    name: &str,
) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_grade_item \
           (org_id, course_id, activity_id, name, grade_type, max_points, weight) \
         values ($1, $2, $3, $4, 'value', 10, 1) returning id",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(activity.get())
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("insert grade item")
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

async fn seed(pool: &PgPool, now: DateTime<Utc>) -> Fixture {
    let org_a = make_org(pool, "org-rubric-a").await;
    let org_b = make_org(pool, "org-rubric-b").await;
    let admin_caps = [
        "course.read",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
    ];
    let student_caps = ["course.read", "assessment.read", "grade.read"];
    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role_a = make_role(pool, org_a, "student", &student_caps).await;
    let outsider_role_a = make_role(pool, org_a, "outsider", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", student_role_a).await;
    let outsider_a = make_user(pool, org_a, "outsider_a", outsider_role_a).await;

    let course_a = make_course(pool, org_a, "RUB101").await;
    let course_b = make_course(pool, org_b, "RUB201").await;
    enroll(pool, org_a, course_a, student_a).await;

    let activity_a = make_activity(pool, org_a, course_a, "assignment", "published", true).await;
    let activity_no_grade =
        make_activity(pool, org_a, course_a, "assignment", "published", true).await;
    let _activity_b = make_activity(pool, org_b, course_b, "assignment", "published", true).await;
    let grade_item_a = make_grade_item(pool, org_a, course_a, activity_a, "Bai tap rubric").await;

    // Tao assignment + bai nop qua AssignmentService (dung service that).
    let assignment_service =
        AssignmentService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let admin_ctx = ctx(org_a, admin_a, now);
    assignment_service
        .create_assignment(
            &admin_ctx,
            CreateAssignmentInput {
                activity_id: activity_a,
                due_at: None,
                cutoff_at: None,
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: Some(grade_item_a),
                settings: None,
            },
        )
        .await
        .expect("tao assignment co grade item");
    assignment_service
        .create_assignment(
            &admin_ctx,
            CreateAssignmentInput {
                activity_id: activity_no_grade,
                due_at: None,
                cutoff_at: None,
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment khong grade item");
    let student_ctx = ctx(org_a, student_a, now);
    let submission = assignment_service
        .submit(
            &student_ctx,
            activity_a,
            SubmitInput {
                text_content: Some("bai lam rubric".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("nop bai");

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        outsider_a,
        course_a,
        course_b,
        activity_a,
        grade_item_a,
        activity_no_grade,
        submission_id: submission.id,
    }
}

fn rubric_input(course: CourseId, activity: ActivityId) -> CreateRubricInput {
    CreateRubricInput {
        course_id: course,
        activity_id: Some(activity),
        name: "  Rubric bai tap  ".to_string(),
        description: Some("  Danh gia bai lam  ".to_string()),
        max_points: dec("10"),
        criteria: vec![
            CreateCriterionInput {
                name: "Noi dung".to_string(),
                description: None,
                weight: dec("1.5"),
                levels: vec![
                    CreateLevelInput {
                        label: "Tot".to_string(),
                        description: None,
                        points: dec("2.5"),
                    },
                    CreateLevelInput {
                        label: "Dat".to_string(),
                        description: None,
                        points: dec("1.25"),
                    },
                ],
            },
            CreateCriterionInput {
                name: "Trinh bay".to_string(),
                description: None,
                weight: dec("1"),
                levels: vec![
                    CreateLevelInput {
                        label: "Tot".to_string(),
                        description: None,
                        points: dec("1.25"),
                    },
                    CreateLevelInput {
                        label: "Dat".to_string(),
                        description: None,
                        points: dec("0.5"),
                    },
                ],
            },
        ],
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.expect("count")
}

async fn history_count(pool: &PgPool, grade_id: i64) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_grade_history where grade_id = $1")
        .bind(grade_id)
        .fetch_one(pool)
        .await
        .expect("count history")
}

#[tokio::test]
async fn rubric_grade_feedback_and_history() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 10, 9, 0, 0);
    let later = dt(2026, 3, 11, 9, 0, 0);
    let fx = seed(&pool, now).await;

    let rubric_service = RubricService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let later_service = RubricService::with_clock(pool.clone(), Arc::new(FixedClock::new(later)));
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let admin_b = ctx(fx.org_b, fx.admin_b, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    let outsider = ctx(fx.org_a, fx.outsider_a, now);
    let anon = RequestContext::new(Uuid::new_v4(), fx.org_a, None, now);

    // --- Tao rubric + criterion + level ---
    let tree = rubric_service
        .create_rubric(&admin, rubric_input(fx.course_a, fx.activity_a))
        .await
        .expect("tao rubric");
    assert_eq!(tree.rubric.name, "Rubric bai tap");
    assert_eq!(tree.rubric.description.as_deref(), Some("Danh gia bai lam"));
    assert_eq!(tree.rubric.max_points, dec("10.0000"));
    assert_eq!(tree.rubric.activity_id, Some(fx.activity_a));
    assert_eq!(tree.criteria.len(), 2);
    assert_eq!(tree.criteria[0].name, "Noi dung");
    assert_eq!(tree.criteria[0].weight, dec("1.5000"));
    assert_eq!(tree.criteria[0].levels.len(), 2);
    assert_eq!(tree.criteria[0].levels[0].points, dec("2.5000"));
    assert_eq!(tree.criteria[1].levels[1].points, dec("0.5000"));
    let rubric_id = tree.rubric.id;
    let c1 = tree.criteria[0].id;
    let c2 = tree.criteria[1].id;
    let c1_dat = tree.criteria[0].levels[1].id;
    let c1_tot = tree.criteria[0].levels[0].id;
    let c2_dat = tree.criteria[1].levels[1].id;
    let c2_tot = tree.criteria[1].levels[0].id;

    assert_eq!(
        count(&pool, "select count(*) from roodle_rubric_criterion").await,
        2
    );
    assert_eq!(
        count(&pool, "select count(*) from roodle_rubric_level").await,
        4
    );

    let fetched = rubric_service
        .get_rubric(&student, rubric_id)
        .await
        .expect("student doc rubric");
    assert_eq!(fetched, tree);
    let denied = rubric_service.get_rubric(&outsider, rubric_id).await;
    assert!(matches!(denied, Err(AppError::Forbidden { .. })), "{denied:?}");
    let cross_org = rubric_service.get_rubric(&admin_b, rubric_id).await;
    assert!(matches!(cross_org, Err(AppError::NotFound)), "{cross_org:?}");
    assert_eq!(
        rubric_service
            .get_rubric(&anon, rubric_id)
            .await
            .unwrap_err()
            .http_status(),
        401
    );

    // --- Cham diem lan dau (expected_version = None) ---
    let first_score = vec![
        CriterionScoreInput {
            criterion_id: c1,
            level_id: c1_dat,
            feedback: Some("  can chi tiet hon  ".to_string()),
        },
        CriterionScoreInput {
            criterion_id: c2,
            level_id: c2_dat,
            feedback: None,
        },
    ];
    let denied_grade = rubric_service
        .grade_submission(
            &student,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: None,
                scores: first_score.clone(),
                feedback: None,
                reason: None,
            },
        )
        .await;
    assert!(
        matches!(denied_grade, Err(AppError::Forbidden { .. })),
        "student khong duoc cham diem: {denied_grade:?}"
    );

    let first = rubric_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: None,
                scores: first_score.clone(),
                feedback: Some("  lam tot, can chi tiet hon  ".to_string()),
                reason: None,
            },
        )
        .await
        .expect("cham diem lan dau");
    // 1.25 * 1.5 = 1.875; 0.5 * 1 = 0.5; tong = 2.375 (Decimal chinh xac).
    assert_eq!(first.grade.version, 1);
    assert_eq!(first.grade.raw_score, Some(dec("2.3750")));
    assert_eq!(first.grade.final_score, Some(dec("2.3750")));
    assert_eq!(first.grade.feedback.as_deref(), Some("lam tot, can chi tiet hon"));
    assert_eq!(first.grade.graded_by, Some(fx.admin_a));
    assert_eq!(first.grade.graded_at, Some(now));
    assert_eq!(first.grade.grade_item_id, fx.grade_item_a);
    assert_eq!(first.grade.user_id, fx.student_a);
    assert_eq!(first.criteria.len(), 2);
    let row_c1 = first
        .criteria
        .iter()
        .find(|row| row.criterion_id == c1)
        .expect("co dong tieu chi 1");
    assert_eq!(row_c1.level_id, Some(c1_dat));
    assert_eq!(row_c1.points, dec("1.2500"));
    assert_eq!(row_c1.feedback.as_deref(), Some("can chi tiet hon"));
    let fb = first.feedback.as_ref().expect("co feedback");
    assert_eq!(fb.body, "lam tot, can chi tiet hon");
    assert_eq!(fb.author_id, Some(fx.admin_a));

    // DB: so diem luu NUMERIC(10,4) chinh xac, khong sai so float.
    let raw_text: String = sqlx::query_scalar(
        "select raw_score::text from roodle_grade where id = $1",
    )
    .bind(first.grade.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(raw_text, "2.3750");
    assert_eq!(
        count(&pool, "select count(*) from roodle_rubric_grade").await,
        2
    );
    assert_eq!(
        count(&pool, "select count(*) from roodle_feedback").await,
        1
    );

    // Tao diem lan 2 khi da co diem -> 409 Conflict, khong them history.
    let dup = rubric_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: None,
                scores: first_score.clone(),
                feedback: None,
                reason: None,
            },
        )
        .await;
    assert!(
        matches!(dup, Err(AppError::Conflict { .. })),
        "cham lai khi da co diem phai 409: {dup:?}"
    );
    assert_eq!(history_count(&pool, first.grade.id).await, 1);

    // --- Sua diem voi expected_version = 1 ---
    let second_scores = vec![
        CriterionScoreInput {
            criterion_id: c1,
            level_id: c1_tot,
            feedback: Some("rat tot".to_string()),
        },
        CriterionScoreInput {
            criterion_id: c2,
            level_id: c2_tot,
            feedback: None,
        },
    ];
    let second = later_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: Some(1),
                scores: second_scores.clone(),
                feedback: Some("da sua diem".to_string()),
                reason: Some("  phuc khao  ".to_string()),
            },
        )
        .await
        .expect("sua diem");
    // 2.5 * 1.5 = 3.75; 1.25 * 1 = 1.25; tong = 5.0.
    assert_eq!(second.grade.version, 2);
    assert_eq!(second.grade.raw_score, Some(dec("5.0000")));
    assert_eq!(second.grade.final_score, Some(dec("5.0000")));
    assert_eq!(second.grade.feedback.as_deref(), Some("da sua diem"));
    assert_eq!(second.grade.graded_at, Some(later));
    assert_eq!(second.criteria.len(), 2);
    assert_eq!(
        count(&pool, "select count(*) from roodle_rubric_grade").await,
        2,
        "cap nhat tai cho, khong nhan doi dong rubric_grade"
    );
    assert_eq!(
        count(&pool, "select count(*) from roodle_feedback").await,
        2,
        "feedback la append-only"
    );
    assert_eq!(history_count(&pool, first.grade.id).await, 2);

    // Version cu (1) -> 409 Conflict, du lieu khong doi.
    let stale = rubric_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: Some(1),
                scores: first_score.clone(),
                feedback: None,
                reason: Some("stale".to_string()),
            },
        )
        .await;
    assert!(
        matches!(stale, Err(AppError::Conflict { .. })),
        "version cu phai 409: {stale:?}"
    );
    let current_version: i32 =
        sqlx::query_scalar("select version from roodle_grade where id = $1")
            .bind(first.grade.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(current_version, 2);
    assert_eq!(history_count(&pool, first.grade.id).await, 2);

    // Khong ton tai version 0 / version khac -> 409.
    let wrong_version = rubric_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: Some(99),
                scores: second_scores.clone(),
                feedback: None,
                reason: None,
            },
        )
        .await;
    assert!(matches!(wrong_version, Err(AppError::Conflict { .. })));

    // --- Lich su diem ---
    let history = rubric_service
        .grade_history(&admin, fx.submission_id)
        .await
        .expect("doc lich su");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].grade_id, first.grade.id);
    assert_eq!(history[0].old_raw_score, None);
    assert_eq!(history[0].old_final_score, None);
    assert_eq!(history[0].new_raw_score, Some(dec("2.3750")));
    assert_eq!(history[0].new_final_score, Some(dec("2.3750")));
    assert_eq!(history[0].changed_by, Some(fx.admin_a));
    assert_eq!(history[0].reason.as_deref(), Some("chấm điểm lần đầu"));
    assert_eq!(history[1].old_raw_score, Some(dec("2.3750")));
    assert_eq!(history[1].old_final_score, Some(dec("2.3750")));
    assert_eq!(history[1].new_raw_score, Some(dec("5.0000")));
    assert_eq!(history[1].new_final_score, Some(dec("5.0000")));
    assert_eq!(history[1].changed_by, Some(fx.admin_a));
    assert_eq!(history[1].changed_at, later);
    assert_eq!(history[1].reason.as_deref(), Some("phuc khao"));

    // Student co grade.read doc duoc lich su; outsider 403.
    let student_history = rubric_service
        .grade_history(&student, fx.submission_id)
        .await
        .expect("student doc lich su");
    assert_eq!(student_history.len(), 2);
    let denied_history = rubric_service
        .grade_history(&outsider, fx.submission_id)
        .await;
    assert!(matches!(denied_history, Err(AppError::Forbidden { .. })));

    // --- Validate lua chon sai thang/tiêu chí ---
    let wrong_level = rubric_service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: Some(2),
                scores: vec![
                    CriterionScoreInput {
                        criterion_id: c1,
                        level_id: c2_tot,
                        feedback: None,
                    },
                    CriterionScoreInput {
                        criterion_id: c2,
                        level_id: c2_tot,
                        feedback: None,
                    },
                ],
                feedback: None,
                reason: None,
            },
        )
        .await;
    assert!(
        matches!(wrong_level, Err(AppError::Domain(_))),
        "level sai tieu chi phai 422: {wrong_level:?}"
    );
    assert_eq!(wrong_level.unwrap_err().http_status(), 422);

    // --- Assignment khong co grade item -> 422 rule violation ---
    let no_grade_submission = {
        let assignment_service =
            AssignmentService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
        let student = ctx(fx.org_a, fx.student_a, now);
        assignment_service
            .submit(
                &student,
                fx.activity_no_grade,
                SubmitInput {
                    text_content: Some("bai khong grade item".to_string()),
                    file_ids: vec![],
                },
            )
            .await
            .expect("nop bai activity khong grade item")
    };
    let no_grade_rubric = rubric_service
        .create_rubric(
            &admin,
            CreateRubricInput {
                course_id: fx.course_a,
                activity_id: Some(fx.activity_no_grade),
                name: "Rubric khong grade item".to_string(),
                description: None,
                max_points: dec("10"),
                criteria: rubric_input(fx.course_a, fx.activity_no_grade).criteria,
            },
        )
        .await
        .expect("tao rubric cho activity khong grade item");
    let no_grade_err = rubric_service
        .grade_submission(
            &admin,
            no_grade_submission.id,
            RubricGradeInput {
                rubric_id: no_grade_rubric.rubric.id,
                expected_version: None,
                scores: vec![
                    CriterionScoreInput {
                        criterion_id: no_grade_rubric.criteria[0].id,
                        level_id: no_grade_rubric.criteria[0].levels[0].id,
                        feedback: None,
                    },
                    CriterionScoreInput {
                        criterion_id: no_grade_rubric.criteria[1].id,
                        level_id: no_grade_rubric.criteria[1].levels[0].id,
                        feedback: None,
                    },
                ],
                feedback: None,
                reason: None,
            },
        )
        .await;
    assert!(
        matches!(
            no_grade_err,
            Err(AppError::Domain(roodle_core::DomainError::RuleViolation {
                rule: "assignment.grade_item_id",
                ..
            }))
        ),
        "assignment khong grade item phai 422: {no_grade_err:?}"
    );

    // Ensure fixture fields used.
    assert_ne!(fx.org_b, fx.org_a);
    assert_ne!(fx.course_a, fx.course_b);
}

#[tokio::test]
async fn concurrent_grade_edit_returns_conflict() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 3, 12, 9, 0, 0);
    let fx = seed(&pool, now).await;

    let service = RubricService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let tree = service
        .create_rubric(&admin, rubric_input(fx.course_a, fx.activity_a))
        .await
        .expect("tao rubric");
    let rubric_id = tree.rubric.id;
    let c1 = tree.criteria[0].id;
    let c2 = tree.criteria[1].id;
    let c1_dat = tree.criteria[0].levels[1].id;
    let c1_tot = tree.criteria[0].levels[0].id;
    let c2_dat = tree.criteria[1].levels[1].id;
    let c2_tot = tree.criteria[1].levels[0].id;

    // Diem ban dau version 1.
    let initial = service
        .grade_submission(
            &admin,
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: None,
                scores: vec![
                    CriterionScoreInput {
                        criterion_id: c1,
                        level_id: c1_dat,
                        feedback: None,
                    },
                    CriterionScoreInput {
                        criterion_id: c2,
                        level_id: c2_dat,
                        feedback: None,
                    },
                ],
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect("cham diem lan dau");
    assert_eq!(initial.grade.version, 1);
    let grade_id = initial.grade.id;

    // Hai yeu cau sua dong thoi cung expected_version = 1, diem khac nhau.
    let score_a = vec![
        CriterionScoreInput {
            criterion_id: c1,
            level_id: c1_tot,
            feedback: None,
        },
        CriterionScoreInput {
            criterion_id: c2,
            level_id: c2_dat,
            feedback: None,
        },
    ]; // 3.75 + 0.5 = 4.25
    let score_b = vec![
        CriterionScoreInput {
            criterion_id: c1,
            level_id: c1_dat,
            feedback: None,
        },
        CriterionScoreInput {
            criterion_id: c2,
            level_id: c2_tot,
            feedback: None,
        },
    ]; // 1.875 + 1.25 = 3.125

    let ctx_a = ctx(fx.org_a, fx.admin_a, now);
    let ctx_b = ctx(fx.org_a, fx.admin_a, now);
    let service_a = service.clone();
    let service_b = service.clone();
    let input_a = RubricGradeInput {
        rubric_id,
        expected_version: Some(1),
        scores: score_a,
        feedback: Some("yeu cau A".to_string()),
        reason: Some("A".to_string()),
    };
    let input_b = RubricGradeInput {
        rubric_id,
        expected_version: Some(1),
        scores: score_b,
        feedback: Some("yeu cau B".to_string()),
        reason: Some("B".to_string()),
    };
    let (res_a, res_b) = tokio::join!(
        service_a.grade_submission(&ctx_a, fx.submission_id, input_a),
        service_b.grade_submission(&ctx_b, fx.submission_id, input_b),
    );

    let ok_count = [&res_a, &res_b].iter().filter(|r| r.is_ok()).count();
    let conflict_count = [&res_a, &res_b]
        .iter()
        .filter(|r| matches!(r, Err(AppError::Conflict { .. })))
        .count();
    assert_eq!(
        ok_count, 1,
        "chi dung mot yeu cau sua duoc phep: a={res_a:?}, b={res_b:?}"
    );
    assert_eq!(
        conflict_count, 1,
        "yeu cau con lai phai 409 Conflict: a={res_a:?}, b={res_b:?}"
    );

    let winner_score = if res_a.is_ok() {
        dec("4.2500")
    } else {
        dec("3.1250")
    };
    let final_row: (i32, String) = sqlx::query_as(
        "select version, raw_score::text from roodle_grade where id = $1",
    )
    .bind(grade_id)
    .fetch_one(&pool)
    .await
    .expect("doc diem cuoi");
    assert_eq!(final_row.0, 2, "version tang dung 1 lan");
    assert_eq!(final_row.1, winner_score.to_string());

    // Chi 1 dong history moi duoc ghi (2 dong tong: tao + sua thang).
    assert_eq!(history_count(&pool, grade_id).await, 2);
    // rubric_grade khong nhan doi dong.
    assert_eq!(
        count(&pool, "select count(*) from roodle_rubric_grade").await,
        2
    );
    // Feedback chi cua nguoi thang (lan dau khong co feedback, lan sua co 1).
    assert_eq!(
        count(&pool, "select count(*) from roodle_feedback").await,
        1
    );

    // Sau conflict, client co the doc lai version 2 va retry thanh cong.
    let retry = service
        .grade_submission(
            &ctx(fx.org_a, fx.admin_a, now),
            fx.submission_id,
            RubricGradeInput {
                rubric_id,
                expected_version: Some(2),
                scores: vec![
                    CriterionScoreInput {
                        criterion_id: c1,
                        level_id: c1_tot,
                        feedback: None,
                    },
                    CriterionScoreInput {
                        criterion_id: c2,
                        level_id: c2_tot,
                        feedback: None,
                    },
                ],
                feedback: Some("retry sau khi doc lai".to_string()),
                reason: Some("retry".to_string()),
            },
        )
        .await
        .expect("retry voi version moi");
    assert_eq!(retry.grade.version, 3);
    assert_eq!(retry.grade.raw_score, Some(dec("5.0000")));
    assert_eq!(history_count(&pool, grade_id).await, 3);
}
