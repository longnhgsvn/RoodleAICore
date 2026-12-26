//! `roodle-identity` — miền identity của core LMS (schema `roodle_*`).
//!
//! Phạm vi các bước nền đã làm:
//! - `auth-session-adapter` (P2, order 25): [`auth`] session cookie opaque
//!   256-bit (DB lưu SHA-256 hash), Argon2id password, rate limit login, audit
//!   login success/failed, CSRF token gắn session (HMAC-SHA256), API token
//!   Bearer (DB lưu hash, scope/expiry/revoke).
//! - `rbac-org` (P2, order 26): [`rbac`] seed role mẫu (admin/teacher/student/
//!   guest), gán role theo scope site/category/course/activity, `authorize`
//!   trong service, org isolation trên mọi truy vấn tenant.
//! - `identity-service-api` (P3, order 27): [`org`], [`user`], [`role`],
//!   [`cohort`] CRUD service (validate email/username, hash password Argon2id,
//!   authorize trong service, org isolation); [`validate`] là rule thuần
//!   không DB cho tầng route/DTO.
//! - `admin-minimal` (P5, order 49): [`setting`] — service cấu hình
//!   `roodle_setting` cho admin tối thiểu (validate scope/key, JSON object,
//!   authorize `org.manage@site`, audit cùng transaction).
//!
//! Theo ADR 0001 mục 3-4, crate miền không kéo `axum`/`tower-http`; extractor
//! `AuthUser`/`RequestContext` cho Axum nằm ở crate tầng route
//! `roodle-route-identity`, gọi service trong crate này.

pub mod auth;
pub mod cohort;
mod db;
pub mod org;
pub mod rbac;
pub mod role;
pub mod setting;
pub mod user;
pub mod validate;

pub use auth::{
    hash_password, login_limiter_key, parse_bearer, verify_password, ApiTokenAuth, AuthConfig,
    AuthService, AuthenticatedPrincipal, CreateApiTokenInput, CreatedApiToken, LoginInput,
    LoginResult, RateLimitPolicy, RateLimiter, SessionAuth, SessionCookie, API_TOKEN_PREFIX,
    CSRF_HEADER, SESSION_COOKIE_NAME,
};
pub use cohort::{CohortId, CohortRecord, CohortService, CreateCohortInput, UpdateCohortInput};
pub use org::{CreateOrgInput, OrgRecord, OrgService, UpdateOrgInput};
pub use rbac::{
    default_capabilities, load_user_capabilities, resolve_target_scopes, AssignRoleInput,
    DefaultRole, Grant, RbacService, RoleArchetype, ScopeRef, ScopeType, SeededRole, Target,
    DEFAULT_ROLES,
};
pub use role::{CreateRoleInput, RoleRecord, RoleService, UpdateRoleInput};
pub use setting::{SettingRecord, SettingService, MAX_SETTING_VALUE_BYTES};
pub use user::{CreateUserInput, UpdateUserInput, UserRecord, UserService, UserStatus};
pub use validate::{
    validate_capability_code, validate_cohort_code, validate_cohort_description,
    validate_cohort_name, validate_display_name, validate_email, validate_locale,
    validate_org_name, validate_org_settings, validate_org_slug, validate_password,
    validate_role_name, validate_role_shortname, validate_setting_key, validate_setting_scope,
    validate_timezone, validate_username, MAX_PASSWORD_LEN, MIN_PASSWORD_LEN,
};
