// Test tich hop mien assignment (roadmap `assignment-domain`, P4 order 35,
// deliverable `tests/assignment.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/assignment.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test assignment \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - State machine draft -> submitted -> graded -> returned; transition sai
//   tra InvalidTransition (409); attempt_no unique (1, 2) va max_attempts.
// - Validate due/cutoff, max_attempts, submission_types; nop truoc cutoff,
//   late khi qua due, chan sau cutoff; file dinh kem dung org/khoa hoc.
// - Race nop bai dong thoi khong tao 2 ban ghi trung (unique DB 23505),
//   ca o tang service (tokio::join!) va tang DB (2 transaction chen cung
//   attempt_no).
// - Outbox assignment.submitted / assignment.graded ghi cung transaction
//   (failpoint trigger tren roodle_outbox lam rollback submission/grading).

use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    AssignmentService, CreateAssignmentInput, GradeInput, SubmissionType, SubmitInput,
};
use roodle_core::{
    ActivityId, AppError, CourseId, DomainError, FileId, FixedClock, OrgId, RequestContext,
    SubmissionId, SubmissionStatus, UserId,
};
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
                "assignment: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("assignment: using database={db_name}");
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

fn service_at(pool: &PgPool, at: DateTime<Utc>) -> AssignmentService {
    AssignmentService::with_clock(pool.clone(), Arc::new(FixedClock::new(at)))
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
    student_b: UserId,
    student_c: UserId,
    outsider_a: UserId,
    course_a: CourseId,
    activity_a: ActivityId,
    activity_b: ActivityId,
    activity_page_a: ActivityId,
    file_a: FileId,
    file_b: FileId,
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

async fn make_file(
    pool: &PgPool,
    org: OrgId,
    course: Option<CourseId>,
    uploaded_by: UserId,
    name: &str,
) -> FileId {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_file \
           (org_id, course_id, storage_key, sha256, size_bytes, mime, original_name, \
            scan_status, uploaded_by) \
         values ($1, $2, $3, $4, 12, 'text/plain', $5, 'skipped', $6) returning id",
    )
    .bind(org.get())
    .bind(course.map(CourseId::get))
    .bind(format!("{}/{name}-{}", org.get(), Uuid::new_v4()))
    .bind("a".repeat(64))
    .bind(name)
    .bind(uploaded_by.get())
    .fetch_one(pool)
    .await
    .expect("insert file");
    FileId::new(id)
}

async fn seed(pool: &PgPool) -> Fixture {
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
    let student_role_b = make_role(pool, org_b, "student", &student_caps).await;
    let outsider_role_a = make_role(pool, org_a, "outsider", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", student_role_a).await;
    let student_b = make_user(pool, org_a, "student_b", student_role_a).await;
    let student_c = make_user(pool, org_a, "student_c", student_role_a).await;
    let outsider_a = make_user(pool, org_a, "outsider_a", outsider_role_a).await;
    let student_b_org = make_user(pool, org_b, "student_org_b", student_role_b).await;

    let course_a = make_course(pool, org_a, "ASG101").await;
    let course_b = make_course(pool, org_b, "ASG201").await;

    enroll(pool, org_a, course_a, student_a).await;
    enroll(pool, org_a, course_a, student_b).await;
    enroll(pool, org_a, course_a, student_c).await;
    enroll(pool, org_b, course_b, student_b_org).await;

    let activity_a = make_activity(pool, org_a, course_a, "assignment", "published", true).await;
    let activity_b = make_activity(pool, org_b, course_b, "assignment", "published", true).await;
    let activity_page_a = make_activity(pool, org_a, course_a, "page", "published", true).await;

    let file_a = make_file(pool, org_a, Some(course_a), student_a, "bai-lam.txt").await;
    let file_b = make_file(pool, org_b, Some(course_b), student_b_org, "bai-org-b.txt").await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        student_b,
        student_c,
        outsider_a,
        course_a,
        activity_a,
        activity_b,
        activity_page_a,
        file_a,
        file_b,
    }
}

