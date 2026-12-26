//! RBAC, capability scope và org isolation cho core LMS (roadmap `rbac-org`,
//! P2 order 26; PHAN-TICH mục 12.9).
//!
//! Thiết kế:
//! - **Capability** là enum [`Capability`] trong `roodle-core` (mã ổn định
//!   `resource.action`), không dùng chuỗi tự do.
//! - **Role mẫu** [`DEFAULT_ROLES`] seed idempotent vào `roodle_role` +
//!   `roodle_role_capability`: `admin`, `teacher`, `student`, `guest`
//!   (`archetype` trùng CHECK của schema). Thêm role tùy biến bằng
//!   `seed_default_roles` rồi gán capability riêng.
//! - **Gán role theo scope** `site` / `category` / `course` / `activity`
//!   (`roodle_user_role.scope_type`, `scope_id`, `expires_at`).
//! - **Authorize trong service** [`RbacService::authorize`]: actor lấy từ
//!   [`RequestContext`], tenant luôn là `ctx.org_id`; grant khớp khi cùng
//!   capability và scope bao trùm đích (site bao tất cả; category bao course
//!   và activity thuộc category; course bao activity của course; activity chỉ
//!   chính nó). Hết hạn (`expires_at <= now`) bị loại.
//! - **Org isolation**: mọi truy vấn tenant lọc `org_id = $ctx.org_id`.
//!   Đích (category/course/activity) không thuộc org hiện tại trả `404`
//!   (`AppError::NotFound`) để không lộ dữ liệu org khác; đủ dữ liệu nhưng
//!   thiếu quyền trả `403` (`AppError::Forbidden`).
//! - **Không `is_admin: bool`** rải rác: mọi quyết định đi qua capability +
//!   scope lưu DB. **Không dùng biến session toàn cục trên pool**
//!   (`set_config`/`current_setting`) vì pool tái dùng kết nối giữa các tenant.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{
    ActivityId, AppError, Capability, CategoryId, Clock, CourseId, DomainError, InfraError, OrgId,
    RequestContext, SystemClock, UserId,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Row};

/// Loại hình role (`roodle_role.archetype`, khớp CHECK của schema).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleArchetype {
    /// Quản trị tổ chức, toàn bộ capability.
    Admin,
    /// Quản lý nội dung/khóa học nhưng không quản trị hệ thống.
    Manager,
    /// Giảng dạy: soạn nội dung, chấm điểm, xem báo cáo.
    Teacher,
    /// Học viên: học và xem điểm của mình.
    Student,
    /// Khách: chỉ xem nội dung công khai.
    Guest,
    /// Role tùy biến do tổ chức tạo.
    Custom,
}

impl RoleArchetype {
    /// Mã lưu DB (`roodle_role.archetype`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Manager => "manager",
            Self::Teacher => "teacher",
            Self::Student => "student",
            Self::Guest => "guest",
            Self::Custom => "custom",
        }
    }

    /// Parse mã archetype.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "admin" => Ok(Self::Admin),
            "manager" => Ok(Self::Manager),
            "teacher" => Ok(Self::Teacher),
            "student" => Ok(Self::Student),
            "guest" => Ok(Self::Guest),
            "custom" => Ok(Self::Custom),
            other => Err(DomainError::invalid_value("archetype", other)),
        }
    }
}

impl fmt::Display for RoleArchetype {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoleArchetype {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Loại scope gán role (`roodle_user_role.scope_type`).
///
/// Thứ bậc: `site` > `category` > `course` > `activity`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeType {
    /// Toàn tổ chức (`scope_id = 0`).
    Site,
    /// Một danh mục khóa học (`scope_id = roodle_category.id`).
    Category,
    /// Một khóa học (`scope_id = roodle_course.id`).
    Course,
    /// Một hoạt động (`scope_id = roodle_activity.id`).
    Activity,
}

impl ScopeType {
    /// Mã lưu DB (`roodle_user_role.scope_type`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Site => "site",
            Self::Category => "category",
            Self::Course => "course",
            Self::Activity => "activity",
        }
    }

    /// Parse mã scope type.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "site" => Ok(Self::Site),
            "category" => Ok(Self::Category),
            "course" => Ok(Self::Course),
            "activity" => Ok(Self::Activity),
            other => Err(DomainError::invalid_value("scope_type", other)),
        }
    }
}

