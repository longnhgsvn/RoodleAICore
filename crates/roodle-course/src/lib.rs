//! `roodle-course` — miền khóa học của core LMS (schema `roodle_*`).
//!
//! Bố cục theo ADR 0001 (R3/R4/R5):
//! - [`model`]: domain thuần (validate, kiểu dữ liệu, event) — không dùng
//!   `sqlx`/`axum`/`askama`.
//! - [`repo`]: hàm truy vấn nhận `&mut PgConnection` (lấy từ transaction của
//!   service), **không** mở pool, **không** có trait `Repository<T>`.
//! - [`service`]: sở hữu transaction (`pool.begin` → repo → outbox → commit),
//!   validate thuần trước, authorize trong service.
//!
//! Quy ước port: chỉ định nghĩa trait port cho thành phần có nhiều
//! implementation thật (`BlobStore`, `Mailer`, `PaymentGateway`, `AiProvider`,
//! `Clock`); không tạo trait `Repository<T>` chung cho bảng.

pub mod activity;
pub mod enrollment;
pub mod model;
pub mod repo;
pub mod service;

pub use enrollment::{
    ensure_enrollment_transition, validate_enroll, EnrollInput, EnrollmentConfirmedPayload,
    EnrollmentEvent, EnrollmentEventPayload, EnrollmentId, EnrollmentListFilter, EnrollmentRecord,
    EnrollmentService, EnrollmentSource, EnrollmentWithdrawnPayload, ValidatedEnroll,
};

pub use model::{
    clamp_cursor_limit, ensure_course_editable, ensure_course_transition, validate_create_category,
    validate_create_course, validate_create_section, validate_update_category,
    validate_update_course, validate_update_section, CategoryRecord, CourseCreatedEvent,
    CourseListFilter, CourseRecord, CreateCategoryInput, CreateCourseInput, CreateSectionInput,
    CursorPage, SectionId, SectionRecord, UpdateCategoryInput, UpdateCourseInput,
    UpdateSectionInput, ValidatedCourseUpdate, ValidatedCreateCategory, ValidatedCreateCourse,
    ValidatedCreateSection, ValidatedUpdateCategory, ValidatedUpdateSection,
};
pub use service::{authorize_course_create, create_course, create_course_with_hook, CourseService};

pub use activity::{
    validate_book_content, validate_create_activity, validate_folder_content,
    validate_page_content, validate_update_activity, validate_url_content, ActivityContent,
    ActivityContentInput, ActivityDetail, ActivityKind, ActivityKindHandler, ActivityListFilter,
    ActivityRecord, ActivityRegistry, ActivityService, BookChapterInput, BookChapterRecord,
    BookContentInput, BookContentRecord, BookNumbering, CompletionMode, CreateActivityInput,
    DisplayMode, FolderContentInput, FolderContentRecord, HandlerFuture, MoveActivityInput,
    PageContentInput, PageContentRecord, PageFormat, SectionRef, UpdateActivityInput,
    UrlContentInput, UrlContentRecord, ValidatedBookChapter, ValidatedContent,
};
