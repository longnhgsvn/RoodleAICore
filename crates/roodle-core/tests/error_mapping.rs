//! Test ánh xạ lỗi -> `application/problem+json`: status, `type`, `code`,
//! `errors[]`, `instance`, và không leak chi tiết hạ tầng.

use roodle_core::error::problem_type;
use roodle_core::{
    AppError, DomainError, InfraError, Lang, ProblemDetails, PROBLEM_JSON_CONTENT_TYPE,
};
use serde_json::Value;

fn parse(error: &AppError, instance: Option<&str>) -> Value {
    serde_json::from_str(&error.problem_json(instance)).expect("valid problem json")
}

#[test]
fn content_type_is_rfc9457() {
    assert_eq!(PROBLEM_JSON_CONTENT_TYPE, "application/problem+json");
    assert_eq!(problem_type("not_found"), "urn:roodle:problem:not_found");
}

#[test]
fn domain_errors_map_status_code_and_type() {
    let cases: Vec<(DomainError, u16, &str)> = vec![
        (
            DomainError::invalid_value("email", "khong-phai-email"),
            422,
            "invalid_value",
        ),
        (DomainError::not_found("course", 7), 404, "not_found"),
        (
            DomainError::conflict("user", "duplicate email"),
            409,
            "conflict",
        ),
        (DomainError::forbidden("not a teacher"), 403, "forbidden"),
        (DomainError::Unauthenticated, 401, "unauthenticated"),
        (
            DomainError::rule_violation("publish", "course is missing a title"),
            422,
            "rule_violation",
        ),
        (
            DomainError::invalid_transition("course", "archived", "draft"),
            409,
            "invalid_transition",
        ),
        (DomainError::MoneyOverflow, 422, "money_overflow"),
    ];
    for (domain, status, code) in cases {
        let app: AppError = domain.into();
        assert_eq!(app.http_status(), status, "status of {code}");
        assert_eq!(app.code(), code);
        let json = parse(&app, Some("/api/v1/x"));
        assert_eq!(json["status"], status);
        assert_eq!(json["code"], code);
        assert_eq!(json["type"], format!("urn:roodle:problem:{code}"));
        assert_eq!(json["instance"], "/api/v1/x");
        assert!(json["title"].as_str().is_some_and(|t| !t.is_empty()));
    }
}

#[test]
fn invalid_value_exposes_field_errors() {
    let app = AppError::from(DomainError::invalid_value("status", "khong-ro"));
    let json = parse(&app, None);
    assert!(json.get("instance").is_none());
    let errors = json["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["field"], "status");
    assert_eq!(errors[0]["code"], "invalid_value");
    assert!(errors[0]["message"].as_str().unwrap().contains("khong-ro"));
}

#[test]
fn infra_error_hides_internal_detail() {
    let app = AppError::from(InfraError::database(
        "insert submission",
        "duplicate key; host=db.lab password=supersecret",
    ));
    assert_eq!(app.http_status(), 500);
    assert!(app.is_server_error());
    let raw = app.problem_json(Some("/api/v1/submissions"));
    assert!(!raw.contains("supersecret"), "leak secret: {raw}");
    assert!(!raw.contains("host=db.lab"), "leak host: {raw}");
    assert!(!raw.contains("duplicate key"), "leak sql detail: {raw}");
    let json = parse(&app, Some("/api/v1/submissions"));
    assert_eq!(json["status"], 500);
    assert_eq!(json["title"], "System error");
    assert!(json.get("detail").is_none());
    // Chi tiết đầy đủ vẫn còn để ghi log nội bộ.
    assert!(app.log_detail().contains("insert submission"));
}

#[test]
fn infra_unavailable_and_timeout_are_503() {
    let unavailable = AppError::from(InfraError::Unavailable {
        service: "database",
    });
    assert_eq!(unavailable.http_status(), 503);
    let timeout = AppError::from(InfraError::Timeout {
        operation: "load course",
    });
    assert_eq!(timeout.http_status(), 503);
    assert_eq!(parse(&unavailable, None)["status"], 503);
}

#[test]
fn internal_error_is_generic() {
    let app = AppError::internal("panic in template XYZ");
    let raw = app.problem_json(None);
    assert!(!raw.contains("panic"));
    assert!(!raw.contains("XYZ"));
    let json = parse(&app, None);
    assert_eq!(json["status"], 500);
    assert_eq!(json["code"], "internal_error");
}

#[test]
fn problem_details_deserializes_back() {
    let app = AppError::from(DomainError::not_found("user", 42));
    let json = app.problem_json(Some("/api/v1/users/42"));
    let problem: ProblemDetails = serde_json::from_str(&json).unwrap();
    assert_eq!(problem.status, 404);
    assert_eq!(problem.code.as_deref(), Some("not_found"));
    assert_eq!(problem.instance.as_deref(), Some("/api/v1/users/42"));
    assert_eq!(problem.type_uri, "urn:roodle:problem:not_found");
}

fn parse_lang(error: &AppError, lang: Lang, instance: Option<&str>) -> Value {
    serde_json::from_str(&error.problem_json_lang(lang, instance)).expect("valid problem json")
}

#[test]
fn problem_json_401_403_404_409_422_follow_request_lang() {
    let cases: Vec<(AppError, u16, &str)> = vec![
        (AppError::Unauthorized, 401, "unauthorized"),
        (
            AppError::forbidden("not allowed: missing permission"),
            403,
            "forbidden",
        ),
        (
            AppError::from(DomainError::not_found("course", 9)),
            404,
            "not_found",
        ),
        (
            AppError::conflict("version conflict: expected 3"),
            409,
            "conflict",
        ),
        (
            AppError::unprocessable("invalid value for email: bad"),
            422,
            "unprocessable",
        ),
    ];
    for (error, status, code) in cases {
        let en = parse_lang(&error, Lang::En, Some("/api/v1/x"));
        let vi = parse_lang(&error, Lang::Vi, Some("/api/v1/x"));
        assert_eq!(en["status"], status, "{code}");
        assert_eq!(vi["status"], status, "{code}");
        assert_eq!(en["code"], code, "{code}");
        assert_eq!(vi["code"], code, "{code}");
        assert_eq!(en["title"], error.title(), "{code} en title");
        assert_ne!(
            en["title"], vi["title"],
            "{code}: title must differ between en and vi"
        );
        assert!(en["title"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(vi["title"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(
            vi["title"].as_str().unwrap().chars().any(|c| !c.is_ascii()),
            "{code}: vi title must be Vietnamese: {}",
            vi["title"]
        );
        assert_eq!(
            en["detail"].is_string(),
            vi["detail"].is_string(),
            "{code}: detail presence must match"
        );
        if let (Some(en_detail), Some(vi_detail)) = (en["detail"].as_str(), vi["detail"].as_str()) {
            assert_ne!(en_detail, vi_detail, "{code}: detail must differ");
        }
    }
}

#[test]
fn problem_json_5xx_never_leaks_detail_in_any_lang() {
    let app = AppError::internal("SELECT password FROM secret");
    for lang in [Lang::En, Lang::Vi] {
        let json = parse_lang(&app, lang, Some("/api/v1/x"));
        assert_eq!(json["status"], 500);
        assert!(json.get("detail").is_none(), "{lang:?}: {json}");
        assert!(!json.to_string().contains("password"));
        assert!(!json.to_string().contains("SELECT"));
    }
    let vi = parse_lang(&app, Lang::Vi, None);
    assert_eq!(vi["title"], roodle_core::i18n::tr(Lang::Vi, "error.system"));
}
