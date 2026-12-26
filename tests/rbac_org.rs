// Test RBAC, capability scope và org isolation của core LMS (roadmap
// `rbac-org`, P2 order 26, deliverable `tests/rbac_org.rs`).
//
// File này là nguồn chính; crate `roodle-identity` nhúng qua
// `crates/roodle-identity/tests/rbac_org.rs` để cargo chạy:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-identity --test rbac_org -- --nocapture --test-threads=1
// ```
//
// - Cần `ROODLE_DB_TEST_URL` trỏ DB test sạch; không set thì integration test
//   in `SKIP` và trả về (unit test + guard kiến trúc vẫn chạy).
// - Test reset `schema public` rồi chạy `roodle_db::migrations::run`.
// - Chỉ chấp nhận DB `roodle_test`, `roodle_test*` hoặc tên chứa `test`;
//   any database name that does not contain `test` is rejected.
//
// Kiểm chứng:
// - Permission matrix: admin/teacher/student/guest × capability × scope
//   site/category/course/activity, grant hết hạn bị từ chối.
// - Cross-tenant: org A không đọc/ghi được org B; đích org khác trả 404,
//   thiếu quyền trong org trả 403, ẩn danh trả 401; không lộ dữ liệu org khác.
// - Guard kiến trúc: mọi câu SQL tenant trong `rbac.rs` lọc `org_id`; không
//   `is_admin` bool trong service core; không biến session toàn cục trên pool.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use roodle_core::{
    ActivityId, AppError, Capability, CategoryId, CourseId, FixedClock, OrgId, RequestContext,
    UserId,
};
use roodle_db::migrations;
use roodle_identity::rbac::{
    default_capabilities, AssignRoleInput, RbacService, RoleArchetype, ScopeRef, ScopeType,
    Target, DEFAULT_ROLES,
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
                "rbac_org: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
        "REFUSE: DB '{db_name}' khong nam trong allowlist test \
         (database name must contain 'test')"
    );

    println!("rbac_org: using database={db_name}");
    Some(pool)
}

/// Reset schema public rồi chạy runner migration core (0001 + 0002).
async fn fresh_schema(pool: &PgPool) {
    sqlx::query("drop schema if exists public cascade")
        .execute(pool)
        .await
        .expect("drop schema public");
    sqlx::query("create schema public")
        .execute(pool)
        .await
        .expect("create schema public");
    migrations::run(pool)
        .await
        .expect("chay migration core that bai");
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 26, 3, 0, 0).unwrap()
}

fn ctx_for(org: i64, user: i64, now: DateTime<Utc>) -> RequestContext {
    RequestContext::new(
        uuid::Uuid::nil(),
        OrgId::new(org),
        Some(UserId::new(user)),
        now,
    )
}

async fn create_org(pool: &PgPool, slug: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_org (slug, name) values ($1, $2) returning id",
    )
    .bind(slug)
    .bind(format!("Org {slug}"))
    .fetch_one(pool)
    .await
    .expect("insert org")
}

async fn create_user(pool: &PgPool, org_id: i64, username: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org_id)
    .bind(username)
    .bind(format!("{username}@example.test"))
    .bind(format!("User {username}"))
    .fetch_one(pool)
    .await
    .expect("insert user")
}

async fn create_category(pool: &PgPool, org_id: i64, slug: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, $2, $3) returning id",
    )
    .bind(org_id)
    .bind(format!("Cat {slug}"))
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert category")
}

async fn create_course(pool: &PgPool, org_id: i64, category_id: i64, code: &str) -> i64 {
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
    .expect("insert course")
}

async fn create_activity(pool: &PgPool, org_id: i64, course_id: i64, title: &str) -> i64 {
    sqlx::query_scalar(
        "insert into roodle_activity (org_id, course_id, kind, title) \
         values ($1, $2, 'page', $3) returning id",
    )
    .bind(org_id)
    .bind(course_id)
    .bind(title)
    .fetch_one(pool)
    .await
    .expect("insert activity")
}

async fn role_id_by_shortname(pool: &PgPool, org_id: i64, shortname: &str) -> i64 {
    sqlx::query_scalar(
        "select id from roodle_role where org_id = $1 and shortname = $2",
    )
    .bind(org_id)
    .bind(shortname)
    .fetch_one(pool)
    .await
    .expect("role by shortname")
}

