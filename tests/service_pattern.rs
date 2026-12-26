// Test mẫu service/transaction/outbox của core LMS (roadmap step
// `service-layer-scaffold`, P2 order 24, deliverable `tests/service_pattern.rs`).
//
// File này là nguồn chính; crate `roodle-course` nhúng qua
// `crates/roodle-course/tests/service_pattern.rs` để cargo chạy:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-course --test service_pattern -- --nocapture --test-threads=1
// ```
//
// - Cần `ROODLE_DB_TEST_URL` trỏ DB test sạch; không set thì integration test
//   in `SKIP` và trả về (unit test thuần vẫn chạy).
// - Test reset `schema public` rồi chạy `roodle_db::migrations::run`.
// - Chỉ chấp nhận DB `roodle_test`, `roodle_test*` hoặc tên chứa `test`;
//   any database name that does not contain `test` is rejected.


use chrono::{TimeZone, Utc};
use roodle_core::{
    AppError, Capability, CategoryId, DomainError, OrgId, Permission, RequestContext,
    Scope, UserId,
};
use roodle_course::model::{validate_create_course, CreateCourseInput};
use roodle_course::service::{authorize_course_create, create_course, create_course_with_hook};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::path::PathBuf;

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "service_pattern: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
                 postgresql:///roodle_test?host=/var/run/postgresql hoac DB test trong CI)"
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
        "REFUSE: DB '{db_name}' khong nam trong allowlist test \
         (database name must contain 'test')"
    );

    println!("service_pattern: using database={db_name}");
    Some(pool)
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

// ---------------------------------------------------------------------------
// Unit test thuần (không cần DB)
// ---------------------------------------------------------------------------

#[test]
fn unit_validate_create_course_is_pure() {
    let input = CreateCourseInput {
        category_id: CategoryId::new(3),
        code: "MIT-101".to_string(),
        title: "  Core LMS  ".to_string(),
        summary: None,
        start_at: None,
        end_at: None,
    };
    let valid = validate_create_course(&input).expect("input hop le");
    assert_eq!(valid.code, "MIT-101");
    assert_eq!(valid.title, "Core LMS");
    assert_eq!(valid.status.as_str(), "draft");

    let mut bad = input.clone();
    bad.code = "bad code!".to_string();
    assert!(matches!(
        validate_create_course(&bad),
        Err(DomainError::InvalidValue { field: "code", .. })
    ));

    let mut bad_dates = input;
    let at = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();
    bad_dates.start_at = Some(at);
    bad_dates.end_at = Some(at);
    assert!(validate_create_course(&bad_dates).is_err());
}

#[test]
fn unit_authorize_course_create() {
    let ctx = RequestContext::new(
        uuid::Uuid::nil(),
        OrgId::new(1),
        Some(UserId::new(2)),
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
    );
    let allowed = [Permission::new(Capability::CourseCreate, Scope::Org)];
    assert!(authorize_course_create(&ctx, &allowed).is_ok());

    // Scope hẹp hơn (Own) không thỏa course.create@org.
    let too_narrow = [Permission::new(Capability::CourseCreate, Scope::Own)];
    assert!(matches!(
        authorize_course_create(&ctx, &too_narrow),
        Err(AppError::Forbidden { .. })
    ));

    // Thiếu hẳn quyền.
    let empty: [Permission; 0] = [];
    assert!(matches!(
        authorize_course_create(&ctx, &empty),
        Err(AppError::Forbidden { .. })
    ));

    // Ẩn danh -> 401.
    let anon = RequestContext::anonymous(OrgId::new(1));
    assert!(matches!(
        authorize_course_create(&anon, &allowed),
        Err(AppError::Domain(DomainError::Unauthenticated))
    ));
}

