//! Seed demo cho core LMS 1.0 (`--seed-demo`) trên schema sạch `roodle_*`.
//!
//! Idempotent: chạy lại không nhân đôi org/role/user/course và không ghi đè
//! mật khẩu đã đặt. Không bao giờ in mật khẩu/hash ra stdout/log.
//!
//! Tạo:
//! - org `demo` ("Roodle Demo") + 4 role mẫu (`admin`, `teacher`, `student`, `guest`);
//! - tài khoản demo `admin`, `teacher1`, `student1` (mật khẩu tạm từ biến môi
//!   trường `SEED_ADMIN_PASSWORD`, `SEED_TEACHER_PASSWORD`, `SEED_STUDENT_PASSWORD`);
//! - danh mục `Demo` + khóa học `DEMO101`.

use anyhow::Context;
use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::{CategoryId, OrgId, RequestContext, UserId};
use roodle_course::{CourseService, CreateCategoryInput, CreateCourseInput};
use roodle_identity::{
    hash_password, AssignRoleInput, CreateOrgInput, OrgService, RbacService, ScopeRef,
};
use sqlx::PgPool;

const DEMO_ORG_SLUG: &str = "demo";
const DEMO_ORG_NAME: &str = "Roodle Demo";
const DEMO_CATEGORY_SLUG: &str = "demo";
const DEMO_CATEGORY_NAME: &str = "Demo";
const DEMO_COURSE_CODE: &str = "DEMO101";
const DEMO_COURSE_TITLE: &str = "Roodle Core 1.0 Demo Course";

fn env_secret(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

async fn ensure_org(pool: &PgPool) -> anyhow::Result<OrgId> {
    if let Some(id) = sqlx::query_scalar::<_, i64>("select id from roodle_org where slug = $1")
        .bind(DEMO_ORG_SLUG)
        .fetch_optional(pool)
        .await
        .context(tr(Lang::En, "server.read_roodle_org"))?
    {
        return Ok(OrgId::new(id));
    }
    let org = OrgService::new(pool.clone())
        .create_org_system(CreateOrgInput {
            slug: DEMO_ORG_SLUG.to_string(),
            name: DEMO_ORG_NAME.to_string(),
            settings: None,
        })
        .await
        .context(tr(Lang::En, "server.create_demo_org"))?;
    Ok(org.id)
}

async fn ensure_user(
    pool: &PgPool,
    org_id: OrgId,
    username: &str,
    display_name: &str,
    password: &str,
) -> anyhow::Result<UserId> {
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "select id from roodle_user where org_id = $1 and username = $2",
    )
    .bind(org_id.get())
    .bind(username)
    .fetch_optional(pool)
    .await
    .context(tr(Lang::En, "server.read_roodle_user"))?
    {
        return Ok(UserId::new(id));
    }
    let password_hash =
        hash_password(password).context(tr(Lang::En, "server.hash_demo_password"))?;
    let email = format!("{username}@example.test");
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_user (org_id, username, email, password_hash, display_name, status) \
         values ($1, $2, $3, $4, $5, 'active') returning id",
    )
    .bind(org_id.get())
    .bind(username)
    .bind(&email)
    .bind(&password_hash)
    .bind(display_name)
    .fetch_one(pool)
    .await
    .context(tr(Lang::En, "server.create_demo_user"))?;
    Ok(UserId::new(id))
}

async fn ensure_role_assignment(
    pool: &PgPool,
    org_id: OrgId,
    user_id: UserId,
    role_shortname: &str,
) -> anyhow::Result<()> {
    let role_id: i64 =
        sqlx::query_scalar("select id from roodle_role where org_id = $1 and shortname = $2")
            .bind(org_id.get())
            .bind(role_shortname)
            .fetch_one(pool)
            .await
            .with_context(|| {
                tr_fmt(
                    Lang::En,
                    "server.missing_built_in_role_role_shortname_seed_default_roles_must_run_first",
                    &[("role_shortname", (role_shortname).to_string())],
                )
            })?;
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from roodle_user_role \
         where org_id = $1 and user_id = $2 and role_id = $3 and scope_type = 'site' and scope_id = 0)",
    )
    .bind(org_id.get())
    .bind(user_id.get())
    .bind(role_id)
    .fetch_one(pool)
    .await
    .context(tr(Lang::En, "server.check_role_assignment"))?;
    if exists {
        return Ok(());
    }
    RbacService::new(pool.clone())
        .assign_role(AssignRoleInput {
            org_id,
            user_id,
            role_id,
            scope: ScopeRef::site(),
            granted_by: None,
            expires_at: None,
        })
        .await
        .context(tr(Lang::En, "server.assign_built_in_role"))?;
    Ok(())
}