fn assert_status(result: Result<impl std::fmt::Debug, AppError>, expected: u16, context: &str) {
    match result {
        Ok(value) => panic!("{context}: mong doi HTTP {expected} nhung thanh cong: {value:?}"),
        Err(error) => assert_eq!(
            error.http_status(),
            expected,
            "{context}: HTTP {} ({error:?}) khac mong doi {expected}",
            error.http_status()
        ),
    }
}

// ---------------------------------------------------------------------------
// Unit test thuần (không cần DB)
// ---------------------------------------------------------------------------

#[test]
fn unit_default_roles_and_capabilities() {
    let names: Vec<&str> = DEFAULT_ROLES.iter().map(|r| r.shortname).collect();
    assert_eq!(names, vec!["admin", "teacher", "student", "guest"]);

    let admin = default_capabilities(RoleArchetype::Admin);
    for capability in Capability::ALL {
        assert!(admin.contains(capability), "admin thieu {capability}");
    }
    assert!(default_capabilities(RoleArchetype::Teacher).contains(&Capability::GradeManage));
    assert!(!default_capabilities(RoleArchetype::Teacher).contains(&Capability::RoleManage));
    assert!(!default_capabilities(RoleArchetype::Student).contains(&Capability::GradeManage));
    assert_eq!(
        default_capabilities(RoleArchetype::Guest),
        &[Capability::CourseRead, Capability::ContentRead]
    );
}

#[test]
fn unit_scope_ref_shape() {
    assert!(ScopeRef::site().validate().is_ok());
    assert!(ScopeRef::category(CategoryId::new(1)).validate().is_ok());
    assert!(ScopeRef::course(CourseId::new(1)).validate().is_ok());
    assert!(ScopeRef::activity(ActivityId::new(1)).validate().is_ok());
    assert!(ScopeRef {
        scope_type: ScopeType::Site,
        scope_id: 5,
    }
    .validate()
    .is_err());
    assert!(ScopeRef {
        scope_type: ScopeType::Activity,
        scope_id: 0,
    }
    .validate()
    .is_err());
}

// ---------------------------------------------------------------------------
// Guard kiến trúc (không cần DB)
// ---------------------------------------------------------------------------

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    manifest_dir().join("../..")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("doc thu muc {dir:?}: {e}"));
    for entry in entries {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|v| v.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Trích các string literal trong một file Rust (đủ cho guard SQL/static).
fn string_literals(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '"' {
            let mut lit = String::new();
            let mut j = i + 1;
            while j < chars.len() {
                match chars[j] {
                    '\\' => {
                        if j + 1 < chars.len() {
                            lit.push(chars[j + 1]);
                            j += 2;
                        } else {
                            break;
                        }
                    }
                    '"' => break,
                    c => {
                        lit.push(c);
                        j += 1;
                    }
                }
            }
            out.push(lit);
            i = j + 1;
        } else {
            i += 1;
        }
    }
    out
}

#[test]
fn guard_rbac_sql_filters_org_id_and_no_session_vars() {
    let source = std::fs::read_to_string(manifest_dir().join("src/rbac.rs"))
        .expect("doc duoc crates/roodle-identity/src/rbac.rs");
    let mut sql_count = 0;
    for literal in string_literals(&source) {
        let trimmed = literal.trim_start().to_ascii_lowercase();
        if trimmed.starts_with("select ")
            || trimmed.starts_with("insert ")
            || trimmed.starts_with("update ")
            || trimmed.starts_with("delete ")
        {
            sql_count += 1;
            let lower = literal.to_ascii_lowercase();
            // Ngoai le duy nhat: tra chinh bang roodle_org theo PK `id`.
            let is_org_lookup = lower.contains("from roodle_org where id =");
            assert!(
                lower.contains("org_id") || is_org_lookup,
                "SQL tenant trong rbac.rs thieu org_id: {literal}"
            );
        }
    }
    assert!(
        sql_count >= 12,
        "chi thay {sql_count} cau SQL trong rbac.rs, co ve scanner sai"
    );
    // Bo dong comment (`//`) vi doc comment co the nhac ten khai niem cam.
    let code_only: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    for forbidden in ["set_config", "current_setting", "set local", "is_admin"] {
        assert!(
            !code_only.contains(forbidden),
            "rbac.rs khong duoc chua '{forbidden}'"
        );
    }
    println!("rbac_org: guard SQL org_id ok, sql_count={sql_count}");
}

