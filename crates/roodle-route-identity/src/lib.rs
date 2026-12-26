//! `roodle-route-identity` — adapter HTTP cho identity/auth (ADR 0001 tầng route).
//!
//! - [`extract`]: `AuthUser` và `RequestContext` implement `FromRequestParts`
//!   (Axum 0.8), tự xác thực cookie session hoặc `Authorization: Bearer` qua
//!   `roodle_identity::AuthService`; lỗi trả `application/problem+json`
//!   (401/403/429).
//! - [`csrf`]: middleware `csrf_guard` bắt buộc `X-CSRF-Token` cho request
//!   mutation dùng cookie session; request dùng API token Bearer được miễn
//!   (không dựa cookie nên không có nguy cơ CSRF trình duyệt).
//! - [`api`] + [`dto`]: router REST `/api/v1` cho users, roles, orgs, cohorts.
//!   Handler không gọi SQL — mọi thao tác đi qua service `roodle-identity`;
//!   lỗi trả problem+json, danh sách dùng `Page<T>` của core.

pub mod api;
pub mod csrf;
pub mod dto;
pub mod extract;

pub use api::{api_router, api_router_without_fallback, openapi, IdentityApiState};
pub use csrf::csrf_guard;
pub use extract::{problem_response, AuthState, AuthUser, HasAuthService, RequestContext};
