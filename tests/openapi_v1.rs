// Kiểm chứng OpenAPI cho REST `/api/v1` (roadmap `openapi-v1-foundation`,
// P3 order 33).
//
// File nguồn ở gốc repo; crate `roodle-route-course` nhúng qua
// `crates/roodle-route-course/tests/openapi_v1.rs`:
//
// ```bash
// ./scripts/cargo.sh test -p roodle-route-course --test openapi_v1 \
//   -- --nocapture --test-threads=1
// ```
//
// Kiểm chứng:
// - Tài liệu OpenAPI sinh từ DTO/handler (`utoipa`) hợp lệ, đủ path/method.
// - Mọi property snake_case; mọi trường thời gian có format `date-time`.
// - Cursor pagination có `cursor` + `limit` với `maximum = 100`.
// - `docs/openapi.json` is valid OpenAPI 3.1 and contains the Bearer security
//   scheme and `ProblemDetails` schema.

use serde_json::{json, Value};

const EXPECTED_PATHS: &[(&str, &[&str])] = &[
    ("/api/v1/auth/login", &["post"]),
    ("/api/v1/auth/logout", &["post"]),
    ("/api/v1/users", &["get", "post"]),
    ("/api/v1/users/{user_id}", &["get", "patch"]),
    ("/api/v1/users/{user_id}/disable", &["post"]),
    ("/api/v1/roles", &["get", "post"]),
    ("/api/v1/roles/{role_id}", &["get", "patch", "delete"]),
    ("/api/v1/orgs", &["get", "post"]),
    ("/api/v1/orgs/{org_id}", &["get", "patch"]),
    ("/api/v1/cohorts", &["get", "post"]),
    ("/api/v1/cohorts/{cohort_id}", &["get", "patch", "delete"]),
    ("/api/v1/cohorts/{cohort_id}/members", &["get", "post"]),
    (
        "/api/v1/cohorts/{cohort_id}/members/{user_id}",
        &["delete"],
    ),
    ("/api/v1/categories", &["get", "post"]),
    ("/api/v1/categories/{category_id}", &["get", "patch"]),
    ("/api/v1/courses", &["get", "post"]),
    ("/api/v1/courses/{course_id}", &["get", "patch"]),
    ("/api/v1/courses/{course_id}/publish", &["post"]),
    ("/api/v1/courses/{course_id}/archive", &["post"]),
    ("/api/v1/courses/{course_id}/sections", &["get", "post"]),
    (
        "/api/v1/courses/{course_id}/sections/{section_id}",
        &["patch"],
    ),
    ("/api/v1/courses/{course_id}/enrollments", &["get", "post"]),
    (
        "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/suspend",
        &["post"],
    ),
    (
        "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/resume",
        &["post"],
    ),
    (
        "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/complete",
        &["post"],
    ),
    (
        "/api/v1/courses/{course_id}/enrollments/{enrollment_id}/withdraw",
        &["post"],
    ),
];

fn merged_route_document() -> Value {
    let mut doc = roodle_route_identity::openapi();
    doc.merge(roodle_route_course::openapi());
    serde_json::to_value(&doc).expect("serialize OpenAPI JSON")
}

fn is_snake_case(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn check_schema_properties(schema: &Value, path: &str) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            assert!(
                is_snake_case(name),
                "property không snake_case tại {path}: {name}"
            );
            if name.ends_with("_at") {
                assert_eq!(
                    property.get("format").and_then(Value::as_str),
                    Some("date-time"),
                    "trường {path}.{name} phải format date-time (RFC3339): {property}"
                );
            }
            check_schema_properties(property, &format!("{path}.{name}"));
        }
    }
    if let Some(items) = schema.get("items") {
        check_schema_properties(items, &format!("{path}[]"));
    }
    if let Some(all_of) = schema.get("allOf").and_then(Value::as_array) {
        for (index, item) in all_of.iter().enumerate() {
            check_schema_properties(item, &format!("{path}.allOf[{index}]"));
        }
    }
}

