//! `roodle-route-assessment` — tầng route miền đánh giá (ADR 0001 tầng route).
//!
//! Bước roadmap `assessment-api-views` (P4, order 41).
//!
//! - [`auth`]: port [`AssessmentAuthProvider`], extractor [`ApiContext`] /
//!   [`PageContext`] và helper `application/problem+json`.
//! - [`dto`]: DTO HTTP riêng; parse RFC3339/`Decimal` ở biên.
//! - [`api`]: router REST `/api/v1/assignments`, `/api/v1/gradebook`,
//!   `/api/v1/attendance`, `/api/v1/quizzes`. Handler **không SQL**: mọi thao
//!   tác đi qua service của `roodle-assessment`.
//! - [`pages`]: router SSR Askama (reference UI) `/assessment/...` cho
//!   teacher/student, form có CSRF; gọi cùng service và map sang view-model của
//!   `roodle-views-assessment`.
//!
//! Kiểm chứng: `tests/assessment_api_views.rs` (API REST + SSR thật trên DB
//! lab, CSRF form, RBAC/org isolation, OpenAPI) và
//! `crates/roodle-views-assessment/tests/render.rs` (template compile/render).

pub mod api;
pub mod auth;
pub mod dto;
pub mod pages;

pub use api::{api_router, api_router_without_fallback, openapi, AssessmentApiState};
pub use auth::{
    problem_response, ApiContext, AssessmentAuthProvider, AuthContext, AuthFuture, PageContext,
    CSRF_HEADER,
};
pub use pages::{pages_router, AssessmentPagesState};
