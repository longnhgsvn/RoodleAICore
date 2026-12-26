//! Service mẫu `create_course`: validate thuần → authorize → `pool.begin` →
//! repo nhận `&mut *tx` → enqueue outbox → commit.
//!
//! Đây là mẫu chuẩn cho mọi miền khác (roadmap step `service-layer-scaffold`):
//! - Service sở hữu transaction; repo không mở pool và không nhận generic
//!   `Executor`.
//! - Authorization kiểm trong service, không chỉ ở route HTTP.
//! - Outbox ghi trong cùng transaction để không mất/không lệch sự kiện.
//! - Không tạo trait `Repository<T>`; chỉ dùng trait port cho `BlobStore`,
//!   `Mailer`, `PaymentGateway`, `AiProvider`... khi thật sự có nhiều
//!   implementation.
//!
//! Ghi chú clippy: ta truyền tường minh `&mut *tx` (Transaction -> PgConnection)
//! theo mẫu chuẩn PHAN-TICH 12.5 để thấy rõ ranh giới service/repo.

#![allow(clippy::explicit_auto_deref)]

use std::future::Future;

use roodle_core::{AppError, Capability, CourseId, InfraError, Permission, RequestContext, Scope};
use sqlx::PgPool;

use crate::model::{
    validate_create_course, CourseCreatedEvent, CreateCourseInput, ValidatedCreateCourse,
};
use crate::repo;

/// Quyền tối thiểu để tạo khóa học trong tổ chức hiện tại.
pub fn required_permission() -> Permission {
    Permission::new(Capability::CourseCreate, Scope::Org)
}

/// Kiểm quyền tạo khóa học từ danh sách quyền đã resolve của actor.
///
/// Trả `Unauthenticated` nếu context không có actor, `Forbidden` nếu thiếu
/// quyền `course.create@org` (hoặc scope rộng hơn).
pub fn authorize_course_create(
    ctx: &RequestContext,
    permissions: &[Permission],
) -> Result<(), AppError> {
    ctx.require_actor().map_err(AppError::from)?;
    let needed = required_permission();
    if permissions.iter().any(|granted| granted.satisfies(needed)) {
        Ok(())
    } else {
        Err(AppError::forbidden(tr(
            Lang::En,
            "course.missing_permission_course_create_org",
        )))
    }
}

async fn noop_hook(_course_id: CourseId) -> Result<(), AppError> {
    Ok(())
}

/// Tạo khóa học trong một transaction: ghi `roodle_course` + outbox
/// `course.created` cùng commit.
pub async fn create_course(
    pool: &PgPool,
    ctx: &RequestContext,
    permissions: &[Permission],
    input: CreateCourseInput,
) -> Result<CourseId, AppError> {
    create_course_with_hook(pool, ctx, permissions, input, noop_hook).await
}

/// Như [`create_course`] nhưng gọi `before_commit(id)` sau khi đã ghi course và
/// outbox, trước `commit`. Dùng cho integration test chứng minh rollback khi có
/// lỗi giữa chừng (failpoint). Không dùng trong luồng production.
pub async fn create_course_with_hook<F, Fut>(
    pool: &PgPool,
    ctx: &RequestContext,
    permissions: &[Permission],
    input: CreateCourseInput,
    before_commit: F,
) -> Result<CourseId, AppError>
where
    F: FnOnce(CourseId) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    // 1. Validate thuần (không DB).
    let valid: ValidatedCreateCourse = validate_create_course(&input).map_err(AppError::from)?;

    // 2. Authorize trong service.
    authorize_course_create(ctx, permissions)?;
    let actor_id = ctx.require_actor().map_err(AppError::from)?;

    // 3. Service sở hữu transaction.
    let mut tx = pool.begin().await.map_err(|error| {
        AppError::from(InfraError::database(
            "begin create_course",
            error.to_string(),
        ))
    })?;

    // 4. Repo nhận &mut *tx (không mở pool).
    let course_id = repo::insert_course(&mut *tx, ctx.org_id, actor_id, &valid).await?;

    // 5. Outbox ghi cùng transaction.
    let event = CourseCreatedEvent::new(
        ctx.org_id,
        course_id,
        ctx.now,
        valid.code.clone(),
        valid.title.clone(),
    );
    repo::enqueue_outbox(&mut *tx, &event).await?;

    // 6. Failpoint test (production là no-op).
    before_commit(course_id).await?;

    // 7. Commit cả course + outbox; nếu bất kỳ bước nào lỗi, `tx` drop → rollback.
    tx.commit().await.map_err(|error| {
        AppError::from(InfraError::database(
            "commit create_course",
            error.to_string(),
        ))
    })?;

    Ok(course_id)
}