impl fmt::Display for ScopeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScopeType {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Một scope cụ thể gán cho role (cặp `scope_type` + `scope_id`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ScopeRef {
    /// Loại scope.
    pub scope_type: ScopeType,
    /// ID đối tượng (0 với `site`).
    pub scope_id: i64,
}

impl ScopeRef {
    /// Scope cấp toàn tổ chức.
    pub const fn site() -> Self {
        Self {
            scope_type: ScopeType::Site,
            scope_id: 0,
        }
    }

    /// Scope cấp danh mục.
    pub const fn category(id: CategoryId) -> Self {
        Self {
            scope_type: ScopeType::Category,
            scope_id: id.get(),
        }
    }

    /// Scope cấp khóa học.
    pub const fn course(id: CourseId) -> Self {
        Self {
            scope_type: ScopeType::Course,
            scope_id: id.get(),
        }
    }

    /// Scope cấp hoạt động.
    pub const fn activity(id: ActivityId) -> Self {
        Self {
            scope_type: ScopeType::Activity,
            scope_id: id.get(),
        }
    }

    /// Kiểm hình dạng giống CHECK `roodle_user_role_scope_shape_check`:
    /// `site` phải có `scope_id = 0`; scope khác phải `scope_id > 0`.
    pub fn validate(self) -> Result<Self, DomainError> {
        match (self.scope_type, self.scope_id) {
            (ScopeType::Site, 0) => Ok(self),
            (ScopeType::Site, other) => {
                Err(DomainError::invalid_value("scope_id", other.to_string()))
            }
            (_, id) if id > 0 => Ok(self),
            (_, id) => Err(DomainError::invalid_value("scope_id", id.to_string())),
        }
    }
}

impl fmt::Display for ScopeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.scope_type.as_str(), self.scope_id)
    }
}

/// Đích cần kiểm quyền trong [`RbacService::authorize`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Target {
    /// Toàn tổ chức (thao tác cấp site: quản lý user, role, cấu hình org).
    Site,
    /// Một danh mục.
    Category(CategoryId),
    /// Một khóa học.
    Course(CourseId),
    /// Một hoạt động.
    Activity(ActivityId),
}

/// Grant đã resolve cho một người dùng (role + capability + scope + hạn).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Grant {
    /// Role nguồn của grant.
    pub role_id: i64,
    /// Capability được cấp.
    pub capability: Capability,
    /// Scope áp dụng.
    pub scope: ScopeRef,
    /// Hết hạn (None = vô thời hạn).
    pub expires_at: Option<DateTime<Utc>>,
}

/// Sau khi seed, thông tin role tương ứng.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeededRole {
    /// `roodle_role.id`.
    pub role_id: i64,
    /// Shortname ổn định trong org.
    pub shortname: &'static str,
    /// Archetype.
    pub archetype: RoleArchetype,
    /// Số capability đã cấp cho role sau khi seed.
    pub capability_count: usize,
}

/// Định nghĩa một role mẫu được seed.
#[derive(Clone, Copy, Debug)]
pub struct DefaultRole {
    /// Shortname (khớp `^[a-z][a-z0-9_]{0,63}$`).
    pub shortname: &'static str,
    /// Tên hiển thị.
    pub name: &'static str,
    /// Archetype.
    pub archetype: RoleArchetype,
}

/// Bốn role mẫu: admin, teacher, student, guest.
pub const DEFAULT_ROLES: &[DefaultRole] = &[
    DefaultRole {
        shortname: "admin",
        name: "Organization admin",
        archetype: RoleArchetype::Admin,
    },
    DefaultRole {
        shortname: "teacher",
        name: "Teacher",
        archetype: RoleArchetype::Teacher,
    },
    DefaultRole {
        shortname: "student",
        name: "Student",
        archetype: RoleArchetype::Student,
    },
    DefaultRole {
        shortname: "guest",
        name: "Guest",
        archetype: RoleArchetype::Guest,
    },
];