#[test]
fn guard_no_is_admin_bool_in_core_service() {
    // Scan the core identity and database service crates.
    let crates = [
        "roodle-core",
        "roodle-identity",
        "roodle-course",
        "roodle-db",
        "roodle-route-identity",
    ];
    let mut scanned = 0;
    for name in crates {
        let src = repo_root().join("crates").join(name).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src, &mut files);
        assert!(!files.is_empty(), "khong tim thay file .rs trong {src:?}");
        for file in files {
            scanned += 1;
            let content = std::fs::read_to_string(&file).expect("doc file .rs");
            let code_only: String = content
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !code_only.contains("is_admin"),
                "service core con is_admin trong {:?}",
                file
            );
        }
    }
    println!("rbac_org: guard is_admin ok, scanned_files={scanned}");
}

// ---------------------------------------------------------------------------
// Integration test (cần ROODLE_DB_TEST_URL)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct Fixture {
    org_a: i64,
    org_b: i64,
    admin_a: i64,
    teacher_a: i64,
    student_a: i64,
    guest_a: i64,
    teacher_b: i64,
    cat_a1: i64,
    cat_a2: i64,
    course_a1: i64,
    course_a2: i64,
    act_a1: i64,
    act_a2: i64,
    cat_b: i64,
    course_b: i64,
    act_b: i64,
    admin_role_a: i64,
    teacher_role_a: i64,
    student_role_a: i64,
    guest_role_a: i64,
    admin_role_b: i64,
    teacher_role_b: i64,
}

async fn setup_fixture(pool: &PgPool) -> Fixture {
    let now = fixed_now();
    let rbac = RbacService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    let org_a = create_org(pool, "org-a").await;
    let org_b = create_org(pool, "org-b").await;

    let admin_a = create_user(pool, org_a, "admin_a").await;
    let teacher_a = create_user(pool, org_a, "teacher_a").await;
    let student_a = create_user(pool, org_a, "student_a").await;
    let guest_a = create_user(pool, org_a, "guest_a").await;
    let teacher_b = create_user(pool, org_b, "teacher_b").await;

    let cat_a1 = create_category(pool, org_a, "cat-a1").await;
    let cat_a2 = create_category(pool, org_a, "cat-a2").await;
    let course_a1 = create_course(pool, org_a, cat_a1, "A-101").await;
    let course_a2 = create_course(pool, org_a, cat_a2, "A-201").await;
    let act_a1 = create_activity(pool, org_a, course_a1, "Page A1").await;
    let act_a2 = create_activity(pool, org_a, course_a2, "Page A2").await;

    let cat_b = create_category(pool, org_b, "cat-b").await;
    let course_b = create_course(pool, org_b, cat_b, "B-101").await;
    let act_b = create_activity(pool, org_b, course_b, "Page B1").await;

    let seeded_a = rbac
        .seed_default_roles(OrgId::new(org_a))
        .await
        .expect("seed roles org A");
    let seeded_b = rbac
        .seed_default_roles(OrgId::new(org_b))
        .await
        .expect("seed roles org B");
    assert_eq!(seeded_a.len(), 4);
    assert_eq!(seeded_b.len(), 4);

    let admin_role_a = role_id_by_shortname(pool, org_a, "admin").await;
    let teacher_role_a = role_id_by_shortname(pool, org_a, "teacher").await;
    let student_role_a = role_id_by_shortname(pool, org_a, "student").await;
    let guest_role_a = role_id_by_shortname(pool, org_a, "guest").await;
    let admin_role_b = role_id_by_shortname(pool, org_b, "admin").await;
    let teacher_role_b = role_id_by_shortname(pool, org_b, "teacher").await;
    assert_ne!(admin_role_a, admin_role_b);

    let assign = |org: i64, user: i64, role: i64, scope: ScopeRef| {
        let rbac = rbac.clone();
        async move {
            rbac.assign_role(AssignRoleInput {
                org_id: OrgId::new(org),
                user_id: UserId::new(user),
                role_id: role,
                scope,
                granted_by: None,
                expires_at: None,
            })
            .await
            .expect("assign role");
        }
    };

    // admin_a: admin@site; teacher_a: teacher@course(course_a1);
    // student_a: student@course(course_a1); guest_a: guest@site;
    // teacher_b: teacher@site (org B).
    assign(org_a, admin_a, admin_role_a, ScopeRef::site()).await;
    assign(
        org_a,
        teacher_a,
        teacher_role_a,
        ScopeRef::course(CourseId::new(course_a1)),
    )
    .await;
    assign(
        org_a,
        student_a,
        student_role_a,
        ScopeRef::course(CourseId::new(course_a1)),
    )
    .await;
    assign(org_a, guest_a, guest_role_a, ScopeRef::site()).await;
    assign(org_b, teacher_b, teacher_role_b, ScopeRef::site()).await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        teacher_a,
        student_a,
        guest_a,
        teacher_b,
        cat_a1,
        cat_a2,
        course_a1,
        course_a2,
        act_a1,
        act_a2,
        cat_b,
        course_b,
        act_b,
        admin_role_a,
        teacher_role_a,
        student_role_a,
        guest_role_a,
        admin_role_b,
        teacher_role_b,
    }
}

