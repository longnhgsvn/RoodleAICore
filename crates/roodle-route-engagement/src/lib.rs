//! `roodle-route-engagement` — tầng route miền tương tác (ADR 0001 tầng route).
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! - [`auth`]: port [`EngagementAuthProvider`], extractor `ApiContext` /
//!   `PageContext` và helper `application/problem+json`.
//! - [`api`]: router REST `/api/v1/notifications` và `/api/v1/calendar/events`.
//!   Handler **không SQL**: mọi thao tác đi qua service `roodle-engagement`.
//! - [`pages`]: router SSR Askama (reference UI) `/notifications`, `/calendar`;
//!   form POST có CSRF; gọi cùng service, map sang view-model
//!   `roodle-views-engagement`.
//!
//! Kiểm chứng: `tests/notification.rs` (nguồn chính ở gốc repo, nhúng qua
//! `crates/roodle-route-engagement/tests/notification.rs`).

pub mod api;
pub mod auth;
pub mod pages;

pub use api::{
    api_router, api_router_without_fallback, openapi, EngagementApiState, EngagementOpenApi,
};
pub use auth::{
    check_form_csrf, problem_response, ApiContext, AuthContext, AuthFuture, EngagementAuthProvider,
    PageContext, CSRF_HEADER,
};
pub use pages::{pages_router, EngagementPagesState};