// ===========================================================================
// CourseService: category / course / section (roadmap
// `course-category-service-api`, P3 order 28)
//
// Quy tắc:
// - Authorize trong service theo RBAC (đọc bảng `roodle_user_role`,
//   `roodle_role`, `roodle_role_capability` trong cùng org; `roodle-course`
//   không phụ thuộc `roodle-identity` theo luật R4 của ADR 0001).
// - Org isolation: mọi truy vấn lọc `org_id`; bản ghi org khác trả `404`.
// - Optimistic lock: mọi lệnh sửa/publish/archive nhận `expected_version`;
//   lệch version trả `409 Conflict`, không ghi gì.
// - Service sở hữu transaction; repo nhận `&mut *tx`.
// ===========================================================================

use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{CategoryId, Clock, CourseStatus, DomainError, Pagination, SystemClock};
use sqlx::Row;

use crate::model::{
    clamp_cursor_limit, ensure_course_editable, ensure_course_transition, validate_create_category,
    validate_create_section, validate_update_category, validate_update_course,
    validate_update_section, CategoryRecord, CourseListFilter, CourseRecord, CreateCategoryInput,
    CreateSectionInput, CursorPage, SectionId, SectionRecord, UpdateCategoryInput,
    UpdateCourseInput, UpdateSectionInput,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Lỗi DB nội bộ của service course (chi tiết chỉ để log).
fn course_db_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

/// Đích cần kiểm quyền trong [`CourseService`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum AuthorizeTarget {
    Site,
    Category(CategoryId),
    Course(CourseId),
}

struct CourseServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service miền khóa học: category, course (create/update/publish/archive),
/// section (position/visibility/ngày). Tất cả thao tác authorize trong service.
#[derive(Clone)]
pub struct CourseService {
    inner: Arc<CourseServiceInner>,
}

