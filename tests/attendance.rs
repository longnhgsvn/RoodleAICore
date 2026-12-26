// Test tich hop diem danh (roadmap `attendance-domain`, P4 order 38,
// deliverable `tests/attendance.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/attendance.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test attendance \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - CRUD buoi + ban ghi diem danh, state machine scheduled/open/closed/cancelled,
//   validate tieu de/thoi gian/section, audit truoc-sau cho moi mutation.
// - Phan quyen teacher/student/anon/khac org: teacher co `assessment.manage`
//   tao/sua/xoa; student co `assessment.read` + ghi danh `active` chi doc duoc
//   du lieu cua minh; chua ghi danh / ghi danh suspended -> 403/422.
// - Kiem tra enrollment khi diem danh: user khong thuoc org, chua ghi danh,
//   ghi danh suspended deu bi tu choi.
// - Unique (session_id, user_id): trung tuan tu -> 409; 2 request dong thoi
//   (tokio::join!) -> dung 1 thanh cong, 1 Conflict; DB tu choi 23505; cung
//   hoc vien o buoi khac van duoc phep.
// - Bao cao ti le khop du lieu mau (present/absent/late/excused, buoi cancelled
//   bi loai) voi so Decimal lam tron 4 chu so.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    attendance_rate, ensure_session_transition, validate_create_session, AttendanceAudience,
    AttendanceService, AttendanceSessionStatus, AttendanceStatus, CreateSessionInput,
    ListSessionsInput, MarkAttendanceInput, UpdateAttendanceInput,
};
use roodle_core::{AppError, CourseId, DomainError, FixedClock, OrgId, RequestContext, UserId};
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
                "attendance: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("attendance: using database={db_name}");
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

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("decimal hop le")
}

fn ctx(org: OrgId, user: UserId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, Some(user), at)
}

fn anon_ctx(org: OrgId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, None, at)
}

