// Test tich hop miền content: doc/cap nhat page/url/folder/book tren bang con
// `roodle_page`, `roodle_url`, `roodle_folder`, `roodle_book` (+ chapter).
//
// Chay:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-content --test content \
//     -- --nocapture --test-threads=1

use roodle_content::{
    BookChapterInput, BookInput, BookNumbering, ContentPayload, ContentService, DisplayMode,
    FolderInput, PageFormat, PageInput, UpdateContentInput, UrlInput,
};
use roodle_core::{ActivityId, AppError, DomainError, OrgId, RequestContext, UserId};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

fn is_allowed_test_database(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "content: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql)"
            );
            return None;
        }
    };
    let pool = PgPoolOptions::new()
        .max_connections(4)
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
    println!("content: using database={db_name}");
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
    org: OrgId,
    manager: UserId,
    student: UserId,
    archived_manager: UserId,
    course_id: i64,
    archived_course_id: i64,
}

async fn seed(pool: &PgPool) -> Fixture {
    let org: OrgId = OrgId::new(
        sqlx::query_scalar(
            "insert into roodle_org (slug, name) values ('org-c','Org C') returning id",
        )
        .fetch_one(pool)
        .await
        .unwrap(),
    );
    let role_mgr: i64 = sqlx::query_scalar(
        "insert into roodle_role (org_id, shortname, name, archetype) \
         values ($1, 'manager', 'Manager', 'manager') returning id",
    )
    .bind(org.get())
    .fetch_one(pool)
    .await
    .unwrap();
    for cap in ["content.read", "content.manage"] {
        sqlx::query("insert into roodle_role_capability (role_id, capability) values ($1, $2)")
            .bind(role_mgr)
            .bind(cap)
            .execute(pool)
            .await
            .unwrap();
    }
    let role_student: i64 = sqlx::query_scalar(
        "insert into roodle_role (org_id, shortname, name, archetype) \
         values ($1, 'student', 'Student', 'student') returning id",
    )
    .bind(org.get())
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into roodle_role_capability (role_id, capability) values ($1, 'content.read')",
    )
    .bind(role_student)
    .execute(pool)
    .await
    .unwrap();

    async fn user(pool: &PgPool, org: OrgId, name: &str, role: i64) -> UserId {
        let id: i64 = sqlx::query_scalar(
            "insert into roodle_user (org_id, username, email, display_name) \
             values ($1, $2, $3, $2) returning id",
        )
        .bind(org.get())
        .bind(name)
        .bind(format!("{name}@lab.test"))
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into roodle_user_role (org_id, user_id, role_id, scope_type, scope_id) \
             values ($1, $2, $3, 'site', 0)",
        )
        .bind(org.get())
        .bind(id)
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
        UserId::new(id)
    }
    let manager = user(pool, org, "mgr", role_mgr).await;
    let archived_manager = user(pool, org, "mgr2", role_mgr).await;
    let student = user(pool, org, "stu", role_student).await;

    let cat: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1,'Cat','cat') returning id",
    )
    .bind(org.get())
    .fetch_one(pool)
    .await
    .unwrap();
    let course_id: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, 'C101', 'Course', 'draft') returning id",
    )
    .bind(org.get())
    .bind(cat)
    .fetch_one(pool)
    .await
    .unwrap();
    let archived_course_id: i64 = sqlx::query_scalar(
        "insert into roodle_course (org_id, category_id, code, title, status) \
         values ($1, $2, 'C102', 'Archived', 'archived') returning id",
    )
    .bind(org.get())
    .bind(cat)
    .fetch_one(pool)
    .await
    .unwrap();
    Fixture {
        org,
        manager,
        student,
        archived_manager,
        course_id,
        archived_course_id,
    }
}

async fn make_activity(
    pool: &PgPool,
    org: OrgId,
    course: i64,
    kind: &str,
    title: &str,
) -> ActivityId {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_activity (org_id, course_id, kind, title) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(org.get())
    .bind(course)
    .bind(kind)
    .bind(title)
    .fetch_one(pool)
    .await
    .unwrap();
    ActivityId::new(id)
}

