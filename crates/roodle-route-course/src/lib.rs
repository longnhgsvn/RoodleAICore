//! `roodle-route-course` — tầng route miền khóa học (ADR 0001 tầng route).
//!
//! - [`auth`]: port [`CourseAuthProvider`], extractor [`ApiContext`] và helper
//!   `application/problem+json`. Router không phụ thuộc chéo route khác hay
//!   `roodle-identity`; composition root cài provider bằng `AuthService`.
//! - [`dto`]: DTO HTTP riêng, parse chuỗi thời gian/trạng thái ở biên.
//! - [`api`]: router REST `/api/v1/categories`, `/api/v1/courses` (kèm
//!   publish/archive và sections). Handler không SQL — mọi thao tác đi qua
//!   `roodle_course::CourseService` (authorize, validate, transaction,
//!   optimistic lock version).
//! - [`pages`]: router SSR Askama (reference UI) `/courses`, `/course/{id}`,
//!   `/course/{id}/content/{activity_id}` + form CSRF; gọi cùng service,
//!   map sang view-model của `roodle-views-course`.
//!
//! Kiểm chứng: `tests/course_api.rs` (integration DB thật + cursor pagination;
//! 409 version conflict; problem+json), `tests/content_views.rs` (render
//! Askama + smoke trang `/courses`, `/course/{id}` trả 200 + CSRF form).

pub mod api;
pub mod auth;
pub mod dto;
pub mod pages;

pub use api::{api_router, api_router_without_fallback, openapi, CourseApiState};
pub use auth::{
    problem_response, ApiContext, AuthContext, AuthFuture, CourseAuthProvider, PageContext,
    CSRF_HEADER,
};
pub use pages::{pages_router, CoursePagesState};
