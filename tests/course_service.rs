// Test tich hop service mien khoa hoc (roadmap `course-category-service-api`,
// P3 order 28, deliverable `tests/course_service.rs`).
//
// File nay la nguon chinh; crate `roodle-course` nhung qua
// `crates/roodle-course/tests/course_service.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-course --test course_service \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung: CRUD category/course/section, optimistic lock version (409 khi
// lech), transition publish/archive, validate ngay, position/visibility,
// cursor pagination, org isolation (404), phan quyen (401/403), outbox
// `course.created` ghi cung transaction.

use chrono::{TimeZone, Utc};
use roodle_core::{AppError, CategoryId, CourseId, CourseStatus, DomainError, OrgId, RequestContext, UserId};
use roodle_course::{
    CourseListFilter, CourseService, CreateCategoryInput, CreateCourseInput, CreateSectionInput,
    SectionId, UpdateCategoryInput, UpdateCourseInput, UpdateSectionInput,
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
                "course_service: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("course_service: using database={db_name}");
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
    student_a: UserId,
    admin_b: UserId,
}

/// Seed org + role (admin/student) + user + gan role site (khong qua API).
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
        "course.delete",
    ];
    let admin_a_role = make_role(pool, org_a, "admin", &admin_caps).await;
    let student_a_role = make_role(pool, org_a, "student", &["course.read"]).await;
    let admin_b_role = make_role(pool, org_b, "admin", &admin_caps).await;
    let admin_a = make_user(pool, org_a, "admin_a", admin_a_role).await;
    let student_a = make_user(pool, org_a, "student_a", student_a_role).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_b_role).await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        student_a,
        admin_b,
    }
}

fn ctx(org: OrgId, user: UserId) -> RequestContext {
    RequestContext::for_actor(org, user)
}

fn category_input(slug: &str) -> CreateCategoryInput {
    CreateCategoryInput {
        parent_id: None,
        name: format!("Danh mục {slug}"),
        slug: slug.to_string(),
        position: None,
        visible: None,
    }
}

fn course_input(category: CategoryId, code: &str) -> CreateCourseInput {
    CreateCourseInput {
        category_id: category,
        code: code.to_string(),
        title: format!("Khóa {code}"),
        summary: Some("tóm tắt".to_string()),
        start_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
        end_at: Some(Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()),
    }
}

#[test]
fn unit_types_are_exported() {
    // Giữ unit test thuan luon chay ke ca khi khong set DB.
    let id = SectionId::try_new(3).unwrap();
    assert_eq!(id.get(), 3);
    assert_eq!(CourseStatus::parse("published").unwrap(), CourseStatus::Published);
}