#[tokio::test]
async fn content_service_reads_and_updates_child_tables_with_validation() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let fx = seed(&pool).await;
    let ctx = RequestContext::for_actor(fx.org, fx.manager);
    let student_ctx = RequestContext::for_actor(fx.org, fx.student);
    let archived_ctx = RequestContext::for_actor(fx.org, fx.archived_manager);
    let service = ContentService::new(pool.clone());

    // --- Seed activity + dong con cho ca 4 loai ---
    let page_id = make_activity(&pool, fx.org, fx.course_id, "page", "Page 1").await;
    sqlx::query(
        "insert into roodle_page (activity_id, org_id, content, format, display) \
         values ($1, $2, 'Noi dung', 'html', 'open')",
    )
    .bind(page_id.get())
    .bind(fx.org.get())
    .execute(&pool)
    .await
    .unwrap();
    let url_id = make_activity(&pool, fx.org, fx.course_id, "url", "Url 1").await;
    sqlx::query(
        "insert into roodle_url (activity_id, org_id, url, display) \
         values ($1, $2, 'https://example.test/a', 'open')",
    )
    .bind(url_id.get())
    .bind(fx.org.get())
    .execute(&pool)
    .await
    .unwrap();
    let folder_id = make_activity(&pool, fx.org, fx.course_id, "folder", "Folder 1").await;
    sqlx::query(
        "insert into roodle_folder (activity_id, org_id, intro, show_expanded) \
         values ($1, $2, 'mo ta', false)",
    )
    .bind(folder_id.get())
    .bind(fx.org.get())
    .execute(&pool)
    .await
    .unwrap();
    let book_id = make_activity(&pool, fx.org, fx.course_id, "book", "Book 1").await;
    sqlx::query(
        "insert into roodle_book (activity_id, org_id, intro, numbering) \
         values ($1, $2, 'sach', 'none')",
    )
    .bind(book_id.get())
    .bind(fx.org.get())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into roodle_book_chapter (org_id, book_activity_id, title, content, position) \
         values ($1, $2, 'C1', 'ND1', 0)",
    )
    .bind(fx.org.get())
    .bind(book_id.get())
    .execute(&pool)
    .await
    .unwrap();

    // --- Doc ca 4 loai ---
    match service.get_content(&ctx, page_id).await.unwrap() {
        ContentPayload::Page(record) => {
            assert_eq!(record.content, "Noi dung");
            assert_eq!(record.revision, 1);
        }
        other => panic!("phai Page: {other:?}"),
    }
    assert!(matches!(
        service.get_content(&ctx, url_id).await.unwrap(),
        ContentPayload::Url(_)
    ));
    match service.get_content(&ctx, folder_id).await.unwrap() {
        ContentPayload::Folder(record) => assert_eq!(record.intro.as_deref(), Some("mo ta")),
        other => panic!("phai Folder: {other:?}"),
    }
    match service.get_content(&ctx, book_id).await.unwrap() {
        ContentPayload::Book(record) => {
            assert_eq!(record.chapters.len(), 1);
            assert_eq!(record.chapters[0].title, "C1");
        }
        other => panic!("phai Book: {other:?}"),
    }

    // --- Cap nhat page: version bump, revision tang ---
    let updated = service
        .update_content(
            &ctx,
            page_id,
            1,
            UpdateContentInput::Page(PageInput {
                content: "  Noi dung moi  ".to_string(),
                format: PageFormat::Markdown,
                display: DisplayMode::Embed,
            }),
        )
        .await
        .expect("update page");
    match updated {
        ContentPayload::Page(record) => {
            assert_eq!(record.content, "Noi dung moi");
            assert_eq!(record.format, PageFormat::Markdown);
            assert_eq!(record.display, DisplayMode::Embed);
            assert_eq!(record.revision, 2);
        }
        other => panic!("phai Page: {other:?}"),
    }
    let version: i32 = sqlx::query_scalar("select version from roodle_activity where id = $1")
        .bind(page_id.get())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, 2);

    // version cu -> 409
    let stale = service
        .update_content(
            &ctx,
            page_id,
            1,
            UpdateContentInput::Page(PageInput {
                content: "cu".to_string(),
                format: PageFormat::Html,
                display: DisplayMode::Open,
            }),
        )
        .await
        .expect_err("version cu phai 409");
    assert!(matches!(stale, AppError::Conflict { .. }));

    // --- Cap nhat url/folder/book ---
    let url_updated = service
        .update_content(
            &ctx,
            url_id,
            1,
            UpdateContentInput::Url(UrlInput {
                url: "https://example.test/b".to_string(),
                display: DisplayMode::Popup,
            }),
        )
        .await
        .expect("update url");
    match url_updated {
        ContentPayload::Url(record) => {
            assert_eq!(record.url, "https://example.test/b");
            assert_eq!(record.display, DisplayMode::Popup);
        }
        other => panic!("phai Url: {other:?}"),
    }
    let folder_updated = service
        .update_content(
            &ctx,
            folder_id,
            1,
            UpdateContentInput::Folder(FolderInput {
                intro: Some("  ".to_string()),
                show_expanded: true,
            }),
        )
        .await
        .expect("update folder");
    match folder_updated {
        ContentPayload::Folder(record) => {
            assert_eq!(record.intro, None);
            assert!(record.show_expanded);
        }
        other => panic!("phai Folder: {other:?}"),
    }
    let book_updated = service
        .update_content(
            &ctx,
            book_id,
            1,
            UpdateContentInput::Book(BookInput {
                intro: Some("sach moi".to_string()),
                numbering: BookNumbering::Numbers,
                custom_titles: true,
                chapters: vec![
                    BookChapterInput {
                        title: "Chuong A".to_string(),
                        content: "ND A".to_string(),
                    },
                    BookChapterInput {
                        title: "Chuong B".to_string(),
                        content: "ND B".to_string(),
                    },
                ],
            }),
        )
        .await
        .expect("update book");
    match book_updated {
        ContentPayload::Book(record) => {
            assert_eq!(record.chapters.len(), 2);
            assert_eq!(record.chapters[1].title, "Chuong B");
            assert_eq!(record.chapters[1].position, 1);
            assert_eq!(record.numbering, BookNumbering::Numbers);
        }
        other => panic!("phai Book: {other:?}"),
    }
    let chapter_rows: i64 =
        sqlx::query_scalar("select count(*) from roodle_book_chapter where book_activity_id = $1")
            .bind(book_id.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(chapter_rows, 2);

    // --- Validate ---
    let bad_url = service
        .update_content(
            &ctx,
            url_id,
            2,
            UpdateContentInput::Url(UrlInput {
                url: "ftp://bad".to_string(),
                display: DisplayMode::Open,
            }),
        )
        .await
        .expect_err("url sai phai 422");
    assert!(matches!(
        bad_url,
        AppError::Domain(DomainError::InvalidValue {
            field: "url.url",
            ..
        })
    ));
    let mismatch = service
        .update_content(
            &ctx,
            page_id,
            2,
            UpdateContentInput::Url(UrlInput {
                url: "https://example.test".to_string(),
                display: DisplayMode::Open,
            }),
        )
        .await
        .expect_err("lech kind phai 422");
    assert!(matches!(
        mismatch,
        AppError::Domain(DomainError::InvalidValue {
            field: "content",
            ..
        })
    ));

    // --- Phan quyen ---
    let student_read = service
        .get_content(&student_ctx, page_id)
        .await
        .expect("student doc duoc");
    assert!(matches!(student_read, ContentPayload::Page(_)));
    let student_write = service
        .update_content(
            &student_ctx,
            page_id,
            2,
            UpdateContentInput::Page(PageInput {
                content: "khong duoc".to_string(),
                format: PageFormat::Html,
                display: DisplayMode::Open,
            }),
        )
        .await
        .expect_err("student khong co content.manage");
    assert!(matches!(student_write, AppError::Forbidden { .. }));

    // --- Course archived -> 422 ---
    let archived_activity = make_activity(
        &pool,
        fx.org,
        fx.archived_course_id,
        "page",
        "Page archived",
    )
    .await;
    sqlx::query(
        "insert into roodle_page (activity_id, org_id, content, format, display) \
         values ($1, $2, 'nd', 'html', 'open')",
    )
    .bind(archived_activity.get())
    .bind(fx.org.get())
    .execute(&pool)
    .await
    .unwrap();
    let archived_err = service
        .update_content(
            &archived_ctx,
            archived_activity,
            1,
            UpdateContentInput::Page(PageInput {
                content: "moi".to_string(),
                format: PageFormat::Html,
                display: DisplayMode::Open,
            }),
        )
        .await
        .expect_err("course archived phai 422");
    assert!(matches!(
        archived_err,
        AppError::Domain(DomainError::RuleViolation { .. })
    ));

    println!("content: get/update page/url/folder/book + validate + RBAC + archived OK");
    pool.close().await;
}
