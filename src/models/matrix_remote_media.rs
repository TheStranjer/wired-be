//! The `matrix_remote_media` table: other servers' media cached for local clients.
//!
//! A file of another server, `mxc://<server_name>/<media_id>`, is fetched over
//! federation once; the bytes live in the uploader backend under
//! `storage_key`. [`insert`] records a fetched copy and [`get`] reads it back.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::error::AppResult;

/// [`insert`]: records a copy unless one is already there.
const INSERT_SQL: &str = "INSERT INTO matrix_remote_media
     (server_name, media_id, content_type, filename, size, storage_key)
 VALUES ($1, $2, $3, $4, $5, $6)
 ON CONFLICT DO NOTHING
 RETURNING server_name, media_id, content_type, filename, size, storage_key, fetched_at";

/// [`get`]: one cached copy by its `mxc://` parts.
const GET_SQL: &str = "SELECT server_name, media_id, content_type, filename, size,
     storage_key, fetched_at
  FROM matrix_remote_media WHERE server_name = $1 AND media_id = $2";

/// One row of `matrix_remote_media`: a cached copy of another server's file.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct RemoteMedia {
    /// The server the `mxc://` URI names.
    pub server_name: String,
    /// The file's id on that server.
    pub media_id: String,
    /// The content type the remote server gave the file.
    pub content_type: String,
    /// The name the remote server gave the file, if any.
    pub filename: Option<String>,
    /// The file's size in bytes.
    pub size: i64,
    /// The key the uploader backend stored the bytes under.
    pub storage_key: String,
    /// When the copy was made.
    pub fetched_at: DateTime<Utc>,
}

/// A fetched copy to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRemoteMedia<'a> {
    /// The server the `mxc://` URI names.
    pub server_name: &'a str,
    /// The file's id on that server.
    pub media_id: &'a str,
    /// The content type the remote server gave the file.
    pub content_type: &'a str,
    /// The name the remote server gave the file, if any.
    pub filename: Option<&'a str>,
    /// The file's size in bytes.
    pub size: i64,
    /// The key the uploader backend stored the bytes under.
    pub storage_key: &'a str,
}

/// Records `media`; `None` when a copy of that file is already recorded.
///
/// The recorded copy is left as it is, so a caller that gets `None` removes
/// the bytes it stored and reads the winner with [`get`].
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert(pool: &PgPool, media: &NewRemoteMedia<'_>) -> AppResult<Option<RemoteMedia>> {
    let row = sqlx::query_as::<_, RemoteMedia>(INSERT_SQL)
        .bind(media.server_name)
        .bind(media.media_id)
        .bind(media.content_type)
        .bind(media.filename)
        .bind(media.size)
        .bind(media.storage_key)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// The cached copy of `mxc://{server_name}/{media_id}`, if there is one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get(
    pool: &PgPool,
    server_name: &str,
    media_id: &str,
) -> AppResult<Option<RemoteMedia>> {
    let row = sqlx::query_as::<_, RemoteMedia>(GET_SQL)
        .bind(server_name)
        .bind(media_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy to record under `media_id`.
    fn new_media(media_id: &str) -> NewRemoteMedia<'_> {
        NewRemoteMedia {
            server_name: "other.example",
            media_id,
            content_type: "image/png",
            filename: Some("cat.png"),
            size: 12,
            storage_key: "matrix-remote/abc.png",
        }
    }

    /// A recorded copy reads back as written.
    #[tokio::test]
    async fn insert_then_get_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");

        let written = insert(db.pool(), &new_media("abc"))
            .await
            .expect("insert")
            .expect("a new row");
        let read = get(db.pool(), "other.example", "abc").await.expect("get");

        assert_eq!(read, Some(written.clone()), "the stored row reads back");
        assert_eq!(written.filename.as_deref(), Some("cat.png"), "filename");
        assert_eq!(written.size, 12, "size");
    }

    /// An unknown file, or the id on another server, is not found.
    #[tokio::test]
    async fn get_of_an_unknown_file_is_none() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _row = insert(db.pool(), &new_media("abc")).await.expect("insert");

        let other_id = get(db.pool(), "other.example", "zzz").await.expect("get");
        let other_server = get(db.pool(), "third.example", "abc").await.expect("get");

        assert_eq!(other_id, None, "unknown media id");
        assert_eq!(other_server, None, "same id on another server");
    }

    /// A second insert of one file is ignored and the first copy stays.
    #[tokio::test]
    async fn a_second_insert_of_one_file_is_ignored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let first = insert(db.pool(), &new_media("abc")).await.expect("first");
        let other = NewRemoteMedia {
            storage_key: "matrix-remote/other.png",
            ..new_media("abc")
        };

        let again = insert(db.pool(), &other).await.expect("again");
        let kept = get(db.pool(), "other.example", "abc")
            .await
            .expect("get")
            .expect("still there");

        assert!(first.is_some(), "the first is new");
        assert_eq!(again, None, "the duplicate is ignored");
        assert_eq!(kept.storage_key, "matrix-remote/abc.png", "first copy kept");
    }
}