const MANAGER_CAPS: &[Capability] = &[
    Capability::OrgRead,
    Capability::UserRead,
    Capability::CourseRead,
    Capability::CourseCreate,
    Capability::CourseUpdate,
    Capability::CourseDelete,
    Capability::EnrollmentRead,
    Capability::EnrollmentManage,
    Capability::ContentRead,
    Capability::ContentManage,
    Capability::AssessmentRead,
    Capability::AssessmentManage,
    Capability::GradeRead,
    Capability::GradeManage,
    Capability::ReportRead,
];

const TEACHER_CAPS: &[Capability] = &[
    Capability::UserRead,
    Capability::CourseRead,
    Capability::CourseUpdate,
    Capability::EnrollmentRead,
    Capability::EnrollmentManage,
    Capability::ContentRead,
    Capability::ContentManage,
    Capability::AssessmentRead,
    Capability::AssessmentManage,
    Capability::GradeRead,
    Capability::GradeManage,
    Capability::ReportRead,
];

const STUDENT_CAPS: &[Capability] = &[
    Capability::CourseRead,
    Capability::EnrollmentRead,
    Capability::ContentRead,
    Capability::AssessmentRead,
    Capability::GradeRead,
];

const GUEST_CAPS: &[Capability] = &[Capability::CourseRead, Capability::ContentRead];

/// Capability mặc định cho từng archetype.
///
/// `Admin` nhận toàn bộ `Capability::ALL` (kể cả capability addon thêm sau).
pub fn default_capabilities(archetype: RoleArchetype) -> &'static [Capability] {
    match archetype {
        RoleArchetype::Admin => Capability::ALL,
        RoleArchetype::Manager => MANAGER_CAPS,
        RoleArchetype::Teacher => TEACHER_CAPS,
        RoleArchetype::Student => STUDENT_CAPS,
        RoleArchetype::Guest => GUEST_CAPS,
        RoleArchetype::Custom => &[],
    }
}

/// Input gán role cho một người dùng trong một scope.
#[derive(Clone, Debug)]
pub struct AssignRoleInput {
    /// Tổ chức/tenant.
    pub org_id: OrgId,
    /// Người nhận role.
    pub user_id: UserId,
    /// `roodle_role.id` (phải thuộc `org_id`).
    pub role_id: i64,
    /// Scope áp dụng.
    pub scope: ScopeRef,
    /// Người thực hiện gán (audit, có thể None cho seed/job).
    pub granted_by: Option<UserId>,
    /// Hạn của grant (None = vô thời hạn).
    pub expires_at: Option<DateTime<Utc>>,
}

struct RbacInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service RBAC: seed role, gán/thu role theo scope, authorize có org isolation.
#[derive(Clone)]
pub struct RbacService {
    inner: Arc<RbacInner>,
}

impl RbacService {
    /// Tạo service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Tạo service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(RbacInner { pool, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Seed 4 role mẫu (`admin`, `teacher`, `student`, `guest`) + capability
    /// của chúng cho một org. Idempotent: chạy lại không nhân đôi role hay
    /// capability và không xóa capability tùy biến đã thêm.
    pub async fn seed_default_roles(&self, org_id: OrgId) -> Result<Vec<SeededRole>, AppError> {
        // Org phải tồn tại (mọi truy vấn đều lọc org_id).
        let exists: bool =
            sqlx::query_scalar("select exists(select 1 from roodle_org where id = $1)")
                .bind(org_id.get())
                .fetch_one(&self.inner.pool)
                .await
                .map_err(|e| db_err("rbac.seed_org_lookup", e))?;
        if !exists {
            return Err(AppError::NotFound);
        }

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|e| db_err("rbac.seed_begin", e))?;

        let mut out = Vec::with_capacity(DEFAULT_ROLES.len());
        for role in DEFAULT_ROLES {
            sqlx::query(
                "insert into roodle_role (org_id, shortname, name, archetype) \
                 values ($1, $2, $3, $4) \
                 on conflict (org_id, shortname) do nothing",
            )
            .bind(org_id.get())
            .bind(role.shortname)
            .bind(role.name)
            .bind(role.archetype.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| db_err("rbac.seed_role_insert", e))?;

            let role_id: i64 = sqlx::query_scalar(
                "select id from roodle_role where org_id = $1 and shortname = $2",
            )
            .bind(org_id.get())
            .bind(role.shortname)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| db_err("rbac.seed_role_lookup", e))?;

