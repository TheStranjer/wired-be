//! The `matrix_media` table: one row per file in the Matrix content repository.
//!
//! A file is addressed as `mxc://<server_name>/<media_id>`; the bytes live in
//! the uploader backend under `storage_key`. [`insert`] records an upload and
//! [`get`] reads a file's row back.

use chrono::{DateTime, Utc};
use sqlx::{PgExecutor, PgPool};

use crate::error::AppResult;

/// [`insert`]: records an upload and returns the row.
const INSERT_SQL: &str = "INSERT INTO matrix_media
     (server_name, media_id, uploader, content_type, filename, size, storage_key)
 VALUES ($1, $2, $3, $4, $5, $6, $7)
 RETURNING server_name, media_id, uploader, content_type, filename, size,
     storage_key, inserted_at";

/// [`get`]: one file by its `mxc://` parts.
const GET_SQL: &str = "SELECT server_name, media_id, uploader, content_type, filename, size,
     storage_key, inserted_at
  FROM matrix_media WHERE server_name = $1 AND media_id = $2";

/// One row of `matrix_media`: a file in the content repository.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixMedia {
    /// The server the `mxc://` URI names.
    pub server_name: String,
    /// The file's id on that server.
    pub media_id: String,
    /// The Matrix user ID of the uploader.
    pub uploader: String,
    /// The content type the file is served with.
    pub content_type: String,
    /// The name the uploader gave the file, if any.
    pub filename: Option<String>,
    /// The file's size in bytes.
    pub size: i64,
    /// The key the uploader backend stored the bytes under.
    pub storage_key: String,
    /// When the file was uploaded.
    pub inserted_at: DateTime<Utc>,
}

/// A file to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMatrixMedia<'a> {
    /// The server the `mxc://` URI names.
    pub server_name: &'a str,
    /// The file's id on that server.
    pub media_id: &'a str,
    /// The Matrix user ID of the uploader.
    pub uploader: &'a str,
    /// The content type the file is served with.
    pub content_type: &'a str,
    /// The name the uploader gave the file, if any.
    pub filename: Option<&'a str>,
    /// The file's size in bytes.
    pub size: i64,
    /// The key the uploader backend stored the bytes under.
    pub storage_key: &'a str,
}

/// Records `media`.
///
/// # Errors
///
/// A `(server_name, media_id)` already recorded fails the primary key; any
/// database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E>(executor: E, media: &NewMatrixMedia<'_>) -> AppResult<MatrixMedia>
where
    E: PgExecutor<'e>,
{
    let row = sqlx::query_as::<_, MatrixMedia>(INSERT_SQL)
        .bind(media.server_name)
        .bind(media.media_id)
        .bind(media.uploader)
        .bind(media.content_type)
        .bind(media.filename)
        .bind(media.size)
        .bind(media.storage_key)
        .fetch_one(executor)
        .await?;
    Ok(row)
}

/// The file `mxc://{server_name}/{media_id}`, if it is recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get(
    pool: &PgPool,
    server_name: &str,
    media_id: &str,
) -> AppResult<Option<MatrixMedia>> {
    let row = sqlx::query_as::<_, MatrixMedia>(GET_SQL)
        .bind(server_name)
        .bind(media_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file to record under `media_id`.
    fn new_media(media_id: &str) -> NewMatrixMedia<'_> {
        NewMatrixMedia {
            server_name: "example.org",
            media_id,
            uploader: "@alice:example.org",
            content_type: "image/png",
            filename: Some("cat.png"),
            size: 12,
            storage_key: "u/abc.png",
        }
    }

    #[tokio::test]
    async fn insert_then_get_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");

        let written = insert(db.pool(), &new_media("abc")).await.expect("insert");
        let read = get(db.pool(), "example.org", "abc").await.expect("get");

        assert_eq!(read, Some(written.clone()), "the stored row reads back");
        assert_eq!(written.filename.as_deref(), Some("cat.png"), "filename");
        assert_eq!(written.size, 12, "size");
    }

    #[tokio::test]
    async fn get_of_an_unknown_file_is_none() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _row = insert(db.pool(), &new_media("abc")).await.expect("insert");

        let other_id = get(db.pool(), "example.org", "zzz").await.expect("get");
        let other_server = get(db.pool(), "other.example", "abc").await.expect("get");

        assert_eq!(other_id, None, "unknown media id");
        assert_eq!(other_server, None, "same id on another server");
    }

    #[tokio::test]
    async fn a_second_insert_of_one_id_fails() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _row = insert(db.pool(), &new_media("abc")).await.expect("insert");

        let again = insert(db.pool(), &new_media("abc")).await;

        assert!(again.is_err(), "the primary key refuses a duplicate");
    }
}
