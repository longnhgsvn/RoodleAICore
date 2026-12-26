// Test property va tich hop cho gradebook (roadmap `gradebook-domain`, P4 order 37,
// deliverable `tests/gradebook_prop.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/gradebook_prop.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test gradebook_prop \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Property test (proptest) cong thuc diem: diem trong [0, 100] (Sum: [0, tong
//   max]), lam tron 4 chu so, missing grade khong lam doi diem, scale
//   max_points khong lam doi phan tram, diem don dieu theo score, weighted_sum
//   nam trong [min, max] phan tram, diem khoa hoc trong [0, 100].
// - Weight khong hop le bi tu choi (am, qua NUMERIC(10,4), tong weight 0 voi
//   weighted_sum, weight am khi tao item qua service).
// - API gradebook tra dung du lieu cho teacher/student (teacher thay tat ca hoc
//   vien + item hidden; student chi thay minh, item hidden bi loc, diem tong hop
//   dung), sua grade item voi optimistic lock, nhap/sua diem co lich su.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use roodle_assessment::{
    calculate_course_grade, calculate_final_grade, final_grade_percent, round_grade,
    validate_category_weights, validate_grade_item, validate_weight_total, CategoryGradeInput,
    CreateGradeCategoryInput, CreateGradeItemInput, GradeAggregation, GradeScoreInput, GradeType,
    GradebookAudience, GradebookService, SetGradeInput, UpdateGradeItemInput,
};
use roodle_core::{
    AppError, CourseId, DomainError, FixedClock, OrgId, RequestContext, UserId,
};
use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

// ===========================================================================
// Proptest: cong thuc diem
// ===========================================================================

fn invalid_field(error: &DomainError, expected: &'static str) -> bool {
    matches!(error, DomainError::InvalidValue { field, .. } if *field == expected)
}

fn aggregation_strategy() -> impl Strategy<Value = GradeAggregation> {
    prop_oneof![
        Just(GradeAggregation::WeightedSum),
        Just(GradeAggregation::Natural),
        Just(GradeAggregation::Mean),
        Just(GradeAggregation::Max),
        Just(GradeAggregation::Min),
        Just(GradeAggregation::Sum),
    ]
}

/// Item ngau nhien: max_points 0.01..100, weight 0..10, score la phan tram
/// 0..100% cua max_points (hoac None = chua co diem).
fn item_strategy() -> impl Strategy<Value = GradeScoreInput> {
    (
        1i64..=10_000i64,
        0i64..=1_000i64,
        prop::option::of(0i64..=10_000i64),
    )
        .prop_map(|(max_cents, weight_cents, score_pct)| {
            let max_points = Decimal::new(max_cents, 2);
            let weight = Decimal::new(weight_cents, 2);
            let score = score_pct.map(|pct| {
                let ratio = Decimal::new(pct, 4); // 0..=1
                round_grade(max_points * ratio)
            });
            GradeScoreInput {
                grade_item_id: 1,
                max_points,
                weight,
                score,
            }
        })
}