            for capability in default_capabilities(role.archetype) {
                sqlx::query(
                    "insert into roodle_role_capability (role_id, capability) \
                     select r.id, $3 from roodle_role r \
                     where r.org_id = $1 and r.id = $2 \
                     on conflict (role_id, capability) do nothing",
                )
                .bind(org_id.get())
                .bind(role_id)
                .bind(capability.as_str())
                .execute(&mut *tx)
                .await
                .map_err(|e| db_err("rbac.seed_capability_insert", e))?;
            }

            let capability_count: i64 = sqlx::query_scalar(
                "select count(*) from roodle_role_capability rc \
                 join roodle_role r on r.id = rc.role_id \
                 where r.org_id = $1 and r.id = $2",
            )
            .bind(org_id.get())
            .bind(role_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| db_err("rbac.seed_capability_count", e))?;

            out.push(SeededRole {
                role_id,
                shortname: role.shortname,
                archetype: role.archetype,
                capability_count: capability_count as usize,
            });
        }

        tx.commit()
            .await
            .map_err(|e| db_err("rbac.seed_commit", e))?;
        Ok(out)
    }

    /// Gán role cho người dùng theo scope. Kiểm user/role/đích đều thuộc
    /// `org_id`; nếu không thuộc org thì trả `NotFound` (không lộ org khác).
    /// Gán lại cùng khóa (user, role, scope) sẽ cập nhật hạn/người gán.
    pub async fn assign_role(&self, input: AssignRoleInput) -> Result<(), AppError> {
        let scope = input.scope.validate().map_err(AppError::from)?;
        let now = self.now();
        if let Some(expires_at) = input.expires_at {
            if expires_at <= now {
                return Err(AppError::unprocessable(tr(
                    Lang::En,
                    "identity.expires_at_must_be_in_the_future",
                )));
            }
        }

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|e| db_err("rbac.assign_begin", e))?;

        let user_ok: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null)",
        )
        .bind(input.org_id.get())
        .bind(input.user_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.assign_user_lookup", e))?;
        if !user_ok {
            return Err(AppError::NotFound);
        }

        let role_ok: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_role where org_id = $1 and id = $2)",
        )
        .bind(input.org_id.get())
        .bind(input.role_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.assign_role_lookup", e))?;
        if !role_ok {
            return Err(AppError::NotFound);
        }

        ensure_scope_target_in_org(&mut tx, input.org_id, scope).await?;

        sqlx::query(
            "insert into roodle_user_role \
               (org_id, user_id, role_id, scope_type, scope_id, granted_by, granted_at, expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             on conflict (user_id, role_id, scope_type, scope_id) do update \
               set granted_by = excluded.granted_by, \
                   granted_at = excluded.granted_at, \
                   expires_at = excluded.expires_at \
               where roodle_user_role.org_id = excluded.org_id",
        )
        .bind(input.org_id.get())
        .bind(input.user_id.get())
        .bind(input.role_id)
        .bind(scope.scope_type.as_str())
        .bind(scope.scope_id)
        .bind(input.granted_by.map(|v| v.get()))
        .bind(now)
        .bind(input.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.assign_insert", e))?;

        tx.commit()
            .await
            .map_err(|e| db_err("rbac.assign_commit", e))?;
        Ok(())
    }

    /// Thu role khỏi người dùng ở đúng scope đã gán. Trả `true` nếu có dòng
    /// bị xóa. Mọi điều kiện lọc `org_id`.
    pub async fn revoke_role(
        &self,
        org_id: OrgId,
        user_id: UserId,
        role_id: i64,
        scope: ScopeRef,
    ) -> Result<bool, AppError> {
        let scope = scope.validate().map_err(AppError::from)?;
        let result = sqlx::query(
            "delete from roodle_user_role \
             where org_id = $1 and user_id = $2 and role_id = $3 \
               and scope_type = $4 and scope_id = $5",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .bind(role_id)
        .bind(scope.scope_type.as_str())
        .bind(scope.scope_id)
        .execute(&self.inner.pool)
        .await
        .map_err(|e| db_err("rbac.revoke", e))?;
        Ok(result.rows_affected() > 0)
    }

    /// Toàn bộ grant còn hiệu lực của người dùng trong một org.
    pub async fn user_grants(
        &self,
        org_id: OrgId,
        user_id: UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<Grant>, AppError> {
        let rows = sqlx::query(
            "select ur.role_id, ur.scope_type, ur.scope_id, ur.expires_at, rc.capability \
             from roodle_user_role ur \
             join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
             join roodle_role_capability rc on rc.role_id = r.id \
             join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
             where ur.org_id = $1 and ur.user_id = $2 \
               and u.deleted_at is null and u.status = 'active' \
               and (ur.expires_at is null or ur.expires_at > $3)",
        )
        .bind(org_id.get())
        .bind(user_id.get())
        .bind(now)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|e| db_err("rbac.user_grants", e))?;

        let mut grants = Vec::with_capacity(rows.len());
        for row in rows {
            let capability_code: String = row.get("capability");
            let Ok(capability) = Capability::parse(&capability_code) else {
                // Capability của addon không thuộc enum core: bỏ qua khi
                // kiểm quyền core (addon tự kiểm phần của mình).
                continue;
            };
            let scope_type: String = row.get("scope_type");
            let Ok(scope_type) = ScopeType::parse(&scope_type) else {
                continue;
            };
            grants.push(Grant {
                role_id: row.get("role_id"),
                capability,
                scope: ScopeRef {
                    scope_type,
                    scope_id: row.get("scope_id"),
                },
                expires_at: row.get("expires_at"),
            });
        }
        Ok(grants)
    }

    /// Authorize trong service: cần actor từ `ctx` (401 nếu ẩn danh), đích phải
    /// thuộc `ctx.org_id` (404 nếu không — không lộ dữ liệu org khác), và actor
    /// phải có grant cùng capability với scope bao trùm đích (403 nếu thiếu).
    pub async fn authorize(
        &self,
        ctx: &RequestContext,
        capability: Capability,
        target: Target,
    ) -> Result<Grant, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if !ctx.allows_capability(capability) {
            return Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.api_token_lacks_scope_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )));
        }
        let chain = resolve_target_scopes(&self.inner.pool, ctx.org_id, target).await?;
        let grants = self.user_grants(ctx.org_id, actor, self.now()).await?;
        grants
            .into_iter()
            .find(|grant| grant.capability == capability && grant_covers(grant.scope, &chain))
            .ok_or_else(|| {
                AppError::forbidden(tr_fmt(
                    Lang::En,
                    "common.missing_permission_arg0",
                    &[("arg0", (capability.as_str()).to_string())],
                ))
            })
    }

    /// Kiểm quyền dạng bool, giữ nguyên lỗi 401/404; chỉ đổi 403 thành `false`.
    pub async fn has_capability(
        &self,
        ctx: &RequestContext,
        capability: Capability,
        target: Target,
    ) -> Result<bool, AppError> {
        match self.authorize(ctx, capability, target).await {
            Ok(_) => Ok(true),
            Err(AppError::Forbidden { .. }) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Toàn bộ capability của người dùng trong org (dùng cho session/API token).
    /// Không phân biệt scope; authorize theo scope dùng [`Self::authorize`].
    pub async fn capabilities_of(
        &self,
        org_id: OrgId,
        user_id: UserId,
    ) -> Result<Vec<Capability>, AppError> {
        load_user_capabilities(&self.inner.pool, org_id.get(), user_id.get(), self.now()).await
    }
}

fn db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

/// Grant có bao đích không: grant `site` bao mọi đích; grant scope hẹp khớp
/// khi scope đó nằm trong chuỗi tổ tiên của đích.
fn grant_covers(grant: ScopeRef, chain: &[ScopeRef]) -> bool {
    grant.scope_type == ScopeType::Site || chain.contains(&grant)
}

/// Kiểm đích của scope (category/course/activity) thuộc `org_id`.
async fn ensure_scope_target_in_org(
    tx: &mut PgConnection,
    org_id: OrgId,
    scope: ScopeRef,
) -> Result<(), AppError> {
    let ok: bool = match scope.scope_type {
        ScopeType::Site => true,
        ScopeType::Category => sqlx::query_scalar(
            "select exists(select 1 from roodle_category where org_id = $1 and id = $2)",
        )
        .bind(org_id.get())
        .bind(scope.scope_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.scope_category_lookup", e))?,
        ScopeType::Course => sqlx::query_scalar(
            "select exists(select 1 from roodle_course \
             where org_id = $1 and id = $2 and deleted_at is null)",
        )
        .bind(org_id.get())
        .bind(scope.scope_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.scope_course_lookup", e))?,
        ScopeType::Activity => sqlx::query_scalar(
            "select exists(select 1 from roodle_activity \
             where org_id = $1 and id = $2 and deleted_at is null)",
        )
        .bind(org_id.get())
        .bind(scope.scope_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_err("rbac.scope_activity_lookup", e))?,
    };
    if ok {
        Ok(())
    } else {
        Err(AppError::NotFound)
    }
}

/// Chuỗi scope tổ tiên của đích (gồm chính đích), tra trong `org_id`.
/// Đích không tồn tại trong org → `404` (`AppError::NotFound`).
pub async fn resolve_target_scopes(
    pool: &PgPool,
    org_id: OrgId,
    target: Target,
) -> Result<Vec<ScopeRef>, AppError> {
    match target {
        Target::Site => Ok(vec![ScopeRef::site()]),
        Target::Category(id) => {
            let ok: bool = sqlx::query_scalar(
                "select exists(select 1 from roodle_category where org_id = $1 and id = $2)",
            )
            .bind(org_id.get())
            .bind(id.get())
            .fetch_one(pool)
            .await
            .map_err(|e| db_err("rbac.target_category", e))?;
            if !ok {
                return Err(AppError::NotFound);
            }
            Ok(vec![ScopeRef::category(id)])
        }
        Target::Course(id) => {
            let row = sqlx::query(
                "select category_id from roodle_course \
                 where org_id = $1 and id = $2 and deleted_at is null",
            )
            .bind(org_id.get())
            .bind(id.get())
            .fetch_optional(pool)
            .await
            .map_err(|e| db_err("rbac.target_course", e))?;
            let Some(row) = row else {
                return Err(AppError::NotFound);
            };
            let category_id: i64 = row.get("category_id");
            Ok(vec![
                ScopeRef::course(id),
                ScopeRef::category(CategoryId::new(category_id)),
            ])
        }
        Target::Activity(id) => {
            let row = sqlx::query(
                "select a.course_id, c.category_id \
                 from roodle_activity a \
                 join roodle_course c on c.org_id = a.org_id and c.id = a.course_id \
                 where a.org_id = $1 and a.id = $2 \
                   and a.deleted_at is null and c.deleted_at is null",
            )
            .bind(org_id.get())
            .bind(id.get())
            .fetch_optional(pool)
            .await
            .map_err(|e| db_err("rbac.target_activity", e))?;
            let Some(row) = row else {
                return Err(AppError::NotFound);
            };
            let course_id: i64 = row.get("course_id");
            let category_id: i64 = row.get("category_id");
            Ok(vec![
                ScopeRef::activity(id),
                ScopeRef::course(CourseId::new(course_id)),
                ScopeRef::category(CategoryId::new(category_id)),
            ])
        }
    }
}

/// Load capability đã resolve của người dùng trong một org (lọc `org_id`, user
/// còn active, grant chưa hết hạn). Dùng chung cho `AuthService`.
pub async fn load_user_capabilities(
    pool: &PgPool,
    org_id: i64,
    user_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<Capability>, AppError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "select distinct rc.capability \
         from roodle_user_role ur \
         join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
         join roodle_role_capability rc on rc.role_id = r.id \
         join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
         where ur.org_id = $1 and ur.user_id = $2 \
           and u.deleted_at is null and u.status = 'active' \
           and (ur.expires_at is null or ur.expires_at > $3)",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(now)
    .fetch_all(pool)
    .await
    .map_err(|e| db_err("rbac.load_user_capabilities", e))?;

    Ok(rows
        .iter()
        .filter_map(|code| Capability::parse(code).ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roles_cover_required_archetypes() {
        let shortnames: Vec<&str> = DEFAULT_ROLES.iter().map(|r| r.shortname).collect();
        assert_eq!(shortnames, vec!["admin", "teacher", "student", "guest"]);
        for role in DEFAULT_ROLES {
            assert!(role
                .shortname
                .bytes()
                .next()
                .map(|b| b.is_ascii_lowercase())
                .unwrap_or(false));
            assert!(role
                .shortname
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
            assert!(!default_capabilities(role.archetype).is_empty());
        }
    }

    #[test]
    fn admin_has_all_teacher_limited_student_minimal_guest_public() {
        assert_eq!(
            default_capabilities(RoleArchetype::Admin).len(),
            Capability::ALL.len()
        );
        let teacher = default_capabilities(RoleArchetype::Teacher);
        assert!(teacher.contains(&Capability::GradeManage));
        assert!(teacher.contains(&Capability::ContentManage));
        assert!(!teacher.contains(&Capability::OrgManage));
        assert!(!teacher.contains(&Capability::UserManage));
        assert!(!teacher.contains(&Capability::RoleManage));

        let student = default_capabilities(RoleArchetype::Student);
        assert!(student.contains(&Capability::CourseRead));
        assert!(!student.contains(&Capability::ContentManage));
        assert!(!student.contains(&Capability::GradeManage));

        let guest = default_capabilities(RoleArchetype::Guest);
        assert_eq!(guest, &[Capability::CourseRead, Capability::ContentRead]);
    }

    #[test]
    fn scope_type_and_archetype_round_trip() {
        for (kind, code) in [
            (ScopeType::Site, "site"),
            (ScopeType::Category, "category"),
            (ScopeType::Course, "course"),
            (ScopeType::Activity, "activity"),
        ] {
            assert_eq!(kind.as_str(), code);
            assert_eq!(ScopeType::parse(code).unwrap(), kind);
            assert_eq!(code.parse::<ScopeType>().unwrap(), kind);
        }
        assert!(ScopeType::parse("org").is_err());
        for (kind, code) in [
            (RoleArchetype::Admin, "admin"),
            (RoleArchetype::Manager, "manager"),
            (RoleArchetype::Teacher, "teacher"),
            (RoleArchetype::Student, "student"),
            (RoleArchetype::Guest, "guest"),
            (RoleArchetype::Custom, "custom"),
        ] {
            assert_eq!(kind.as_str(), code);
            assert_eq!(RoleArchetype::parse(code).unwrap(), kind);
        }
        assert!(RoleArchetype::parse("owner").is_err());
    }

    #[test]
    fn scope_ref_validation_matches_schema_shape() {
        assert!(ScopeRef::site().validate().is_ok());
        assert!(ScopeRef::category(CategoryId::new(3)).validate().is_ok());
        assert!(ScopeRef::course(CourseId::new(4)).validate().is_ok());
        assert!(ScopeRef::activity(ActivityId::new(5)).validate().is_ok());
        assert!(ScopeRef {
            scope_type: ScopeType::Site,
            scope_id: 1,
        }
        .validate()
        .is_err());
        assert!(ScopeRef {
            scope_type: ScopeType::Course,
            scope_id: 0,
        }
        .validate()
        .is_err());
    }

    #[test]
    fn grant_covers_site_or_exact_chain_member() {
        let chain = vec![
            ScopeRef::activity(ActivityId::new(9)),
            ScopeRef::course(CourseId::new(4)),
            ScopeRef::category(CategoryId::new(2)),
        ];
        assert!(grant_covers(ScopeRef::site(), &chain));
        assert!(grant_covers(ScopeRef::course(CourseId::new(4)), &chain));
        assert!(grant_covers(ScopeRef::category(CategoryId::new(2)), &chain));
        assert!(grant_covers(ScopeRef::activity(ActivityId::new(9)), &chain));
        assert!(!grant_covers(ScopeRef::course(CourseId::new(5)), &chain));
        assert!(!grant_covers(
            ScopeRef::category(CategoryId::new(3)),
            &chain
        ));
    }
}