/// Quy định kiến trúc: service sở hữu transaction, repo không mở pool, không có
/// trait `Repository<T>`, model không kéo sqlx.
#[test]
fn source_follows_service_transaction_outbox_pattern() {
    let root = manifest_dir().join("src");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).expect("doc file src");
    let model = read("model.rs");
    let repo = read("repo.rs");
    let service = read("service.rs");
    let code_only = |source: &str| -> String {
        source
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    };

    assert!(
        !code_only(&model).contains("sqlx"),
        "model.rs phai la domain thuan, khong duoc dung sqlx"
    );
    assert!(
        !code_only(&repo).contains("PgPool"),
        "repo.rs khong duoc nhan/mo PgPool; chi nhan &mut PgConnection"
    );
    assert!(
        repo.contains("&mut PgConnection"),
        "repo.rs phai nhan &mut PgConnection"
    );
    assert!(
        service.contains("pool.begin()") && service.contains("tx.commit()"),
        "service.rs phai so huu transaction (pool.begin + tx.commit)"
    );
    assert!(
        service.contains("&mut *tx"),
        "service.rs phai truyen &mut *tx cho repo"
    );
    assert!(
        service.contains("enqueue_outbox"),
        "service.rs phai ghi outbox trong cung transaction"
    );

    // Khong duoc dinh nghia trait Repository<T> o bat ky file src nao.
    let mut hits = Vec::new();
    for entry in std::fs::read_dir(&root).expect("doc thu muc src") {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            for line in text.lines() {
                let code = line.split("//").next().unwrap_or("");
                if code.contains("trait Repository") {
                    hits.push(path.display().to_string());
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "khong duoc dinh nghia trait Repository<T>: {hits:?}"
    );
}

// ---------------------------------------------------------------------------
// Integration test service + transaction + outbox (cần Postgres lab sạch)
// ---------------------------------------------------------------------------

struct Seed {
    org_id: OrgId,
    user_id: UserId,
    category_id: CategoryId,
    other_org_id: OrgId,
    other_category_id: CategoryId,
}

async fn seed(pool: &PgPool) -> Seed {
    let org_id: i64 =
        sqlx::query_scalar("insert into roodle_org (slug, name) values ('lab', 'Lab') returning id")
            .fetch_one(pool)
            .await
            .expect("insert roodle_org");
    let user_id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, display_name) \
         values ($1, 'tester', 'tester@example.test', 'Tester') returning id",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .expect("insert roodle_user");
    let category_id: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, 'Root', 'root') returning id",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .expect("insert roodle_category");

    let other_org_id: i64 = sqlx::query_scalar(
        "insert into roodle_org (slug, name) values ('other', 'Other Org') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert roodle_org other");
    let other_category_id: i64 = sqlx::query_scalar(
        "insert into roodle_category (org_id, name, slug) values ($1, 'Root', 'root') returning id",
    )
    .bind(other_org_id)
    .fetch_one(pool)
    .await
    .expect("insert roodle_category other");

    Seed {
        org_id: OrgId::new(org_id),
        user_id: UserId::new(user_id),
        category_id: CategoryId::new(category_id),
        other_org_id: OrgId::new(other_org_id),
        other_category_id: CategoryId::new(other_category_id),
    }
}

fn ctx(seed: &Seed) -> RequestContext {
    RequestContext::new(
        uuid::Uuid::new_v4(),
        seed.org_id,
        Some(seed.user_id),
        Utc.with_ymd_and_hms(2026, 12, 26, 1, 2, 3).unwrap(),
    )
}

fn input(seed: &Seed, code: &str) -> CreateCourseInput {
    CreateCourseInput {
        category_id: seed.category_id,
        code: code.to_string(),
        title: "Khóa học mẫu".to_string(),
        summary: Some("Mô tả".to_string()),
        start_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
        end_at: Some(Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()),
    }
}

async fn count_courses(pool: &PgPool, code: &str) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_course where code = $1")
        .bind(code)
        .fetch_one(pool)
        .await
        .expect("count roodle_course")
}

async fn count_outbox(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from roodle_outbox")
        .fetch_one(pool)
        .await
        .expect("count roodle_outbox")
}