#[tokio::test]
async fn rbac_permission_matrix() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let f = setup_fixture(&pool).await;
    let now = fixed_now();
    let rbac = RbacService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    let course1 = Target::Course(CourseId::new(f.course_a1));
    let course2 = Target::Course(CourseId::new(f.course_a2));
    let act1 = Target::Activity(ActivityId::new(f.act_a1));
    let act2 = Target::Activity(ActivityId::new(f.act_a2));
    let cat1 = Target::Category(CategoryId::new(f.cat_a1));

    // --- admin@site: toàn bộ capability ở mọi đích trong org ---
    let admin_ctx = ctx_for(f.org_a, f.admin_a, now);
    for capability in Capability::ALL {
        rbac.authorize(&admin_ctx, *capability, Target::Site)
            .await
            .unwrap_or_else(|e| panic!("admin thieu {capability}@site: {e:?}"));
        rbac.authorize(&admin_ctx, *capability, course2)
            .await
            .unwrap_or_else(|e| panic!("admin thieu {capability}@course: {e:?}"));
        rbac.authorize(&admin_ctx, *capability, act2)
            .await
            .unwrap_or_else(|e| panic!("admin thieu {capability}@activity: {e:?}"));
    }
    // admin@site không phải admin của org B: course B trả 404 (không lộ dữ liệu org B).
    assert_status(
        rbac.authorize(&admin_ctx, Capability::CourseRead, Target::Course(CourseId::new(f.course_b)))
            .await,
        404,
        "admin org A doc course org B",
    );

    // --- teacher@course(course_a1) ---
    let teacher_ctx = ctx_for(f.org_a, f.teacher_a, now);
    for allowed in [
        Capability::CourseRead,
        Capability::CourseUpdate,
        Capability::ContentManage,
        Capability::GradeManage,
        Capability::EnrollmentManage,
        Capability::ReportRead,
    ] {
        assert!(
            rbac.has_capability(&teacher_ctx, allowed, course1)
                .await
                .unwrap(),
            "teacher phai co {allowed}@course_a1"
        );
        assert!(
            rbac.has_capability(&teacher_ctx, allowed, act1)
                .await
                .unwrap(),
            "teacher phai co {allowed}@activity_a1"
        );
    }
    for forbidden in [
        Capability::OrgManage,
        Capability::UserManage,
        Capability::RoleManage,
        Capability::CourseCreate,
        Capability::CourseDelete,
        Capability::AuditRead,
        Capability::IntegrationManage,
    ] {
        assert!(
            !rbac.has_capability(&teacher_ctx, forbidden, Target::Site)
                .await
                .unwrap(),
            "teacher khong duoc co {forbidden}@site"
        );
    }
    // Scope course_a1 không áp sang course_a2 / activity course_a2.
    for capability in [
        Capability::GradeManage,
        Capability::ContentManage,
        Capability::CourseUpdate,
        Capability::CourseRead,
    ] {
        assert_status(
            rbac.authorize(&teacher_ctx, capability, course2).await,
            403,
            "teacher@course_a1 khong duoc vao course_a2",
        );
        assert_status(
            rbac.authorize(&teacher_ctx, capability, act2).await,
            403,
            "teacher@course_a1 khong duoc vao activity course_a2",
        );
    }
    // course_a1 nằm trong cat_a1: grant course a1 không cấp quyền ở category.
    assert_status(
        rbac.authorize(&teacher_ctx, Capability::CourseRead, cat1).await,
        403,
        "teacher@course khong duoc doc category",
    );

    // --- student@course(course_a1) ---
    let student_ctx = ctx_for(f.org_a, f.student_a, now);
    for allowed in [
        Capability::CourseRead,
        Capability::ContentRead,
        Capability::AssessmentRead,
        Capability::GradeRead,
        Capability::EnrollmentRead,
    ] {
        assert!(
            rbac.has_capability(&student_ctx, allowed, course1)
                .await
                .unwrap(),
            "student phai co {allowed}@course_a1"
        );
    }
    for forbidden in [
        Capability::ContentManage,
        Capability::AssessmentManage,
        Capability::GradeManage,
        Capability::EnrollmentManage,
        Capability::CourseUpdate,
        Capability::UserRead,
    ] {
        assert!(
            !rbac.has_capability(&student_ctx, forbidden, course1)
                .await
                .unwrap(),
            "student khong duoc co {forbidden}@course_a1"
        );
    }
    assert_status(
        rbac.authorize(&student_ctx, Capability::CourseRead, course2).await,
        403,
        "student@course_a1 khong duoc doc course_a2",
    );
    assert!(rbac
        .has_capability(&student_ctx, Capability::GradeRead, act1)
        .await
        .unwrap(),
        "student@course_a1 phai doc duoc diem o activity_a1"
    );

    // --- guest@site: chỉ đọc nội dung/course ---
    let guest_ctx = ctx_for(f.org_a, f.guest_a, now);
    assert!(rbac
        .has_capability(&guest_ctx, Capability::CourseRead, course2)
        .await
        .unwrap());
    assert!(rbac
        .has_capability(&guest_ctx, Capability::ContentRead, act2)
        .await
        .unwrap());
    for forbidden in [
        Capability::ContentManage,
        Capability::GradeRead,
        Capability::AssessmentRead,
        Capability::EnrollmentRead,
        Capability::UserRead,
    ] {
        assert!(
            !rbac.has_capability(&guest_ctx, forbidden, course2)
                .await
                .unwrap(),
            "guest khong duoc co {forbidden}"
        );
    }

    // --- ẩn danh: 401 ---
    let anon = RequestContext::anonymous(OrgId::new(f.org_a));
    assert_status(
        rbac.authorize(&anon, Capability::CourseRead, course1).await,
        401,
        "an danh khong duoc authorize",
    );

    // --- grant hết hạn bị loại ---
    let expired_user = create_user(&pool, f.org_a, "expired_teacher").await;
    sqlx::query(
        "insert into roodle_user_role \
           (org_id, user_id, role_id, scope_type, scope_id, granted_at, expires_at) \
         values ($1, $2, $3, 'site', 0, $4, $5)",
    )
    .bind(f.org_a)
    .bind(expired_user)
    .bind(f.teacher_role_a)
    .bind(now - Duration::hours(2))
    .bind(now - Duration::hours(1))
    .execute(&pool)
    .await
    .expect("insert expired grant");
    let expired_ctx = ctx_for(f.org_a, expired_user, now);
    assert_status(
        rbac.authorize(&expired_ctx, Capability::GradeManage, course1)
            .await,
        403,
        "grant het han phai bi tu choi",
    );
    let active_ctx = ctx_for(f.org_a, expired_user, now);
    let later_rbac = RbacService::with_clock(
        pool.clone(),
        Arc::new(FixedClock::new(now - Duration::minutes(90))),
    );
    assert!(
        later_rbac
            .authorize(&active_ctx, Capability::GradeManage, course1)
            .await
            .is_ok(),
        "grant con han phai duoc chap nhan"
    );

    println!("rbac_org: permission matrix PASS (admin/teacher/student/guest/anonymous/expiry)");
}