async fn ensure_demo_course(pool: &PgPool, org_id: OrgId, admin_id: UserId) -> anyhow::Result<()> {
    let courses = CourseService::new(pool.clone());
    let ctx = RequestContext::for_actor(org_id, admin_id);

    let category_id: i64 = match sqlx::query_scalar::<_, i64>(
        "select id from roodle_category where org_id = $1 and parent_id is null and slug = $2",
    )
    .bind(org_id.get())
    .bind(DEMO_CATEGORY_SLUG)
    .fetch_optional(pool)
    .await
    .context(tr(Lang::En, "server.read_roodle_category"))?
    {
        Some(id) => id,
        None => courses
            .create_category(
                &ctx,
                CreateCategoryInput {
                    parent_id: None,
                    name: DEMO_CATEGORY_NAME.to_string(),
                    slug: DEMO_CATEGORY_SLUG.to_string(),
                    position: Some(0),
                    visible: Some(true),
                },
            )
            .await
            .context(tr(Lang::En, "server.create_demo_category"))?
            .id
            .get(),
    };

    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from roodle_course where org_id = $1 and code = $2 and deleted_at is null)",
    )
    .bind(org_id.get())
    .bind(DEMO_COURSE_CODE)
    .fetch_one(pool)
    .await
    .context(tr(Lang::En, "server.check_demo_course"))?;
    if !exists {
        courses
            .create_course(
                &ctx,
                CreateCourseInput {
                    category_id: CategoryId::new(category_id),
                    code: DEMO_COURSE_CODE.to_string(),
                    title: DEMO_COURSE_TITLE.to_string(),
                    summary: Some(
                        "Sample data seeded by `roodle-core-server --seed-demo`.".to_string(),
                    ),
                    start_at: None,
                    end_at: None,
                },
            )
            .await
            .context(tr(Lang::En, "server.create_demo_course"))?;
    }
    Ok(())
}

/// Chạy seed demo idempotent.
pub async fn seed_demo(pool: &PgPool) -> anyhow::Result<()> {
    let admin_password = env_secret("SEED_ADMIN_PASSWORD").context(tr(
        Lang::En,
        "server.missing_seed_admin_password_temporary_password_for_the_demo_admin_acco",
    ))?;

    let org_id = ensure_org(pool).await?;
    RbacService::new(pool.clone())
        .seed_default_roles(org_id)
        .await
        .context(tr(
            Lang::En,
            "server.seed_built_in_roles_admin_teacher_student_guest",
        ))?;

    let admin_id = ensure_user(pool, org_id, "admin", "Demo Admin", &admin_password).await?;
    ensure_role_assignment(pool, org_id, admin_id, "admin").await?;

    let mut created = vec!["admin".to_string()];
    if let Some(password) = env_secret("SEED_TEACHER_PASSWORD") {
        let teacher_id = ensure_user(pool, org_id, "teacher1", "Demo Teacher", &password).await?;
        ensure_role_assignment(pool, org_id, teacher_id, "teacher").await?;
        created.push("teacher1".to_string());
    }
    if let Some(password) = env_secret("SEED_STUDENT_PASSWORD") {
        let student_id = ensure_user(pool, org_id, "student1", "Demo Student", &password).await?;
        ensure_role_assignment(pool, org_id, student_id, "student").await?;
        created.push("student1".to_string());
    }

    ensure_demo_course(pool, org_id, admin_id).await?;

    println!(
        "Seed demo core: org={} (id={}), accounts={}, category={}, course={}.",
        DEMO_ORG_SLUG,
        org_id.get(),
        created.join(","),
        DEMO_CATEGORY_SLUG,
        DEMO_COURSE_CODE
    );
    println!("Passwords come from SEED_* environment variables (not printed).");
    Ok(())
}
