//! The `matrix_filters` table: the filters Matrix clients upload.
//!
//! A client uploads a filter once and passes the returned id to `/sync` and
//! `/messages`. [`insert`] stores the filter JSON as sent and returns the new
//! id; [`get`] reads one back, only for the account that owns it.

use serde_json::Value;
use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// [`insert`]: stores the filter and returns its id.
const INSERT_SQL: &str = "INSERT INTO matrix_filters (user_id, filter) VALUES ($1, $2)
  RETURNING filter_id";

/// [`get`]: one account's filter by id.
const GET_SQL: &str = "SELECT filter FROM matrix_filters WHERE user_id = $1 AND filter_id = $2";

/// Stores `filter` for `user_id` and returns the id the server gave it.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E>(executor: E, user_id: Uuid, filter: &Value) -> AppResult<i64>
where
    E: Executor<'e, Database = Postgres>,
{
    let filter_id = sqlx::query_scalar::<_, i64>(INSERT_SQL)
        .bind(user_id)
        .bind(filter)
        .fetch_one(executor)
        .await?;
    Ok(filter_id)
}

/// The filter `filter_id` of `user_id`, or `None` when the account has none by that id.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(executor: E, user_id: Uuid, filter_id: i64) -> AppResult<Option<Value>>
where
    E: Executor<'e, Database = Postgres>,
{
    let filter = sqlx::query_scalar::<_, Value>(GET_SQL)
        .bind(user_id)
        .bind(filter_id)
        .fetch_optional(executor)
        .await?;
    Ok(filter)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_fixtures::local_user;

    /// A stored filter reads back as sent, and ids are distinct.
    #[tokio::test]
    async fn a_stored_filter_reads_back() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_filter_model").await;
        let first = json!({"room": {"timeline": {"limit": 5}}});
        let second = json!({"event_fields": ["type"]});

        let first_id = insert(db.pool(), user.id, &first).await.expect("insert");
        let second_id = insert(db.pool(), user.id, &second).await.expect("insert");

        assert_ne!(first_id, second_id, "each upload gets its own id");
        assert_eq!(
            get(db.pool(), user.id, first_id).await.expect("get"),
            Some(first),
            "the first filter"
        );
        assert_eq!(
            get(db.pool(), user.id, second_id).await.expect("get"),
            Some(second),
            "the second filter"
        );
    }

    /// An unknown id, and another account's id, read as none.
    #[tokio::test]
    async fn an_unknown_or_foreign_filter_is_none() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let owner = local_user(db.pool(), "matrix_filter_owner").await;
        let other = local_user(db.pool(), "matrix_filter_other").await;
        let id = insert(db.pool(), owner.id, &json!({}))
            .await
            .expect("insert");

        assert_eq!(
            get(db.pool(), owner.id, id.saturating_add(1000))
                .await
                .expect("get"),
            None,
            "unknown id"
        );
        assert_eq!(
            get(db.pool(), other.id, id).await.expect("get"),
            None,
            "another account's id"
        );
    }
}
