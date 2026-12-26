//! Sự kiện lịch (`roodle_calendar_event`).
//!
//! Bước roadmap `notification-calendar` (P5, order 45).
//!
//! ## Quyền hiển thị
//!
//! Bảng `roodle_calendar_event` (migration 0001) có `visibility`:
//! `private | course | org | public` và `created_by`.
//!
//! - `private`: chỉ người tạo thấy.
//! - `course`: thành viên đang ghi danh active của khóa học thấy.
//! - `org`: mọi thành viên trong org thấy.
//! - `public`: mọi thành viên đã xác thực trong org thấy (core chưa mở public
//!   ẩn danh; addon có thể mở).
//! - Người có quyền quản trị org (`org.manage` scope site) thấy toàn bộ sự kiện
//!   của org (phục vụ trang quản trị).
//!
//! Mọi truy vấn đều lọc `org_id = ctx.org_id` ⇒ không rò dữ liệu chéo org.
//! Service kiểm quyền tạo sự kiện trong service, không chỉ ở route.

use chrono::{DateTime, Utc};
use roodle_core::i18n::{tr, Lang};
use roodle_core::{AppError, Capability, DomainError, InfraError, OrgId, RequestContext, UserId};
use sqlx::{FromRow, PgConnection, PgPool, Row};

/// Độ dài tối đa của tiêu đề sự kiện.
pub const MAX_TITLE_LEN: usize = 200;
/// Độ dài tối đa của mô tả sự kiện.
pub const MAX_DESCRIPTION_LEN: usize = 4000;

/// Mức hiển thị của sự kiện lịch (khớp CHECK 0001).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarVisibility {
    Private,
    Course,
    Org,
    Public,
}

impl CalendarVisibility {
    /// Giá trị text lưu DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Course => "course",
            Self::Org => "org",
            Self::Public => "public",
        }
    }

    /// Parse text trong DB/request; `None` nếu không hợp lệ.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "private" => Some(Self::Private),
            "course" => Some(Self::Course),
            "org" => Some(Self::Org),
            "public" => Some(Self::Public),
            _ => None,
        }
    }
}

/// Loại sự kiện hợp lệ theo CHECK 0001.
pub const EVENT_KINDS: [&str; 6] = [
    "event",
    "deadline",
    "quiz",
    "attendance",
    "holiday",
    "other",
];

/// Một sự kiện lịch đã lưu.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct CalendarEvent {
    pub id: i64,
    pub org_id: i64,
    pub course_id: Option<i64>,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub all_day: bool,
    pub kind: String,
    pub visibility: String,
    pub created_by: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Dữ liệu tạo sự kiện lịch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCalendarEventInput {
    pub course_id: Option<i64>,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub all_day: bool,
    pub kind: String,
    pub visibility: CalendarVisibility,
}

/// Bộ lọc liệt kê sự kiện hiển thị cho người dùng.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEventsInput {
    /// Chỉ lấy sự kiện bắt đầu trước mốc này (tuỳ chọn).
    pub until: Option<DateTime<Utc>>,
    /// Chỉ lấy sự kiện kết thúc sau mốc này (tuỳ chọn).
    pub since: Option<DateTime<Utc>>,
    /// Lọc theo khóa học (tuỳ chọn).
    pub course_id: Option<i64>,
    /// Giới hạn số dòng (1..=200).
    pub limit: i64,
}

impl Default for ListEventsInput {
    fn default() -> Self {
        Self {
            until: None,
            since: None,
            course_id: None,
            limit: 100,
        }
    }
}

/// Kiểm tra dữ liệu tạo sự kiện (thuần, không DB).
pub fn validate_event(input: &CreateCalendarEventInput) -> Result<(), DomainError> {
    let title = input.title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE_LEN {
        return Err(DomainError::invalid_value("title", input.title.clone()));
    }
    if let Some(desc) = &input.description {
        if desc.chars().count() > MAX_DESCRIPTION_LEN {
            return Err(DomainError::invalid_value(
                "description",
                tr(Lang::En, "engagement.too_long"),
            ));
        }
    }
    if input.ends_at <= input.starts_at {
        return Err(DomainError::rule_violation(
            "calendar_event_time",
            tr(Lang::En, "engagement.ends_at_must_be_after_starts_at"),
        ));
    }
    if !EVENT_KINDS.contains(&input.kind.as_str()) {
        return Err(DomainError::invalid_value("kind", input.kind.clone()));
    }
    if input.visibility == CalendarVisibility::Course && input.course_id.is_none() {
        return Err(DomainError::invalid_value(
            "course_id",
            tr(
                Lang::En,
                "engagement.event_with_visibility_course_must_have_course_id",
            ),
        ));
    }
    if input.visibility == CalendarVisibility::Course && input.course_id.is_some_and(|id| id <= 0) {
        return Err(DomainError::invalid_value(
            "course_id",
            tr(Lang::En, "common.must_be_0"),
        ));
    }
    Ok(())
}

