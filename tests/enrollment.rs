// Test tich hop miền ghi danh (roadmap `enrollment-service-api`, P3 order 29,
// deliverable `tests/enrollment.rs`).
//
// File nay la nguon chinh; crate `roodle-course` nhung qua
// `crates/roodle-course/tests/enrollment.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-course --test enrollment \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - State machine active/suspended/completed/withdrawn: transition hop le va
//   transition sai tra InvalidTransition (422).
// - Unique (course_id, user_id): ghi danh trung tra 409 Conflict, ca tuan tu
//   lan 2 transaction dong thoi (1 thang / 1 thua); so dong DB giu 1.
// - Outbox enrollment.confirmed / enrollment.withdrawn ghi cung transaction
//   (failpoint trigger tren roodle_outbox lam rollback ca enrollment).
// - Nguon manual/import/sync tach rieng; validate start/end; list cursor +
//   filter; org isolation 404; phan quyen 403.

use chrono::{TimeZone, Utc};
use roodle_core::{
    AppError, CourseId, DomainError, EnrollmentStatus, OrgId, RequestContext, UserId,
};
use roodle_course::{
    CourseService, CreateCategoryInput, CreateCourseInput, EnrollmentId, EnrollmentListFilter,
    EnrollmentService, EnrollmentSource, EnrollInput,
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
                "enrollment: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("enrollment: using database={db_name}");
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
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    /// Hoc vien chi co `course.read` (khong co enrollment.*).
    student_a: UserId,
    /// Cac hoc vien khac trong org A (chi de ghi danh).
    learners: Vec<UserId>,
}

async fn seed_fixture(pool: &PgPool) -> Fixture {
    async fn make_org(pool: &PgPool, slug: &str) -> OrgId {
        let id: i64 = sqlx::query_scalar(
            "insert into roodle_org (slug, name) values ($1, $2) returning id",
        )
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
            sqlx::query(
                "insert into roodle_role_capability (role_id, capability) values ($1, $2)",
            )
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

    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;
    let admin_caps = [
        "course.read",
        "course.create",
        "course.update",
        "enrollment.read",
        "enrollment.manage",
    ];
    let admin_a_role = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_b_role = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role = make_role(pool, org_a, "student", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_a_role).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_b_role).await;
    let student_a = make_user(pool, org_a, "student_a", student_role).await;
    let mut learners = Vec::new();
    for idx in 1..=5 {
        learners.push(
            make_user(pool, org_a, &format!("learner_{idx}"), student_role).await,
        );
    }

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        learners,
    }
}

fn ctx(org: OrgId, user: UserId) -> RequestContext {
    RequestContext::for_actor(org, user)
}

async fn create_course(pool: &PgPool, org: OrgId, admin: UserId) -> CourseId {
    let courses = CourseService::new(pool.clone());
    let admin_ctx = ctx(org, admin);
    let cat = courses
        .create_category(
            &admin_ctx,
            CreateCategoryInput {
                parent_id: None,
                name: "Danh mục ghi danh".to_string(),
                slug: "ghi-danh".to_string(),
                position: None,
                visible: None,
            },
        )
        .await
        .expect("tao category");
    let course = courses
        .create_course(
            &admin_ctx,
            CreateCourseInput {
                category_id: cat.id,
                code: "ENR101".to_string(),
                title: "Khoá ghi danh".to_string(),
                summary: Some("test enrollment".to_string()),
                start_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
                end_at: Some(Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()),
            },
        )
        .await
        .expect("tao course");
    course.id
}

async fn outbox_count(pool: &PgPool, event_type: &str, enrollment_id: EnrollmentId) -> i64 {
    sqlx::query_scalar(
        "select count(*) from roodle_outbox \
         where event_type = $1 and aggregate_type = 'enrollment' and aggregate_id = $2",
    )
    .bind(event_type)
    .bind(enrollment_id.get())
    .fetch_one(pool)
    .await
    .expect("dem outbox")
}