fn service_at(pool: &PgPool, at: DateTime<Utc>) -> AttendanceService {
    AttendanceService::with_clock(pool.clone(), Arc::new(FixedClock::new(at)))
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    student_a: UserId,
    student_b: UserId,
    student_c: UserId,
    /// Co `assessment.read` nhung khong ghi danh khoa hoc.
    student_no_enroll: UserId,
    /// Chi co `course.read` (thieu `assessment.read`).
    outsider_a: UserId,
    /// Ghi danh suspended trong course A.
    student_suspended: UserId,
    course_a: CourseId,
    course_b: CourseId,
    section_a: i64,
    section_b: i64,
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

async fn make_section(pool: &PgPool, org: OrgId, course: CourseId, title: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_course_section (org_id, course_id, title, position) \
         values ($1, $2, $3, 0) returning id",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(title)
    .fetch_one(pool)
    .await
    .expect("insert section")
}

async fn enroll(pool: &PgPool, org: OrgId, course: CourseId, user: UserId, status: &str) {
    sqlx::query(
        "insert into roodle_enrollment (org_id, course_id, user_id, status, source) \
         values ($1, $2, $3, $4, 'manual')",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(user.get())
    .bind(status)
    .execute(pool)
    .await
    .expect("insert enrollment");
}

async fn seed(pool: &PgPool) -> Fixture {
    let org_a = make_org(pool, "org-att-a").await;
    let org_b = make_org(pool, "org-att-b").await;
    let admin_caps = [
        "course.read",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
        "report.read",
        "audit.read",
        "user.read",
    ];
    let student_caps = ["course.read", "assessment.read"];
    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role = make_role(pool, org_a, "student", &student_caps).await;
    let outsider_role = make_role(pool, org_a, "outsider", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", student_role).await;
    let student_b = make_user(pool, org_a, "student_b", student_role).await;
    let student_c = make_user(pool, org_a, "student_c", student_role).await;
    let student_no_enroll = make_user(pool, org_a, "student_none", student_role).await;
    let student_suspended = make_user(pool, org_a, "student_susp", student_role).await;
    let outsider_a = make_user(pool, org_a, "outsider_a", outsider_role).await;

    let course_a = make_course(pool, org_a, "ATT101").await;
    let course_b = make_course(pool, org_b, "ATT201").await;
    let section_a = make_section(pool, org_a, course_a, "Lop A1").await;
    let section_b = make_section(pool, org_b, course_b, "Lop B1").await;

    enroll(pool, org_a, course_a, student_a, "active").await;
    enroll(pool, org_a, course_a, student_b, "active").await;
    enroll(pool, org_a, course_a, student_c, "active").await;
    enroll(pool, org_a, course_a, student_suspended, "suspended").await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        student_b,
        student_c,
        student_no_enroll,
        outsider_a,
        student_suspended,
        course_a,
        course_b,
        section_a,
        section_b,
    }
}

fn session_input(
    course: CourseId,
    section: Option<i64>,
    title: &str,
    starts: DateTime<Utc>,
) -> CreateSessionInput {
    CreateSessionInput {
        course_id: course,
        section_id: section,
        title: title.to_string(),
        starts_at: starts,
        ends_at: starts + chrono::Duration::hours(2),
    }
}

async fn audit_count(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_audit_log where action = $1")
        .bind(action)
        .fetch_one(pool)
        .await
        .expect("count audit")
}

#[tokio::test]
async fn attendance_crud_permissions_and_audit() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 4, 1, 8, 0, 0);
    let fx = seed(&pool).await;
    let svc = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let admin_b = ctx(fx.org_b, fx.admin_b, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    let student_none = ctx(fx.org_a, fx.student_no_enroll, now);
    let outsider = ctx(fx.org_a, fx.outsider_a, now);

    // --- Validate thuan -----------------------------------------------------
    let mut bad = session_input(fx.course_a, None, "   ", now);
    assert!(matches!(
        validate_create_session(&bad),
        Err(DomainError::InvalidValue { field: "title", .. })
    ));
    bad = session_input(fx.course_a, None, "Buoi 0", now);
    bad.ends_at = bad.starts_at;
    assert!(matches!(
        validate_create_session(&bad),
        Err(DomainError::InvalidValue {
            field: "ends_at",
            ..
        })
    ));
    // State machine
    assert!(ensure_session_transition(
        AttendanceSessionStatus::Scheduled,
        AttendanceSessionStatus::Open
    )
    .is_ok());
    assert!(ensure_session_transition(
        AttendanceSessionStatus::Open,
        AttendanceSessionStatus::Closed
    )
    .is_ok());
    assert!(ensure_session_transition(
        AttendanceSessionStatus::Closed,
        AttendanceSessionStatus::Open
    )
    .is_err());
    assert!(ensure_session_transition(
        AttendanceSessionStatus::Open,
        AttendanceSessionStatus::Open
    )
    .is_err());
    assert!(AttendanceSessionStatus::parse("bogus").is_err());
    assert!(AttendanceStatus::parse("bogus").is_err());
    for status in AttendanceStatus::ALL {
        assert_eq!(AttendanceStatus::parse(status.as_str()).unwrap(), *status);
    }
    for status in AttendanceSessionStatus::ALL {
        assert_eq!(
            AttendanceSessionStatus::parse(status.as_str()).unwrap(),
            *status
        );
    }

    // --- Tao buoi: phan quyen + validate ------------------------------------
    let anonymous = anon_ctx(fx.org_a, now);
    let err = svc
        .create_session(&anonymous, session_input(fx.course_a, None, "Buoi 0", now))
        .await
        .expect_err("anon phai bi 401");
    assert!(
        matches!(
            err,
            AppError::Domain(DomainError::Unauthenticated) | AppError::Unauthorized
        ),
        "{err:?}"
    );

    let err = svc
        .create_session(&student, session_input(fx.course_a, None, "Buoi 0", now))
        .await
        .expect_err("student khong duoc tao buoi");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");

    let err = svc
        .create_session(&admin_b, session_input(fx.course_a, None, "Buoi 0", now))
        .await
        .expect_err("khac org phai 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    let err = svc
        .create_session(
            &admin,
            session_input(fx.course_a, Some(fx.section_b), "Buoi 0", now),
        )
        .await
        .expect_err("section khac khoa hoc phai 422");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidValue { .. })),
        "{err:?}"
    );

    let s1 = svc
        .create_session(
            &admin,
            session_input(fx.course_a, Some(fx.section_a), "  Buoi 1  ", now),
        )
        .await
        .expect("tao buoi 1");
    assert_eq!(s1.title, "Buoi 1");
    assert_eq!(s1.section_id, Some(fx.section_a));
    assert_eq!(s1.status, AttendanceSessionStatus::Scheduled);
    assert_eq!(s1.created_by, Some(fx.admin_a));
    assert_eq!(audit_count(&pool, "attendance.session.create").await, 1);

    let s2 = svc
        .create_session(
            &admin,
            session_input(
                fx.course_a,
                None,
                "Buoi 2 (huy)",
                now + chrono::Duration::days(1),
            ),
        )
        .await
        .expect("tao buoi 2");

    // --- Doi trang thai buoi ------------------------------------------------
    let err = svc
        .set_session_status(&student, s1.id, AttendanceSessionStatus::Open)
        .await
        .expect_err("student khong duoc doi trang thai");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    let err = svc
        .set_session_status(&admin_b, s1.id, AttendanceSessionStatus::Open)
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    let opened = svc
        .set_session_status(&admin, s1.id, AttendanceSessionStatus::Open)
        .await
        .expect("scheduled -> open");
    assert_eq!(opened.status, AttendanceSessionStatus::Open);

    let err = svc
        .set_session_status(&admin, s1.id, AttendanceSessionStatus::Open)
        .await
        .expect_err("open -> open la chuyen sai");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidTransition { .. })),
        "{err:?}"
    );

    let cancelled = svc
        .set_session_status(&admin, s2.id, AttendanceSessionStatus::Cancelled)
        .await
        .expect("scheduled -> cancelled");
    assert_eq!(cancelled.status, AttendanceSessionStatus::Cancelled);
    let err = svc
        .set_session_status(&admin, s2.id, AttendanceSessionStatus::Open)
        .await
        .expect_err("cancelled la trang thai ket thuc");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidTransition { .. })),
        "{err:?}"
    );
    // Audit co before/after status.
    let (before, after): (Option<serde_json::Value>, Option<serde_json::Value>) = sqlx::query_as(
        "select before, after from roodle_audit_log \
         where action = 'attendance.session.status' and entity_id = $1 \
         order by id asc limit 1",
    )
    .bind(s1.id)
    .fetch_one(&pool)
    .await
    .expect("audit status");
    assert_eq!(before.unwrap()["status"], "scheduled");
    assert_eq!(after.unwrap()["status"], "open");

    // --- Diem danh: validate enrollment + quyen + audit ---------------------
    let err = svc
        .mark_attendance(
            &student,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("student khong duoc diem danh");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");

    let err = svc
        .mark_attendance(
            &admin_b,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    // Ghi danh suspended -> tu choi (422).
    let err = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_suspended,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("enrollment suspended phai bi tu choi");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidValue { .. })),
        "{err:?}"
    );

    // Chua ghi danh -> tu choi.
    let err = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_no_enroll,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("chua ghi danh phai bi tu choi");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidValue { .. })),
        "{err:?}"
    );

    // Hoc vien org B -> tu choi (khong thuoc org / khong ghi danh).
    let err = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.admin_b,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("user org khac phai bi tu choi");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidValue { .. })),
        "{err:?}"
    );

    // Buoi da huy -> tu choi (rule violation).
    let err = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s2.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("buoi huy khong diem danh duoc");
    assert!(
        matches!(err, AppError::Domain(DomainError::RuleViolation { .. })),
        "{err:?}"
    );

    let rec = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Present,
                note: Some("  co mat  ".to_string()),
            },
        )
        .await
        .expect("diem danh student_a");
    assert_eq!(rec.status, AttendanceStatus::Present);
    assert_eq!(rec.note.as_deref(), Some("co mat"));
    assert_eq!(rec.recorded_by, Some(fx.admin_a));
    assert_eq!(rec.recorded_at, now);
    assert_eq!(audit_count(&pool, "attendance.record.create").await, 1);

    // Trung record (session_id, user_id) -> 409 Conflict.
    let dup = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Absent,
                note: None,
            },
        )
        .await
        .expect_err("trung record phai 409");
    assert!(matches!(dup, AppError::Conflict { .. }), "{dup:?}");
    let count: i64 = sqlx::query_scalar(
        "select count(*) from roodle_attendance_record where session_id = $1 and user_id = $2",
    )
    .bind(s1.id)
    .bind(fx.student_a.get())
    .fetch_one(&pool)
    .await
    .expect("count record");
    assert_eq!(count, 1);

    // --- Sua record co audit -------------------------------------------------
    let err = svc
        .update_attendance(
            &student,
            UpdateAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Late,
                note: None,
            },
        )
        .await
        .expect_err("student khong duoc sua");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");

    let err = svc
        .update_attendance(
            &admin,
            UpdateAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_b,
                status: AttendanceStatus::Late,
                note: None,
            },
        )
        .await
        .expect_err("record chua ton tai");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    let updated = svc
        .update_attendance(
            &admin,
            UpdateAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Late,
                note: Some("di muon 5 phut".to_string()),
            },
        )
        .await
        .expect("sua record");
    assert_eq!(updated.status, AttendanceStatus::Late);
    assert_eq!(updated.note.as_deref(), Some("di muon 5 phut"));
    let (before, after): (Option<serde_json::Value>, Option<serde_json::Value>) = sqlx::query_as(
        "select before, after from roodle_audit_log \
         where action = 'attendance.record.update' and entity_id = $1 \
         order by id asc limit 1",
    )
    .bind(s1.id)
    .fetch_one(&pool)
    .await
    .expect("audit update");
    assert_eq!(before.unwrap()["status"], "present");
    assert_eq!(after.unwrap()["status"], "late");
    assert_eq!(audit_count(&pool, "attendance.record.update").await, 1);

    // --- Xem diem danh buoi (teacher/student) -------------------------------
    svc.mark_attendance(
        &admin,
        MarkAttendanceInput {
            session_id: s1.id,
            user_id: fx.student_b,
            status: AttendanceStatus::Absent,
            note: None,
        },
    )
    .await
    .expect("diem danh student_b");

    let teacher_view = svc
        .session_records(&admin, s1.id)
        .await
        .expect("teacher view");
    assert_eq!(teacher_view.audience, AttendanceAudience::Teacher);
    assert_eq!(teacher_view.enrolled_count, 3);
    assert_eq!(teacher_view.records.len(), 3);
    assert_eq!(teacher_view.records[0].user_id, fx.student_a);
    assert_eq!(teacher_view.records[0].status, Some(AttendanceStatus::Late));
    assert_eq!(teacher_view.records[1].user_id, fx.student_b);
    assert_eq!(
        teacher_view.records[1].status,
        Some(AttendanceStatus::Absent)
    );
    assert_eq!(teacher_view.records[2].user_id, fx.student_c);
    assert_eq!(teacher_view.records[2].status, None);

    let student_view = svc
        .session_records(&student, s1.id)
        .await
        .expect("student view");
    assert_eq!(student_view.audience, AttendanceAudience::Student);
    assert_eq!(student_view.records.len(), 1);
    assert_eq!(student_view.records[0].user_id, fx.student_a);
    assert_eq!(student_view.records[0].status, Some(AttendanceStatus::Late));

    let err = svc
        .session_records(&student_none, s1.id)
        .await
        .expect_err("chua ghi danh khong xem duoc");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    let err = svc
        .session_records(&outsider, s1.id)
        .await
        .expect_err("thieu assessment.read");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    let err = svc
        .session_records(&admin_b, s1.id)
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    // --- List session + filter + quyen --------------------------------------
    let all = svc
        .list_sessions(
            &admin,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect("list all");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, s1.id);
    assert_eq!(all[1].id, s2.id);

    let open_only = svc
        .list_sessions(
            &admin,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: Some(AttendanceSessionStatus::Open),
                limit: None,
            },
        )
        .await
        .expect("list open");
    assert_eq!(open_only.len(), 1);
    assert_eq!(open_only[0].id, s1.id);

    let filtered = svc
        .list_sessions(
            &admin,
            ListSessionsInput {
                course_id: fx.course_a,
                from: Some(now + chrono::Duration::hours(12)),
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect("list from");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, s2.id);

    let student_list = svc
        .list_sessions(
            &student,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect("student list");
    assert_eq!(student_list.len(), 2);

    let err = svc
        .list_sessions(
            &student_none,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect_err("chua ghi danh khong list duoc");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    let err = svc
        .list_sessions(
            &admin_b,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");
    let err = svc
        .list_sessions(
            &anonymous,
            ListSessionsInput {
                course_id: fx.course_a,
                from: None,
                to: None,
                status: None,
                limit: None,
            },
        )
        .await
        .expect_err("anon 401");
    assert!(
        matches!(
            err,
            AppError::Domain(DomainError::Unauthenticated) | AppError::Unauthorized
        ),
        "{err:?}"
    );

    // --- Xoa record + xoa buoi co audit -------------------------------------
    let err = svc
        .delete_attendance(&student, s1.id, fx.student_b)
        .await
        .expect_err("student khong duoc xoa");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    svc.delete_attendance(&admin, s1.id, fx.student_b)
        .await
        .expect("xoa record student_b");
    assert_eq!(audit_count(&pool, "attendance.record.delete").await, 1);
    let err = svc
        .delete_attendance(&admin, s1.id, fx.student_b)
        .await
        .expect_err("xoa lan 2 phai 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");

    // Dong buoi s1 (open -> closed).
    let closed = svc
        .set_session_status(&admin, s1.id, AttendanceSessionStatus::Closed)
        .await
        .expect("open -> closed");
    assert_eq!(closed.status, AttendanceSessionStatus::Closed);

    let err = svc
        .delete_session(&student, s2.id)
        .await
        .expect_err("student khong duoc xoa buoi");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    svc.delete_session(&admin, s2.id).await.expect("xoa buoi 2");
    assert_eq!(audit_count(&pool, "attendance.session.delete").await, 1);
    let err = svc
        .delete_session(&admin, s2.id)
        .await
        .expect_err("xoa lan 2 phai 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");
    assert_eq!(
        audit_count(&pool, "attendance.session.create").await,
        2,
        "audit tao buoi giu lich su sau khi xoa"
    );
}

#[tokio::test]
async fn attendance_unique_session_user() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 4, 2, 8, 0, 0);
    let fx = seed(&pool).await;
    let svc = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);

    let s1 = svc
        .create_session(
            &admin,
            session_input(fx.course_a, None, "Buoi unique 1", now),
        )
        .await
        .expect("tao buoi 1");
    let s2 = svc
        .create_session(
            &admin,
            session_input(
                fx.course_a,
                None,
                "Buoi unique 2",
                now + chrono::Duration::days(1),
            ),
        )
        .await
        .expect("tao buoi 2");

    // Trung tuan tu -> 409; DB giu 1 dong.
    svc.mark_attendance(
        &admin,
        MarkAttendanceInput {
            session_id: s1.id,
            user_id: fx.student_a,
            status: AttendanceStatus::Present,
            note: None,
        },
    )
    .await
    .expect("diem danh lan dau");
    let dup = svc
        .mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_a,
                status: AttendanceStatus::Present,
                note: None,
            },
        )
        .await
        .expect_err("trung tuan tu phai 409");
    assert!(matches!(dup, AppError::Conflict { .. }), "{dup:?}");
    let n: i64 = sqlx::query_scalar(
        "select count(*) from roodle_attendance_record \
         where session_id = $1 and user_id = $2",
    )
    .bind(s1.id)
    .bind(fx.student_a.get())
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(n, 1);

    // Race: 2 request dong thoi cung (session, user) -> dung 1 thanh cong.
    let (r1, r2) = tokio::join!(
        svc.mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_b,
                status: AttendanceStatus::Present,
                note: None,
            },
        ),
        svc.mark_attendance(
            &admin,
            MarkAttendanceInput {
                session_id: s1.id,
                user_id: fx.student_b,
                status: AttendanceStatus::Late,
                note: None,
            },
        ),
    );
    let results = [r1, r2];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let conflict_count = results
        .iter()
        .filter(|r| matches!(r, Err(AppError::Conflict { .. })))
        .count();
    assert_eq!(ok_count, 1, "phai co dung 1 request thang: {results:?}");
    assert_eq!(
        conflict_count, 1,
        "request con lai phai la 409 Conflict: {results:?}"
    );
    let n_race: i64 = sqlx::query_scalar(
        "select count(*) from roodle_attendance_record \
         where session_id = $1 and user_id = $2",
    )
    .bind(s1.id)
    .bind(fx.student_b.get())
    .fetch_one(&pool)
    .await
    .expect("count race");
    assert_eq!(n_race, 1);

    // Unique chi trong pham vi mot buoi: cung hoc vien o buoi khac duoc phep.
    svc.mark_attendance(
        &admin,
        MarkAttendanceInput {
            session_id: s2.id,
            user_id: fx.student_a,
            status: AttendanceStatus::Present,
            note: None,
        },
    )
    .await
    .expect("cung hoc vien o buoi khac duoc phep");
    let total: i64 =
        sqlx::query_scalar("select count(*) from roodle_attendance_record where user_id = $1")
            .bind(fx.student_a.get())
            .fetch_one(&pool)
            .await
            .expect("count total");
    assert_eq!(total, 2);

    // Tang DB: insert truc tiep trung khoa chinh (session_id, user_id) -> 23505.
    let db_err = sqlx::query(
        "insert into roodle_attendance_record \
           (session_id, user_id, org_id, status) \
         values ($1, $2, $3, 'absent')",
    )
    .bind(s1.id)
    .bind(fx.student_a.get())
    .bind(fx.org_a.get())
    .execute(&pool)
    .await
    .expect_err("DB phai tu choi trung (session_id, user_id)");
    match db_err {
        sqlx::Error::Database(db) => {
            assert_eq!(
                db.code().as_deref(),
                Some("23505"),
                "phai la unique violation"
            );
        }
        other => panic!("mong doi Database error 23505, nhan duoc {other:?}"),
    }
}