async fn submission_count(pool: &PgPool, assignment: ActivityId, user: UserId) -> i64 {
    sqlx::query_scalar(
        "select count(*) from roodle_submission where assignment_id = $1 and user_id = $2",
    )
    .bind(assignment.get())
    .bind(user.get())
    .fetch_one(pool)
    .await
    .expect("count submission")
}

async fn outbox_count(pool: &PgPool, event_type: &str, submission_id: SubmissionId) -> i64 {
    sqlx::query_scalar(
        "select count(*) from roodle_outbox \
         where event_type = $1 and aggregate_type = 'submission' and aggregate_id = $2",
    )
    .bind(event_type)
    .bind(submission_id.get())
    .fetch_one(pool)
    .await
    .expect("count outbox")
}

async fn outbox_payload(
    pool: &PgPool,
    event_type: &str,
    submission_id: SubmissionId,
) -> serde_json::Value {
    sqlx::query_scalar(
        "select payload from roodle_outbox \
         where event_type = $1 and aggregate_type = 'submission' and aggregate_id = $2",
    )
    .bind(event_type)
    .bind(submission_id.get())
    .fetch_one(pool)
    .await
    .expect("outbox payload")
}

#[tokio::test]
async fn state_machine_unique_attempt_and_outbox_events() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let now = dt(2026, 2, 15, 10, 0, 0);
    let service = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let admin_b = ctx(fx.org_b, fx.admin_b, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    let outsider = ctx(fx.org_a, fx.outsider_a, now);
    let anon = RequestContext::new(Uuid::new_v4(), fx.org_a, None, now);

    // --- Tao assignment hop le ---
    let due = dt(2026, 3, 1, 0, 0, 0);
    let cutoff = dt(2026, 3, 8, 0, 0, 0);
    let assignment = service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_a,
                due_at: Some(due),
                cutoff_at: Some(cutoff),
                max_attempts: 2,
                submission_types: vec![SubmissionType::OnlineText, SubmissionType::OnlineFile],
                grade_item_id: None,
                settings: Some(serde_json::json!({ "allow_late": true })),
            },
        )
        .await
        .expect("tao assignment");
    assert_eq!(assignment.activity_id, fx.activity_a);
    assert_eq!(assignment.org_id, fx.org_a);
    assert_eq!(assignment.course_id, fx.course_a);
    assert_eq!(assignment.due_at, Some(due));
    assert_eq!(assignment.cutoff_at, Some(cutoff));
    assert_eq!(assignment.max_attempts, 2);
    assert_eq!(assignment.submission_types.len(), 2);
    assert_eq!(assignment.settings["allow_late"], true);
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_assignment where org_id = $1 and activity_id = $2",
    )
    .bind(fx.org_a.get())
    .bind(fx.activity_a.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);

    // --- Trung assignment (PK activity_id) -> 409 Conflict ---
    let dup = service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_a,
                due_at: Some(due),
                cutoff_at: Some(cutoff),
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await;
    assert!(
        matches!(dup, Err(AppError::Conflict { .. })),
        "tao assignment trung phai 409: {dup:?}"
    );

    // --- Chi activity kind assignment; cau hinh sai -> 422 ---
    let wrong_kind = service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_page_a,
                due_at: None,
                cutoff_at: None,
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await;
    assert!(
        matches!(
            wrong_kind,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "activity.kind",
                ..
            }))
        ),
        "activity page khong duoc tao assignment: {wrong_kind:?}"
    );
    let bad_window = service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_b,
                due_at: Some(cutoff),
                cutoff_at: Some(due),
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await;
    // activity_b thuoc org khac -> NotFound truoc khi validate window? validate
    // chay truoc nen phai la InvalidValue cutoff_at.
    assert!(
        matches!(
            bad_window,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "cutoff_at",
                ..
            }))
        ),
        "cutoff < due phai 422: {bad_window:?}"
    );

    // --- get_assignment: student assessment.read ok, outsider 403, khac org 404, anon 401 ---
    let fetched = service
        .get_assignment(&student, fx.activity_a)
        .await
        .expect("student doc assignment");
    assert_eq!(fetched.activity_id, fx.activity_a);
    assert!(matches!(
        service.get_assignment(&outsider, fx.activity_a).await,
        Err(AppError::Forbidden { .. })
    ));
    assert!(matches!(
        service.get_assignment(&admin_b, fx.activity_a).await,
        Err(AppError::NotFound)
    ));
    assert_eq!(
        service
            .get_assignment(&anon, fx.activity_a)
            .await
            .unwrap_err()
            .http_status(),
        401
    );

    // --- Luu nhap: tao draft attempt 1, khong phat outbox ---
    let draft = service
        .save_draft(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("  ban nhap 1  ".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("luu nhap");
    assert_eq!(draft.status, SubmissionStatus::Draft);
    assert_eq!(draft.attempt_no, 1);
    assert_eq!(draft.user_id, fx.student_a);
    assert_eq!(draft.text_content.as_deref(), Some("ban nhap 1"));
    assert!(draft.submitted_at.is_none());
    assert!(draft.graded_at.is_none());
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_a).await,
        1
    );
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", draft.id).await,
        0
    );

    // Luu nhap lan 2 -> cap nhat cung draft, khong tang attempt
    let draft2 = service
        .save_draft(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("ban nhap 2".to_string()),
                file_ids: vec![fx.file_a],
            },
        )
        .await
        .expect("luu nhap lan 2");
    assert_eq!(draft2.id, draft.id);
    assert_eq!(draft2.attempt_no, 1);
    assert!(draft2.version > draft.version);
    assert_eq!(draft2.file_ids, vec![fx.file_a]);
    let file_rows: i64 =
        sqlx::query_scalar("select count(*) from roodle_submission_file where submission_id = $1")
            .bind(draft.id.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(file_rows, 1);
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_a).await,
        1
    );

    // --- draft -> submitted, phat assignment.submitted cung transaction ---
    let submitted = service
        .submit_submission(&student, draft.id)
        .await
        .expect("nop ban nhap");
    assert_eq!(submitted.status, SubmissionStatus::Submitted);
    assert_eq!(submitted.attempt_no, 1);
    assert_eq!(submitted.submitted_at, Some(now));
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", submitted.id).await,
        1
    );
    let payload = outbox_payload(&pool, "assignment.submitted", submitted.id).await;
    assert_eq!(payload["submission_id"], submitted.id.get());
    assert_eq!(payload["assignment_id"], fx.activity_a.get());
    assert_eq!(payload["org_id"], fx.org_a.get());
    assert_eq!(payload["user_id"], fx.student_a.get());
    assert_eq!(payload["attempt_no"], 1);
    assert_eq!(payload["late"], false);
    let meta = sqlx::query(
        "select org_id, aggregate_type, event_type, processed_at, event_id \
         from roodle_outbox where event_type = 'assignment.submitted' and aggregate_id = $1",
    )
    .bind(submitted.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    use sqlx::Row;
    assert_eq!(meta.get::<i64, _>("org_id"), fx.org_a.get());
    assert_eq!(meta.get::<String, _>("aggregate_type"), "submission");
    assert_eq!(meta.get::<String, _>("event_type"), "assignment.submitted");
    assert!(meta
        .get::<Option<DateTime<Utc>>, _>("processed_at")
        .is_none());
    let event_id: Uuid = meta.get("event_id");
    assert_ne!(event_id, Uuid::nil());

    // Nop lai ban nhap da submitted -> 409 InvalidTransition, khong them outbox
    let resubmit = service.submit_submission(&student, draft.id).await;
    assert!(
        matches!(
            resubmit,
            Err(AppError::Domain(DomainError::InvalidTransition {
                entity: "submission",
                ..
            }))
        ),
        "submitted -> submitted phai bi chan: {resubmit:?}"
    );
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", submitted.id).await,
        1
    );

    // --- student khong duoc cham diem (403); admin cham -> graded + outbox ---
    let denied = service
        .grade_submission(
            &student,
            submitted.id,
            GradeInput {
                grade: 9.0,
                feedback: None,
            },
        )
        .await;
    assert!(
        matches!(denied, Err(AppError::Forbidden { .. })),
        "{denied:?}"
    );
    let graded = service
        .grade_submission(
            &admin,
            submitted.id,
            GradeInput {
                grade: 8.5,
                feedback: Some("  tot  ".to_string()),
            },
        )
        .await
        .expect("cham diem");
    assert_eq!(graded.status, SubmissionStatus::Graded);
    assert_eq!(graded.grade, Some(8.5));
    assert_eq!(graded.feedback.as_deref(), Some("tot"));
    assert_eq!(graded.graded_by, Some(fx.admin_a));
    assert_eq!(graded.graded_at, Some(now));
    assert_eq!(
        outbox_count(&pool, "assignment.graded", submitted.id).await,
        1
    );
    let graded_payload = outbox_payload(&pool, "assignment.graded", submitted.id).await;
    assert_eq!(graded_payload["submission_id"], submitted.id.get());
    assert_eq!(graded_payload["assignment_id"], fx.activity_a.get());
    assert_eq!(graded_payload["user_id"], fx.student_a.get());
    assert_eq!(graded_payload["grade"], 8.5);
    assert_eq!(graded_payload["graded_by"], fx.admin_a.get());
    assert_eq!(graded_payload["attempt_no"], 1);

    // graded -> graded bi chan
    let grade_again = service
        .grade_submission(
            &admin,
            submitted.id,
            GradeInput {
                grade: 9.0,
                feedback: None,
            },
        )
        .await;
    assert!(matches!(
        grade_again,
        Err(AppError::Domain(DomainError::InvalidTransition { .. }))
    ));

    // --- graded -> returned: giu grade, xoa graded_at (CHECK DB) ---
    let returned = service
        .return_submission(&admin, submitted.id)
        .await
        .expect("tra bai");
    assert_eq!(returned.status, SubmissionStatus::Returned);
    assert_eq!(returned.grade, Some(8.5));
    assert_eq!(returned.feedback.as_deref(), Some("tot"));
    assert!(returned.graded_at.is_none());
    let returned_again = service.return_submission(&admin, submitted.id).await;
    assert!(matches!(
        returned_again,
        Err(AppError::Domain(DomainError::InvalidTransition { .. }))
    ));
    let grade_returned = service
        .grade_submission(
            &admin,
            submitted.id,
            GradeInput {
                grade: 7.0,
                feedback: None,
            },
        )
        .await;
    assert!(matches!(
        grade_returned,
        Err(AppError::Domain(DomainError::InvalidTransition { .. }))
    ));

    // --- Attempt 2 hop le (max_attempts=2), attempt 3 bi chan ---
    let attempt2 = service
        .submit(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("lan nop thu 2".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("nop lan 2");
    assert_eq!(attempt2.attempt_no, 2);
    assert_eq!(attempt2.status, SubmissionStatus::Submitted);
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", attempt2.id).await,
        1
    );
    let attempt3 = service
        .submit(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("lan nop thu 3".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(
            attempt3,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "assignment.max_attempts",
                ..
            }))
        ),
        "vuot max_attempts phai 422: {attempt3:?}"
    );
    let attempts: Vec<i32> = sqlx::query_scalar(
        "select attempt_no from roodle_submission \
         where assignment_id = $1 and user_id = $2 order by attempt_no",
    )
    .bind(fx.activity_a.get())
    .bind(fx.student_a.get())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, vec![1, 2]);
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_a).await,
        2
    );

    println!("assignment: state machine + unique attempt + outbox submitted/graded OK");
    pool.close().await;
}