#[tokio::test]
async fn rbac_scope_hierarchy_category_and_activity() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let f = setup_fixture(&pool).await;
    let now = fixed_now();
    let rbac = RbacService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    // teacher_cat: teacher@category(cat_a1) -> bao course_a1 + act_a1, không bao cat_a2/course_a2/act_a2.
    let teacher_cat = create_user(&pool, f.org_a, "teacher_cat").await;
    rbac.assign_role(AssignRoleInput {
        org_id: OrgId::new(f.org_a),
        user_id: UserId::new(teacher_cat),
        role_id: f.teacher_role_a,
        scope: ScopeRef::category(CategoryId::new(f.cat_a1)),
        granted_by: Some(UserId::new(f.admin_a)),
        expires_at: None,
    })
    .await
    .expect("assign teacher@category");

    let ctx = ctx_for(f.org_a, teacher_cat, now);
    assert!(rbac
        .has_capability(&ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a1)))
        .await
        .unwrap());
    assert!(rbac
        .has_capability(&ctx, Capability::GradeManage, Target::Activity(ActivityId::new(f.act_a1)))
        .await
        .unwrap());
    assert!(!rbac
        .has_capability(&ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a2)))
        .await
        .unwrap());

    // teacher_act: teacher@activity(act_a1) -> chỉ act_a1, không course/course2/act2.
    let teacher_act = create_user(&pool, f.org_a, "teacher_act").await;
    rbac.assign_role(AssignRoleInput {
        org_id: OrgId::new(f.org_a),
        user_id: UserId::new(teacher_act),
        role_id: f.teacher_role_a,
        scope: ScopeRef::activity(ActivityId::new(f.act_a1)),
        granted_by: Some(UserId::new(f.admin_a)),
        expires_at: None,
    })
    .await
    .expect("assign teacher@activity");
    let act_ctx = ctx_for(f.org_a, teacher_act, now);
    assert!(rbac
        .has_capability(&act_ctx, Capability::GradeManage, Target::Activity(ActivityId::new(f.act_a1)))
        .await
        .unwrap());
    assert!(!rbac
        .has_capability(&act_ctx, Capability::GradeManage, Target::Activity(ActivityId::new(f.act_a2)))
        .await
        .unwrap());
    assert!(!rbac
        .has_capability(&act_ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a1)))
        .await
        .unwrap());

    // teacher_only_course: teacher@course_a2 không bao cat_a2.
    let teacher_c2 = create_user(&pool, f.org_a, "teacher_c2").await;
    rbac.assign_role(AssignRoleInput {
        org_id: OrgId::new(f.org_a),
        user_id: UserId::new(teacher_c2),
        role_id: f.teacher_role_a,
        scope: ScopeRef::course(CourseId::new(f.course_a2)),
        granted_by: None,
        expires_at: None,
    })
    .await
    .expect("assign teacher@course_a2");
    let c2_ctx = ctx_for(f.org_a, teacher_c2, now);
    assert!(!rbac
        .has_capability(&c2_ctx, Capability::CourseRead, Target::Category(CategoryId::new(f.cat_a2)))
        .await
        .unwrap());
    assert!(rbac
        .has_capability(&c2_ctx, Capability::CourseRead, Target::Course(CourseId::new(f.course_a2)))
        .await
        .unwrap());
    assert!(rbac
        .has_capability(&c2_ctx, Capability::CourseRead, Target::Activity(ActivityId::new(f.act_a2)))
        .await
        .unwrap());

    println!("rbac_org: scope hierarchy PASS (category/course/activity)");
}

