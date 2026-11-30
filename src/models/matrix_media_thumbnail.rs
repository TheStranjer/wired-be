//! The `matrix_media_thumbnails` table: the thumbnails of a local Matrix image.
//!
//! A row is one stored thumbnail of `mxc://<server_name>/<media_id>`, its bytes
//! in the uploader backend under `storage_key`. [`insert`] records one (a second
//! thumbnail of the same size and method is ignored) and [`list`] reads all of a
//! file's.

use sqlx::PgPool;

use crate::error::AppResult;

/// [`insert`]: records a thumbnail unless its size and method are already there.
const INSERT_SQL: &str = "INSERT INTO matrix_media_thumbnails
     (server_name, media_id, width, height, method, content_type, storage_key, size)
 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
 ON CONFLICT DO NOTHING";

/// [`list`]: every thumbnail of one file.
const LIST_SQL: &str = "SELECT server_name, media_id, width, height, method, content_type,
     storage_key, size
  FROM matrix_media_thumbnails WHERE server_name = $1 AND media_id = $2
  ORDER BY width, height, method";

/// One row of `matrix_media_thumbnails`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixMediaThumbnail {
    /// The server the `mxc://` URI of the original names.
    pub server_name: String,
    /// The original's id on that server.
    pub media_id: String,
    /// The thumbnail's width in pixels.
    pub width: i32,
    /// The thumbnail's height in pixels.
    pub height: i32,
    /// How it was made: `crop` or `scale`.
    pub method: String,
    /// The content type of the thumbnail's bytes.
    pub content_type: String,
    /// The key the uploader backend stored the bytes under.
    pub storage_key: String,
    /// The thumbnail's size in bytes.
    pub size: i64,
}

/// Records `thumbnail`; returns whether it was new.
///
/// A thumbnail of the same size and method is kept as it is and `false` comes
/// back, so a race between the job and an on-demand request loses nothing.
///
/// # Errors
///
/// A file that is not in `matrix_media` fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert(pool: &PgPool, thumbnail: &MatrixMediaThumbnail) -> AppResult<bool> {
    let written = sqlx::query(INSERT_SQL)
        .bind(&thumbnail.server_name)
        .bind(&thumbnail.media_id)
        .bind(thumbnail.width)
        .bind(thumbnail.height)
        .bind(&thumbnail.method)
        .bind(&thumbnail.content_type)
        .bind(&thumbnail.storage_key)
        .bind(thumbnail.size)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(written > 0)
}

/// Every stored thumbnail of `mxc://{server_name}/{media_id}`, smallest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list(
    pool: &PgPool,
    server_name: &str,
    media_id: &str,
) -> AppResult<Vec<MatrixMediaThumbnail>> {
    let rows = sqlx::query_as::<_, MatrixMediaThumbnail>(LIST_SQL)
        .bind(server_name)
        .bind(media_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::matrix_media::{self, NewMatrixMedia};

    /// Records a file `abc` for the thumbnails to belong to.
    async fn original(pool: &PgPool) {
        let _row = matrix_media::insert(
            pool,
            &NewMatrixMedia {
                server_name: "example.org",
                media_id: "abc",
                uploader: "@alice:example.org",
                content_type: "image/png",
                filename: None,
                size: 12,
                storage_key: "u/abc.png",
            },
        )
        .await
        .expect("original");
    }

    /// A thumbnail of `abc`, `width` wide.
    fn thumbnail(width: i32, method: &str) -> MatrixMediaThumbnail {
        MatrixMediaThumbnail {
            server_name: "example.org".to_owned(),
            media_id: "abc".to_owned(),
            width,
            height: width,
            method: method.to_owned(),
            content_type: "image/jpeg".to_owned(),
            storage_key: format!("u/abc_{width}.jpg"),
            size: 5,
        }
    }

    #[tokio::test]
    async fn insert_then_list_returns_the_rows_smallest_first() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        original(db.pool()).await;

        let big = insert(db.pool(), &thumbnail(96, "crop"))
            .await
            .expect("big");
        let small = insert(db.pool(), &thumbnail(32, "crop"))
            .await
            .expect("small");
        let listed = list(db.pool(), "example.org", "abc").await.expect("list");

        assert!(big && small, "both are new");
        assert_eq!(
            listed,
            [thumbnail(32, "crop"), thumbnail(96, "crop")],
            "smallest first"
        );
    }

    #[tokio::test]
    async fn a_second_thumbnail_of_one_size_and_method_is_ignored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        original(db.pool()).await;
        let first = insert(db.pool(), &thumbnail(32, "crop"))
            .await
            .expect("first");

        let again = insert(db.pool(), &thumbnail(32, "crop"))
            .await
            .expect("again");
        let other_method = insert(db.pool(), &thumbnail(32, "scale"))
            .await
            .expect("other method");

        assert!(first, "the first is new");
        assert!(!again, "the same size and method is kept as it was");
        assert!(other_method, "another method is another row");
    }

    #[tokio::test]
    async fn list_of_another_file_is_empty() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        original(db.pool()).await;
        let _new = insert(db.pool(), &thumbnail(32, "crop"))
            .await
            .expect("insert");

        let listed = list(db.pool(), "example.org", "zzz").await.expect("list");

        assert!(listed.is_empty(), "no thumbnails of an unknown file");
    }

    #[tokio::test]
    async fn a_thumbnail_of_an_unknown_file_is_refused() {
        let db = crate::test_db::test_db().await.expect("test database slot");

        let refused = insert(db.pool(), &thumbnail(32, "crop")).await;

        assert!(refused.is_err(), "the foreign key needs the original");
    }
}