#[tokio::test]
async fn validation_due_cutoff_types_files_and_permissions() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let admin = ctx(fx.org_a, fx.admin_a, dt(2026, 2, 1, 0, 0, 0));
    let due = dt(2026, 3, 1, 0, 0, 0);
    let cutoff = dt(2026, 3, 8, 0, 0, 0);
    let base_service = service_at(&pool, dt(2026, 2, 1, 0, 0, 0));

    // Assignment A: online_text, max_attempts=0 (khong gioi han)
    base_service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_a,
                due_at: Some(due),
                cutoff_at: Some(cutoff),
                max_attempts: 0,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment A");

    // --- Nop sau due nhung truoc cutoff: ok, late=true ---
    let late_at = dt(2026, 3, 3, 12, 0, 0);
    let late_service = service_at(&pool, late_at);
    let student_a_late = ctx(fx.org_a, fx.student_a, late_at);
    let late_sub = late_service
        .submit(
            &student_a_late,
            fx.activity_a,
            SubmitInput {
                text_content: Some("nop muon".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("nop sau due truoc cutoff");
    assert_eq!(late_sub.submitted_at, Some(late_at));
    let late_payload = outbox_payload(&pool, "assignment.submitted", late_sub.id).await;
    assert_eq!(late_payload["late"], true);

    // --- Nop sau cutoff: 422 assignment.cutoff_at, khong tao dong ---
    let after_cutoff = dt(2026, 3, 9, 0, 0, 0);
    let cutoff_service = service_at(&pool, after_cutoff);
    let student_b_cutoff = ctx(fx.org_a, fx.student_b, after_cutoff);
    let too_late = cutoff_service
        .submit(
            &student_b_cutoff,
            fx.activity_a,
            SubmitInput {
                text_content: Some("qua han".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(
            too_late,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "assignment.cutoff_at",
                ..
            }))
        ),
        "qua cutoff phai 422: {too_late:?}"
    );
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_b).await,
        0
    );
    let draft_cutoff = cutoff_service
        .save_draft(
            &student_b_cutoff,
            fx.activity_a,
            SubmitInput {
                text_content: Some("nhap qua han".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(matches!(
        draft_cutoff,
        Err(AppError::Domain(DomainError::RuleViolation {
            rule: "assignment.cutoff_at",
            ..
        }))
    ));

    // --- submission_types: assignment chi online_file ---
    let file_activity = make_activity(
        &pool,
        fx.org_a,
        fx.course_a,
        "assignment",
        "published",
        true,
    )
    .await;
    let now = dt(2026, 2, 15, 0, 0, 0);
    let service = service_at(&pool, now);
    let admin_now = ctx(fx.org_a, fx.admin_a, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    service
        .create_assignment(
            &admin_now,
            CreateAssignmentInput {
                activity_id: file_activity,
                due_at: Some(due),
                cutoff_at: Some(cutoff),
                max_attempts: 0,
                submission_types: vec![SubmissionType::OnlineFile],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment file");

    let text_not_allowed = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: Some("khong duoc nop text".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(
            text_not_allowed,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "text_content",
                ..
            }))
        ),
        "{text_not_allowed:?}"
    );

    let empty = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: None,
                file_ids: vec![],
            },
        )
        .await;
    assert!(matches!(
        empty,
        Err(AppError::Domain(DomainError::RuleViolation {
            rule: "submission.content",
            ..
        }))
    ));

    // Tep khac org / khong ton tai / khac khoa hoc -> 422 file_ids
    let missing_file = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: None,
                file_ids: vec![FileId::new(9_999_999)],
            },
        )
        .await;
    assert!(
        matches!(
            missing_file,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "file_ids",
                ..
            }))
        ),
        "{missing_file:?}"
    );
    let wrong_org_file = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: None,
                file_ids: vec![fx.file_b],
            },
        )
        .await;
    assert!(
        matches!(
            wrong_org_file,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "file_ids",
                ..
            }))
        ),
        "{wrong_org_file:?}"
    );
    let other_course = make_course(&pool, fx.org_a, "ASG102").await;
    let other_course_file = make_file(
        &pool,
        fx.org_a,
        Some(other_course),
        fx.admin_a,
        "khac-kh.txt",
    )
    .await;
    let wrong_course_file = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: None,
                file_ids: vec![other_course_file],
            },
        )
        .await;
    assert!(
        matches!(
            wrong_course_file,
            Err(AppError::Domain(DomainError::InvalidValue {
                field: "file_ids",
                ..
            }))
        ),
        "{wrong_course_file:?}"
    );

    let file_sub = service
        .submit(
            &student,
            file_activity,
            SubmitInput {
                text_content: None,
                file_ids: vec![fx.file_a],
            },
        )
        .await
        .expect("nop file hop le");
    assert_eq!(file_sub.file_ids, vec![fx.file_a]);
    assert_eq!(file_sub.status, SubmissionStatus::Submitted);
    let link_rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_submission_file \
         where submission_id = $1 and file_id = $2 and org_id = $3",
    )
    .bind(file_sub.id.get())
    .bind(fx.file_a.get())
    .bind(fx.org_a.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(link_rows, 1);

    // --- Activity chua xuat ban (draft) -> khong cho nop ---
    let draft_activity =
        make_activity(&pool, fx.org_a, fx.course_a, "assignment", "draft", true).await;
    service
        .create_assignment(
            &admin_now,
            CreateAssignmentInput {
                activity_id: draft_activity,
                due_at: Some(cutoff),
                cutoff_at: None,
                max_attempts: 0,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment tren activity draft");
    let not_published = service
        .submit(
            &student,
            draft_activity,
            SubmitInput {
                text_content: Some("x".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(
            not_published,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "activity.status",
                ..
            }))
        ),
        "{not_published:?}"
    );

    // --- Phan quyen: anon 401, chua ghi danh 403, khac org 404 ---
    let anon = RequestContext::new(Uuid::new_v4(), fx.org_a, None, now);
    assert_eq!(
        service
            .submit(
                &anon,
                fx.activity_a,
                SubmitInput {
                    text_content: Some("x".to_string()),
                    file_ids: vec![],
                },
            )
            .await
            .unwrap_err()
            .http_status(),
        401
    );
    let outsider = ctx(fx.org_a, fx.outsider_a, now);
    let not_enrolled = service
        .submit(
            &outsider,
            fx.activity_a,
            SubmitInput {
                text_content: Some("x".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(not_enrolled, Err(AppError::Forbidden { .. })),
        "{not_enrolled:?}"
    );
    let other_org = ctx(fx.org_b, fx.admin_b, now);
    let cross_org = service
        .submit(
            &other_org,
            fx.activity_a,
            SubmitInput {
                text_content: Some("x".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(cross_org, Err(AppError::NotFound)),
        "{cross_org:?}"
    );
    // student org B khong nop duoc activity org A
    let cross_student = ctx(fx.org_a, fx.admin_b, now);
    assert!(matches!(
        service
            .submit(
                &cross_student,
                fx.activity_a,
                SubmitInput {
                    text_content: Some("x".to_string()),
                    file_ids: vec![],
                },
            )
            .await,
        Err(AppError::NotFound) | Err(AppError::Forbidden { .. })
    ));

    println!("assignment: due/cutoff, submission_types, file checks va phan quyen OK");
    pool.close().await;
}

#[tokio::test]
async fn concurrent_submit_race_creates_one_row() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let now = dt(2026, 2, 15, 10, 0, 0);
    let service = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);

    service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_a,
                due_at: Some(dt(2026, 3, 1, 0, 0, 0)),
                cutoff_at: Some(dt(2026, 3, 8, 0, 0, 0)),
                max_attempts: 1,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment race");

    // --- Race service: 2 request nop dong thoi cua cung hoc vien ---
    let mut expected_events = 0i64;
    for learner in [fx.student_a, fx.student_b] {
        let s1 = service.clone();
        let s2 = service.clone();
        let c1 = ctx(fx.org_a, learner, now);
        let c2 = ctx(fx.org_a, learner, now);
        let (r1, r2) = tokio::join!(
            s1.submit(
                &c1,
                fx.activity_a,
                SubmitInput {
                    text_content: Some("bai A".to_string()),
                    file_ids: vec![],
                },
            ),
            s2.submit(
                &c2,
                fx.activity_a,
                SubmitInput {
                    text_content: Some("bai B".to_string()),
                    file_ids: vec![],
                },
            )
        );
        let ok_count = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok_count, 1, "race phai dung 1 thanh cong: {r1:?} / {r2:?}");
        let err = [&r1, &r2]
            .iter()
            .find_map(|r| r.as_ref().err())
            .expect("phai co 1 request loi");
        let is_conflict = matches!(err, AppError::Conflict { .. });
        let is_max_attempts = matches!(
            err,
            AppError::Domain(DomainError::RuleViolation {
                rule: "assignment.max_attempts",
                ..
            })
        );
        assert!(
            is_conflict || is_max_attempts,
            "loi race phai Conflict (unique attempt_no) hoac max_attempts: {err:?}"
        );
        let rows = submission_count(&pool, fx.activity_a, learner).await;
        assert_eq!(rows, 1, "race khong duoc tao 2 ban ghi trung");
        expected_events += 1;
        let total_events: i64 = sqlx::query_scalar(
            "select count(*) from roodle_outbox where event_type = 'assignment.submitted'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total_events, expected_events, "chi 1 event cho 1 ban ghi");
    }

    // --- Deterministic DB unique: 2 transaction chen cung attempt_no=1 ---
    let mut tx1 = pool.begin().await.expect("begin tx1");
    sqlx::query(
        "insert into roodle_submission \
           (org_id, assignment_id, user_id, attempt_no, status, text_content, submitted_at) \
         values ($1, $2, $3, 1, 'submitted', 'tx1', now())",
    )
    .bind(fx.org_a.get())
    .bind(fx.activity_a.get())
    .bind(fx.student_c.get())
    .execute(&mut *tx1)
    .await
    .expect("tx1 chen attempt 1");

    let pool2 = pool.clone();
    let org = fx.org_a;
    let activity = fx.activity_a;
    let user = fx.student_c;
    let blocked = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("begin tx2");
        let result = sqlx::query(
            "insert into roodle_submission \
               (org_id, assignment_id, user_id, attempt_no, status, text_content, submitted_at) \
             values ($1, $2, $3, 1, 'submitted', 'tx2', now())",
        )
        .bind(org.get())
        .bind(activity.get())
        .bind(user.get())
        .execute(&mut *tx2)
        .await;
        match result {
            Ok(_) => {
                tx2.commit().await.expect("commit tx2");
                Ok(())
            }
            Err(error) => Err(error),
        }
    });
    // tx2 se block tren unique index (hoac thay dong da commit) -> chi tx1 thanh cong.
    tx1.commit().await.expect("commit tx1");
    let outcome = blocked.await.expect("join tx2");
    let err = outcome.expect_err("tx2 phai bi unique (assignment_id,user_id,attempt_no) chan");
    let db_err = err.as_database_error().expect("phai la loi database");
    assert_eq!(db_err.code().as_deref(), Some("23505"));
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_c).await,
        1
    );

    // Service cung gap unique o tang DB: attempt 1 da ton tai -> insert attempt 1
    // khong the tao dong thu 2; submit tao attempt 2 bi max_attempts=1 chan.
    let student_c = ctx(fx.org_a, fx.student_c, now);
    let after_race = service
        .submit(
            &student_c,
            fx.activity_a,
            SubmitInput {
                text_content: Some("sau race".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        matches!(
            after_race,
            Err(AppError::Domain(DomainError::RuleViolation {
                rule: "assignment.max_attempts",
                ..
            }))
        ),
        "{after_race:?}"
    );
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_c).await,
        1
    );

    println!("assignment: race nop bai khong tao ban ghi trung (service + unique DB) OK");
    pool.close().await;
}