#[tokio::test]
async fn rbac_cross_tenant_isolation() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let f = setup_fixture(&pool).await;
    let now = fixed_now();
    let rbac = RbacService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    let admin_a_ctx = ctx_for(f.org_a, f.admin_a, now);
    let admin_b_ctx = ctx_for(f.org_b, f.teacher_b, now);

    // 1) Đích của org B khi ctx là org A -> 404 (không lộ tồn tại/dữ liệu).
    assert_status(
        rbac.authorize(&admin_a_ctx, Capability::CourseRead, Target::Course(CourseId::new(f.course_b)))
            .await,
        404,
        "doc course org B tu org A",
    );
    assert_status(
        rbac.authorize(&admin_a_ctx, Capability::CourseRead, Target::Activity(ActivityId::new(f.act_b)))
            .await,
        404,
        "doc activity org B tu org A",
    );
    assert_status(
        rbac.authorize(&admin_a_ctx, Capability::CourseRead, Target::Category(CategoryId::new(f.cat_b)))
            .await,
        404,
        "doc category org B tu org A",
    );

    // 2) Org B vẫn hoạt động bình thường trong org B (không phải chặn tất cả).
    assert!(rbac
        .has_capability(&admin_b_ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_b)))
        .await
        .unwrap());
    assert_status(
        rbac.authorize(&admin_b_ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a1)))
            .await,
        404,
        "teacher org B khong duoc doc course org A",
    );

    // 3) Actor org A dùng ctx org B -> 403 (không có grant trong org B).
    let forged_ctx = ctx_for(f.org_b, f.admin_a, now);
    assert_status(
        rbac.authorize(&forged_ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_b)))
            .await,
        403,
        "actor org A dung ctx org B",
    );

    // 4) user_grants lọc org_id: không trả grant chéo org.
    let cross_a = rbac
        .user_grants(OrgId::new(f.org_b), UserId::new(f.admin_a), now)
        .await
        .expect("user_grants org B cho user org A");
    assert!(cross_a.is_empty(), "lo grant cheo org: {cross_a:?}");
    let cross_b = rbac
        .user_grants(OrgId::new(f.org_a), UserId::new(f.teacher_b), now)
        .await
        .expect("user_grants org A cho user org B");
    assert!(cross_b.is_empty(), "lo grant cheo org: {cross_b:?}");
    let own = rbac
        .user_grants(OrgId::new(f.org_a), UserId::new(f.admin_a), now)
        .await
        .expect("user_grants org A cho admin A");
    assert!(!own.is_empty());

    // 5) Gán role chéo org bị từ chối và không ghi dòng nào.
    let before_user_role: i64 = sqlx::query_scalar("select count(*) from roodle_user_role")
        .fetch_one(&pool)
        .await
        .unwrap();

    // 5a) Scope là course org B nhưng gán trong org A.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(f.student_a),
            role_id: f.student_role_a,
            scope: ScopeRef::course(CourseId::new(f.course_b)),
            granted_by: None,
            expires_at: None,
        })
        .await,
        404,
        "gan role scope course org B trong org A",
    );
    // 5b) Role của org B gán cho user org A.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(f.student_a),
            role_id: f.admin_role_b,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
        .await,
        404,
        "gan role org B trong org A",
    );
    // 5c) User org B gán role trong org A.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(f.teacher_b),
            role_id: f.admin_role_a,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
        .await,
        404,
        "gan role cho user org B trong org A",
    );
    // 5d) Activity của org B trong scope activity gán ở org A.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(f.student_a),
            role_id: f.student_role_a,
            scope: ScopeRef::activity(ActivityId::new(f.act_b)),
            granted_by: None,
            expires_at: None,
        })
        .await,
        404,
        "gan role scope activity org B trong org A",
    );

    let after_user_role: i64 = sqlx::query_scalar("select count(*) from roodle_user_role")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before_user_role, after_user_role,
        "gan role cheo org khong duoc ghi dong nao"
    );

    // 6) revoke_role lọc org_id: org B không thu được role của org A.
    let revoked = rbac
        .revoke_role(
            OrgId::new(f.org_b),
            UserId::new(f.admin_a),
            f.admin_role_a,
            ScopeRef::site(),
        )
        .await
        .expect("revoke cheo org");
    assert!(!revoked, "org B khong duoc thu role cua org A");
    let still_admin = rbac
        .authorize(&admin_a_ctx, Capability::RoleManage, Target::Site)
        .await;
    assert!(still_admin.is_ok(), "grant org A bi thu nham");

    println!("rbac_org: cross-tenant isolation PASS (404/403, khong lo du lieu org khac)");
}

