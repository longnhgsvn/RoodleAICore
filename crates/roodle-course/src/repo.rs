//! Repo của miền khóa học.
//!
//! Quy tắc (PHAN-TICH 12.5, ADR 0001):
//! - Mọi hàm nhận `&mut PgConnection` (service truyền `&mut *tx`), KHÔNG nhận
//!   `PgPool` và KHÔNG tự mở transaction.
//! - Không có trait `Repository<T>` chung; repo là các hàm cụ thể theo use case.
//! - SQL viết bằng `sqlx::query`/`query_scalar` runtime (không cần DB lúc build).

use roodle_core::{AppError, CourseId, InfraError, OrgId, UserId};
use sqlx::PgConnection;

use crate::model::{CourseCreatedEvent, ValidatedCreateCourse};

/// Ánh xạ lỗi sqlx: vi phạm unique/FK thành lỗi nghiệp vụ, còn lại là lỗi hạ
/// tầng (chi tiết chỉ để log, không trả ra client).
fn map_db_error(operation: &'static str, error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &error {
        match db.code().as_deref() {
            Some("23505") => {
                return AppError::Conflict {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_unique_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23503") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_invalid_reference",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23514") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_data_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            _ => {}
        }
    }
    AppError::Infra(InfraError::database(operation, error.to_string()))
}

/// Chèn khóa học vào `roodle_course` trong transaction hiện tại.
///
/// Trả về `CourseId` sinh bởi DB. Trạng thái ban đầu luôn `draft`.
pub async fn insert_course(
    conn: &mut PgConnection,
    org_id: OrgId,
    actor_id: UserId,
    course: &ValidatedCreateCourse,
) -> Result<CourseId, AppError> {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_course \
         (org_id, category_id, code, title, summary, status, start_at, end_at, created_by, updated_by) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9) \
         returning id",
    )
    .bind(org_id.get())
    .bind(course.category_id.get())
    .bind(&course.code)
    .bind(&course.title)
    .bind(course.summary.as_deref())
    .bind(course.status.as_str())
    .bind(course.start_at)
    .bind(course.end_at)
    .bind(actor_id.get())
    .fetch_one(conn)
    .await
    .map_err(|error| map_db_error("insert roodle_course", error))?;

    Ok(CourseId::new(id))
}

