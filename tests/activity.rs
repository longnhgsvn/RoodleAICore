// Test tich hop activity registry + CRUD page/url/folder/book
// (roadmap `activity-registry`, P3 order 30, deliverable `tests/activity.rs`).
//
// Chay:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-course --test activity \
//     -- --nocapture --test-threads=1
//
// Kiem chung:
// - CRUD (create/get/list/update/move/delete mem) cho ca 4 loai page/url/
//   folder/book; du lieu loai rieng nam o bang con tuong ung, khong EAV.
// - Validate du lieu: url sai, page rong, book khong chuong, lech kind,
//   kind chua dang ky handler.
// - RBAC content.read/content.manage, org isolation 404, optimistic lock 409.
// - Dang ky handler compile-time cho kind moi khong sua match core.

use std::sync::Arc;

use roodle_core::{
    ActivityId, ActivityStatus, AppError, CourseId, DomainError, OrgId, RequestContext, UserId,
};
use roodle_course::{
    ActivityContent, ActivityContentInput, ActivityKind, ActivityKindHandler, ActivityListFilter,
    ActivityRegistry, ActivityService, BookChapterInput, BookContentInput, BookNumbering,
    CompletionMode, CreateActivityInput, DisplayMode, FolderContentInput, HandlerFuture,
    MoveActivityInput, PageContentInput, PageFormat, SectionRef, UpdateActivityInput,
    UrlContentInput, ValidatedContent,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgConnection, PgPool};

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "activity: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("activity: using database={db_name}");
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
    student_a: UserId,
    course_a: CourseId,
    course_b: CourseId,
    section_a1: SectionRef,
    section_a2: SectionRef,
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

async fn make_course(pool: &PgPool, org: OrgId, slug: &str, code: &str) -> CourseId {
    let cat_id: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, $2, $3) returning id",
    )
    .bind(org.get())
    .bind(format!("Cat {slug}"))
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert category");
    let course_id: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, $3, $4, 'draft') returning id",
    )
    .bind(org.get())
    .bind(cat_id)
    .bind(code)
    .bind(format!("Khoa {code}"))
    .fetch_one(pool)
    .await
    .expect("insert course");
    CourseId::new(course_id)
}