fn items_strategy() -> impl Strategy<Value = Vec<GradeScoreInput>> {
    prop::collection::vec(item_strategy(), 0..=6)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        // File nay duoc include! tu crate khac nen proptest khong do duoc
        // duong dan lib.rs/main.rs; tat ghi file failure cho gon output.
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_final_score_in_range_and_rounded(
        items in items_strategy(),
        aggregation in aggregation_strategy(),
    ) {
        let result = calculate_final_grade(&items, aggregation).expect("du lieu hop le");
        prop_assert_eq!(result.graded_items + result.missing_items, items.len());
        prop_assert_eq!(result.final_score, round_grade(result.final_score));
        prop_assert!(result.final_score.scale() <= 4);
        prop_assert!(result.final_score >= Decimal::ZERO);
        if aggregation == GradeAggregation::Sum {
            prop_assert!(result.final_score <= result.total_max_points);
        } else {
            prop_assert!(result.final_score <= Decimal::from(100));
        }
        prop_assert!(final_grade_percent(&result) <= Decimal::from(100));
    }

    #[test]
    fn prop_missing_grade_does_not_change_final_score(
        items in items_strategy(),
        aggregation in aggregation_strategy(),
    ) {
        let base = calculate_final_grade(&items, aggregation).expect("hop le");
        for index in 0..items.len() {
            let mut modified = items.clone();
            modified[index].score = None;
            let with_missing = calculate_final_grade(&modified, aggregation).expect("hop le");
            // Bo item missing khoi danh sach cho ket qua giong het.
            let mut removed = items.clone();
            removed.remove(index);
            let without_item = calculate_final_grade(&removed, aggregation).expect("hop le");

            prop_assert_eq!(with_missing.final_score, without_item.final_score);
            prop_assert_eq!(with_missing.total_score, without_item.total_score);
            prop_assert_eq!(with_missing.graded_items, without_item.graded_items);
            prop_assert_eq!(with_missing.missing_items, without_item.missing_items + 1);
            // Diem cuoi khong doi so voi khi item con diem chi khi item do
            // khong tham gia (vd weight 0 voi weighted_sum).
            let _ = base.final_score;
        }
    }

    #[test]
    fn prop_scaling_max_points_keeps_percent(
        specs in prop::collection::vec((1i64..=10_000i64, 0i64..=10_000i64), 1..=5),
        aggregation in aggregation_strategy(),
    ) {
        prop_assume!(aggregation != GradeAggregation::Sum);
        let original: Vec<GradeScoreInput> = specs
            .iter()
            .map(|(max_cents, pct)| {
                let max_points = Decimal::new(*max_cents, 2);
                let score = round_grade(max_points * Decimal::new(*pct, 4));
                GradeScoreInput {
                    grade_item_id: 1,
                    max_points,
                    weight: Decimal::ONE,
                    score: Some(score),
                }
            })
            .collect();
        // Nhan doi max_points va score -> phan tram khong doi.
        let scaled: Vec<GradeScoreInput> = original
            .iter()
            .map(|item| {
                let max_points = round_grade(item.max_points * Decimal::from(2));
                let score = item.score.map(|score| round_grade(score * Decimal::from(2)));
                GradeScoreInput {
                    grade_item_id: item.grade_item_id,
                    max_points,
                    weight: item.weight,
                    score,
                }
            })
            .collect();
        let a = calculate_final_grade(&original, aggregation).expect("hop le");
        let b = calculate_final_grade(&scaled, aggregation).expect("hop le");
        prop_assert_eq!(a.final_score, b.final_score);
    }

    #[test]
    fn prop_final_score_monotonic_in_score(
        items in items_strategy(),
        aggregation in aggregation_strategy(),
    ) {
        let original = calculate_final_grade(&items, aggregation).expect("hop le");
        for index in 0..items.len() {
            let Some(score) = items[index].score else {
                continue;
            };
            let delta = round_grade(items[index].max_points / Decimal::from(10));
            let bumped = round_grade(score + delta).min(items[index].max_points);
            prop_assume!(bumped > score);
            let mut modified = items.clone();
            modified[index].score = Some(bumped);
            let after = calculate_final_grade(&modified, aggregation).expect("hop le");
            prop_assert!(after.final_score >= original.final_score);
        }
    }

    #[test]
    fn prop_weighted_sum_between_min_and_max_percent(
        specs in prop::collection::vec((1i64..=10_000i64, 1i64..=1_000i64, 0i64..=10_000i64), 1..=5),
    ) {
        let items: Vec<GradeScoreInput> = specs
            .iter()
            .map(|(max_cents, weight_cents, pct)| {
                let max_points = Decimal::new(*max_cents, 2);
                let score = round_grade(max_points * Decimal::new(*pct, 4));
                GradeScoreInput {
                    grade_item_id: 1,
                    max_points,
                    weight: Decimal::new(*weight_cents, 2),
                    score: Some(score),
                }
            })
            .collect();
        let result =
            calculate_final_grade(&items, GradeAggregation::WeightedSum).expect("hop le");
        let mut min_pct = Decimal::from(101);
        let mut max_pct = Decimal::from(-1);
        for item in &items {
            let score = item.score.expect("tat ca co diem");
            let pct = round_grade(score * Decimal::from(100) / item.max_points);
            if pct < min_pct {
                min_pct = pct;
            }
            if pct > max_pct {
                max_pct = pct;
            }
        }
        prop_assert!(result.final_score >= min_pct);
        prop_assert!(result.final_score <= max_pct);
    }

    #[test]
    fn prop_course_grade_in_range(
        categories in prop::collection::vec(
            (
                1i64..=500i64,
                aggregation_strategy(),
                prop::collection::vec(item_strategy(), 0..=3),
            ),
            0..=3,
        ),
    ) {
        let inputs: Vec<CategoryGradeInput> = categories
            .into_iter()
            .enumerate()
            .map(|(index, (weight_cents, aggregation, items))| CategoryGradeInput {
                category_id: Some(index as i64 + 1),
                weight: Decimal::new(weight_cents, 2),
                aggregation,
                items,
            })
            .collect();
        let result = calculate_course_grade(&inputs).expect("hop le");
        prop_assert_eq!(result.categories.len(), inputs.len());
        prop_assert!(result.final_grade.final_score >= Decimal::ZERO);
        prop_assert!(result.final_grade.final_score <= Decimal::from(100));
        prop_assert_eq!(result.final_grade.final_score, round_grade(result.final_grade.final_score));
    }

    #[test]
    fn prop_negative_weight_always_rejected(
        max_cents in 1i64..=10_000i64,
        weight_neg in 1i64..=1_000i64,
        score_pct in 0i64..=10_000i64,
        aggregation in aggregation_strategy(),
    ) {
        let max_points = Decimal::new(max_cents, 2);
        let score = round_grade(max_points * Decimal::new(score_pct, 4));
        let input = GradeScoreInput {
            grade_item_id: 1,
            max_points,
            weight: -Decimal::new(weight_neg, 2),
            score: Some(score),
        };
        let err = calculate_final_grade(&[input], aggregation).expect_err("weight am phai bi tu choi");
        prop_assert!(invalid_field(&err, "weight"));
        prop_assert!(validate_weight_total(
            &[-Decimal::new(weight_neg, 2), Decimal::ONE],
            aggregation
        )
        .is_err());
    }

    #[test]
    fn prop_score_over_max_points_rejected(
        max_cents in 1i64..=10_000i64,
        extra in 1i64..=1_000i64,
        aggregation in aggregation_strategy(),
    ) {
        let max_points = Decimal::new(max_cents, 2);
        let score = round_grade(max_points + Decimal::new(extra, 2));
        let input = GradeScoreInput {
            grade_item_id: 1,
            max_points,
            weight: Decimal::ONE,
            score: Some(score),
        };
        let err = calculate_final_grade(&[input], aggregation).expect_err("score > max phai bi tu choi");
        prop_assert!(invalid_field(&err, "score"));
    }
}