/// Service lịch.
#[derive(Debug, Clone)]
pub struct CalendarService {
    pool: PgPool,
}

impl CalendarService {
    /// Tạo service từ pool.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Pool nội bộ.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Tạo sự kiện lịch trong org của `ctx`.
    ///
    /// - `private`: mọi người dùng đã xác thực.
    /// - `course`: cần `course.update`/`course.create` (scope site/category/course)
    ///   trên khóa học, và khóa học phải thuộc org.
    /// - `org`/`public`: cần `org.manage` scope site (hoặc `course.update` site).
    pub async fn create_event(
        &self,
        ctx: &RequestContext,
        input: CreateCalendarEventInput,
    ) -> Result<CalendarEvent, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        validate_event(&input).map_err(AppError::from)?;

        let mut conn = self.pool.acquire().await.map_err(|error| {
            AppError::from(InfraError::database("calendar.acquire", error.to_string()))
        })?;

        match input.visibility {
            CalendarVisibility::Private => {}
            CalendarVisibility::Course => {
                let course_id = input.course_id.ok_or_else(|| {
                    AppError::from(DomainError::invalid_value(
                        "course_id",
                        tr(
                            Lang::En,
                            "engagement.event_with_visibility_course_must_have_course_id",
                        ),
                    ))
                })?;
                let category_id: Option<i64> = sqlx::query_scalar(
                    "select category_id from roodle_course \
                     where org_id = $1 and id = $2 and deleted_at is null",
                )
                .bind(ctx.org_id.get())
                .bind(course_id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|error| {
                    AppError::from(InfraError::database("calendar.course", error.to_string()))
                })?;
                let Some(category_id) = category_id else {
                    return Err(AppError::NotFound);
                };
                let allowed = actor_has_capability(
                    &mut conn,
                    ctx.org_id,
                    actor,
                    ctx.now,
                    &[Capability::CourseUpdate, Capability::CourseCreate],
                    Some((course_id, category_id)),
                )
                .await?;
                if !allowed {
                    return Err(AppError::forbidden(
                        tr(Lang::En, "engagement.missing_permission_course_update_to_create_course_calendar_events"),
                    ));
                }
            }
            CalendarVisibility::Org | CalendarVisibility::Public => {
                let allowed = actor_has_capability(
                    &mut conn,
                    ctx.org_id,
                    actor,
                    ctx.now,
                    &[Capability::OrgManage, Capability::CourseUpdate],
                    None,
                )
                .await?;
                if !allowed {
                    return Err(AppError::forbidden(
                        tr(Lang::En, "engagement.missing_permission_org_manage_to_create_organization_wide_calendar_eve"),
                    ));
                }
            }
        }