async fn make_section(pool: &PgPool, org: OrgId, course: CourseId, title: &str, pos: i32) -> SectionRef {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_course_section (org_id, course_id, title, \"position\") \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org.get())
    .bind(course.get())
    .bind(title)
    .bind(pos)
    .fetch_one(pool)
    .await
    .expect("insert section");
    SectionRef::new(id)
}

async fn seed_fixture(pool: &PgPool) -> Fixture {
    let org_a = make_org(pool, "org-a").await;
    let org_b = make_org(pool, "org-b").await;
    let admin_role_a = make_role(
        pool,
        org_a,
        "manager",
        &["content.read", "content.manage", "course.read"],
    )
    .await;
    let admin_role_b = make_role(
        pool,
        org_b,
        "manager",
        &["content.read", "content.manage", "course.read"],
    )
    .await;
    let student_role = make_role(pool, org_a, "student", &["content.read"]).await;
    let admin_a = make_user(pool, org_a, "admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "student_a", student_role).await;
    let course_a = make_course(pool, org_a, "cat-a", "ACT101").await;
    let course_b = make_course(pool, org_b, "cat-b", "ACT101").await;
    let section_a1 = make_section(pool, org_a, course_a, "Tuan 1", 0).await;
    let section_a2 = make_section(pool, org_a, course_a, "Tuan 2", 1).await;
    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        course_a,
        course_b,
        section_a1,
        section_a2,
    }
}

fn ctx(org: OrgId, user: UserId) -> RequestContext {
    RequestContext::for_actor(org, user)
}

fn page_input(title: &str) -> CreateActivityInput {
    CreateActivityInput {
        section_id: None,
        kind: ActivityKind::page(),
        title: title.to_string(),
        visible: None,
        position: None,
        completion_mode: CompletionMode::Automatic,
        availability: serde_json::json!({}),
        content: ActivityContentInput::Page(PageContentInput {
            content: "<p>Noi dung trang</p>".to_string(),
            format: PageFormat::Html,
            display: DisplayMode::Open,
        }),
    }
}

fn url_input(title: &str) -> CreateActivityInput {
    CreateActivityInput {
        section_id: None,
        kind: ActivityKind::url(),
        title: title.to_string(),
        visible: Some(true),
        position: None,
        completion_mode: CompletionMode::Manual,
        availability: serde_json::json!({}),
        content: ActivityContentInput::Url(UrlContentInput {
            url: "https://example.test/tai-lieu".to_string(),
            display: DisplayMode::Popup,
        }),
    }
}

fn folder_input(title: &str) -> CreateActivityInput {
    CreateActivityInput {
        section_id: None,
        kind: ActivityKind::folder(),
        title: title.to_string(),
        visible: None,
        position: None,
        completion_mode: CompletionMode::None,
        availability: serde_json::json!({"date_from": "2026-01-01"}),
        content: ActivityContentInput::Folder(FolderContentInput {
            intro: Some("  Thu muc hoc lieu  ".to_string()),
            show_expanded: true,
        }),
    }
}

fn book_input(title: &str) -> CreateActivityInput {
    CreateActivityInput {
        section_id: None,
        kind: ActivityKind::book(),
        title: title.to_string(),
        visible: None,
        position: None,
        completion_mode: CompletionMode::Automatic,
        availability: serde_json::json!({}),
        content: ActivityContentInput::Book(BookContentInput {
            intro: Some("Sach nhap mon".to_string()),
            numbering: BookNumbering::Numbers,
            custom_titles: true,
            chapters: vec![
                BookChapterInput {
                    title: "Chuong 1".to_string(),
                    content: "Noi dung chuong 1".to_string(),
                },
                BookChapterInput {
                    title: "Chuong 2".to_string(),
                    content: "Noi dung chuong 2".to_string(),
                },
            ],
        }),
    }
}

async fn count_rows(pool: &PgPool, table: &str, activity_id: ActivityId) -> i64 {
    let sql = format!("select count(*) from {table} where activity_id = $1");
    sqlx::query_scalar(&sql)
        .bind(activity_id.get())
        .fetch_one(pool)
        .await
        .expect("dem dong con")
}

#[tokio::test]
async fn activity_crud_page_url_folder_book_validation_permissions_and_no_eav() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed_fixture(&pool).await;
    let service = ActivityService::new(pool.clone());
    let admin = ctx(fx.org_a, fx.admin_a);
    let admin_b = ctx(fx.org_b, fx.admin_b);
    let student = ctx(fx.org_a, fx.student_a);
    let anon = RequestContext::anonymous(fx.org_a);

    // --- Tao du 4 loai: page, url, folder, book ---
    let page = service
        .create_activity(&admin, fx.course_a, page_input("Trang gioi thieu"))
        .await
        .expect("create page");
    assert_eq!(page.activity.kind.as_str(), "page");
    assert_eq!(page.activity.status, ActivityStatus::Draft);
    assert_eq!(page.activity.position, 0);
    assert_eq!(page.activity.version, 1);
    assert_eq!(page.activity.course_id, fx.course_a);
    match &page.content {
        ActivityContent::Page(record) => {
            assert_eq!(record.content, "<p>Noi dung trang</p>");
            assert_eq!(record.format, PageFormat::Html);
            assert_eq!(record.revision, 1);
        }
        other => panic!("page content phai la Page, nhan: {other:?}"),
    }
    assert_eq!(count_rows(&pool, "roodle_page", page.activity.id).await, 1);
    assert_eq!(count_rows(&pool, "roodle_url", page.activity.id).await, 0);

    let url = service
        .create_activity(&admin, fx.course_a, url_input("Tai lieu ngoai"))
        .await
        .expect("create url");
    assert_eq!(url.activity.position, 1);
    match &url.content {
        ActivityContent::Url(record) => {
            assert_eq!(record.url, "https://example.test/tai-lieu");
            assert_eq!(record.display, DisplayMode::Popup);
        }
        other => panic!("url content phai la Url, nhan: {other:?}"),
    }
    assert_eq!(count_rows(&pool, "roodle_url", url.activity.id).await, 1);

    let folder = service
        .create_activity(&admin, fx.course_a, folder_input("Thu muc tuan 1"))
        .await
        .expect("create folder");
    assert_eq!(folder.activity.position, 2);
    match &folder.content {
        ActivityContent::Folder(record) => {
            assert_eq!(record.intro.as_deref(), Some("Thu muc hoc lieu"));
            assert!(record.show_expanded);
        }
        other => panic!("folder content phai la Folder, nhan: {other:?}"),
    }
    assert_eq!(count_rows(&pool, "roodle_folder", folder.activity.id).await, 1);

    let book = service
        .create_activity(&admin, fx.course_a, book_input("Sach nhap mon"))
        .await
        .expect("create book");
    assert_eq!(book.activity.position, 3);
    match &book.content {
        ActivityContent::Book(record) => {
            assert_eq!(record.numbering, BookNumbering::Numbers);
            assert!(record.custom_titles);
            assert_eq!(record.chapters.len(), 2);
            assert_eq!(record.chapters[0].title, "Chuong 1");
            assert_eq!(record.chapters[1].position, 1);
        }
        other => panic!("book content phai la Book, nhan: {other:?}"),
    }
    assert_eq!(count_rows(&pool, "roodle_book", book.activity.id).await, 1);
    let chapter_rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_book_chapter where book_activity_id = $1",
    )
    .bind(book.activity.id.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(chapter_rows, 2);

    // --- Khong dung EAV: co bang con that, khong co bang field(name,value) ---
    let content_tables: Vec<String> = sqlx::query_scalar(
        "select tablename from pg_tables where schemaname='public' \
         and tablename in ('roodle_page','roodle_url','roodle_folder','roodle_book', \
                           'roodle_book_chapter') order by tablename",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        content_tables,
        vec![
            "roodle_book".to_string(),
            "roodle_book_chapter".to_string(),
            "roodle_folder".to_string(),
            "roodle_page".to_string(),
            "roodle_url".to_string(),
        ]
    );
    let eav_tables: i64 = sqlx::query_scalar(
        "select count(*) from pg_tables where schemaname='public' \
         and (tablename ilike '%activity_field%' or tablename ilike '%eav%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(eav_tables, 0, "khong duoc co bang EAV");

    // --- get + list cursor ---
    let got = service
        .get_activity(&admin, book.activity.id)
        .await
        .expect("get book");
    assert_eq!(got.activity.title, "Sach nhap mon");
    assert!(matches!(got.content, ActivityContent::Book(_)));
    let list = service
        .list_activities(
            &admin,
            fx.course_a,
            ActivityListFilter {
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("list page 1");
    assert_eq!(list.items.len(), 2);
    assert!(list.next_cursor.is_some());
    let list2 = service
        .list_activities(
            &admin,
            fx.course_a,
            ActivityListFilter {
                cursor: list.next_cursor,
                limit: Some(10),
                ..Default::default()
            },
        )
        .await
        .expect("list page 2");
    assert_eq!(list2.items.len(), 2);
    assert_eq!(list2.items[0].kind.as_str(), "folder");
    let only_url = service
        .list_activities(
            &admin,
            fx.course_a,
            ActivityListFilter {
                kind: Some(ActivityKind::url()),
                ..Default::default()
            },
        )
        .await
        .expect("list url filter");
    assert_eq!(only_url.items.len(), 1);

    // --- Validate du lieu ---
    let mut bad_url = url_input("URL hong");
    bad_url.content = ActivityContentInput::Url(UrlContentInput {
        url: "javascript:alert(1)".to_string(),
        display: DisplayMode::Open,
    });
    let err = service
        .create_activity(&admin, fx.course_a, bad_url)
        .await
        .expect_err("javascript url phai bi chan");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue { field: "url.url", .. })
    ));

    let mut bad_page = page_input("Trang rong");
    bad_page.content = ActivityContentInput::Page(PageContentInput {
        content: "   ".to_string(),
        format: PageFormat::Html,
        display: DisplayMode::Open,
    });
    let err = service
        .create_activity(&admin, fx.course_a, bad_page)
        .await
        .expect_err("page rong phai bi chan");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue {
            field: "page.content",
            ..
        })
    ));

    let mut bad_book = book_input("Sach rong");
    bad_book.content = ActivityContentInput::Book(BookContentInput {
        intro: None,
        numbering: BookNumbering::None,
        custom_titles: false,
        chapters: vec![],
    });
    let err = service
        .create_activity(&admin, fx.course_a, bad_book)
        .await
        .expect_err("book khong chuong phai bi chan");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue {
            field: "book.chapters",
            ..
        })
    ));

    let mut mismatch = page_input("Lech kind");
    mismatch.content = ActivityContentInput::Url(UrlContentInput {
        url: "https://example.test".to_string(),
        display: DisplayMode::Open,
    });
    let err = service
        .create_activity(&admin, fx.course_a, mismatch)
        .await
        .expect_err("content khac kind phai bi chan");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue {
            field: "content",
            ..
        })
    ));

    let mut unknown = url_input("Kind chua dang ky");
    unknown.kind = ActivityKind::parse("quiz").unwrap();
    unknown.content = ActivityContentInput::Custom {
        kind: "quiz".to_string(),
        data: serde_json::json!({}),
    };
    let err = service
        .create_activity(&admin, fx.course_a, unknown)
        .await
        .expect_err("kind chua dang ky handler phai bi chan");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue { field: "kind", .. })
    ));

    // --- Update co optimistic lock + cap nhat bang con ---
    let updated = service
        .update_activity(
            &admin,
            page.activity.id,
            1,
            UpdateActivityInput {
                title: Some("Trang da sua".to_string()),
                visible: Some(false),
                position: None,
                section_id: Some(Some(fx.section_a1)),
                completion_mode: Some(CompletionMode::Manual),
                availability: Some(serde_json::json!({"grade_min": 5})),
                content: Some(ActivityContentInput::Page(PageContentInput {
                    content: "Noi dung moi".to_string(),
                    format: PageFormat::Markdown,
                    display: DisplayMode::Embed,
                })),
            },
        )
        .await
        .expect("update page");
    assert_eq!(updated.activity.version, 2);
    assert_eq!(updated.activity.title, "Trang da sua");
    assert!(!updated.activity.visible);
    assert_eq!(updated.activity.section_id, Some(fx.section_a1));
    assert_eq!(updated.activity.completion_mode, CompletionMode::Manual);
    match updated.content {
        ActivityContent::Page(record) => {
            assert_eq!(record.content, "Noi dung moi");
            assert_eq!(record.format, PageFormat::Markdown);
            assert_eq!(record.display, DisplayMode::Embed);
            assert_eq!(record.revision, 2, "revision phai tang khi sua noi dung");
        }
        other => panic!("phai la Page, nhan: {other:?}"),
    }
    let stale = service
        .update_activity(
            &admin,
            page.activity.id,
            1,
            UpdateActivityInput {
                title: Some("Version cu".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("version cu phai 409");
    assert!(matches!(stale, AppError::Conflict { .. }));

    // Update book thay danh sach chuong
    let book_v2 = service
        .update_activity(
            &admin,
            book.activity.id,
            1,
            UpdateActivityInput {
                content: Some(ActivityContentInput::Book(BookContentInput {
                    intro: None,
                    numbering: BookNumbering::Bullets,
                    custom_titles: false,
                    chapters: vec![BookChapterInput {
                        title: "Chuong duy nhat".to_string(),
                        content: "Noi dung".to_string(),
                    }],
                })),
                ..Default::default()
            },
        )
        .await
        .expect("update book");
    match book_v2.content {
        ActivityContent::Book(record) => {
            assert_eq!(record.chapters.len(), 1);
            assert_eq!(record.chapters[0].title, "Chuong duy nhat");
            assert_eq!(record.numbering, BookNumbering::Bullets);
        }
        other => panic!("phai la Book, nhan: {other:?}"),
    }

    // --- Move sang section khac + vi tri ---
    let moved = service
        .move_activity(
            &admin,
            url.activity.id,
            1,
            MoveActivityInput {
                section_id: Some(fx.section_a2),
                position: Some(10),
            },
        )
        .await
        .expect("move url");
    assert_eq!(moved.section_id, Some(fx.section_a2));
    assert_eq!(moved.position, 10);
    assert_eq!(moved.version, 2);
    let stale_move = service
        .move_activity(
            &admin,
            url.activity.id,
            1,
            MoveActivityInput {
                section_id: None,
                position: None,
            },
        )
        .await
        .expect_err("move version cu 409");
    assert!(matches!(stale_move, AppError::Conflict { .. }));

    // --- Xoa mem folder ---
    let deleted = service
        .delete_activity(&admin, folder.activity.id, 1)
        .await
        .expect("delete folder");
    assert!(deleted.deleted_at.is_some());
    assert_eq!(deleted.version, 2);
    let gone = service
        .get_activity(&admin, folder.activity.id)
        .await
        .expect_err("da xoa mem -> 404");
    assert!(matches!(gone, AppError::NotFound));
    let remaining = service
        .list_activities(&admin, fx.course_a, ActivityListFilter::default())
        .await
        .expect("list sau xoa");
    assert_eq!(remaining.items.len(), 3);
    let child_kept = count_rows(&pool, "roodle_folder", folder.activity.id).await;
    assert_eq!(child_kept, 1, "xoa mem khong xoa cung dong con");

    // --- Phan quyen + org isolation ---
    let student_get = service
        .get_activity(&student, page.activity.id)
        .await
        .expect("student co content.read duoc doc");
    assert_eq!(student_get.activity.id, page.activity.id);
    let student_create = service
        .create_activity(&student, fx.course_a, page_input("Khong duoc phep"))
        .await
        .expect_err("student thieu content.manage");
    assert!(matches!(student_create, AppError::Forbidden { .. }));
    let anon_get = service
        .get_activity(&anon, page.activity.id)
        .await
        .expect_err("anon 401");
    assert!(matches!(
        anon_get,
        AppError::Domain(DomainError::Unauthenticated)
    ));
    let cross_org_get = service
        .get_activity(&admin_b, page.activity.id)
        .await
        .expect_err("org khac 404");
    assert!(matches!(cross_org_get, AppError::NotFound));
    let cross_org_create = service
        .create_activity(&admin_b, fx.course_a, page_input("Cross org"))
        .await
        .expect_err("org khac tao vao course A 404");
    assert!(matches!(cross_org_create, AppError::NotFound));
    // Section khac course -> 404
    let other_course = make_course(&pool, fx.org_a, "cat-a2", "ACT102").await;
    let section_other = make_section(&pool, fx.org_a, other_course, "Section khac", 0).await;
    let mut wrong_section = page_input("Sai section");
    wrong_section.section_id = Some(section_other);
    let err = service
        .create_activity(&admin, fx.course_a, wrong_section)
        .await
        .expect_err("section khac course phai 404");
    assert!(matches!(err, AppError::NotFound));

    // Course khong ton tai trong org -> 404
    let _ = fx.course_b; // course B chi de xac nhan fixture 2 org
    println!("activity: CRUD page/url/folder/book + validate + RBAC + org isolation OK");
    pool.close().await;
}

// --- Compile-time extension: handler kind moi khong sua match core ----------

struct ExternalHandler;

impl ActivityKindHandler for ExternalHandler {
    fn kind(&self) -> &'static str {
        "external_tool"
    }

    fn validate(&self, content: &ActivityContentInput) -> Result<ValidatedContent, DomainError> {
        match content {
            ActivityContentInput::Custom { kind, data } if kind == "external_tool" => {
                if data.get("resource_url").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
                    return Err(DomainError::invalid_value(
                        "external_tool.resource_url",
                        "không được rỗng",
                    ));
                }
                Ok(ValidatedContent::Custom {
                    kind: kind.clone(),
                    data: data.clone(),
                })
            }
            other => Err(DomainError::invalid_value("content", other.kind().to_owned())),
        }
    }

    fn insert<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _org_id: OrgId,
        _activity_id: ActivityId,
        _content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn update<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _org_id: OrgId,
        _activity_id: ActivityId,
        _content: &'a ValidatedContent,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn load<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _org_id: OrgId,
        activity_id: ActivityId,
    ) -> HandlerFuture<'a, ActivityContent> {
        Box::pin(async move {
            Ok(ActivityContent::Custom {
                kind: "external_tool".to_string(),
                data: serde_json::json!({"activity_id": activity_id.get()}),
            })
        })
    }
}

