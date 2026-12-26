// Test question bank / question payload validate / CRUD + lich su version
// (roadmap `quiz-qbank-domain`, P4 order 39, deliverable `tests/qbank.rs`).
//
// File nay la nguon chinh; crate `roodle-assessment` nhung qua
// `crates/roodle-assessment/tests/qbank.rs` de cargo chay:
//
// ```bash
// ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//   ./scripts/cargo.sh test -p roodle-assessment --test qbank \
//   -- --nocapture --test-threads=1
// ```
//
// Kiem chung:
// - Validate thuan tung loai cau hoi (multichoice/truefalse/shortanswer/numerical)
//   pass; payload sai schema (thieu field, field la, sai kieu, khong phai object,
//   lua chon trung/correct sai, dap an rong) va sai schema_version bi tu choi
//   ro rang voi DomainError::InvalidValue dung field.
// - CRUD bank + cau hoi: tao/doc/sua/xoa mem; loc qtype; audit ghi du.
// - Sua cau hoi giu lich su version: version 1 khi tao, version 2 sau sua, payload
//   snapshot khong bi ghi de; version cu -> 409 Conflict; hai request sua dong
//   thoi cung expected_version -> dung 1 thang, 1 Conflict.
// - Phan quyen: teacher assessment.manage tao/sua/xoa; student assessment.read
//   doc duoc; outsider thieu quyen -> 403; khac org -> 404; anon -> 401.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use roodle_assessment::{
    validate_create_question, validate_question_payload, BankVisibility, CreateBankInput,
    CreateQuestionInput, QuestionBankService, QuestionPayload, QuestionStatus, QuestionType,
    UpdateBankInput, UpdateQuestionInput,
};
use roodle_core::{AppError, CourseId, DomainError, FixedClock, OrgId, RequestContext, UserId};
use serde_json::{json, Value};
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
                "qbank: SKIP - chua set ROODLE_DB_TEST_URL (vi du \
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
    println!("qbank: using database={db_name}");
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

fn anon_ctx(org: OrgId, at: DateTime<Utc>) -> RequestContext {
    RequestContext::new(Uuid::new_v4(), org, None, at)
}

fn service_at(pool: &PgPool, at: DateTime<Utc>) -> QuestionBankService {
    QuestionBankService::with_clock(pool.clone(), Arc::new(FixedClock::new(at)))
}