        let row = sqlx::query_as::<_, CalendarEvent>(
            "insert into roodle_calendar_event \
               (org_id, course_id, title, description, starts_at, ends_at, all_day, kind, visibility, created_by) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             returning id, org_id, course_id, title, description, starts_at, ends_at, \
                       all_day, kind, visibility, created_by, created_at, updated_at",
        )
        .bind(ctx.org_id.get())
        .bind(input.course_id)
        .bind(input.title.trim())
        .bind(input.description.as_deref())
        .bind(input.starts_at)
        .bind(input.ends_at)
        .bind(input.all_day)
        .bind(&input.kind)
        .bind(input.visibility.as_str())
        .bind(actor.get())
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| {
            AppError::from(InfraError::database("calendar.create", error.to_string()))
        })?;
        Ok(row)
    }

    /// Liệt kê sự kiện mà `ctx.actor` được phép thấy (đã lọc quyền theo
    /// visibility + ghi danh + org; quản trị org thấy tất cả).
    pub async fn list_visible_events(
        &self,
        ctx: &RequestContext,
        filter: ListEventsInput,
    ) -> Result<Vec<CalendarEvent>, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let limit = clamp_limit(filter.limit);

        let mut conn = self.pool.acquire().await.map_err(|error| {
            AppError::from(InfraError::database("calendar.acquire", error.to_string()))
        })?;

        let manager = actor_has_capability(
            &mut conn,
            ctx.org_id,
            actor,
            ctx.now,
            &[Capability::OrgManage],
            None,
        )
        .await?;

        let rows = sqlx::query_as::<_, CalendarEvent>(
            "select e.id, e.org_id, e.course_id, e.title, e.description, e.starts_at, \
                    e.ends_at, e.all_day, e.kind, e.visibility, e.created_by, \
                    e.created_at, e.updated_at \
             from roodle_calendar_event e \
             where e.org_id = $1 \
               and ($2::timestamptz is null or e.ends_at > $2) \
               and ($3::timestamptz is null or e.starts_at < $3) \
               and ($4::bigint is null or e.course_id = $4) \
               and ( \
                    $5::bool \
                    or e.visibility in ('org', 'public') \
                    or (e.visibility = 'private' and e.created_by = $6) \
                    or (e.visibility = 'course' and exists ( \
                        select 1 from roodle_enrollment en \
                        where en.org_id = $1 and en.course_id = e.course_id \
                          and en.user_id = $6 and en.status = 'active' \
                    )) \
               ) \
             order by e.starts_at asc, e.id asc \
             limit $7",
        )
        .bind(ctx.org_id.get())
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.course_id)
        .bind(manager)
        .bind(actor.get())
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| {
            AppError::from(InfraError::database("calendar.list", error.to_string()))
        })?;
        Ok(rows)
    }

    /// Lấy một sự kiện nếu `ctx.actor` được phép thấy; `404` nếu không thấy
    /// (dùng chung bộ lọc quyền với [`Self::list_visible_events`]).
    pub async fn get_visible_event(
        &self,
        ctx: &RequestContext,
        event_id: i64,
    ) -> Result<CalendarEvent, AppError> {
        let events = self
            .list_visible_events(
                ctx,
                ListEventsInput {
                    limit: 200,
                    ..ListEventsInput::default()
                },
            )
            .await?;
        events
            .into_iter()
            .find(|event| event.id == event_id)
            .ok_or(AppError::NotFound)
    }
}

fn clamp_limit(limit: i64) -> i64 {
    if limit <= 0 {
        100
    } else {
        limit.min(200)
    }
}

/// Kiểm tra actor có một trong các `capabilities` hay không.
///
/// - `course`: `Some((course_id, category_id))` ⇒ chấp nhận grant scope
///   `site`, `category` khớp category, hoặc `course` khớp course.
/// - `None` ⇒ chỉ chấp nhận grant scope `site`.
async fn actor_has_capability(
    conn: &mut PgConnection,
    org_id: OrgId,
    actor: UserId,
    now: DateTime<Utc>,
    capabilities: &[Capability],
    course: Option<(i64, i64)>,
) -> Result<bool, AppError> {
    let rows = sqlx::query(
        "select ur.scope_type, ur.scope_id, rc.capability \
         from roodle_user_role ur \
         join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
         join roodle_role_capability rc on rc.role_id = r.id \
         join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
         where ur.org_id = $1 and ur.user_id = $2 \
           and u.deleted_at is null and u.status = 'active' \
           and (ur.expires_at is null or ur.expires_at > $3)",
    )
    .bind(org_id.get())
    .bind(actor.get())
    .bind(now)
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| AppError::from(InfraError::database("calendar.grants", error.to_string())))?;

    let allowed_caps: Vec<&str> = capabilities.iter().map(|c| c.as_str()).collect();
    Ok(rows.iter().any(|row| {
        let capability: String = row.get("capability");
        if !allowed_caps.contains(&capability.as_str()) {
            return false;
        }
        let scope_type: String = row.get("scope_type");
        let scope_id: i64 = row.get("scope_id");
        match scope_type.as_str() {
            "site" => true,
            "category" => course.is_some_and(|(_, category_id)| scope_id == category_id),
            "course" => course.is_some_and(|(course_id, _)| scope_id == course_id),
            _ => false,
        }
    }))
}