#[tokio::test]
async fn service_course_crud_optimistic_lock_and_sections() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed_fixture(&pool).await;
    let service = CourseService::new(pool.clone());
    let admin = ctx(fx.org_a, fx.admin_a);

    // --- Category CRUD ---
    let cat = service
        .create_category(&admin, category_input("khoa-hoc"))
        .await
        .expect("tao category");
    assert_eq!(cat.slug, "khoa-hoc");
    assert!(cat.visible);

    let updated_cat = service
        .update_category(
            &admin,
            cat.id,
            UpdateCategoryInput {
                name: Some("Khoa học CNTT".to_string()),
                position: Some(3),
                visible: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("sua category");
    assert_eq!(updated_cat.name, "Khoa học CNTT");
    assert_eq!(updated_cat.position, 3);
    assert!(!updated_cat.visible);

    // --- Course create + outbox ---
    let course = service
        .create_course(&admin, course_input(cat.id, "CS101"))
        .await
        .expect("tao course");
    assert_eq!(course.status, CourseStatus::Draft);
    assert_eq!(course.version, 1);
    assert_eq!(course.created_by, Some(fx.admin_a));

    let outbox_count: i64 = sqlx::query_scalar(
        "select count(*) from roodle_outbox where event_type = 'course.created' and aggregate_id = $1",
    )
    .bind(course.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(outbox_count, 1);

    // --- Update version 1 -> 2 ---
    let updated = service
        .update_course(
            &admin,
            course.id,
            1,
            UpdateCourseInput {
                title: Some("Nhập môn CNTT".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("sua course");
    assert_eq!(updated.title, "Nhập môn CNTT");
    assert_eq!(updated.version, 2);

    // --- Update with stale version 1 -> 409 Conflict, khong ghi gi ---
    let stale = service
        .update_course(
            &admin,
            course.id,
            1,
            UpdateCourseInput {
                title: Some("Không được ghi".to_string()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(stale, Err(AppError::Conflict { .. })),
        "phai 409 Conflict, nhan: {stale:?}"
    );
    let still = service.get_course(&admin, course.id).await.unwrap();
    assert_eq!(still.title, "Nhập môn CNTT");
    assert_eq!(still.version, 2);

    // --- Validate ngay: end_at <= start_at -> 422 ---
    let bad_dates = service
        .update_course(
            &admin,
            course.id,
            2,
            UpdateCourseInput {
                end_at: Some(Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap())),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(bad_dates, Err(AppError::Domain(DomainError::InvalidValue { field: "end_at", .. }))),
        "phai loi validate end_at, nhan: {bad_dates:?}"
    );

    // --- Publish với version lệch -> 409 ---
    let publish_stale = service.publish_course(&admin, course.id, 1).await;
    assert!(
        matches!(publish_stale, Err(AppError::Conflict { .. })),
        "publish version lech phai 409, nhan: {publish_stale:?}"
    );

    // --- Publish version 2 -> published, version 3 ---
    let published = service
        .publish_course(&admin, course.id, 2)
        .await
        .expect("publish");
    assert_eq!(published.status, CourseStatus::Published);
    assert_eq!(published.version, 3);

    // Publish lan nua (published -> published) -> 422 rule violation.
    let double_publish = service.publish_course(&admin, course.id, 3).await;
    assert!(
        matches!(
            double_publish,
            Err(AppError::Domain(DomainError::RuleViolation { .. }))
        ),
        "published -> published phai bi tu choi, nhan: {double_publish:?}"
    );

    // Sua course da publish van duoc, version 3 -> 4.
    let edited = service
        .update_course(
            &admin,
            course.id,
            3,
            UpdateCourseInput {
                summary: Some(Some("mô tả mới".to_string())),
                ..Default::default()
            },
        )
        .await
        .expect("sua course published");
    assert_eq!(edited.version, 4);
    assert_eq!(edited.summary.as_deref(), Some("mô tả mới"));

    // --- Section: position mac dinh, visibility, ngay ---
    let s1 = service
        .create_section(
            &admin,
            course.id,
            CreateSectionInput {
                title: "Tuần 1".to_string(),
                position: None,
                visible: None,
                start_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
                end_at: Some(Utc.with_ymd_and_hms(2026, 1, 8, 0, 0, 0).unwrap()),
            },
        )
        .await
        .expect("tao section 1");
    assert_eq!(s1.position, 0);
    assert!(s1.visible);

    let s2 = service
        .create_section(
            &admin,
            course.id,
            CreateSectionInput {
                title: "Tuần 2".to_string(),
                position: None,
                visible: Some(false),
                start_at: None,
                end_at: None,
            },
        )
        .await
        .expect("tao section 2");
    assert_eq!(s2.position, 1);
    assert!(!s2.visible);

    // Validate ngay section: end <= start -> 422.
    let bad_section = service
        .create_section(
            &admin,
            course.id,
            CreateSectionInput {
                title: "Sai ngày".to_string(),
                position: None,
                visible: None,
                start_at: Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
                end_at: Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
            },
        )
        .await;
    assert!(
        matches!(
            bad_section,
            Err(AppError::Domain(DomainError::InvalidValue { field: "end_at", .. }))
        ),
        "section ngay sai phai 422, nhan: {bad_section:?}"
    );

    // Doi position/visibility -> list sap theo (position, id).
    let moved = service
        .update_section(
            &admin,
            course.id,
            s2.id,
            UpdateSectionInput {
                position: Some(0),
                visible: Some(true),
                title: Some("Tuần 1 (mở đầu)".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("sua section");
    assert_eq!(moved.position, 0);
    assert!(moved.visible);

    let sections = service.list_sections(&admin, course.id).await.unwrap();
    assert_eq!(sections.len(), 2);
    // Cung position 0 -> sap theo id tang dan (s1 tao truoc).
    assert_eq!(sections[0].id, s1.id, "cung position thi id nho hon dung dau");
    assert_eq!(sections[1].id, s2.id);
    assert_eq!(sections[1].title, "Tuần 1 (mở đầu)");

    // --- Archive version 4 -> archived version 5 ---
    let archived = service
        .archive_course(&admin, course.id, 4)
        .await
        .expect("archive");
    assert_eq!(archived.status, CourseStatus::Archived);
    assert_eq!(archived.version, 5);

    // Course da archive khong sua duoc -> 422.
    let edit_archived = service
        .update_course(
            &admin,
            course.id,
            5,
            UpdateCourseInput {
                title: Some("X".to_string()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(
            edit_archived,
            Err(AppError::Domain(DomainError::RuleViolation { .. }))
        ),
        "sua course archived phai 422, nhan: {edit_archived:?}"
    );

    let add_section_archived = service
        .create_section(
            &admin,
            course.id,
            CreateSectionInput {
                title: "Không được thêm".to_string(),
                position: None,
                visible: None,
                start_at: None,
                end_at: None,
            },
        )
        .await;
    assert!(matches!(
        add_section_archived,
        Err(AppError::Domain(DomainError::RuleViolation { .. }))
    ));

    // --- Org isolation: admin org B khong thay course/category org A ---
    let admin_b = ctx(fx.org_b, fx.admin_b);
    let cross = service.get_course(&admin_b, course.id).await;
    assert!(
        matches!(cross, Err(AppError::NotFound)),
        "org khac phai 404, nhan: {cross:?}"
    );
    let cross_cat = service.get_category(&admin_b, cat.id).await;
    assert!(matches!(cross_cat, Err(AppError::NotFound)));

    // --- Phan quyen: student chi co course.read -> tao course 403 ---
    let student = ctx(fx.org_a, fx.student_a);
    let denied = service
        .create_course(&student, course_input(cat.id, "DENIED"))
        .await;
    assert!(
        matches!(denied, Err(AppError::Forbidden { .. })),
        "student phai 403, nhan: {denied:?}"
    );

    // An danh -> 401.
    let anon = RequestContext::anonymous(fx.org_a);
    let unauth = service.list_courses(&anon, CourseListFilter::default()).await;
    assert!(matches!(
        unauth,
        Err(AppError::Domain(DomainError::Unauthenticated))
    ));

    // --- Cursor pagination list_courses ---
    for code in ["CS201", "CS202", "CS203", "CS204"] {
        service
            .create_course(&admin, course_input(cat.id, code))
            .await
            .expect("tao course cho cursor");
    }

    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = service
            .list_courses(
                &admin,
                CourseListFilter {
                    category_id: None,
                    status: None,
                    cursor,
                    limit: Some(2),
                },
            )
            .await
            .expect("list page");
        assert_eq!(page.limit, 2);
        assert!(page.items.len() <= 2);
        for item in &page.items {
            seen.push(item.id.get());
        }
        pages += 1;
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(pages < 10, "vong lap cursor vo han");
    }
    // 5 course trong org A (CS101 + 4 moi), khong trung, tang dan.
    assert_eq!(seen.len(), 5, "phai thay du 5 course: {seen:?}");
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    assert_eq!(seen, sorted, "cursor phai tra id tang dan");
    assert_eq!(pages, 3, "limit=2 voi 5 dong => 3 trang");

    // Loc theo trang thai published (chi CS101 da archive, con lai draft).
    let drafts = service
        .list_courses(
            &admin,
            CourseListFilter {
                status: Some(CourseStatus::Draft),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(drafts.items.len(), 4);
    assert!(drafts.items.iter().all(|c| c.status == CourseStatus::Draft));

    // Loc theo category org khac: khong thay gi.
    let cross_list = service
        .list_courses(
            &admin_b,
            CourseListFilter::default(),
        )
        .await
        .unwrap();
    assert!(cross_list.items.is_empty());

    // Section cua course org khac -> 404.
    let cross_sections = service.list_sections(&admin_b, course.id).await;
    assert!(matches!(cross_sections, Err(AppError::NotFound)));

    // CourseId/SectionId types do compiler dam bao.
    let _: CourseId = course.id;
}