impl CourseService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(CourseServiceInner { pool, clock }),
        }
    }

    /// Đồng hồ đang dùng.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }

    /// Pool dùng chung (để composition root dựng service liên quan cùng DB,
    /// ví dụ `EnrollmentService` trong `roodle-route-course`).
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Authorize theo capability + scope trong org của `ctx`.
    ///
    /// Grant `site` bao mọi đích; grant `category(k)` bao category `k`; grant
    /// `course(k)` bao course `k`. Đích không thuộc org → `404`.
    async fn authorize(
        &self,
        ctx: &RequestContext,
        capability: Capability,
        target: AuthorizeTarget,
    ) -> Result<(), AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if !ctx.allows_capability(capability) {
            return Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.api_token_lacks_scope_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )));
        }
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.authorize.acquire", error))?;

        // Kiểm đích thuộc org và lấy chuỗi scope hợp lệ.
        let (category_scope, course_scope) = match target {
            AuthorizeTarget::Site => (None, None),
            AuthorizeTarget::Category(id) => {
                if repo::find_category(&mut conn, ctx.org_id, id)
                    .await?
                    .is_none()
                {
                    return Err(AppError::NotFound);
                }
                (Some(id.get()), None)
            }
            AuthorizeTarget::Course(id) => {
                let Some(course) = repo::find_course(&mut conn, ctx.org_id, id).await? else {
                    return Err(AppError::NotFound);
                };
                (Some(course.category_id.get()), Some(id.get()))
            }
        };

        let rows = sqlx::query(
            "select ur.scope_type, ur.scope_id \
             from roodle_user_role ur \
             join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
             join roodle_role_capability rc on rc.role_id = r.id \
             join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
             where ur.org_id = $1 and ur.user_id = $2 and rc.capability = $3 \
               and u.deleted_at is null and u.status = 'active' \
               and (ur.expires_at is null or ur.expires_at > $4)",
        )
        .bind(ctx.org_id.get())
        .bind(actor.get())
        .bind(capability.as_str())
        .bind(self.now())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| course_db_err("course.authorize.grants", error))?;

        let allowed = rows.iter().any(|row| {
            let scope_type: String = row.get("scope_type");
            let scope_id: i64 = row.get("scope_id");
            match scope_type.as_str() {
                "site" => true,
                "category" => category_scope == Some(scope_id),
                "course" => course_scope == Some(scope_id),
                _ => false,
            }
        });
        if allowed {
            Ok(())
        } else {
            Err(AppError::forbidden(tr_fmt(
                Lang::En,
                "common.missing_permission_arg0",
                &[("arg0", (capability.as_str()).to_string())],
            )))
        }
    }

    // -----------------------------------------------------------------------
    // Category
    // -----------------------------------------------------------------------

    /// Tạo danh mục. Cần `course.create` (site hoặc theo danh mục cha).
    pub async fn create_category(
        &self,
        ctx: &RequestContext,
        input: CreateCategoryInput,
    ) -> Result<CategoryRecord, AppError> {
        let valid = validate_create_category(&input).map_err(AppError::from)?;
        let target = match valid.parent_id {
            Some(parent) => AuthorizeTarget::Category(parent),
            None => AuthorizeTarget::Site,
        };
        self.authorize(ctx, Capability::CourseCreate, target)
            .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin create_category", error))?;
        let record = repo::insert_category(&mut *tx, ctx.org_id, &valid).await?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit create_category", error))?;
        Ok(record)
    }

    /// Đọc danh mục. Cần `course.read`.
    pub async fn get_category(
        &self,
        ctx: &RequestContext,
        id: CategoryId,
    ) -> Result<CategoryRecord, AppError> {
        self.authorize(ctx, Capability::CourseRead, AuthorizeTarget::Category(id))
            .await?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.get_category.acquire", error))?;
        repo::find_category(&mut conn, ctx.org_id, id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Liệt kê danh mục (cursor keyset theo `id`). Cần `course.read@site`.
    pub async fn list_categories(
        &self,
        ctx: &RequestContext,
        cursor: Option<i64>,
        limit: Option<u32>,
    ) -> Result<CursorPage<CategoryRecord>, AppError> {
        self.authorize(ctx, Capability::CourseRead, AuthorizeTarget::Site)
            .await?;
        let limit = clamp_cursor_limit(limit);
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.list_categories.acquire", error))?;
        let rows =
            repo::list_categories(&mut conn, ctx.org_id, cursor, i64::from(limit) + 1).await?;
        Ok(CursorPage::from_rows(rows, limit, |row| row.id.get()))
    }

    /// Sửa danh mục. Cần `course.update` trên danh mục đó.
    pub async fn update_category(
        &self,
        ctx: &RequestContext,
        id: CategoryId,
        input: UpdateCategoryInput,
    ) -> Result<CategoryRecord, AppError> {
        self.authorize(ctx, Capability::CourseUpdate, AuthorizeTarget::Category(id))
            .await?;
        let valid = validate_update_category(&input).map_err(AppError::from)?;
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin update_category", error))?;
        let record = repo::update_category(&mut *tx, ctx.org_id, id, &valid)
            .await?
            .ok_or(AppError::NotFound)?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit update_category", error))?;
        Ok(record)
    }

    // -----------------------------------------------------------------------
    // Course
    // -----------------------------------------------------------------------

    /// Tạo khóa học (trạng thái draft) + outbox `course.created` cùng
    /// transaction. Cần `course.create` trên category chứa nó.
    pub async fn create_course(
        &self,
        ctx: &RequestContext,
        input: CreateCourseInput,
    ) -> Result<CourseRecord, AppError> {
        let valid = validate_create_course(&input).map_err(AppError::from)?;
        self.authorize(
            ctx,
            Capability::CourseCreate,
            AuthorizeTarget::Category(valid.category_id),
        )
        .await?;
        let actor_id = ctx.require_actor().map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin create_course", error))?;
        let course_id = repo::insert_course(&mut *tx, ctx.org_id, actor_id, &valid).await?;
        let event = CourseCreatedEvent::new(
            ctx.org_id,
            course_id,
            self.now(),
            valid.code.clone(),
            valid.title.clone(),
        );
        repo::enqueue_outbox(&mut *tx, &event).await?;
        let record = repo::find_course(&mut *tx, ctx.org_id, course_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(Lang::En, "course.created_course_could_not_be_read_back"))
            })?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit create_course", error))?;
        Ok(record)
    }

    /// Đọc khóa học. Cần `course.read` trên khóa học.
    pub async fn get_course(
        &self,
        ctx: &RequestContext,
        id: CourseId,
    ) -> Result<CourseRecord, AppError> {
        self.authorize(ctx, Capability::CourseRead, AuthorizeTarget::Course(id))
            .await?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.get_course.acquire", error))?;
        repo::find_course(&mut conn, ctx.org_id, id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Liệt kê khóa học với cursor pagination (`?cursor=&limit=`), lọc theo
    /// danh mục/trạng thái. Cần `course.read@site`.
    pub async fn list_courses(
        &self,
        ctx: &RequestContext,
        filter: CourseListFilter,
    ) -> Result<CursorPage<CourseRecord>, AppError> {
        self.authorize(ctx, Capability::CourseRead, AuthorizeTarget::Site)
            .await?;
        let limit = clamp_cursor_limit(filter.limit);
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.list_courses.acquire", error))?;
        let rows = repo::list_courses(&mut conn, ctx.org_id, &filter, i64::from(limit) + 1).await?;
        Ok(CursorPage::from_rows(rows, limit, |row| row.id.get()))
    }

    /// Sửa khóa học có optimistic lock.
    ///
    /// - Course đã archive → `422`.
    /// - Version lệch → `409 Conflict`.
    /// - Danh mục mới phải thuộc cùng org (FK + org isolation → `404` nếu
    ///   không thuộc org này).
    pub async fn update_course(
        &self,
        ctx: &RequestContext,
        id: CourseId,
        expected_version: i32,
        input: UpdateCourseInput,
    ) -> Result<CourseRecord, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        self.authorize(ctx, Capability::CourseUpdate, AuthorizeTarget::Course(id))
            .await?;
        let actor_id = ctx.require_actor().map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin update_course", error))?;
        let current = repo::find_course(&mut *tx, ctx.org_id, id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_course_editable(current.status).map_err(AppError::from)?;
        if let Some(category_id) = input.category_id {
            if repo::find_category(&mut *tx, ctx.org_id, category_id)
                .await?
                .is_none()
            {
                return Err(AppError::NotFound);
            }
        }
        let patch = validate_update_course(current.start_at, current.end_at, &input)
            .map_err(AppError::from)?;
        if current.version != expected_version {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "course.version_conflict_expected_arg0_current_arg1",
                &[
                    ("arg0", (expected_version).to_string()),
                    ("arg1", (current.version).to_string()),
                ],
            )));
        }
        let updated =
            repo::update_course(&mut *tx, ctx.org_id, id, expected_version, &patch, actor_id)
                .await?
                .ok_or_else(|| {
                    AppError::conflict(tr(Lang::En, "course.version_changed_concurrently"))
                })?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit update_course", error))?;
        Ok(updated)
    }

    /// Xuất bản khóa học `draft -> published` với optimistic lock.
    pub async fn publish_course(
        &self,
        ctx: &RequestContext,
        id: CourseId,
        expected_version: i32,
    ) -> Result<CourseRecord, AppError> {
        self.change_status(ctx, id, expected_version, CourseStatus::Published)
            .await
    }

    /// Lưu trữ khóa học (`draft|published -> archived`) với optimistic lock.
    pub async fn archive_course(
        &self,
        ctx: &RequestContext,
        id: CourseId,
        expected_version: i32,
    ) -> Result<CourseRecord, AppError> {
        self.change_status(ctx, id, expected_version, CourseStatus::Archived)
            .await
    }

    async fn change_status(
        &self,
        ctx: &RequestContext,
        id: CourseId,
        expected_version: i32,
        next_status: CourseStatus,
    ) -> Result<CourseRecord, AppError> {
        if expected_version <= 0 {
            return Err(AppError::from(DomainError::invalid_value(
                "version",
                expected_version.to_string(),
            )));
        }
        self.authorize(ctx, Capability::CourseUpdate, AuthorizeTarget::Course(id))
            .await?;
        let actor_id = ctx.require_actor().map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin change_course_status", error))?;
        let current = repo::find_course(&mut *tx, ctx.org_id, id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_course_transition(current.status, next_status).map_err(AppError::from)?;
        if current.version != expected_version {
            return Err(AppError::conflict(tr_fmt(
                Lang::En,
                "course.version_conflict_expected_arg0_current_arg1",
                &[
                    ("arg0", (expected_version).to_string()),
                    ("arg1", (current.version).to_string()),
                ],
            )));
        }
        let updated = repo::set_course_status(
            &mut *tx,
            ctx.org_id,
            id,
            expected_version,
            next_status,
            actor_id,
        )
        .await?
        .ok_or_else(|| AppError::conflict(tr(Lang::En, "course.version_changed_concurrently")))?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit change_course_status", error))?;
        Ok(updated)
    }

    // -----------------------------------------------------------------------
    // Section
    // -----------------------------------------------------------------------

    /// Tạo section trong khóa học. Cần `course.update` trên khóa học.
    /// `position` mặc định = max + 1; ngày bắt đầu/kết thúc được validate.
    pub async fn create_section(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        input: CreateSectionInput,
    ) -> Result<SectionRecord, AppError> {
        let valid = validate_create_section(&input).map_err(AppError::from)?;
        self.authorize(
            ctx,
            Capability::CourseUpdate,
            AuthorizeTarget::Course(course_id),
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin create_section", error))?;
        let course = repo::find_course(&mut *tx, ctx.org_id, course_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_course_editable(course.status).map_err(AppError::from)?;
        let record = repo::insert_section(&mut *tx, ctx.org_id, course_id, &valid).await?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit create_section", error))?;
        Ok(record)
    }

    /// Liệt kê section của khóa học theo `(position, id)`. Cần `course.read`.
    pub async fn list_sections(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
    ) -> Result<Vec<SectionRecord>, AppError> {
        self.authorize(
            ctx,
            Capability::CourseRead,
            AuthorizeTarget::Course(course_id),
        )
        .await?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| course_db_err("course.list_sections.acquire", error))?;
        repo::list_sections(&mut conn, ctx.org_id, course_id).await
    }

    /// Sửa section (tiêu đề, position, visibility, ngày). Cần `course.update`.
    pub async fn update_section(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
        section_id: SectionId,
        input: UpdateSectionInput,
    ) -> Result<SectionRecord, AppError> {
        self.authorize(
            ctx,
            Capability::CourseUpdate,
            AuthorizeTarget::Course(course_id),
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| course_db_err("begin update_section", error))?;
        let course = repo::find_course(&mut *tx, ctx.org_id, course_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_course_editable(course.status).map_err(AppError::from)?;
        let current = repo::find_section(&mut *tx, ctx.org_id, course_id, section_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let patch = validate_update_section(current.start_at, current.end_at, &input)
            .map_err(AppError::from)?;
        let record = repo::update_section(&mut *tx, ctx.org_id, course_id, section_id, &patch)
            .await?
            .ok_or(AppError::NotFound)?;
        tx.commit()
            .await
            .map_err(|error| course_db_err("commit update_section", error))?;
        Ok(record)
    }
}

// Pagination của core dùng cho tài liệu/route nếu cần offset sau này.
#[allow(dead_code)]
fn _pagination_type_used(_: Pagination) {}