// ===========================================================================
// Test thuong: weight khong hop le bi tu choi (khong can DB)
// ===========================================================================

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("decimal hop le")
}

#[test]
fn invalid_weights_are_rejected() {
    // Weight am.
    assert!(matches!(
        validate_weight_total(&[dec("-1")], GradeAggregation::WeightedSum),
        Err(DomainError::InvalidValue { field: "weight", .. })
    ));
    // Tong weight 0 voi weighted_sum.
    assert!(matches!(
        validate_weight_total(&[dec("0"), dec("0")], GradeAggregation::WeightedSum),
        Err(DomainError::InvalidValue { field: "weight", .. })
    ));
    assert!(matches!(
        validate_category_weights(&[dec("0")]),
        Err(DomainError::InvalidValue { field: "weight", .. })
    ));
    // Weight vuot NUMERIC(10,4).
    assert!(matches!(
        validate_weight_total(&[dec("1000000")], GradeAggregation::WeightedSum),
        Err(DomainError::InvalidValue { field: "weight", .. })
    ));
    // Weight hop le.
    assert_eq!(
        validate_weight_total(&[dec("1.5"), dec("2.5")], GradeAggregation::WeightedSum)
            .expect("hop le"),
        dec("4.0")
    );

    // Validate input grade item: weight am, max_points <= 0, ten rong.
    let base = CreateGradeItemInput {
        course_id: CourseId::new(1),
        category_id: None,
        activity_id: None,
        name: "Bai tap".to_string(),
        grade_type: GradeType::Value,
        max_points: dec("10"),
        weight: dec("1"),
        hidden: false,
        position: 0,
    };
    let mut negative = base.clone();
    negative.weight = dec("-0.0001");
    assert!(matches!(
        validate_grade_item(&negative),
        Err(DomainError::InvalidValue { field: "weight", .. })
    ));
    let mut zero_max = base.clone();
    zero_max.max_points = Decimal::ZERO;
    assert!(matches!(
        validate_grade_item(&zero_max),
        Err(DomainError::InvalidValue { field: "max_points", .. })
    ));
    let mut empty_name = base;
    empty_name.name = "   ".to_string();
    assert!(validate_grade_item(&empty_name).is_err());
}