/// Ghi event outbox vào `roodle_outbox` trong cùng transaction với mutation.
///
/// Gọi cùng `conn` (transaction) của service để event và dữ liệu rollback/commit
/// cùng nhau.
pub async fn enqueue_outbox(
    conn: &mut PgConnection,
    event: &CourseCreatedEvent,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(&event.payload).map_err(|error| {
        AppError::Infra(InfraError::Serialization {
            context: "course.created payload",
            detail: error.to_string(),
        })
    })?;

    sqlx::query(
        "insert into roodle_outbox \
         (org_id, event_id, event_type, aggregate_type, aggregate_id, payload, occurred_at) \
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event.org_id.get())
    .bind(event.event_id)
    .bind(event.event_type)
    .bind(event.aggregate_type)
    .bind(event.aggregate_id.get())
    .bind(payload)
    .bind(event.occurred_at)
    .execute(conn)
    .await
    .map_err(|error| map_db_error("insert roodle_outbox", error))?;

    Ok(())
}

// ===========================================================================
// Catalog repo (roadmap `course-category-service-api`, P3 order 28)
//
// Tất cả hàm nhận `&mut PgConnection` (transaction của service), lọc `org_id`
// ở mọi truy vấn và không tự mở transaction.
// ===========================================================================

use chrono::{DateTime, Utc};
use roodle_core::{CategoryId, CourseStatus};
use sqlx::Row;

use crate::model::{
    CategoryRecord, CourseListFilter, CourseRecord, SectionId, SectionRecord,
    ValidatedCreateCategory, ValidatedCreateSection, ValidatedUpdateCategory,
    ValidatedUpdateSection,
};

fn map_category_row(row: &sqlx::postgres::PgRow) -> CategoryRecord {
    CategoryRecord {
        id: CategoryId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        parent_id: row.get::<Option<i64>, _>("parent_id").map(CategoryId::new),
        name: row.get("name"),
        slug: row.get("slug"),
        position: row.get("position"),
        visible: row.get("visible"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn map_course_row(row: &sqlx::postgres::PgRow) -> CourseRecord {
    let status_raw: String = row.get("status");
    let status = CourseStatus::parse(&status_raw).unwrap_or(CourseStatus::Draft);
    CourseRecord {
        id: CourseId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        category_id: CategoryId::new(row.get("category_id")),
        code: row.get("code"),
        title: row.get("title"),
        summary: row.get("summary"),
        status,
        start_at: row.get("start_at"),
        end_at: row.get("end_at"),
        created_by: row.get::<Option<i64>, _>("created_by").map(UserId::new),
        updated_by: row.get::<Option<i64>, _>("updated_by").map(UserId::new),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        version: row.get("version"),
    }
}

fn map_section_row(row: &sqlx::postgres::PgRow) -> SectionRecord {
    SectionRecord {
        id: SectionId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        title: row.get("title"),
        position: row.get("position"),
        visible: row.get("visible"),
        start_at: row.get("start_at"),
        end_at: row.get("end_at"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

const CATEGORY_COLUMNS: &str =
    "id, org_id, parent_id, name, slug, position, visible, created_at, updated_at";

const COURSE_COLUMNS: &str = "id, org_id, category_id, code, title, summary, status, \
     start_at, end_at, created_by, updated_by, created_at, updated_at, version";

const SECTION_COLUMNS: &str =
    "id, org_id, course_id, title, \"position\", visible, start_at, end_at, created_at, updated_at";

/// Chèn danh mục mới trong transaction hiện tại.
pub async fn insert_category(
    conn: &mut PgConnection,
    org_id: OrgId,
    category: &ValidatedCreateCategory,
) -> Result<CategoryRecord, AppError> {
    let sql = format!(
        "insert into roodle_category (org_id, parent_id, name, slug, position, visible) \
         values ($1, $2, $3, $4, $5, $6) returning {CATEGORY_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(category.parent_id.map(CategoryId::get))
        .bind(&category.name)
        .bind(&category.slug)
        .bind(category.position)
        .bind(category.visible)
        .fetch_one(conn)
        .await
        .map_err(|error| map_db_error("insert roodle_category", error))?;
    Ok(map_category_row(&row))
}

/// Tìm danh mục theo `(org_id, id)`.
pub async fn find_category(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: CategoryId,
) -> Result<Option<CategoryRecord>, AppError> {
    let sql =
        format!("select {CATEGORY_COLUMNS} from roodle_category where org_id = $1 and id = $2");
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("find roodle_category", error))?;
    Ok(row.as_ref().map(map_category_row))
}

/// Cập nhật danh mục (cột `None` giữ nguyên) và trả bản ghi sau khi ghi.
pub async fn update_category(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: CategoryId,
    patch: &ValidatedUpdateCategory,
) -> Result<Option<CategoryRecord>, AppError> {
    let sql = format!(
        "update roodle_category set \
           name = coalesce($3, name), \
           slug = coalesce($4, slug), \
           position = coalesce($5, position), \
           visible = coalesce($6, visible) \
         where org_id = $1 and id = $2 returning {CATEGORY_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .bind(patch.name.as_deref())
        .bind(patch.slug.as_deref())
        .bind(patch.position)
        .bind(patch.visible)
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("update roodle_category", error))?;
    Ok(row.as_ref().map(map_category_row))
}

/// Liệt kê danh mục theo keyset `id > cursor`, tối đa `limit` dòng (service
/// truyền `limit + 1` để biết còn trang sau).
pub async fn list_categories(
    conn: &mut PgConnection,
    org_id: OrgId,
    cursor: Option<i64>,
    fetch_limit: i64,
) -> Result<Vec<CategoryRecord>, AppError> {
    let sql = format!(
        "select {CATEGORY_COLUMNS} from roodle_category \
         where org_id = $1 and ($2::bigint is null or id > $2) \
         order by id asc limit $3"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(cursor)
        .bind(fetch_limit)
        .fetch_all(conn)
        .await
        .map_err(|error| map_db_error("list roodle_category", error))?;
    Ok(rows.iter().map(map_category_row).collect())
}

/// Tìm khóa học chưa xóa theo `(org_id, id)`.
pub async fn find_course(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: CourseId,
) -> Result<Option<CourseRecord>, AppError> {
    let sql = format!(
        "select {COURSE_COLUMNS} from roodle_course \
         where org_id = $1 and id = $2 and deleted_at is null"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("find roodle_course", error))?;
    Ok(row.as_ref().map(map_course_row))
}

/// Cập nhật khóa học có optimistic lock: chỉ ghi khi `version = expected`.
///
/// Trả `Ok(None)` nếu không có dòng nào khớp (id sai/đã xóa hoặc version cũ);
/// service phân biệt 404 hay 409 bằng [`find_course`]. Mỗi lần ghi tăng
/// `version` lên 1.
pub async fn update_course(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: CourseId,
    expected_version: i32,
    patch: &crate::model::ValidatedCourseUpdate,
    actor_id: UserId,
) -> Result<Option<CourseRecord>, AppError> {
    let sql = format!(
        "update roodle_course set \
           category_id = coalesce($4, category_id), \
           title = coalesce($5, title), \
           summary = case when $6 then $7 else summary end, \
           start_at = case when $8 then $9 else start_at end, \
           end_at = case when $10 then $11 else end_at end, \
           updated_by = $3, \
           version = version + 1 \
         where org_id = $1 and id = $2 and version = $12 and deleted_at is null \
         returning {COURSE_COLUMNS}"
    );
    let (set_summary, summary_value) = match &patch.summary {
        Some(value) => (true, value.clone()),
        None => (false, None),
    };
    let (set_start, start_value) = match patch.start_at {
        Some(value) => (true, value),
        None => (false, None),
    };
    let (set_end, end_value) = match patch.end_at {
        Some(value) => (true, value),
        None => (false, None),
    };
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .bind(actor_id.get())
        .bind(patch.category_id.map(CategoryId::get))
        .bind(patch.title.as_deref())
        .bind(set_summary)
        .bind(summary_value.as_deref())
        .bind(set_start)
        .bind(start_value)
        .bind(set_end)
        .bind(end_value)
        .bind(expected_version)
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("update roodle_course", error))?;
    Ok(row.as_ref().map(map_course_row))
}

/// Đặt trạng thái khóa học có optimistic lock (`version = expected`), tăng
/// `version` lên 1 và trả bản ghi mới (None nếu version cũ/không tồn tại).
pub async fn set_course_status(
    conn: &mut PgConnection,
    org_id: OrgId,
    id: CourseId,
    expected_version: i32,
    next_status: CourseStatus,
    actor_id: UserId,
) -> Result<Option<CourseRecord>, AppError> {
    let sql = format!(
        "update roodle_course set status = $4, updated_by = $3, version = version + 1 \
         where org_id = $1 and id = $2 and version = $5 and deleted_at is null \
         returning {COURSE_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(id.get())
        .bind(actor_id.get())
        .bind(next_status.as_str())
        .bind(expected_version)
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("set roodle_course.status", error))?;
    Ok(row.as_ref().map(map_course_row))
}

/// Liệt kê khóa học theo keyset `id > cursor` với bộ lọc danh mục/trạng thái.
pub async fn list_courses(
    conn: &mut PgConnection,
    org_id: OrgId,
    filter: &CourseListFilter,
    fetch_limit: i64,
) -> Result<Vec<CourseRecord>, AppError> {
    let sql = format!(
        "select {COURSE_COLUMNS} from roodle_course \
         where org_id = $1 and deleted_at is null \
           and ($2::bigint is null or id > $2) \
           and ($3::bigint is null or category_id = $3) \
           and ($4::text is null or status = $4) \
         order by id asc limit $5"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(filter.cursor)
        .bind(filter.category_id.map(CategoryId::get))
        .bind(filter.status.map(CourseStatus::as_str))
        .bind(fetch_limit)
        .fetch_all(conn)
        .await
        .map_err(|error| map_db_error("list roodle_course", error))?;
    Ok(rows.iter().map(map_course_row).collect())
}

/// Chèn section; nếu `position` là `None` thì lấy `max(position) + 1` trong
/// khóa học (đọc trong cùng transaction để không lệch khi tạo tuần tự).
pub async fn insert_section(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    section: &ValidatedCreateSection,
) -> Result<SectionRecord, AppError> {
    let position = match section.position {
        Some(value) => value,
        None => {
            let max_pos: Option<i32> = sqlx::query_scalar(
                "select max(\"position\") from roodle_course_section \
                 where org_id = $1 and course_id = $2",
            )
            .bind(org_id.get())
            .bind(course_id.get())
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| map_db_error("max position roodle_course_section", error))?;
            max_pos.unwrap_or(-1) + 1
        }
    };
    let sql = format!(
        "insert into roodle_course_section \
           (org_id, course_id, title, \"position\", visible, start_at, end_at) \
         values ($1, $2, $3, $4, $5, $6, $7) returning {SECTION_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(&section.title)
        .bind(position)
        .bind(section.visible)
        .bind(section.start_at)
        .bind(section.end_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_course_section", error))?;
    Ok(map_section_row(&row))
}

/// Tìm section theo `(org_id, course_id, id)`.
pub async fn find_section(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    id: SectionId,
) -> Result<Option<SectionRecord>, AppError> {
    let sql = format!(
        "select {SECTION_COLUMNS} from roodle_course_section \
         where org_id = $1 and course_id = $2 and id = $3"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_course_section", error))?;
    Ok(row.as_ref().map(map_section_row))
}

/// Cập nhật section (cột `None` giữ nguyên).
pub async fn update_section(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    id: SectionId,
    patch: &ValidatedUpdateSection,
) -> Result<Option<SectionRecord>, AppError> {
    let sql = format!(
        "update roodle_course_section set \
           title = coalesce($4, title), \
           \"position\" = coalesce($5, \"position\"), \
           visible = coalesce($6, visible), \
           start_at = case when $7 then $8 else start_at end, \
           end_at = case when $9 then $10 else end_at end \
         where org_id = $1 and course_id = $2 and id = $3 returning {SECTION_COLUMNS}"
    );
    let (set_start, start_value) = match patch.start_at {
        Some(value) => (true, value),
        None => (false, None),
    };
    let (set_end, end_value) = match patch.end_at {
        Some(value) => (true, value),
        None => (false, None),
    };
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(id.get())
        .bind(patch.title.as_deref())
        .bind(patch.position)
        .bind(patch.visible)
        .bind(set_start)
        .bind(start_value)
        .bind(set_end)
        .bind(end_value)
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("update roodle_course_section", error))?;
    Ok(row.as_ref().map(map_section_row))
}

/// Liệt kê section của khóa học theo `(position, id)`.
pub async fn list_sections(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
) -> Result<Vec<SectionRecord>, AppError> {
    let sql = format!(
        "select {SECTION_COLUMNS} from roodle_course_section \
         where org_id = $1 and course_id = $2 order by \"position\" asc, id asc"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .fetch_all(conn)
        .await
        .map_err(|error| map_db_error("list roodle_course_section", error))?;
    Ok(rows.iter().map(map_section_row).collect())
}

// Giữ import không bị cảnh báo khi file chỉ dùng ở nhánh test/khác.
#[allow(dead_code)]
fn _assert_datetime_used(_: DateTime<Utc>) {}

// ===========================================================================
// Enrollment repo (roadmap `enrollment-service-api`, P3 order 29)
//
// Unique `(course_id, user_id)` do DB đảm bảo (`roodle_enrollment_course_user_key`);
// `map_db_error` đổi `23505` thành `AppError::Conflict` (409). Mọi hàm nhận
// `&mut PgConnection` (transaction của service), lọc `org_id` ở mọi truy vấn.
// ===========================================================================

use roodle_core::EnrollmentStatus;

use crate::enrollment::{
    EnrollmentEvent, EnrollmentId, EnrollmentListFilter, EnrollmentRecord, EnrollmentSource,
    ValidatedEnroll,
};
use roodle_core::i18n::{tr_fmt, Lang};

const ENROLLMENT_COLUMNS: &str = "id, org_id, course_id, user_id, status, source, \
     enrolled_at, start_at, end_at, completed_at, updated_at";

fn map_enrollment_row(row: &sqlx::postgres::PgRow) -> EnrollmentRecord {
    let status_raw: String = row.get("status");
    let status = EnrollmentStatus::parse(&status_raw).unwrap_or(EnrollmentStatus::Active);
    let source_raw: String = row.get("source");
    let source = EnrollmentSource::parse(&source_raw).unwrap_or(EnrollmentSource::Manual);
    EnrollmentRecord {
        id: EnrollmentId::new(row.get("id")),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        user_id: UserId::new(row.get("user_id")),
        status,
        source,
        enrolled_at: row.get("enrolled_at"),
        start_at: row.get("start_at"),
        end_at: row.get("end_at"),
        completed_at: row.get("completed_at"),
        updated_at: row.get("updated_at"),
    }
}

/// Chèn ghi danh mới (`status = active`). Trùng `(course_id, user_id)` trả
/// `AppError::Conflict` (409) do ràng buộc unique DB.
pub async fn insert_enrollment(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    enrollment: &ValidatedEnroll,
) -> Result<EnrollmentRecord, AppError> {
    let sql = format!(
        "insert into roodle_enrollment \
         (org_id, course_id, user_id, status, source, start_at, end_at) \
         values ($1, $2, $3, 'active', $4, $5, $6) returning {ENROLLMENT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(enrollment.user_id.get())
        .bind(enrollment.source.as_str())
        .bind(enrollment.start_at)
        .bind(enrollment.end_at)
        .fetch_one(conn)
        .await
        .map_err(|error| map_db_error("insert roodle_enrollment", error))?;
    Ok(map_enrollment_row(&row))
}

/// Tìm ghi danh theo `(org_id, course_id, id)`.
pub async fn find_enrollment(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    id: EnrollmentId,
) -> Result<Option<EnrollmentRecord>, AppError> {
    let sql = format!(
        "select {ENROLLMENT_COLUMNS} from roodle_enrollment \
         where org_id = $1 and course_id = $2 and id = $3"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(id.get())
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("find roodle_enrollment", error))?;
    Ok(row.as_ref().map(map_enrollment_row))
}

/// Liệt kê ghi danh của khóa học theo keyset `id > cursor` (service truyền
/// `limit + 1` để biết còn trang sau).
pub async fn list_enrollments(
    conn: &mut PgConnection,
    org_id: OrgId,
    filter: &EnrollmentListFilter,
    fetch_limit: i64,
) -> Result<Vec<EnrollmentRecord>, AppError> {
    let sql = format!(
        "select {ENROLLMENT_COLUMNS} from roodle_enrollment \
         where org_id = $1 and course_id = $2 \
           and ($3::bigint is null or user_id = $3) \
           and ($4::text is null or status = $4) \
           and ($5::bigint is null or id > $5) \
         order by id asc limit $6"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(filter.course_id.get())
        .bind(filter.user_id.map(UserId::get))
        .bind(filter.status.map(EnrollmentStatus::as_str))
        .bind(filter.cursor)
        .bind(fetch_limit)
        .fetch_all(conn)
        .await
        .map_err(|error| map_db_error("list roodle_enrollment", error))?;
    Ok(rows.iter().map(map_enrollment_row).collect())
}

/// Đặt trạng thái ghi danh và `completed_at` (chỉ `Some` khi completed, theo
/// CHECK `roodle_enrollment_completed_check`).
pub async fn set_enrollment_status(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    id: EnrollmentId,
    status: EnrollmentStatus,
    completed_at: Option<DateTime<Utc>>,
) -> Result<Option<EnrollmentRecord>, AppError> {
    let sql = format!(
        "update roodle_enrollment set status = $4, completed_at = $5 \
         where org_id = $1 and course_id = $2 and id = $3 returning {ENROLLMENT_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(id.get())
        .bind(status.as_str())
        .bind(completed_at)
        .fetch_optional(conn)
        .await
        .map_err(|error| map_db_error("set roodle_enrollment.status", error))?;
    Ok(row.as_ref().map(map_enrollment_row))
}

/// Ghi event outbox ghi danh (`enrollment.confirmed` / `enrollment.withdrawn`)
/// trong cùng transaction với mutation.
pub async fn enqueue_enrollment_outbox(
    conn: &mut PgConnection,
    event: &EnrollmentEvent,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(&event.payload).map_err(|error| {
        AppError::Infra(InfraError::Serialization {
            context: "enrollment event payload",
            detail: error.to_string(),
        })
    })?;

    sqlx::query(
        "insert into roodle_outbox \
         (org_id, event_id, event_type, aggregate_type, aggregate_id, payload, occurred_at) \
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event.org_id.get())
    .bind(event.event_id)
    .bind(event.event_type)
    .bind(event.aggregate_type)
    .bind(event.aggregate_id.get())
    .bind(payload)
    .bind(event.occurred_at)
    .execute(conn)
    .await
    .map_err(|error| map_db_error("insert roodle_outbox enrollment", error))?;

    Ok(())
}