fn check_operation_docs(doc: &Value) {
    let paths = doc["paths"]
        .as_object()
        .unwrap_or_else(|| panic!("thiếu paths: {doc}"));
    for (path, methods) in EXPECTED_PATHS {
        let item = paths
            .get(*path)
            .unwrap_or_else(|| panic!("thiếu path {path} trong OpenAPI"));
        for method in *methods {
            let op = item
                .get(*method)
                .unwrap_or_else(|| panic!("thiếu {method} {path}"));
            assert!(
                op["operationId"].as_str().is_some_and(|v| !v.is_empty()),
                "thiếu operationId cho {method} {path}"
            );
            assert!(
                op["tags"]
                    .as_array()
                    .is_some_and(|tags| !tags.is_empty()),
                "thiếu tag cho {method} {path}"
            );
            assert!(
                op["responses"].get("401").is_some(),
                "thiếu response 401 cho {method} {path}"
            );
            // Login công khai (không có session/bearer); các endpoint còn lại
            // bắt buộc 403 + security bearerAuth.
            if *path == "/api/v1/auth/login" {
                continue;
            }
            assert!(
                op["responses"].get("403").is_some(),
                "thiếu response 403 cho {method} {path}"
            );
            let security = op["security"].as_array().unwrap_or(&Vec::new()).clone();
            assert!(
                security
                    .iter()
                    .any(|item| item.get("bearerAuth").is_some()),
                "thiếu security bearerAuth cho {method} {path}"
            );
        }
    }
}

#[test]
fn openapi_schema_hop_le_snake_case_rfc3339_va_cursor_limit_100() {
    let doc = merged_route_document();
    assert_eq!(doc["openapi"], "3.1.0", "phải là OpenAPI 3.1");
    assert!(doc["info"]["title"].is_string());
    check_operation_docs(&doc);

    let schemas = doc["components"]["schemas"]
        .as_object()
        .expect("phải có components.schemas");
    for (name, schema) in schemas {
        check_schema_properties(schema, name);
    }
    let problem = &schemas["ProblemDetails"];
    for field in ["type", "title", "status", "code"] {
        assert!(
            problem["properties"].get(field).is_some(),
            "ProblemDetails thiếu {field}: {problem}"
        );
    }

    // Cursor pagination: các list endpoint dùng cursor + limit maximum 100.
    for path in [
        "/api/v1/courses",
        "/api/v1/categories",
        "/api/v1/courses/{course_id}/enrollments",
    ] {
        let params = doc["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("thiếu parameters cho {path}"));
        let cursor = params
            .iter()
            .find(|p| p["name"] == "cursor" && p["in"] == "query")
            .unwrap_or_else(|| panic!("thiếu cursor cho {path}"));
        assert_eq!(cursor["schema"]["type"], "integer");
        let limit = params
            .iter()
            .find(|p| p["name"] == "limit" && p["in"] == "query")
            .unwrap_or_else(|| panic!("thiếu limit cho {path}"));
        assert_eq!(
            limit["schema"]["maximum"], 100,
            "limit phải có maximum=100 tại {path}: {limit}"
        );
        let response = &doc["paths"][path]["get"]["responses"]["200"]["content"];
        assert!(
            response
                .get("application/json")
                .is_some_and(|body| body["schema"].is_object()),
            "thiếu schema response 200 cho {path}"
        );
    }

    // Request body và response lỗi đều tham chiếu ProblemDetails.
    let create_course = &doc["paths"]["/api/v1/courses"]["post"];
    assert_eq!(
        create_course["responses"]["422"]["content"]["application/json"]["schema"]
            ["$ref"],
        "#/components/schemas/ProblemDetails"
    );
    let request_schema = &create_course["requestBody"]["content"]["application/json"]["schema"];
    assert!(
        request_schema["$ref"]
            .as_str()
            .is_some_and(|value| value.ends_with("/CreateCourseRequest")),
        "requestBody phải là CreateCourseRequest: {request_schema}"
    );
    // RFC3339 trong request body (String được chú thích format DateTime).
    let create_schema = &schemas["CreateCourseRequest"]["properties"];
    for field in ["start_at", "end_at"] {
        assert_eq!(
            create_schema[field]["format"], "date-time",
            "CreateCourseRequest.{field} phải date-time: {create_schema}"
        );
    }
    assert_eq!(
        schemas["CourseResponse"]["properties"]["created_at"]["format"],
        "date-time"
    );
}

#[test]
fn docs_openapi_json_hop_le_va_du_security_problem() {
    let raw = include_str!("../docs/openapi.json");
    let doc: Value = serde_json::from_str(raw).expect("docs/openapi.json phải là JSON hợp lệ");
    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(
        doc["components"]["securitySchemes"]["bearerAuth"]["type"], "http"
    );
    assert_eq!(
        doc["components"]["securitySchemes"]["bearerAuth"]["scheme"], "bearer"
    );
    assert!(doc["components"]["schemas"]["ProblemDetails"].is_object());
    check_operation_docs(&doc);
    let paths = doc["paths"].as_object().unwrap();
    for (path, _) in EXPECTED_PATHS {
        assert!(
            paths.contains_key(*path),
            "docs/openapi.json thiếu path {path}"
        );
    }
    assert_eq!(
        json!(doc["paths"]["/api/v1/courses"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "limit")
            .unwrap()["schema"]["maximum"]),
        json!(100)
    );
}