#[tokio::test]
async fn outbox_written_in_same_transaction() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let now = dt(2026, 2, 15, 10, 0, 0);
    let service = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let student = ctx(fx.org_a, fx.student_a, now);

    service
        .create_assignment(
            &admin,
            CreateAssignmentInput {
                activity_id: fx.activity_a,
                due_at: Some(dt(2026, 3, 1, 0, 0, 0)),
                cutoff_at: Some(dt(2026, 3, 8, 0, 0, 0)),
                max_attempts: 0,
                submission_types: vec![SubmissionType::OnlineText],
                grade_item_id: None,
                settings: None,
            },
        )
        .await
        .expect("tao assignment outbox");

    // --- Failpoint outbox assignment.submitted -> rollback ca submission ---
    sqlx::query(
        "create or replace function assignment_test_fail_outbox() returns trigger \
         language plpgsql as $$ begin \
           if new.event_type = 'assignment.submitted' then \
             raise exception 'failpoint outbox submitted'; \
           end if; \
           return new; \
         end $$",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint function");
    sqlx::query(
        "create trigger assignment_test_fail_outbox \
         before insert on roodle_outbox for each row \
         execute function assignment_test_fail_outbox()",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint trigger");

    let failed = service
        .submit(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("khong duoc commit".to_string()),
                file_ids: vec![],
            },
        )
        .await;
    assert!(
        failed.is_err(),
        "outbox fail phai lam submit loi: {failed:?}"
    );
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_a).await,
        0,
        "outbox loi -> submission phai rollback cung transaction"
    );
    let orphan_outbox: i64 = sqlx::query_scalar(
        "select count(*) from roodle_outbox where event_type = 'assignment.submitted'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(orphan_outbox, 0);

    sqlx::query("drop trigger assignment_test_fail_outbox on roodle_outbox")
        .execute(&pool)
        .await
        .expect("drop trigger");
    sqlx::query("drop function assignment_test_fail_outbox()")
        .execute(&pool)
        .await
        .expect("drop function");

    // Submit thanh cong -> 1 submission + 1 outbox committed cung nhau
    let submitted = service
        .submit(
            &student,
            fx.activity_a,
            SubmitInput {
                text_content: Some("bai lam that".to_string()),
                file_ids: vec![],
            },
        )
        .await
        .expect("submit sau khi go failpoint");
    assert_eq!(
        submission_count(&pool, fx.activity_a, fx.student_a).await,
        1
    );
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", submitted.id).await,
        1
    );

    // --- Failpoint outbox assignment.graded -> rollback grading ---
    sqlx::query(
        "create or replace function assignment_test_fail_graded() returns trigger \
         language plpgsql as $$ begin \
           if new.event_type = 'assignment.graded' then \
             raise exception 'failpoint outbox graded'; \
           end if; \
           return new; \
         end $$",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint graded function");
    sqlx::query(
        "create trigger assignment_test_fail_graded \
         before insert on roodle_outbox for each row \
         execute function assignment_test_fail_graded()",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint graded trigger");

    let grade_failed = service
        .grade_submission(
            &admin,
            submitted.id,
            GradeInput {
                grade: 7.5,
                feedback: Some("khong duoc commit".to_string()),
            },
        )
        .await;
    assert!(
        grade_failed.is_err(),
        "outbox graded fail phai lam grade loi"
    );
    let current = service
        .get_submission(&student, submitted.id)
        .await
        .expect("doc lai submission");
    assert_eq!(
        current.status,
        SubmissionStatus::Submitted,
        "grade rollback phai giu trang thai submitted"
    );
    assert!(current.grade.is_none());
    assert!(current.graded_at.is_none());
    assert_eq!(
        outbox_count(&pool, "assignment.graded", submitted.id).await,
        0
    );
    assert_eq!(
        outbox_count(&pool, "assignment.submitted", submitted.id).await,
        1
    );

    sqlx::query("drop trigger assignment_test_fail_graded on roodle_outbox")
        .execute(&pool)
        .await
        .expect("drop graded trigger");
    sqlx::query("drop function assignment_test_fail_graded()")
        .execute(&pool)
        .await
        .expect("drop graded function");

    let graded = service
        .grade_submission(
            &admin,
            submitted.id,
            GradeInput {
                grade: 7.5,
                feedback: Some("on".to_string()),
            },
        )
        .await
        .expect("grade sau khi go failpoint");
    assert_eq!(graded.status, SubmissionStatus::Graded);
    assert_eq!(graded.grade, Some(7.5));
    assert_eq!(
        outbox_count(&pool, "assignment.graded", submitted.id).await,
        1
    );
    let graded_payload = outbox_payload(&pool, "assignment.graded", submitted.id).await;
    assert_eq!(graded_payload["grade"], 7.5);
    assert_eq!(graded_payload["graded_by"], fx.admin_a.get());

    // event_id khac nhau giua submitted va graded, occurred_at theo Clock
    let event_ids: Vec<Uuid> = sqlx::query_scalar(
        "select event_id from roodle_outbox \
         where aggregate_type = 'submission' and aggregate_id = $1 order by id",
    )
    .bind(submitted.id.get())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(event_ids.len(), 2);
    assert_ne!(event_ids[0], event_ids[1]);
    let occurred: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "select occurred_at from roodle_outbox \
         where aggregate_type = 'submission' and aggregate_id = $1 order by id",
    )
    .bind(submitted.id.get())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(occurred.iter().all(|value| *value == now));

    println!("assignment: outbox submitted/graded ghi dung transaction OK");
    pool.close().await;
}