#[tokio::test]
async fn registered_extension_kind_works_without_core_match_changes() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed_fixture(&pool).await;
    let admin = ctx(fx.org_a, fx.admin_a);

    let mut registry = ActivityRegistry::with_builtins();
    registry.register(Arc::new(ExternalHandler));
    assert!(registry.supports("external_tool"));
    assert!(registry.supports("page"));
    let service = ActivityService::with_registry(pool.clone(), registry);

    let input = CreateActivityInput {
        section_id: None,
        kind: ActivityKind::parse("external_tool").unwrap(),
        title: "Cong cu ngoai".to_string(),
        visible: None,
        position: None,
        completion_mode: CompletionMode::None,
        availability: serde_json::json!({}),
        content: ActivityContentInput::Custom {
            kind: "external_tool".to_string(),
            data: serde_json::json!({"resource_url": "https://tool.example.test/x"}),
        },
    };
    let created = service
        .create_activity(&admin, fx.course_a, input.clone())
        .await
        .expect("create kind mo rong");
    assert_eq!(created.activity.kind.as_str(), "external_tool");
    assert!(matches!(created.content, ActivityContent::Custom { .. }));
    let loaded = service
        .get_activity(&admin, created.activity.id)
        .await
        .expect("get kind mo rong");
    match loaded.content {
        ActivityContent::Custom { kind, data } => {
            assert_eq!(kind, "external_tool");
            assert_eq!(data["activity_id"], created.activity.id.get());
        }
        other => panic!("phai la Custom, nhan: {other:?}"),
    }

    // Handler tu validate du lieu rieng
    let bad = CreateActivityInput {
        content: ActivityContentInput::Custom {
            kind: "external_tool".to_string(),
            data: serde_json::json!({"resource_url": ""}),
        },
        ..input
    };
    let err = service
        .create_activity(&admin, fx.course_a, bad)
        .await
        .expect_err("handler extension phai validate");
    assert!(matches!(
        err,
        AppError::Domain(DomainError::InvalidValue {
            field: "external_tool.resource_url",
            ..
        })
    ));
    println!("activity: compile-time extension kind OK (khong sua match core)");
    pool.close().await;
}