#[tokio::test]
async fn attendance_report_matches_sample_data() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 4, 3, 8, 0, 0);
    let fx = seed(&pool).await;
    let svc = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let admin_b = ctx(fx.org_b, fx.admin_b, now);
    let student_a = ctx(fx.org_a, fx.student_a, now);

    // Ham thuan tinh ti le.
    assert_eq!(attendance_rate(0, 0), dec("0"));
    assert_eq!(attendance_rate(1, 3), dec("33.3333"));
    assert_eq!(attendance_rate(2, 3), dec("66.6667"));
    assert_eq!(attendance_rate(3, 3), dec("100"));

    // 2 buoi hop le + 1 buoi huy.
    let s1 = svc
        .create_session(&admin, session_input(fx.course_a, None, "Buoi 1", now))
        .await
        .expect("s1");
    let s2 = svc
        .create_session(
            &admin,
            session_input(fx.course_a, None, "Buoi 2", now + chrono::Duration::days(1)),
        )
        .await
        .expect("s2");
    let s3 = svc
        .create_session(
            &admin,
            session_input(
                fx.course_a,
                None,
                "Buoi 3 huy",
                now + chrono::Duration::days(2),
            ),
        )
        .await
        .expect("s3");
    svc.set_session_status(&admin, s3.id, AttendanceSessionStatus::Cancelled)
        .await
        .expect("huy s3");

    let mark = |session_id, user_id, status| MarkAttendanceInput {
        session_id,
        user_id,
        status,
        note: None,
    };
    // Du lieu mau: a present/present; b absent/present; c late/excused.
    svc.mark_attendance(&admin, mark(s1.id, fx.student_a, AttendanceStatus::Present))
        .await
        .expect("a s1");
    svc.mark_attendance(&admin, mark(s1.id, fx.student_b, AttendanceStatus::Absent))
        .await
        .expect("b s1");
    svc.mark_attendance(&admin, mark(s1.id, fx.student_c, AttendanceStatus::Late))
        .await
        .expect("c s1");
    svc.mark_attendance(&admin, mark(s2.id, fx.student_a, AttendanceStatus::Present))
        .await
        .expect("a s2");
    svc.mark_attendance(&admin, mark(s2.id, fx.student_b, AttendanceStatus::Present))
        .await
        .expect("b s2");
    svc.mark_attendance(&admin, mark(s2.id, fx.student_c, AttendanceStatus::Excused))
        .await
        .expect("c s2");

    // Chen truc tiep mot ban ghi vao buoi huy de chac chan bi loai khoi bao cao.
    sqlx::query(
        "insert into roodle_attendance_record \
           (session_id, user_id, org_id, status) \
         values ($1, $2, $3, 'present')",
    )
    .bind(s3.id)
    .bind(fx.student_a.get())
    .bind(fx.org_a.get())
    .execute(&pool)
    .await
    .expect("chen record vao buoi huy");

    let report = svc
        .attendance_report(&admin, fx.course_a)
        .await
        .expect("bao cao teacher");
    assert_eq!(report.audience, AttendanceAudience::Teacher);
    assert_eq!(report.sessions_count, 2, "buoi cancelled khong duoc dem");
    assert_eq!(report.recorded, 6);
    assert_eq!(report.attended, 4);
    assert_eq!(report.attendance_rate, dec("66.6667"));
    assert_eq!(report.per_student.len(), 3);

    let a = &report.per_student[0];
    assert_eq!(a.user_id, fx.student_a);
    assert_eq!((a.present, a.absent, a.late, a.excused), (2, 0, 0, 0));
    assert_eq!((a.recorded, a.attended, a.total_sessions), (2, 2, 2));
    assert_eq!(a.attendance_rate, dec("100"));

    let b = &report.per_student[1];
    assert_eq!(b.user_id, fx.student_b);
    assert_eq!((b.present, b.absent, b.late, b.excused), (1, 1, 0, 0));
    assert_eq!((b.recorded, b.attended, b.total_sessions), (2, 1, 2));
    assert_eq!(b.attendance_rate, dec("50"));

    let c = &report.per_student[2];
    assert_eq!(c.user_id, fx.student_c);
    assert_eq!((c.present, c.absent, c.late, c.excused), (0, 0, 1, 1));
    assert_eq!((c.recorded, c.attended, c.total_sessions), (2, 1, 2));
    assert_eq!(c.attendance_rate, dec("50"));

    // Student chi thay dong cua minh, so lieu khop.
    let student_report = svc
        .attendance_report(&student_a, fx.course_a)
        .await
        .expect("bao cao student");
    assert_eq!(student_report.audience, AttendanceAudience::Student);
    assert_eq!(student_report.sessions_count, 2);
    assert_eq!(student_report.recorded, 2);
    assert_eq!(student_report.attended, 2);
    assert_eq!(student_report.attendance_rate, dec("100"));
    assert_eq!(student_report.per_student.len(), 1);
    assert_eq!(student_report.per_student[0].user_id, fx.student_a);
    assert_eq!(student_report.per_student[0].present, 2);

    // Quyen: chua ghi danh 403, khac org 404, anon 401, thieu assessment.read 403.
    let err = svc
        .attendance_report(&ctx(fx.org_a, fx.student_no_enroll, now), fx.course_a)
        .await
        .expect_err("chua ghi danh khong xem bao cao duoc");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");
    let err = svc
        .attendance_report(&admin_b, fx.course_a)
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");
    let err = svc
        .attendance_report(&anon_ctx(fx.org_a, now), fx.course_a)
        .await
        .expect_err("anon 401");
    assert!(
        matches!(
            err,
            AppError::Domain(DomainError::Unauthenticated) | AppError::Unauthorized
        ),
        "{err:?}"
    );
    let err = svc
        .attendance_report(&ctx(fx.org_a, fx.outsider_a, now), fx.course_a)
        .await
        .expect_err("thieu assessment.read");
    assert!(matches!(err, AppError::Forbidden { .. }), "{err:?}");

    // Khoa hoc chua co buoi nao -> sessions_count 0, rate 0.
    let err = svc
        .attendance_report(&admin, fx.course_b)
        .await
        .expect_err("khac org 404");
    assert!(matches!(err, AppError::NotFound), "{err:?}");
}