#[tokio::test]
async fn rbac_seed_idempotent_assign_revoke_and_validation() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let f = setup_fixture(&pool).await;
    let now = fixed_now();
    let rbac = RbacService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));

    // Seed lại lần nữa: cùng id, không nhân đôi capability.
    let role_count_before: i64 = sqlx::query_scalar("select count(*) from roodle_role")
        .fetch_one(&pool)
        .await
        .unwrap();
    let cap_count_before: i64 = sqlx::query_scalar("select count(*) from roodle_role_capability")
        .fetch_one(&pool)
        .await
        .unwrap();
    let seeded = rbac
        .seed_default_roles(OrgId::new(f.org_a))
        .await
        .expect("seed lai");
    assert_eq!(seeded.len(), 4);
    assert_eq!(
        role_id_by_shortname(&pool, f.org_a, "admin").await,
        f.admin_role_a
    );
    let role_count_after: i64 = sqlx::query_scalar("select count(*) from roodle_role")
        .fetch_one(&pool)
        .await
        .unwrap();
    let cap_count_after: i64 = sqlx::query_scalar("select count(*) from roodle_role_capability")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(role_count_before, role_count_after, "seed nhân đôi role");
    assert_eq!(
        cap_count_before, cap_count_after,
        "seed nhân đôi capability"
    );
    let admin_seed = seeded.iter().find(|r| r.shortname == "admin").unwrap();
    assert_eq!(admin_seed.capability_count, Capability::ALL.len());
    assert!(seeded.iter().all(|r| r.capability_count > 0));

    // Seed org không tồn tại -> 404.
    let missing_org = rbac.seed_default_roles(OrgId::new(9_999_999)).await;
    assert_status(missing_org, 404, "seed org khong ton tai");

    // Gán rồi thu.
    let extra = create_user(&pool, f.org_a, "extra_teacher").await;
    rbac.assign_role(AssignRoleInput {
        org_id: OrgId::new(f.org_a),
        user_id: UserId::new(extra),
        role_id: f.teacher_role_a,
        scope: ScopeRef::category(CategoryId::new(f.cat_a1)),
        granted_by: Some(UserId::new(f.admin_a)),
        expires_at: None,
    })
    .await
    .expect("assign");
    let ctx = ctx_for(f.org_a, extra, now);
    assert!(rbac
        .authorize(&ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a1)))
        .await
        .is_ok());
    assert!(rbac
        .revoke_role(
            OrgId::new(f.org_a),
            UserId::new(extra),
            f.teacher_role_a,
            ScopeRef::category(CategoryId::new(f.cat_a1)),
        )
        .await
        .expect("revoke"));
    assert_status(
        rbac.authorize(&ctx, Capability::GradeManage, Target::Course(CourseId::new(f.course_a1)))
            .await,
        403,
        "sau khi thu role",
    );
    assert!(!rbac
        .revoke_role(
            OrgId::new(f.org_a),
            UserId::new(extra),
            f.teacher_role_a,
            ScopeRef::category(CategoryId::new(f.cat_a1)),
        )
        .await
        .expect("revoke lan 2"));

    // Gán lại cùng khóa cập nhật (idempotent, không lỗi PK).
    for _ in 0..2 {
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(extra),
            role_id: f.teacher_role_a,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
        .await
        .expect("assign lai");
    }

    // expires_at trong quá khứ -> 422.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(extra),
            role_id: f.teacher_role_a,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: Some(now - Duration::minutes(1)),
        })
        .await,
        422,
        "expires_at qua khu",
    );

    // Scope sai hình dạng -> 422.
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(extra),
            role_id: f.teacher_role_a,
            scope: ScopeRef {
                scope_type: ScopeType::Course,
                scope_id: 0,
            },
            granted_by: None,
            expires_at: None,
        })
        .await,
        422,
        "scope course id 0",
    );

    // User đã xóa mềm không được gán role -> 404.
    let removed = create_user(&pool, f.org_a, "removed_user").await;
    sqlx::query("update roodle_user set deleted_at = now() where org_id = $1 and id = $2")
        .bind(f.org_a)
        .bind(removed)
        .execute(&pool)
        .await
        .unwrap();
    assert_status(
        rbac.assign_role(AssignRoleInput {
            org_id: OrgId::new(f.org_a),
            user_id: UserId::new(removed),
            role_id: f.student_role_a,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
        .await,
        404,
        "gan role cho user da xoa",
    );

    // capabilities_of chỉ trả capability của org hiện tại.
    let caps = rbac
        .capabilities_of(OrgId::new(f.org_a), UserId::new(f.admin_a))
        .await
        .expect("capabilities_of");
    assert_eq!(caps.len(), Capability::ALL.len());
    let no_caps = rbac
        .capabilities_of(OrgId::new(f.org_b), UserId::new(f.admin_a))
        .await
        .expect("capabilities_of cheo org");
    assert!(no_caps.is_empty());

    println!("rbac_org: seed idempotent + assign/revoke + validation PASS");
}
