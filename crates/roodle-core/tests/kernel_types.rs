//! Test hợp đồng công khai của kernel `roodle-core` như một crate tiêu thụ bên
//! ngoài (chỉ dùng API export ở crate root).

use chrono::{TimeZone, Utc};
use roodle_core::{
    ActivityId, ActivityStatus, AppError, AppResult, AttemptId, AttemptStatus, Capability, Clock,
    CourseId, CourseStatus, Currency, DomainError, EnrollmentStatus, FixedClock, Money, OrgId,
    Page, Pagination, Permission, QuestionId, RequestContext, Scope, SubmissionId,
    SubmissionStatus, UserId, DEFAULT_LIMIT, KERNEL_VERSION, MAX_LIMIT,
};
use uuid::Uuid;

#[test]
fn ids_parse_display_and_serde() {
    assert_eq!("12".parse::<OrgId>().unwrap(), OrgId::new(12));
    assert_eq!("12".parse::<UserId>().unwrap().get(), 12);
    assert_eq!("12".parse::<CourseId>().unwrap().get(), 12);
    assert_eq!("12".parse::<ActivityId>().unwrap().get(), 12);
    assert_eq!("12".parse::<SubmissionId>().unwrap().get(), 12);
    assert_eq!("12".parse::<QuestionId>().unwrap().get(), 12);
    assert_eq!("12".parse::<AttemptId>().unwrap().get(), 12);

    assert!(OrgId::try_new(0).is_err());
    assert!("-1".parse::<CourseId>().is_err());

    let json = serde_json::to_string(&CourseId::new(99)).unwrap();
    assert_eq!(json, "99");
    let back: CourseId = serde_json::from_str(&json).unwrap();
    assert_eq!(back, CourseId::new(99));
}

#[test]
fn money_and_currency_behaviour() {
    let fee = Money::new(2_500_000, Currency::Vnd);
    let paid = Money::new(1_000_000, Currency::Vnd);
    let remaining = fee.checked_sub(paid).unwrap();
    assert_eq!(remaining.amount_minor(), 1_500_000);
    assert_eq!(remaining.currency(), Currency::Vnd);
    assert_eq!(remaining.to_decimal_string(), "1500000 VND");

    let usd = Money::new(1500, Currency::Usd);
    assert_eq!(usd.to_decimal_string(), "15.00 USD");
    assert!(matches!(
        fee.checked_add(usd),
        Err(DomainError::CurrencyMismatch { .. })
    ));

    let json = serde_json::to_value(usd).unwrap();
    assert_eq!(json["amount_minor"], 1500);
    assert_eq!(json["currency"], "USD");
}

#[test]
fn status_enums_parse_and_serialize_stable() {
    assert_eq!(
        CourseStatus::parse("published").unwrap(),
        CourseStatus::Published
    );
    assert_eq!(
        serde_json::to_string(&CourseStatus::Archived).unwrap(),
        "\"archived\""
    );
    assert_eq!(
        serde_json::to_string(&EnrollmentStatus::Active).unwrap(),
        "\"active\""
    );
    assert_eq!(
        serde_json::to_string(&ActivityStatus::Hidden).unwrap(),
        "\"hidden\""
    );
    assert_eq!(
        serde_json::to_string(&SubmissionStatus::Graded).unwrap(),
        "\"graded\""
    );
    assert_eq!(
        serde_json::to_string(&AttemptStatus::InProgress).unwrap(),
        "\"in_progress\""
    );
    assert!(AttemptStatus::parse("in-progress").is_err());
}

#[test]
fn request_context_and_clock() {
    let at = Utc.with_ymd_and_hms(2026, 12, 25, 23, 0, 0).unwrap();
    let clock = FixedClock::new(at);
    let ctx = RequestContext::new(
        Uuid::nil(),
        OrgId::new(1),
        Some(UserId::new(2)),
        clock.now(),
    );
    assert_eq!(ctx.org_id, OrgId::new(1));
    assert_eq!(ctx.actor_id, Some(UserId::new(2)));
    assert_eq!(ctx.now, at);
    assert!(ctx.is_authenticated());
    assert_eq!(ctx.require_actor().unwrap(), UserId::new(2));

    let anon = RequestContext::anonymous(OrgId::new(1));
    assert!(matches!(
        anon.require_actor(),
        Err(DomainError::Unauthenticated)
    ));

    let json = serde_json::to_string(&ctx).unwrap();
    let back: RequestContext = serde_json::from_str(&json).unwrap();
    assert_eq!(back, ctx);
}

#[test]
fn pagination_and_page_contract() {
    assert_eq!(DEFAULT_LIMIT, 20);
    assert_eq!(MAX_LIMIT, 100);
    let pagination = Pagination::new(25, 50).unwrap();
    assert_eq!(pagination.window(), 50..75);
    assert_eq!(pagination.next().offset, 75);
    assert!(Pagination::new(0, 0).is_err());
    assert_eq!(Pagination::clamped(Some(500), None).limit, MAX_LIMIT);

    let page: Page<ActivityId> = Page::new(
        vec![ActivityId::new(1), ActivityId::new(2)],
        Some(3),
        Pagination::new(2, 0).unwrap(),
    );
    assert_eq!(page.has_more(), Some(true));
    let json = serde_json::to_value(&page).unwrap();
    assert_eq!(json["items"][1], 2);
    assert_eq!(json["total"], 3);
}

#[test]
fn capability_scope_permission_contract() {
    assert_eq!(
        Capability::parse("course.create").unwrap(),
        Capability::CourseCreate
    );
    assert_eq!(Capability::CourseCreate.as_str(), "course.create");
    assert_eq!(
        "course.create".parse::<Capability>().unwrap(),
        Capability::CourseCreate
    );
    assert!(Capability::parse("course.create2").is_err());
    assert_eq!(Capability::ALL.len(), 20);

    assert!(Scope::Org.covers(Scope::Course));
    assert!(!Scope::Course.covers(Scope::Org));
    let grant = Permission::new(Capability::CourseUpdate, Scope::Course);
    assert!(grant.satisfies(Permission::new(Capability::CourseUpdate, Scope::Course)));
    assert!(!grant.satisfies(Permission::new(Capability::CourseUpdate, Scope::Org)));
    assert_eq!(grant.to_string(), "course.update@course");
}

#[test]
fn app_error_result_alias_and_kernel_version() {
    fn load(ok: bool) -> AppResult<OrgId> {
        if ok {
            Ok(OrgId::new(1))
        } else {
            Err(DomainError::not_found("org", 1).into())
        }
    }
    assert_eq!(load(true).unwrap(), OrgId::new(1));
    let error = load(false).unwrap_err();
    assert_eq!(error.http_status(), 404);
    assert!(!error.is_server_error());
    assert_eq!(KERNEL_VERSION, "0.1.0");
    let _: AppError = AppError::Unauthorized;
}
