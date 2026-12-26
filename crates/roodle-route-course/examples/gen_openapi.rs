//! Sinh `docs/openapi.yaml` từ DTO/handler đã chú thích `utoipa`.
//!
//! Chạy:
//! `./scripts/cargo.sh run -p roodle-route-course --example gen_openapi > docs/openapi.yaml`
//!
//! Phần `base` (info, server `/`, security scheme `bearerAuth`) khớp với
//! `roodle_http_common::api::openapi::base_openapi` mà server dùng cho endpoint
//! runtime `GET /api/v1/openapi.json`.

use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityRequirement, SecurityScheme};
use utoipa::openapi::{Components, Info, OpenApi, Paths, Server};

const DESCRIPTION: &str = "REST /api/v1 cho core LMS Roodle (identity, course, enrollment). Lỗi trả application/problem+json; xác thực bằng session cookie hoặc API token Bearer.";

fn main() {
    let mut info = Info::new("Roodle Core LMS API", env!("CARGO_PKG_VERSION"));
    info.description = Some(DESCRIPTION.to_string());
    let mut doc = OpenApi::new(info, Paths::new());
    doc.servers = Some(vec![Server::new("/")]);
    let mut components = Components::new();
    components.add_security_scheme(
        "bearerAuth",
        SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
    );
    doc.components = Some(components);
    doc.security = Some(vec![SecurityRequirement::new(
        "bearerAuth",
        Vec::<String>::new(),
    )]);

    doc.merge(roodle_route_identity::openapi());
    doc.merge(roodle_route_course::openapi());
    let yaml = serde_yaml::to_string(&doc).expect("serialize OpenAPI YAML");
    print!("{yaml}");
}
