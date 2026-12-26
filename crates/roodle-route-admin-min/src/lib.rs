//! `roodle-route-admin-min` — minimal admin surface for Roodle Core LMS.
//!
//! Scope is intentionally small: organization, user, role, course, and basic
//! settings only.
//!
//! - REST `/api/v1/admin/*` ([`api`]): DTO JSON, problem+json, gọi đúng
//!   service domain (`UserService`, `OrgService`, `RoleService`,
//!   `SettingService`, `CourseService`); mọi mutation ghi audit qua
//!   `roodle_reporting::AuditRecorder`.
//! - SSR `/manage/*` ([`pages`]): Askama reference UI tối thiểu + form CSRF,
//!   dùng cùng service và cùng audit.
//! - Cổng admin: mọi route yêu cầu `org.manage@site` ([`AdminGate`]) ngay ở
//!   extractor; từng service vẫn tự authorize theo capability cụ thể.
//! - Handler không gọi SQL trực tiếp (ADR 0001 R6).

pub mod api;
pub mod auth;
pub mod dto;
pub mod pages;

use axum::http::{HeaderMap, Method};
use roodle_core::{Capability, RequestContext};
use roodle_course::CourseService;
use roodle_identity::{OrgService, RbacService, RoleService, SettingService, UserService};
use roodle_reporting::AuditRecorder;
use serde_json::Value;

pub use api::{api_router, api_router_without_fallback};
pub use auth::{
    problem_response, AdminAuthProvider, AdminGate, ApiContext, AuthContext, AuthFuture,
    GateFuture, PageContext, CSRF_HEADER,
};
pub use pages::pages_router;
use roodle_core::i18n::{tr, Lang};

/// Ngân sách số thao tác HTTP (method + path) của admin core 1.0.
///
/// Chốt ở `docs/19-admin-scope.md`; test `tests/admin_min.rs` đếm từ source
/// router của crate này và fail nếu vượt ngân sách hoặc lệch prefix.
pub const ADMIN_ROUTE_BUDGET: usize = 40;

/// Ngân sách số đường dẫn (path) khai báo trong crate admin tối thiểu.
pub const ADMIN_ROUTE_PATH_BUDGET: usize = 20;

/// State dùng chung cho REST `/api/v1/admin` và SSR `/manage`.
#[derive(Clone)]
pub struct AdminState<A: AdminAuthProvider> {
    /// Port xác thực (composition root cài `AuthService`).
    pub auth: A,
    /// RBAC dùng cho cổng admin (`org.manage@site`).
    pub rbac: RbacService,
    /// Service người dùng.
    pub users: UserService,
    /// Service tổ chức.
    pub orgs: OrgService,
    /// Service vai trò.
    pub roles: RoleService,
    /// Service cấu hình `roodle_setting`.
    pub settings: SettingService,
    /// Service khóa học/danh mục.
    pub courses: CourseService,
    /// Ghi audit thao tác admin (append-only).
    pub audit: AuditRecorder,
}

impl<A: AdminAuthProvider> AdminAuthProvider for AdminState<A> {
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap, method: &'a Method) -> AuthFuture<'a> {
        self.auth.authenticate(headers, method)
    }
}

impl<A: AdminAuthProvider> AdminGate for AdminState<A> {
    fn ensure_admin<'a>(&'a self, ctx: &'a RequestContext) -> GateFuture<'a> {
        Box::pin(async move {
            self.rbac
                .authorize(ctx, Capability::OrgManage, roodle_identity::Target::Site)
                .await
                .map(|_| ())
        })
    }
}

impl<A: AdminAuthProvider> AdminState<A> {
    /// Dựng state từ các service đã tạo ở composition root. `RbacService` dùng
    /// chung pool của `CourseService`.
    pub fn new(
        auth: A,
        users: UserService,
        orgs: OrgService,
        roles: RoleService,
        settings: SettingService,
        courses: CourseService,
        audit: AuditRecorder,
    ) -> Self {
        let rbac = RbacService::new(courses.pool().clone());
        Self {
            auth,
            rbac,
            users,
            orgs,
            roles,
            settings,
            courses,
            audit,
        }
    }

    /// Ghi audit sau mutation thành công. Lỗi audit không làm fail response
    /// (mutation đã commit) nhưng được log để điều tra.
    pub async fn audit_action(
        &self,
        ctx: &RequestContext,
        action: &str,
        entity_type: &str,
        entity_id: Option<i64>,
        before: Option<Value>,
        after: Option<Value>,
    ) {
        if let Err(err) = self
            .audit
            .record_action(ctx, action, entity_type, entity_id, before, after)
            .await
        {
            tracing::warn!(
                action,
                error = %roodle_core::redact_text(&err.to_string()),
                "{}", tr(Lang::En, "route_admin.cannot_write_audit_for_admin_action")
            );
        }
    }
}