// ===========================================================================
// Test tich hop DB: API gradebook cho teacher/student + lich su diem
// ===========================================================================

fn is_allowed_test_database(name: &str) -> bool {
    name.to_ascii_lowercase().contains("test")
}

async fn connect_test_db() -> Option<PgPool> {
    let url = match std::env::var("ROODLE_DB_TEST_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!(
                "gradebook_prop: SKIP DB test - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("gradebook_prop: using database={db_name}");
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

#[tokio::test]
async fn gradebook_api_teacher_student_weight_and_history() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 4, 1, 8, 0, 0);
    let later = dt(2026, 4, 2, 8, 0, 0);

    let org_a = make_org(&pool, "org-gradebook-a").await;
    let org_b = make_org(&pool, "org-gradebook-b").await;
    let teacher_caps = [
        "course.read",
        "enrollment.manage",
        "assessment.read",
        "assessment.manage",
        "grade.read",
        "grade.manage",
    ];
    let student_caps = ["course.read", "grade.read"];
    let outsider_caps = ["course.read"];

    let teacher_role = make_role(&pool, org_a, "teacher", &teacher_caps).await;
    let teacher_role_b = make_role(&pool, org_b, "teacher", &teacher_caps).await;
    let student_role = make_role(&pool, org_a, "student", &student_caps).await;
    let outsider_role = make_role(&pool, org_a, "outsider", &outsider_caps).await;

    let teacher = make_user(&pool, org_a, "teacher_a", teacher_role).await;
    let teacher_b = make_user(&pool, org_b, "teacher_b", teacher_role_b).await;
    let student_1 = make_user(&pool, org_a, "student_1", student_role).await;
    let student_2 = make_user(&pool, org_a, "student_2", student_role).await;
    let outsider = make_user(&pool, org_a, "outsider_a", outsider_role).await;

    let course = make_course(&pool, org_a, "GB101").await;
    enroll(&pool, org_a, course, student_1, "active").await;
    enroll(&pool, org_a, course, student_2, "active").await;
    enroll(&pool, org_a, course, outsider, "active").await;

    let service = GradebookService::with_clock(pool.clone(), Arc::new(FixedClock::new(now)));
    let teacher_ctx = ctx(org_a, teacher, now);
    let student_ctx = ctx(org_a, student_1, now);
    let student2_ctx = ctx(org_a, student_2, now);
    let outsider_ctx = ctx(org_a, outsider, now);

    // --- Weight khong hop le bi tu choi (qua service) ---
    let neg_weight = service
        .create_grade_item(
            &teacher_ctx,
            CreateGradeItemInput {
                course_id: course,
                category_id: None,
                activity_id: None,
                name: "Item weight am".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("-1"),
                hidden: false,
                position: 99,
            },
        )
        .await
        .expect_err("weight am phai bi tu choi");
    assert!(
        matches!(neg_weight, AppError::Domain(DomainError::InvalidValue { field: "weight", .. })),
        "mong doi InvalidValue(weight), nhan duoc {neg_weight:?}"
    );
    let neg_category = service
        .create_category(
            &teacher_ctx,
            CreateGradeCategoryInput {
                course_id: course,
                name: "Category am".to_string(),
                weight: dec("-0.5"),
                aggregation: GradeAggregation::WeightedSum,
                position: 9,
            },
        )
        .await
        .expect_err("category weight am phai bi tu choi");
    assert!(matches!(
        neg_category,
        AppError::Domain(DomainError::InvalidValue { field: "weight", .. })
    ));

    // --- Tao category + grade item ---
    let midterm = service
        .create_category(
            &teacher_ctx,
            CreateGradeCategoryInput {
                course_id: course,
                name: "  Giua ky  ".to_string(),
                weight: dec("2"),
                aggregation: GradeAggregation::WeightedSum,
                position: 0,
            },
        )
        .await
        .expect("tao category");
    assert_eq!(midterm.name, "Giua ky");
    assert_eq!(midterm.weight, dec("2"));
    assert_eq!(midterm.aggregation, GradeAggregation::WeightedSum);

    let item_a = service
        .create_grade_item(
            &teacher_ctx,
            CreateGradeItemInput {
                course_id: course,
                category_id: Some(midterm.id),
                activity_id: None,
                name: "Quiz 1".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("1"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect("tao item A");
    assert_eq!(item_a.version, 1);
    let item_b = service
        .create_grade_item(
            &teacher_ctx,
            CreateGradeItemInput {
                course_id: course,
                category_id: Some(midterm.id),
                activity_id: None,
                name: "Essay".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("20"),
                weight: dec("3"),
                hidden: false,
                position: 1,
            },
        )
        .await
        .expect("tao item B");
    let item_hidden = service
        .create_grade_item(
            &teacher_ctx,
            CreateGradeItemInput {
                course_id: course,
                category_id: None,
                activity_id: None,
                name: "Nhap".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("1"),
                hidden: true,
                position: 2,
            },
        )
        .await
        .expect("tao item hidden");

    // --- Nhap diem (grade + grade_history) ---
    let grade_a = service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_a.id,
                user_id: student_1,
                expected_version: None,
                score: dec("8"),
                feedback: Some("  tot  ".to_string()),
                reason: None,
            },
        )
        .await
        .expect("nhap diem A");
    assert_eq!(grade_a.version, 1);
    assert_eq!(grade_a.raw_score, Some(dec("8")));
    assert_eq!(grade_a.final_score, Some(dec("8")));
    assert_eq!(grade_a.feedback.as_deref(), Some("tot"));

    // Sua diem voi optimistic lock.
    let grade_a_v2 = service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_a.id,
                user_id: student_1,
                expected_version: Some(1),
                score: dec("9"),
                feedback: None,
                reason: Some("phuc khao".to_string()),
            },
        )
        .await
        .expect("sua diem A");
    assert_eq!(grade_a_v2.version, 2);
    assert_eq!(grade_a_v2.final_score, Some(dec("9")));

    // Version cu -> 409 Conflict.
    let stale = service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_a.id,
                user_id: student_1,
                expected_version: Some(1),
                score: dec("7"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect_err("version cu phai 409");
    assert!(matches!(stale, AppError::Conflict { .. }), "nhan duoc {stale:?}");

    // Diem vuot max_points bi tu choi.
    let over = service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_a.id,
                user_id: student_1,
                expected_version: Some(2),
                score: dec("11"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect_err("diem vuot max_points phai bi tu choi");
    assert!(matches!(
        over,
        AppError::Domain(DomainError::InvalidValue { field: "score", .. })
    ));

    // Hoc vien khong duoc nhap diem (403).
    let student_grade_attempt = service
        .set_grade(
            &student_ctx,
            SetGradeInput {
                grade_item_id: item_a.id,
                user_id: student_1,
                expected_version: Some(2),
                score: dec("10"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect_err("student khong duoc nhap diem");
    assert!(matches!(student_grade_attempt, AppError::Forbidden { .. }));

    // Lich su: 2 dong (tao + sua) cho grade A.
    let history = service
        .grade_history(&teacher_ctx, grade_a_v2.id)
        .await
        .expect("doc lich su");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].old_raw_score, None);
    assert_eq!(history[0].new_raw_score, Some(dec("8")));
    assert_eq!(history[1].old_raw_score, Some(dec("8")));
    assert_eq!(history[1].new_raw_score, Some(dec("9")));
    assert_eq!(history[1].reason.as_deref(), Some("phuc khao"));
    // Hoc vien doc duoc lich su cua chinh minh.
    let own_history = service
        .grade_history(&student_ctx, grade_a_v2.id)
        .await
        .expect("student doc lich su cua minh");
    assert_eq!(own_history.len(), 2);
    // Hoc vien khac khong doc duoc lich su nguoi khac.
    let other_history = service
        .grade_history(&student2_ctx, grade_a_v2.id)
        .await
        .expect_err("student khac khong duoc doc lich su");
    assert!(matches!(other_history, AppError::Forbidden { .. }));

    // Nhap diem item B (10/20 = 50%) cho student_1, item hidden (5/10) cho student_1.
    service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_b.id,
                user_id: student_1,
                expected_version: None,
                score: dec("10"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect("nhap diem B");
    service
        .set_grade(
            &teacher_ctx,
            SetGradeInput {
                grade_item_id: item_hidden.id,
                user_id: student_1,
                expected_version: None,
                score: dec("5"),
                feedback: None,
                reason: None,
            },
        )
        .await
        .expect("nhap diem hidden");

    // --- Cap nhat grade item voi optimistic lock ---
    let updated = service
        .update_grade_item(
            &teacher_ctx,
            UpdateGradeItemInput {
                grade_item_id: item_a.id,
                expected_version: 1,
                category_id: Some(midterm.id),
                name: "Quiz 1 (sua)".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("1"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect("cap nhat item A");
    assert_eq!(updated.version, 2);
    assert_eq!(updated.name, "Quiz 1 (sua)");

    let stale_item = service
        .update_grade_item(
            &teacher_ctx,
            UpdateGradeItemInput {
                grade_item_id: item_a.id,
                expected_version: 1,
                category_id: Some(midterm.id),
                name: "Quiz 1 (cu)".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("1"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect_err("version item cu phai 409");
    assert!(matches!(stale_item, AppError::Conflict { .. }));

    let student_update_attempt = service
        .update_grade_item(
            &student_ctx,
            UpdateGradeItemInput {
                grade_item_id: item_a.id,
                expected_version: 2,
                category_id: Some(midterm.id),
                name: "Hack".to_string(),
                grade_type: GradeType::Value,
                max_points: dec("10"),
                weight: dec("1"),
                hidden: false,
                position: 0,
            },
        )
        .await
        .expect_err("student khong duoc sua item");
    assert!(matches!(student_update_attempt, AppError::Forbidden { .. }));

    // --- API gradebook: TEACHER ---
    let teacher_view = service
        .view_gradebook(&teacher_ctx, course)
        .await
        .expect("teacher xem gradebook");
    assert_eq!(teacher_view.audience, GradebookAudience::Teacher);
    assert_eq!(teacher_view.categories.len(), 1);
    assert_eq!(teacher_view.categories[0].id, midterm.id);
    // Teacher thay ca 3 item (ke ca hidden), theo (position, id).
    let item_names: Vec<&str> = teacher_view.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(item_names, vec!["Quiz 1 (sua)", "Essay", "Nhap"]);
    // Rows: 3 hoc vien active (student_1, student_2, outsider).
    assert_eq!(teacher_view.rows.len(), 3);
    let row1 = teacher_view
        .rows
        .iter()
        .find(|row| row.user_id == student_1)
        .expect("row student_1");
    // grades aligned items: 9, 10, 5.
    assert_eq!(row1.grades.len(), 3);
    assert_eq!(row1.grades[0].as_ref().unwrap().final_score, Some(dec("9")));
    assert_eq!(row1.grades[1].as_ref().unwrap().final_score, Some(dec("10")));
    assert_eq!(row1.grades[2].as_ref().unwrap().final_score, Some(dec("5")));
    assert_eq!(row1.graded_items, 3);
    assert_eq!(row1.missing_items, 0);
    // Giua ky: Quiz1 90% weight1 + Essay 50% weight3 => (90 + 150)/4 = 60.
    assert_eq!(row1.category_grades.len(), 2);
    assert_eq!(row1.category_grades[0].category_id, Some(midterm.id));
    assert_eq!(row1.category_grades[0].final_score, dec("60"));
    // Nhom khong category (hidden): 50%.
    assert_eq!(row1.category_grades[1].category_id, None);
    assert_eq!(row1.category_grades[1].final_score, dec("50"));
    // Khoa hoc: (60*2 + 50*1)/3 = 56.666666... -> 56.6667.
    assert_eq!(row1.final_score, dec("56.6667"));

    let row2 = teacher_view
        .rows
        .iter()
        .find(|row| row.user_id == student_2)
        .expect("row student_2");
    assert!(row2.grades.iter().all(|grade| grade.is_none()));
    assert_eq!(row2.graded_items, 0);
    assert_eq!(row2.missing_items, 3);
    assert_eq!(row2.final_score, Decimal::ZERO);

    // --- API gradebook: STUDENT ---
    let student_view = service
        .view_gradebook(&student_ctx, course)
        .await
        .expect("student xem gradebook");
    assert_eq!(student_view.audience, GradebookAudience::Student);
    // Item hidden bi loc; chi con 2 item.
    let visible_names: Vec<&str> = student_view.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(visible_names, vec!["Quiz 1 (sua)", "Essay"]);
    // Chi 1 row: chinh student_1.
    assert_eq!(student_view.rows.len(), 1);
    let my_row = &student_view.rows[0];
    assert_eq!(my_row.user_id, student_1);
    assert_eq!(my_row.grades.len(), 2);
    assert_eq!(my_row.grades[0].as_ref().unwrap().final_score, Some(dec("9")));
    assert_eq!(my_row.grades[1].as_ref().unwrap().final_score, Some(dec("10")));
    assert_eq!(my_row.graded_items, 2);
    assert_eq!(my_row.missing_items, 0);
    // Chi con category Giua ky: (90*1 + 50*3)/4 = 60.
    assert_eq!(student_view.categories.len(), 1);
    assert_eq!(my_row.category_grades.len(), 1);
    assert_eq!(my_row.category_grades[0].final_score, dec("60"));
    // Diem cuoi student (khong tinh item hidden) = 60.
    assert_eq!(my_row.final_score, dec("60"));

    // Student 2 chua co diem: row rieng, diem 0, missing 2.
    let student2_view = service
        .view_gradebook(&student2_ctx, course)
        .await
        .expect("student_2 xem gradebook");
    assert_eq!(student2_view.rows.len(), 1);
    assert_eq!(student2_view.rows[0].user_id, student_2);
    assert_eq!(student2_view.rows[0].graded_items, 0);
    assert_eq!(student2_view.rows[0].missing_items, 2);
    assert_eq!(student2_view.rows[0].final_score, Decimal::ZERO);

    // Outsider khong co grade.read -> 403.
    let outsider_view = service
        .view_gradebook(&outsider_ctx, course)
        .await
        .expect_err("out of capability");
    assert!(matches!(outsider_view, AppError::Forbidden { .. }));

    // Teacher org khac -> 404 (course khong thuoc org).
    let other_org_view = service
        .view_gradebook(&ctx(org_b, teacher_b, now), course)
        .await
        .expect_err("khac org");
    assert!(matches!(other_org_view, AppError::NotFound));

    // Anon (khong actor) -> 401.
    let anon = RequestContext::new(Uuid::new_v4(), org_a, None, now);
    let anon_view = service
        .view_gradebook(&anon, course)
        .await
        .expect_err("anon");
    assert_ne!(anon_view.http_status(), 200);

    // Dung dong y voi DB: roodle_grade_history la append-only, grade item
    // version 2, category weight 2.
    let history_rows: i64 = sqlx::query_scalar(
        "select count(*) from roodle_grade_history \
         where org_id = $1 and grade_id = $2",
    )
    .bind(org_a.get())
    .bind(grade_a_v2.id)
    .fetch_one(&pool)
    .await
    .expect("count history");
    assert_eq!(history_rows, 2);
    let stored_version: i32 =
        sqlx::query_scalar("select version from roodle_grade_item where id = $1")
            .bind(item_a.id)
            .fetch_one(&pool)
            .await
            .expect("version item");
    assert_eq!(stored_version, 2);

    // Dong ho khac: clock service khong anh huong du lieu da ghi.
    let _ = later;
}