struct Fixture {
    org_a: OrgId,
    org_b: OrgId,
    admin_a: UserId,
    admin_b: UserId,
    student_a: UserId,
    outsider_a: UserId,
    course_a: CourseId,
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

async fn seed(pool: &PgPool) -> Fixture {
    let org_a = make_org(pool, "org-qb-a").await;
    let org_b = make_org(pool, "org-qb-b").await;
    let admin_caps = [
        "course.read",
        "assessment.read",
        "assessment.manage",
        "audit.read",
    ];
    let admin_role_a = make_role(pool, org_a, "admin", &admin_caps).await;
    let admin_role_b = make_role(pool, org_b, "admin", &admin_caps).await;
    let student_role = make_role(pool, org_a, "student", &["course.read", "assessment.read"]).await;
    let outsider_role = make_role(pool, org_a, "outsider", &["course.read"]).await;

    let admin_a = make_user(pool, org_a, "qb_admin_a", admin_role_a).await;
    let admin_b = make_user(pool, org_b, "qb_admin_b", admin_role_b).await;
    let student_a = make_user(pool, org_a, "qb_student_a", student_role).await;
    let outsider_a = make_user(pool, org_a, "qb_outsider_a", outsider_role).await;
    let course_a = make_course(pool, org_a, "QB101").await;

    Fixture {
        org_a,
        org_b,
        admin_a,
        admin_b,
        student_a,
        outsider_a,
        course_a,
    }
}

fn valid_payload(qtype: &str) -> Value {
    match qtype {
        "multichoice" => json!({
            "prompt": "2 + 2 = ?",
            "choices": [
                {"id": "a", "text": "3", "correct": false},
                {"id": "b", "text": "4", "correct": true},
                {"id": "c", "text": "5", "correct": false}
            ]
        }),
        "truefalse" => json!({"prompt": "Hà Nội là thủ đô Việt Nam", "correct": true}),
        "shortanswer" => json!({
            "prompt": "Thủ đô Việt Nam?",
            "accepted_answers": ["Hà Nội", "Ha Noi"]
        }),
        "numerical" => json!({"prompt": "Tính 7 / 2", "answer": 3.5, "tolerance": 0.01}),
        other => panic!("qtype khong ho tro trong test: {other}"),
    }
}

fn question_input(bank_id: i64, qtype: &str, name: &str) -> CreateQuestionInput {
    CreateQuestionInput {
        bank_id,
        qtype: qtype.to_string(),
        name: name.to_string(),
        payload: valid_payload(qtype),
        schema_version: None,
        status: None,
    }
}

fn expect_invalid_field(
    result: Result<QuestionPayload, DomainError>,
    field: &str,
) -> String {
    match result {
        Err(DomainError::InvalidValue {
            field: actual,
            value,
        }) => {
            assert_eq!(actual, field, "field phải là {field}, nhận {actual}");
            value
        }
        other => panic!("mong đợi InvalidValue field={field}, nhận {other:?}"),
    }
}

// ===========================================================================
// Test 1: validate thuan (khong can DB)
// ===========================================================================

#[test]
fn qbank_validate_payloads_each_type_and_reject_bad_schema() {
    // --- 4 loai hop le pass ------------------------------------------------
    let mc = validate_question_payload("multichoice", 1, &valid_payload("multichoice"))
        .expect("multichoice hop le");
    assert_eq!(mc.qtype(), QuestionType::Multichoice);
    match &mc {
        QuestionPayload::Multichoice(payload) => {
            assert_eq!(payload.choices.len(), 3);
            assert!(payload.single, "single mặc định true");
            assert_eq!(payload.choices.iter().filter(|c| c.correct).count(), 1);
        }
        other => panic!("sai variant: {other:?}"),
    }
    // round-trip JSON chuan
    let round_trip =
        validate_question_payload("multichoice", 1, &mc.to_json()).expect("round-trip payload");
    assert_eq!(round_trip, mc);

    // multichoice nhieu dap an dung
    let multi = validate_question_payload(
        "multichoice",
        1,
        &json!({
            "prompt": "Chọn số chẵn",
            "single": false,
            "choices": [
                {"id": "a", "text": "2", "correct": true},
                {"id": "b", "text": "3", "correct": false},
                {"id": "c", "text": "4", "correct": true}
            ]
        }),
    )
    .expect("multichoice nhiều đáp án");
    assert_eq!(
        match multi {
            QuestionPayload::Multichoice(p) => p.choices.iter().filter(|c| c.correct).count(),
            _ => unreachable!(),
        },
        2
    );

    let tf = validate_question_payload("truefalse", 1, &valid_payload("truefalse"))
        .expect("truefalse hop le");
    assert_eq!(tf.qtype(), QuestionType::TrueFalse);
    assert_eq!(
        validate_question_payload("truefalse", 1, &tf.to_json()).expect("round-trip tf"),
        tf
    );

    let sa = validate_question_payload("shortanswer", 1, &valid_payload("shortanswer"))
        .expect("shortanswer hop le");
    assert_eq!(sa.qtype(), QuestionType::ShortAnswer);
    assert_eq!(
        validate_question_payload("shortanswer", 1, &sa.to_json()).expect("round-trip sa"),
        sa
    );

    let num = validate_question_payload("numerical", 1, &valid_payload("numerical"))
        .expect("numerical hop le");
    assert_eq!(num.qtype(), QuestionType::Numerical);
    match &num {
        QuestionPayload::Numerical(p) => {
            assert_eq!(p.answer, rust_decimal::Decimal::from_str("3.5").unwrap());
            assert_eq!(p.tolerance, rust_decimal::Decimal::from_str("0.01").unwrap());
        }
        other => panic!("sai variant: {other:?}"),
    }
    let num_json = num.to_json();
    assert_eq!(num_json["answer"], "3.5", "Decimal luu chuoi chinh xac");
    assert_eq!(
        validate_question_payload("numerical", 1, &num_json).expect("round-trip num"),
        num
    );
    // answer dang chuoi so cung duoc chap nhan
    assert!(validate_question_payload(
        "numerical",
        1,
        &json!({"prompt": "p", "answer": "12.50"})
    )
    .is_ok());

    // --- schema_version sai bi tu choi ro rang -----------------------------
    for bad_version in [0, 2, -1] {
        let err = expect_invalid_field(
            validate_question_payload("truefalse", bad_version, &valid_payload("truefalse")),
            "schema_version",
        );
        assert!(
            err.contains(&bad_version.to_string()),
            "thông báo cần nêu schema_version nhận được: {err}"
        );
    }

    // --- qtype la bi tu choi -----------------------------------------------
    let err = expect_invalid_field(
        validate_question_payload("essay", 1, &json!({"prompt": "x"})),
        "qtype",
    );
    assert!(err.contains("essay"), "{err}");

    // --- payload khong phai object -----------------------------------------
    expect_invalid_field(
        validate_question_payload("truefalse", 1, &json!(["khong", "phai", "object"])),
        "payload",
    );

    // --- thieu field bat buoc -------------------------------------------------
    expect_invalid_field(
        validate_question_payload("truefalse", 1, &json!({"prompt": "Thiếu correct"})),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload("multichoice", 1, &json!({"choices": []})),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload("shortanswer", 1, &json!({"prompt": "p"})),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload("numerical", 1, &json!({"prompt": "p"})),
        "payload",
    );

    // --- field la (sai schema) ------------------------------------------------
    expect_invalid_field(
        validate_question_payload(
            "truefalse",
            1,
            &json!({"prompt": "p", "correct": true, "extra": 1}),
        ),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload(
            "numerical",
            1,
            &json!({"prompt": "p", "answer": "1", "unknown": true}),
        ),
        "payload",
    );

    // --- sai kieu du lieu ------------------------------------------------------
    expect_invalid_field(
        validate_question_payload("truefalse", 1, &json!({"prompt": "p", "correct": "yes"})),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload(
            "numerical",
            1,
            &json!({"prompt": "p", "answer": "khong-phai-so"}),
        ),
        "payload",
    );
    expect_invalid_field(
        validate_question_payload(
            "numerical",
            1,
            &json!({"prompt": "p", "answer": 1, "tolerance": "NaN"}),
        ),
        "payload",
    );

    // --- rang buoc nghiep vu ---------------------------------------------------
    // Prompt rong
    expect_invalid_field(
        validate_question_payload("truefalse", 1, &json!({"prompt": "   ", "correct": true})),
        "prompt",
    );
    // It hon 2 lua chon
    expect_invalid_field(
        validate_question_payload(
            "multichoice",
            1,
            &json!({"prompt": "p", "choices": [{"id":"a","text":"x","correct":true}]}),
        ),
        "choices",
    );
    // Trung id lua chon
    expect_invalid_field(
        validate_question_payload(
            "multichoice",
            1,
            &json!({
                "prompt": "p",
                "choices": [
                    {"id":"a","text":"x","correct":true},
                    {"id":"a","text":"y","correct":false}
                ]
            }),
        ),
        "choices.id",
    );
    // single=true nhung 2 dap an dung
    expect_invalid_field(
        validate_question_payload(
            "multichoice",
            1,
            &json!({
                "prompt": "p",
                "choices": [
                    {"id":"a","text":"x","correct":true},
                    {"id":"b","text":"y","correct":true}
                ]
            }),
        ),
        "choices",
    );
    // Khong co dap an dung nao
    expect_invalid_field(
        validate_question_payload(
            "multichoice",
            1,
            &json!({
                "prompt": "p",
                "single": false,
                "choices": [
                    {"id":"a","text":"x","correct":false},
                    {"id":"b","text":"y","correct":false}
                ]
            }),
        ),
        "choices",
    );
    // accepted_answers rong
    expect_invalid_field(
        validate_question_payload(
            "shortanswer",
            1,
            &json!({"prompt": "p", "accepted_answers": []}),
        ),
        "accepted_answers",
    );
    // accepted_answers trung (khong phan biet hoa thuong)
    expect_invalid_field(
        validate_question_payload(
            "shortanswer",
            1,
            &json!({"prompt": "p", "accepted_answers": ["Ha Noi", "ha noi"]}),
        ),
        "accepted_answers",
    );
    // tolerance am
    expect_invalid_field(
        validate_question_payload(
            "numerical",
            1,
            &json!({"prompt": "p", "answer": 1, "tolerance": -0.5}),
        ),
        "tolerance",
    );

    // --- validate_create_question: ten rong, schema sai -----------------------
    let bad_name = CreateQuestionInput {
        bank_id: 1,
        qtype: "truefalse".to_string(),
        name: "   ".to_string(),
        payload: valid_payload("truefalse"),
        schema_version: Some(1),
        status: None,
    };
    assert!(matches!(
        validate_create_question(&bad_name),
        Err(DomainError::InvalidValue { field: "name", .. })
    ));
    let bad_schema = CreateQuestionInput {
        name: "Câu schema sai".to_string(),
        schema_version: Some(7),
        ..bad_name.clone()
    };
    assert!(matches!(
        validate_create_question(&bad_schema),
        Err(DomainError::InvalidValue {
            field: "schema_version",
            ..
        })
    ));
    let ok = validate_create_question(&CreateQuestionInput {
        bank_id: 1,
        qtype: "truefalse".to_string(),
        name: "  Câu 1  ".to_string(),
        payload: valid_payload("truefalse"),
        schema_version: None,
        status: Some(QuestionStatus::Draft),
    })
    .expect("validate create hop le");
    assert_eq!(ok.name, "Câu 1");
    assert_eq!(ok.status, QuestionStatus::Draft);
    assert_eq!(ok.schema_version, 1);

    println!("qbank: pure validation OK (4 types + schema_version + bad payloads)");
}

// ===========================================================================
// Test 2: service CRUD + version history + phan quyen (can DB)
// ===========================================================================

#[tokio::test]
async fn qbank_service_crud_version_history_and_permissions() {
    let Some(pool) = connect_test_db().await else {
        return;
    };
    fresh_schema(&pool).await;
    let now = dt(2026, 5, 1, 9, 0, 0);
    let fx = seed(&pool).await;
    let svc = service_at(&pool, now);
    let admin = ctx(fx.org_a, fx.admin_a, now);
    let admin_b = ctx(fx.org_b, fx.admin_b, now);
    let student = ctx(fx.org_a, fx.student_a, now);
    let outsider = ctx(fx.org_a, fx.outsider_a, now);
    let anon = anon_ctx(fx.org_a, now);

    // --- Bank CRUD -----------------------------------------------------------
    let bank = svc
        .create_bank(
            &admin,
            CreateBankInput {
                course_id: Some(fx.course_a),
                name: "  Ngân hàng Toán  " .to_string(),
                visibility: BankVisibility::Course,
            },
        )
        .await
        .expect("tao bank");
    assert_eq!(bank.name, "Ngân hàng Toán");
    assert_eq!(bank.course_id, Some(fx.course_a));
    assert_eq!(bank.visibility, BankVisibility::Course);
    assert_eq!(bank.created_by, Some(fx.admin_a));

    let updated_bank = svc
        .update_bank(
            &admin,
            bank.id,
            UpdateBankInput {
                name: "Ngân hàng Toán 12".to_string(),
                visibility: BankVisibility::Org,
            },
        )
        .await
        .expect("sua bank");
    assert_eq!(updated_bank.name, "Ngân hàng Toán 12");
    assert_eq!(updated_bank.visibility, BankVisibility::Org);

    let got_bank = svc.get_bank(&student, bank.id).await.expect("student doc bank");
    assert_eq!(got_bank.id, bank.id);
    let banks = svc
        .list_banks(&admin, Some(fx.course_a))
        .await
        .expect("list bank theo course");
    assert_eq!(banks.len(), 1);

    // Bank cap to chuc (course_id = None) dung quyen site scope
    let org_bank = svc
        .create_bank(
            &admin,
            CreateBankInput {
                course_id: None,
                name: "Bank toàn tổ chức".to_string(),
                visibility: BankVisibility::Org,
            },
        )
        .await
        .expect("tao bank cap org");
    assert_eq!(org_bank.course_id, None);

    // --- Tao cau hoi 4 loai ---------------------------------------------------
    let mut ids = Vec::new();
    for (qtype, name) in [
        ("multichoice", "Trắc nghiệm 2+2"),
        ("truefalse", "Đúng sai thủ đô"),
        ("shortanswer", "Trả lời ngắn thủ đô"),
        ("numerical", "Số 7/2"),
    ] {
        let created = svc
            .create_question(&admin, question_input(bank.id, qtype, name))
            .await
            .unwrap_or_else(|err| panic!("tao cau hoi {qtype}: {err:?}"));
        assert_eq!(created.version, 1);
        assert_eq!(created.qtype, QuestionType::parse(qtype).unwrap());
        assert_eq!(created.schema_version, 1);
        assert_eq!(created.status, QuestionStatus::Active);
        assert_eq!(created.created_by, Some(fx.admin_a));
        ids.push(created.id);
    }
    let mc_id = ids[0];
    let tf_id = ids[1];
    let num_id = ids[3];

    // Payload numerical luu Decimal dang chuoi trong JSONB
    let num_row: Value = sqlx::query_scalar(
        "select payload from roodle_question where org_id = $1 and id = $2",
    )
    .bind(fx.org_a.get())
    .bind(num_id)
    .fetch_one(&pool)
    .await
    .expect("doc payload numerical");
    assert_eq!(num_row["answer"], "3.5");
    assert_eq!(num_row["tolerance"], "0.01");

    // --- Validate payload sai o service: tu choi, khong ghi DB ---------------
    let before_count: i64 =
        sqlx::query_scalar("select count(*) from roodle_question where org_id = $1")
            .bind(fx.org_a.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut bad = question_input(bank.id, "truefalse", "Sai schema");
    bad.payload = json!({"prompt": "x", "correct": true, "unknown": 1});
    let err = svc
        .create_question(&admin, bad.clone())
        .await
        .expect_err("payload field lạ phải bị từ chối");
    assert!(
        matches!(
            err,
            AppError::Domain(DomainError::InvalidValue {
                field: "payload",
                ..
            })
        ),
        "{err:?}"
    );
    bad.payload = valid_payload("truefalse");
    bad.schema_version = Some(2);
    let err = svc
        .create_question(&admin, bad)
        .await
        .expect_err("schema_version 2 phải bị từ chối");
    assert!(
        matches!(
            err,
            AppError::Domain(DomainError::InvalidValue {
                field: "schema_version",
                ..
            })
        ),
        "{err:?}"
    );
    let after_count: i64 =
        sqlx::query_scalar("select count(*) from roodle_question where org_id = $1")
            .bind(fx.org_a.get())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after_count, before_count, "payload sai khong duoc ghi DB");

    // --- Doc / liet ke / loc qtype -------------------------------------------
    let got_mc = svc.get_question(&student, mc_id).await.expect("doc cau hoi");
    assert_eq!(got_mc.name, "Trắc nghiệm 2+2");
    let all = svc
        .list_questions(&admin, bank.id, None)
        .await
        .expect("list cau hoi");
    assert_eq!(all.len(), 4);
    let only_num = svc
        .list_questions(&admin, bank.id, Some(QuestionType::Numerical))
        .await
        .expect("list theo qtype");
    assert_eq!(only_num.len(), 1);
    assert_eq!(only_num[0].id, num_id);

    // --- Sua cau hoi: version 2 + lich su ------------------------------------
    let v2_payload = json!({
        "prompt": "2 + 2 = ? (sửa)",
        "choices": [
            {"id": "a", "text": "4", "correct": true},
            {"id": "b", "text": "5", "correct": false}
        ]
    });
    let updated_q = svc
        .update_question(
            &admin,
            UpdateQuestionInput {
                question_id: mc_id,
                qtype: "multichoice".to_string(),
                name: "Trắc nghiệm 2+2 (v2)".to_string(),
                payload: v2_payload.clone(),
                schema_version: Some(1),
                status: QuestionStatus::Active,
                expected_version: 1,
                change_reason: Some("Sửa đáp án và đề".to_string()),
            },
        )
        .await
        .expect("sua cau hoi v1 -> v2");
    assert_eq!(updated_q.version, 2);
    assert_eq!(updated_q.name, "Trắc nghiệm 2+2 (v2)");
    assert_eq!(updated_q.payload["prompt"], "2 + 2 = ? (sửa)");
    assert_eq!(updated_q.payload["choices"].as_array().unwrap().len(), 2);

    // version cu -> 409 Conflict
    let conflict = svc
        .update_question(
            &admin,
            UpdateQuestionInput {
                question_id: mc_id,
                qtype: "multichoice".to_string(),
                name: "Xung đột version".to_string(),
                payload: v2_payload.clone(),
                schema_version: Some(1),
                status: QuestionStatus::Active,
                expected_version: 1,
                change_reason: None,
            },
        )
        .await
        .expect_err("expected_version cu phai Conflict");
    assert!(
        matches!(conflict, AppError::Conflict { .. }),
        "{conflict:?}"
    );

    // Hai request sua dong thoi cung expected_version=2 -> dung 1 thang, 1 Conflict
    let input_a = UpdateQuestionInput {
        question_id: mc_id,
        qtype: "multichoice".to_string(),
        name: "Bản A".to_string(),
        payload: v2_payload.clone(),
        schema_version: Some(1),
        status: QuestionStatus::Active,
        expected_version: 2,
        change_reason: Some("Concurrent A".to_string()),
    };
    let input_b = UpdateQuestionInput {
        name: "Bản B".to_string(),
        change_reason: Some("Concurrent B".to_string()),
        ..input_a.clone()
    };
    let (res_a, res_b) = tokio::join!(
        svc.update_question(&admin, input_a),
        svc.update_question(&admin, input_b)
    );
    let ok_count = [&res_a, &res_b].iter().filter(|r| r.is_ok()).count();
    let conflict_count = [&res_a, &res_b]
        .iter()
        .filter(|r| matches!(r, Err(AppError::Conflict { .. })))
        .count();
    assert_eq!(
        (ok_count, conflict_count),
        (1, 1),
        "dong thoi cung version: {res_a:?} / {res_b:?}"
    );
    let winner = res_a.or(res_b).expect("co 1 request thanh cong");
    assert_eq!(winner.version, 3);

    // Lich su version: 1 (tao), 2 (sua), 3 (concurrent)
    let versions = svc
        .question_versions(&student, mc_id)
        .await
        .expect("lich su version");
    assert_eq!(versions.len(), 3, "phai giu du 3 snapshot");
    assert_eq!(
        versions.iter().map(|v| v.version).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(versions[0].name, "Trắc nghiệm 2+2");
    assert_eq!(versions[0].payload["prompt"], "2 + 2 = ?");
    assert_eq!(versions[0].payload["choices"].as_array().unwrap().len(), 3);
    assert_eq!(versions[0].change_reason.as_deref(), Some("create"));
    assert_eq!(versions[1].name, "Trắc nghiệm 2+2 (v2)");
    assert_eq!(versions[1].payload["prompt"], "2 + 2 = ? (sửa)");
    assert_eq!(versions[1].change_reason.as_deref(), Some("Sửa đáp án và đề"));
    assert_eq!(versions[2].version, 3);
    assert_eq!(versions[2].name, winner.name);
    assert_eq!(versions[2].changed_by, Some(fx.admin_a));
    // Snapshot v1 khong bi ghi de khi sua
    let db_snapshot_v1: Value = sqlx::query_scalar(
        "select payload from roodle_question_version \
         where org_id = $1 and question_id = $2 and version = 1",
    )
    .bind(fx.org_a.get())
    .bind(mc_id)
    .fetch_one(&pool)
    .await
    .expect("doc snapshot v1");
    assert_eq!(db_snapshot_v1["prompt"], "2 + 2 = ?");

    // --- Xoa mem cau hoi ------------------------------------------------------
    svc.delete_question(&admin, tf_id)
        .await
        .expect("xoa mem cau hoi");
    assert!(matches!(
        svc.get_question(&admin, tf_id).await,
        Err(AppError::NotFound)
    ));
    let remaining = svc
        .list_questions(&admin, bank.id, None)
        .await
        .expect("list sau xoa");
    assert_eq!(remaining.len(), 3);
    assert!(remaining.iter().all(|q| q.id != tf_id));
    // Van doc duoc lich su cua cau hoi da xoa mem
    let tf_versions = svc
        .question_versions(&admin, tf_id)
        .await
        .expect("lich su cau hoi da xoa mem");
    assert_eq!(tf_versions.len(), 1);

    // --- Phan quyen -----------------------------------------------------------
    assert!(matches!(
        svc.create_bank(
            &student,
            CreateBankInput {
                course_id: Some(fx.course_a),
                name: "Student khong duoc tao".to_string(),
                visibility: BankVisibility::Private,
            },
        )
        .await,
        Err(AppError::Forbidden { .. })
    ));
    assert!(matches!(
        svc.list_questions(&outsider, bank.id, None).await,
        Err(AppError::Forbidden { .. })
    ));
    let anon_err = svc
        .get_bank(&anon, bank.id)
        .await
        .expect_err("anon phai bi tu choi");
    assert_eq!(anon_err.http_status(), 401, "{anon_err:?}");
    // Khac org -> NotFound (scope org)
    assert!(matches!(
        svc.get_bank(&admin_b, bank.id).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        svc.get_question(&admin_b, mc_id).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        svc.question_versions(&admin_b, mc_id).await,
        Err(AppError::NotFound)
    ));

    // --- Xoa mem bank ---------------------------------------------------------
    svc.delete_bank(&admin, bank.id)
        .await
        .expect("xoa mem bank");
    assert!(matches!(
        svc.get_bank(&admin, bank.id).await,
        Err(AppError::NotFound)
    ));
    assert!(matches!(
        svc.create_question(&admin, question_input(bank.id, "truefalse", "Sau khi xoa bank"))
            .await,
        Err(AppError::NotFound)
    ));
    let banks_after = svc
        .list_banks(&admin, Some(fx.course_a))
        .await
        .expect("list bank sau xoa");
    assert!(banks_after.is_empty());
    // Bank cap org con lai van doc duoc
    assert_eq!(
        svc.get_bank(&admin, org_bank.id)
            .await
            .expect("doc org bank")
            .id,
        org_bank.id
    );

    // --- Audit da ghi cho cac mutation ---------------------------------------
    let audit_actions: Vec<String> = sqlx::query_scalar(
        "select distinct action from roodle_audit_log where org_id = $1 order by action",
    )
    .bind(fx.org_a.get())
    .fetch_all(&pool)
    .await
    .expect("doc audit action");
    for action in [
        "question_bank.create",
        "question_bank.update",
        "question_bank.delete",
        "question.create",
        "question.update",
        "question.delete",
    ] {
        assert!(
            audit_actions.iter().any(|a| a == action),
            "thieu audit action {action}: {audit_actions:?}"
        );
    }

    println!(
        "qbank: service CRUD + version history OK (versions=3, conflict=409, \
         concurrent=1 ok/1 conflict, audit actions={})",
        audit_actions.len()
    );
    pool.close().await;
}