#[test]
fn unit_enrollment_types_are_exported() {
    let id = EnrollmentId::try_new(7).unwrap();
    assert_eq!(id.get(), 7);
    assert_eq!(EnrollmentSource::parse("sync").unwrap(), EnrollmentSource::Sync);
    assert!(EnrollmentId::try_new(0).is_err());
    assert!(EnrollmentSource::parse("nope").is_err());
}

#[tokio::test]
async fn service_enrollment_state_machine_unique_outbox_and_api_contract() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed_fixture(&pool).await;
    let service = EnrollmentService::new(pool.clone());
    let admin = ctx(fx.org_a, fx.admin_a);
    let admin_b = ctx(fx.org_b, fx.admin_b);
    let student = ctx(fx.org_a, fx.student_a);

    let course_id = create_course(&pool, fx.org_a, fx.admin_a).await;
    let learner1 = fx.learners[0];
    let learner2 = fx.learners[1];
    let learner3 = fx.learners[2];
    let learner4 = fx.learners[3];
    let learner5 = fx.learners[4];

    // --- Enroll hop le: active, source manual, outbox enrollment.confirmed ---
    let e1 = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner1,
                source: EnrollmentSource::Manual,
                start_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
                end_at: Some(Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()),
            },
        )
        .await
        .expect("enroll learner1");
    assert_eq!(e1.status, EnrollmentStatus::Active);
    assert_eq!(e1.source, EnrollmentSource::Manual);
    assert_eq!(e1.course_id, course_id);
    assert_eq!(e1.user_id, learner1);
    assert_eq!(outbox_count(&pool, "enrollment.confirmed", e1.id).await, 1);
    let payload: serde_json::Value = sqlx::query_scalar(
        "select payload from roodle_outbox where aggregate_id = $1 and event_type = 'enrollment.confirmed'",
    )
    .bind(e1.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["enrollment_id"], e1.id.get());
    assert_eq!(payload["course_id"], course_id.get());
    assert_eq!(payload["user_id"], learner1.get());
    assert_eq!(payload["source"], "manual");

    // --- Duplicate (course_id, user_id) -> 409 Conflict, khong ghi them ---
    let dup = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner1,
                source: EnrollmentSource::Manual,
                start_at: None,
                end_at: None,
            },
        )
        .await;
    assert!(
        matches!(dup, Err(AppError::Conflict { .. })),
        "enroll trung phai 409 Conflict, nhan: {dup:?}"
    );
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_enrollment where course_id = $1 and user_id = $2",
    )
    .bind(course_id.get())
    .bind(learner1.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "unique (course_id, user_id) phai giu 1 dong");
    assert_eq!(outbox_count(&pool, "enrollment.confirmed", e1.id).await, 1);

    // --- Validate start/end: end <= start -> InvalidValue (422) ---
    let bad_dates = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner2,
                source: EnrollmentSource::Import,
                start_at: Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
                end_at: Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
            },
        )
        .await;
    assert!(
        matches!(
            bad_dates,
            Err(AppError::Domain(DomainError::InvalidValue { field: "end_at", .. }))
        ),
        "ngay sai phai 422 invalid_value, nhan: {bad_dates:?}"
    );

    // --- Nguon import/sync tach rieng ---
    let e2 = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner2,
                source: EnrollmentSource::Import,
                start_at: None,
                end_at: None,
            },
        )
        .await
        .expect("enroll learner2 import");
    assert_eq!(e2.source, EnrollmentSource::Import);
    let e3 = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner3,
                source: EnrollmentSource::Sync,
                start_at: None,
                end_at: None,
            },
        )
        .await
        .expect("enroll learner3 sync");
    assert_eq!(e3.source, EnrollmentSource::Sync);

    // --- State machine: active -> suspended -> active -> suspended -> withdrawn ---
    let suspended = service
        .suspend(&admin, course_id, e1.id)
        .await
        .expect("suspend active");
    assert_eq!(suspended.status, EnrollmentStatus::Suspended);
    let double_suspend = service.suspend(&admin, course_id, e1.id).await;
    assert!(
        matches!(
            double_suspend,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "suspended -> suspended phai 422 invalid_transition, nhan: {double_suspend:?}"
    );
    let resumed = service
        .resume(&admin, course_id, e1.id)
        .await
        .expect("resume suspended");
    assert_eq!(resumed.status, EnrollmentStatus::Active);
    let suspended2 = service
        .suspend(&admin, course_id, e1.id)
        .await
        .expect("suspend lan 2");
    assert_eq!(suspended2.status, EnrollmentStatus::Suspended);
    let withdrawn = service
        .withdraw(&admin, course_id, e1.id)
        .await
        .expect("withdraw suspended");
    assert_eq!(withdrawn.status, EnrollmentStatus::Withdrawn);
    assert_eq!(outbox_count(&pool, "enrollment.withdrawn", e1.id).await, 1);
    let withdraw_again = service.withdraw(&admin, course_id, e1.id).await;
    assert!(
        matches!(
            withdraw_again,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "withdrawn -> withdrawn phai bi chan, nhan: {withdraw_again:?}"
    );

    // --- Complete: chi active -> completed, set completed_at ---
    let completed = service
        .complete(&admin, course_id, e2.id)
        .await
        .expect("complete active");
    assert_eq!(completed.status, EnrollmentStatus::Completed);
    assert!(completed.completed_at.is_some(), "completed phai co completed_at");
    let complete_again = service.complete(&admin, course_id, e2.id).await;
    assert!(
        matches!(
            complete_again,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "completed -> completed phai bi chan, nhan: {complete_again:?}"
    );
    let complete_withdrawn = service.complete(&admin, course_id, e1.id).await;
    assert!(
        matches!(
            complete_withdrawn,
            Err(AppError::Domain(DomainError::InvalidTransition { .. }))
        ),
        "withdrawn -> completed phai bi chan"
    );
    let missing = service
        .suspend(&admin, course_id, EnrollmentId::new(999_999))
        .await;
    assert!(matches!(missing, Err(AppError::NotFound)));

    // --- Race 2 transaction dong thoi cung (course_id, user_id): 1 thang, 1 409 ---
    let s1 = service.clone();
    let s2 = service.clone();
    let admin_ctx1 = admin.clone();
    let admin_ctx2 = admin.clone();
    let input1 = EnrollInput {
        user_id: learner4,
        source: EnrollmentSource::Manual,
        start_at: None,
        end_at: None,
    };
    let input2 = input1.clone();
    let (r1, r2) = tokio::join!(
        s1.enroll(&admin_ctx1, course_id, input1),
        s2.enroll(&admin_ctx2, course_id, input2)
    );
    let ok_count = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    let conflict_count = [&r1, &r2]
        .iter()
        .filter(|r| matches!(r, Err(AppError::Conflict { .. })))
        .count();
    assert_eq!(ok_count, 1, "race phai dung 1 thang: {r1:?} / {r2:?}");
    assert_eq!(conflict_count, 1, "race phai dung 1 thua 409: {r1:?} / {r2:?}");
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_enrollment where course_id = $1 and user_id = $2",
    )
    .bind(course_id.get())
    .bind(learner4.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);

    // --- List cursor + filter ---
    let page1 = service
        .list(
            &admin,
            EnrollmentListFilter {
                course_id,
                user_id: None,
                status: None,
                cursor: None,
                limit: Some(2),
            },
        )
        .await
        .expect("list page1");
    assert_eq!(page1.items.len(), 2);
    assert!(page1.next_cursor.is_some());
    let page2 = service
        .list(
            &admin,
            EnrollmentListFilter {
                course_id,
                user_id: None,
                status: None,
                cursor: page1.next_cursor,
                limit: Some(2),
            },
        )
        .await
        .expect("list page2");
    assert_eq!(page2.items.len(), 2);
    assert!(page2.next_cursor.is_none());
    let withdrawn_only = service
        .list(
            &admin,
            EnrollmentListFilter {
                course_id,
                user_id: None,
                status: Some(EnrollmentStatus::Withdrawn),
                cursor: None,
                limit: None,
            },
        )
        .await
        .expect("list withdrawn");
    assert_eq!(withdrawn_only.items.len(), 1);
    assert_eq!(withdrawn_only.items[0].id, e1.id);
    let by_user = service
        .list(
            &admin,
            EnrollmentListFilter {
                course_id,
                user_id: Some(learner3),
                status: None,
                cursor: None,
                limit: None,
            },
        )
        .await
        .expect("list by user");
    assert_eq!(by_user.items.len(), 1);
    assert_eq!(by_user.items[0].id, e3.id);

    // --- Org isolation 404 + phan quyen 403 ---
    let cross_org = service.list(&admin_b, EnrollmentListFilter {
        course_id,
        user_id: None,
        status: None,
        cursor: None,
        limit: None,
    }).await;
    assert!(matches!(cross_org, Err(AppError::NotFound)), "org khac phai 404: {cross_org:?}");
    let cross_enroll = service
        .enroll(
            &admin_b,
            course_id,
            EnrollInput {
                user_id: learner5,
                source: EnrollmentSource::Manual,
                start_at: None,
                end_at: None,
            },
        )
        .await;
    assert!(matches!(cross_enroll, Err(AppError::NotFound)));
    let forbidden_enroll = service
        .enroll(
            &student,
            course_id,
            EnrollInput {
                user_id: learner5,
                source: EnrollmentSource::Manual,
                start_at: None,
                end_at: None,
            },
        )
        .await;
    assert!(matches!(forbidden_enroll, Err(AppError::Forbidden { .. })));
    let forbidden_list = service.list(&student, EnrollmentListFilter {
        course_id,
        user_id: None,
        status: None,
        cursor: None,
        limit: None,
    }).await;
    assert!(matches!(forbidden_list, Err(AppError::Forbidden { .. })));

    // --- Outbox cung transaction: failpoint tren roodle_outbox -> rollback enrollment ---
    sqlx::query(
        "create or replace function enrollment_test_fail_outbox() returns trigger \
         language plpgsql as $$ begin \
           if new.event_type = 'enrollment.confirmed' then \
             raise exception 'failpoint outbox'; \
           end if; \
           return new; \
         end $$",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint function");
    sqlx::query(
        "create trigger enrollment_test_fail_outbox \
         before insert on roodle_outbox for each row \
         execute function enrollment_test_fail_outbox()",
    )
    .execute(&pool)
    .await
    .expect("tao failpoint trigger");
    let fail = service
        .enroll(
            &admin,
            course_id,
            EnrollInput {
                user_id: learner5,
                source: EnrollmentSource::Manual,
                start_at: None,
                end_at: None,
            },
        )
        .await;
    assert!(fail.is_err(), "outbox fail phai lam enroll loi: {fail:?}");
    sqlx::query("drop trigger enrollment_test_fail_outbox on roodle_outbox")
        .execute(&pool)
        .await
        .expect("drop trigger");
    sqlx::query("drop function enrollment_test_fail_outbox()")
        .execute(&pool)
        .await
        .expect("drop function");
    let rolled_back: i64 = sqlx::query_scalar(
        "select count(*) from roodle_enrollment where course_id = $1 and user_id = $2",
    )
    .bind(course_id.get())
    .bind(learner5.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rolled_back, 0,
        "outbox loi -> enrollment phai rollback cung transaction"
    );

    // Kiem tra created/updated: outbox confirmed khong bi nhan doi cho e1.
    assert_eq!(outbox_count(&pool, "enrollment.confirmed", e1.id).await, 1);
}