#[tokio::test]
async fn service_create_course_commit_and_rollback_with_outbox() {
    let Some(pool) = connect_test_db().await else {
        return;
    };

    // Fresh schema (0001 + 0002) trên DB test sạch.
    sqlx::raw_sql("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .expect("reset schema public");
    roodle_db::migrations::run(&pool)
        .await
        .expect("chay migration core");

    let seed = seed(&pool).await;
    let context = ctx(&seed);
    let perms = [Permission::new(Capability::CourseCreate, Scope::Org)];

    // --- 1. Happy path: course + outbox cùng transaction -------------------
    let course_id = create_course(&pool, &context, &perms, input(&seed, "MIT101"))
        .await
        .expect("create_course phai thanh cong");
    assert!(course_id.get() > 0);
    assert_eq!(count_courses(&pool, "MIT101").await, 1);
    assert_eq!(count_outbox(&pool).await, 1);

    let row = sqlx::query(
        "select org_id, category_id, title, summary, status, created_by, updated_by, version \
         from roodle_course where id = $1",
    )
    .bind(course_id.get())
    .fetch_one(&pool)
    .await
    .expect("doc course vua tao");
    assert_eq!(row.get::<i64, _>("org_id"), seed.org_id.get());
    assert_eq!(row.get::<i64, _>("category_id"), seed.category_id.get());
    assert_eq!(row.get::<String, _>("title"), "Khóa học mẫu");
    assert_eq!(row.get::<String, _>("status"), "draft");
    assert_eq!(row.get::<i64, _>("created_by"), seed.user_id.get());
    assert_eq!(row.get::<i64, _>("updated_by"), seed.user_id.get());
    assert_eq!(row.get::<i32, _>("version"), 1);

    let outbox = sqlx::query(
        "select org_id, event_id, event_type, aggregate_type, aggregate_id, payload, \
                occurred_at, processed_at, attempts \
         from roodle_outbox where aggregate_id = $1 and aggregate_type = 'course'",
    )
    .bind(course_id.get())
    .fetch_one(&pool)
    .await
    .expect("doc outbox course.created");
    assert_eq!(outbox.get::<i64, _>("org_id"), seed.org_id.get());
    assert_eq!(outbox.get::<String, _>("event_type"), "course.created");
    assert_eq!(outbox.get::<String, _>("aggregate_type"), "course");
    assert_eq!(outbox.get::<i64, _>("aggregate_id"), course_id.get());
    assert_eq!(outbox.get::<i32, _>("attempts"), 0);
    assert!(outbox.get::<Option<chrono::DateTime<Utc>>, _>("processed_at").is_none());
    let payload: serde_json::Value = outbox.get("payload");
    assert_eq!(payload["course_id"], course_id.get());
    assert_eq!(payload["org_id"], seed.org_id.get());
    assert_eq!(payload["code"], "MIT101");
    assert_eq!(payload["title"], "Khóa học mẫu");
    assert_eq!(
        outbox.get::<chrono::DateTime<Utc>, _>("occurred_at"),
        context.now
    );
    println!("service_pattern: happy path ok course_id={} outbox=1", course_id.get());

    // --- 2. Authorize: thiếu quyền / ẩn danh không ghi gì ------------------
    let err = create_course(&pool, &context, &[], input(&seed, "NOPERM"))
        .await
        .expect_err("thieu quyen phai bi tu choi");
    assert!(matches!(err, AppError::Forbidden { .. }), "gap: {err:?}");
    assert_eq!(count_courses(&pool, "NOPERM").await, 0);
    assert_eq!(count_outbox(&pool).await, 1);

    let anon = RequestContext::anonymous(seed.org_id);
    let err = create_course(&pool, &anon, &perms, input(&seed, "ANON"))
        .await
        .expect_err("an danh phai bi tu choi");
    assert!(
        matches!(err, AppError::Domain(DomainError::Unauthenticated)),
        "gap: {err:?}"
    );
    assert_eq!(count_courses(&pool, "ANON").await, 0);
    assert_eq!(count_outbox(&pool).await, 1);

    // --- 3. Validate: mã trùng -> Conflict, rollback không để lại outbox ---
    let err = create_course(&pool, &context, &perms, input(&seed, "MIT101"))
        .await
        .expect_err("ma trung phai Conflict");
    assert!(matches!(err, AppError::Conflict { .. }), "gap: {err:?}");
    assert_eq!(count_courses(&pool, "MIT101").await, 1);
    assert_eq!(count_outbox(&pool).await, 1);

    // Input sai validate thuần -> 422, không chạm DB.
    let mut bad_input = input(&seed, "BAD CODE");
    bad_input.code = "BAD CODE".to_string();
    let err = create_course(&pool, &context, &perms, bad_input)
        .await
        .expect_err("code sai phai 422");
    assert!(
        matches!(err, AppError::Domain(DomainError::InvalidValue { field: "code", .. })),
        "gap: {err:?}"
    );
    assert_eq!(count_outbox(&pool).await, 1);

    // --- 4. Cross-org: category của org khác bị FK chặn --------------------
    let mut cross = input(&seed, "CROSSORG");
    cross.category_id = seed.other_category_id;
    let err = create_course(&pool, &context, &perms, cross)
        .await
        .expect_err("category khac org phai bi FK chan");
    assert!(matches!(err, AppError::Unprocessable { .. }), "gap: {err:?}");
    assert_eq!(count_courses(&pool, "CROSSORG").await, 0);
    assert_eq!(count_outbox(&pool).await, 1);
    assert_ne!(seed.org_id, seed.other_org_id);

    // --- 5. Rollback giữa chừng: course + outbox đã ghi nhưng commit lỗi ----
    // Hook chạy SAU insert_course và enqueue_outbox, TRƯỚC commit, trả lỗi.
    // Transaction bị drop -> rollback cả course và outbox.
    let err = create_course_with_hook(
        &pool,
        &context,
        &perms,
        input(&seed, "ROLLBACK1"),
        |_course_id| async {
            Err::<(), AppError>(AppError::internal("failpoint giua transaction"))
        },
    )
    .await
    .expect_err("failpoint phai tra loi");
    assert!(matches!(err, AppError::Internal { .. }), "gap: {err:?}");
    assert_eq!(
        count_courses(&pool, "ROLLBACK1").await,
        0,
        "course phai rollback khi commit khong xay ra"
    );
    assert_eq!(
        count_outbox(&pool).await,
        1,
        "outbox phai rollback cung transaction (khong con event cua ROLLBACK1)"
    );

    // --- 6. Direct repo transaction check: repo không tự commit -------------
    let mut tx = pool.begin().await.expect("begin tx");
    let valid = validate_create_course(&input(&seed, "ROLLBACK2")).unwrap();
    let id = roodle_course::repo::insert_course(
        &mut tx,
        seed.org_id,
        seed.user_id,
        &valid,
    )
    .await
    .expect("insert_course trong tx");
    assert_eq!(count_courses(&pool, "ROLLBACK2").await, 0, "tx chưa commit thì ngoài tx chưa thấy (READ COMMITTED)");
    let event = roodle_course::model::CourseCreatedEvent::new(
        seed.org_id,
        id,
        context.now,
        valid.code.clone(),
        valid.title.clone(),
    );
    roodle_course::repo::enqueue_outbox(&mut tx, &event)
        .await
        .expect("enqueue_outbox trong tx");
    // Rollback tường minh (tương đương drop tx khi service gặp lỗi).
    tx.rollback().await.expect("rollback tx");
    assert_eq!(count_courses(&pool, "ROLLBACK2").await, 0);
    assert_eq!(count_outbox(&pool).await, 1);

    // --- 7. Dữ liệu cuối: đúng 1 course + 1 outbox từ happy path ------------
    let courses: i64 = sqlx::query_scalar("select count(*) from roodle_course")
        .fetch_one(&pool)
        .await
        .unwrap();
    let outbox_count = count_outbox(&pool).await;
    assert_eq!(courses, 1);
    assert_eq!(outbox_count, 1);
    println!(
        "service_pattern: ok rollback_course=0 rollback_outbox=1 final_courses={courses} \
         final_outbox={outbox_count} db_isolation=ok"
    );
    pool.close().await;
}
