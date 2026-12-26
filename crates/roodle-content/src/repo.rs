//! Repo miền nội dung: hàm nhận `&mut PgConnection` (transaction của service),
//! lọc `org_id`, không mở pool và không có trait `Repository<T>`.
//!
//! Dữ liệu loại riêng nằm ở bảng con `roodle_page`, `roodle_url`,
//! `roodle_folder`, `roodle_book` (+ `roodle_book_chapter`). Không EAV.

use roodle_core::{ActivityId, AppError, InfraError, OrgId};
use sqlx::{PgConnection, Row};

use crate::model::{
    BookChapterRecord, BookNumbering, BookRecord, ContentPayload, DisplayMode, FolderRecord,
    PageFormat, PageRecord, UrlRecord, ValidatedBook, ValidatedFolder, ValidatedPage, ValidatedUrl,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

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

fn missing_child(table: &'static str) -> AppError {
    AppError::Infra(InfraError::database(
        table,
        tr(Lang::En, "content.missing_child_row_for_activity"),
    ))
}

/// Đọc page.
pub async fn load_page(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<PageRecord, AppError> {
    let row = sqlx::query(
        "select activity_id, org_id, content, format, display, revision, created_at, updated_at \
         from roodle_page where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_page", error))?
    .ok_or_else(|| missing_child("roodle_page"))?;
    Ok(PageRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        content: row.get("content"),
        format: PageFormat::parse(&row.get::<String, _>("format")).map_err(AppError::from)?,
        display: DisplayMode::parse(&row.get::<String, _>("display")).map_err(AppError::from)?,
        revision: row.get("revision"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Cập nhật page, tăng revision 1.
pub async fn update_page(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
    page: &ValidatedPage,
) -> Result<PageRecord, AppError> {
    let rows = sqlx::query(
        "update roodle_page set content = $3, format = $4, display = $5, \
            revision = revision + 1 \
         where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .bind(&page.content)
    .bind(page.format.as_str())
    .bind(page.display.as_str())
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("update roodle_page", error))?
    .rows_affected();
    if rows == 0 {
        return Err(AppError::NotFound);
    }
    load_page(&mut *conn, org_id, activity_id).await
}

/// Đọc url.
pub async fn load_url(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<UrlRecord, AppError> {
    let row = sqlx::query(
        "select activity_id, org_id, url, display, created_at, updated_at \
         from roodle_url where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_url", error))?
    .ok_or_else(|| missing_child("roodle_url"))?;
    Ok(UrlRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        url: row.get("url"),
        display: DisplayMode::parse(&row.get::<String, _>("display")).map_err(AppError::from)?,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Cập nhật url.
pub async fn update_url(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
    url: &ValidatedUrl,
) -> Result<UrlRecord, AppError> {
    let rows = sqlx::query(
        "update roodle_url set url = $3, display = $4 where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .bind(&url.url)
    .bind(url.display.as_str())
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("update roodle_url", error))?
    .rows_affected();
    if rows == 0 {
        return Err(AppError::NotFound);
    }
    load_url(&mut *conn, org_id, activity_id).await
}

/// Đọc folder.
pub async fn load_folder(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<FolderRecord, AppError> {
    let row = sqlx::query(
        "select activity_id, org_id, intro, show_expanded, created_at, updated_at \
         from roodle_folder where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_folder", error))?
    .ok_or_else(|| missing_child("roodle_folder"))?;
    Ok(FolderRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        intro: row.get("intro"),
        show_expanded: row.get("show_expanded"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Cập nhật folder.
pub async fn update_folder(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
    folder: &ValidatedFolder,
) -> Result<FolderRecord, AppError> {
    let rows = sqlx::query(
        "update roodle_folder set intro = $3, show_expanded = $4 \
         where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .bind(folder.intro.as_deref())
    .bind(folder.show_expanded)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("update roodle_folder", error))?
    .rows_affected();
    if rows == 0 {
        return Err(AppError::NotFound);
    }
    load_folder(&mut *conn, org_id, activity_id).await
}

/// Đọc book + chương.
pub async fn load_book(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<BookRecord, AppError> {
    let row = sqlx::query(
        "select activity_id, org_id, intro, numbering, custom_titles, created_at, updated_at \
         from roodle_book where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_book", error))?
    .ok_or_else(|| missing_child("roodle_book"))?;
    let chapters = sqlx::query(
        "select id, book_activity_id as activity_id, org_id, title, content, position \
         from roodle_book_chapter where org_id = $1 and book_activity_id = $2 \
         order by position asc, id asc",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("list roodle_book_chapter", error))?;
    let chapters = chapters
        .iter()
        .map(|row| BookChapterRecord {
            id: row.get("id"),
            activity_id: ActivityId::new(row.get("activity_id")),
            org_id: OrgId::new(row.get("org_id")),
            title: row.get("title"),
            content: row.get("content"),
            position: row.get("position"),
        })
        .collect();
    Ok(BookRecord {
        activity_id: ActivityId::new(row.get("activity_id")),
        org_id: OrgId::new(row.get("org_id")),
        intro: row.get("intro"),
        numbering: BookNumbering::parse(&row.get::<String, _>("numbering"))
            .map_err(AppError::from)?,
        custom_titles: row.get("custom_titles"),
        chapters,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Cập nhật book + thay toàn bộ chương theo thứ tự mới.
pub async fn update_book(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
    book: &ValidatedBook,
) -> Result<BookRecord, AppError> {
    let rows = sqlx::query(
        "update roodle_book set intro = $3, numbering = $4, custom_titles = $5 \
         where org_id = $1 and activity_id = $2",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .bind(book.intro.as_deref())
    .bind(book.numbering.as_str())
    .bind(book.custom_titles)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("update roodle_book", error))?
    .rows_affected();
    if rows == 0 {
        return Err(AppError::NotFound);
    }
    sqlx::query("delete from roodle_book_chapter where org_id = $1 and book_activity_id = $2")
        .bind(org_id.get())
        .bind(activity_id.get())
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_error("delete roodle_book_chapter", error))?;
    for (idx, chapter) in book.chapters.iter().enumerate() {
        sqlx::query(
            "insert into roodle_book_chapter \
                (org_id, book_activity_id, title, content, position) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(org_id.get())
        .bind(activity_id.get())
        .bind(&chapter.title)
        .bind(&chapter.content)
        .bind(idx as i32)
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_book_chapter", error))?;
    }
    load_book(&mut *conn, org_id, activity_id).await
}

/// Đọc nội dung theo kind.
pub async fn load_content(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
    kind: &str,
) -> Result<ContentPayload, AppError> {
    match kind {
        "page" => Ok(ContentPayload::Page(
            load_page(&mut *conn, org_id, activity_id).await?,
        )),
        "url" => Ok(ContentPayload::Url(
            load_url(&mut *conn, org_id, activity_id).await?,
        )),
        "folder" => Ok(ContentPayload::Folder(
            load_folder(&mut *conn, org_id, activity_id).await?,
        )),
        "book" => Ok(ContentPayload::Book(
            load_book(&mut *conn, org_id, activity_id).await?,
        )),
        other => Err(AppError::Unprocessable {
            detail: tr_fmt(
                Lang::En,
                "content.unsupported_kind_in_content_domain_other",
                &[("other", (other).to_string())],
            ),
        }),
    }
}
