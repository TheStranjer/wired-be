//! The `matrix_knock_room_state` table: knocks on rooms this server is not in.
//!
//! A server that is not in a room has none of its events, so a knock of a
//! local user is kept as the stub the resident server answered with.
//! [`upsert`] stores one, [`get`] reads it and [`delete`] drops it when the
//! knock is rescinded.

use serde_json::Value;
use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// [`get`]: the knock of one user on one room.
const GET_SQL: &str = "SELECT room_id, user_id, event_id, server, knock_room_state
       FROM matrix_knock_room_state
      WHERE room_id = $1 AND user_id = $2";

/// [`upsert`]: stores the knock, replacing an earlier one for the same room and user.
const UPSERT_SQL: &str = "INSERT INTO matrix_knock_room_state
       (room_id, user_id, event_id, server, knock_room_state)
     VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (room_id, user_id) DO UPDATE SET
       event_id = EXCLUDED.event_id,
       server = EXCLUDED.server,
       knock_room_state = EXCLUDED.knock_room_state";

/// [`delete`]: drops the knock.
const DELETE_SQL: &str = "DELETE FROM matrix_knock_room_state WHERE room_id = $1 AND user_id = $2";

/// One row of `matrix_knock_room_state`: a local user's knock on a remote room.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct RemoteKnock {
    /// The room the user knocked on.
    pub room_id: String,
    /// The knocking local user.
    pub user_id: String,
    /// The knock's `m.room.member` event.
    pub event_id: String,
    /// The resident server that took the knock.
    pub server: String,
    /// The stripped state events that came with the answer.
    pub knock_room_state: Value,
}

/// The knock of `user_id` on `room_id`, or `None` when there is none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Option<RemoteKnock>> {
    let knock = sqlx::query_as::<_, RemoteKnock>(GET_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(knock)
}

/// Stores `knock`, replacing the knock of the same user on the same room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert<'e, E: PgExecutor<'e>>(executor: E, knock: &RemoteKnock) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(&knock.room_id)
        .bind(&knock.user_id)
        .bind(&knock.event_id)
        .bind(&knock.server)
        .bind(&knock.knock_room_state)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Drops the knock of `user_id` on `room_id`; whether there was one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    let deleted = sqlx::query(DELETE_SQL)
        .bind(room_id)
        .bind(user_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_db::test_db;

    /// A knock of `@bob:here.test` on a room of `there.test`.
    fn knock() -> RemoteKnock {
        RemoteKnock {
            room_id: "!room:there.test".to_owned(),
            user_id: "@bob:here.test".to_owned(),
            event_id: "$knock".to_owned(),
            server: "there.test".to_owned(),
            knock_room_state: json!([{"type": "m.room.name", "content": {"name": "x"}}]),
        }
    }

    /// A knock is stored, replaced and dropped.
    #[tokio::test]
    async fn a_knock_round_trips() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool();
        let stored = knock();
        assert_eq!(
            get(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("lookup"),
            None,
            "nothing stored yet"
        );
        upsert(pool, &stored).await.expect("stores");
        let newer = RemoteKnock {
            event_id: "$newer".to_owned(),
            ..stored.clone()
        };
        upsert(pool, &newer).await.expect("replaces");
        assert_eq!(
            get(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("lookup"),
            Some(newer),
            "the second upsert replaced the first"
        );
        assert!(
            delete(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("deletes"),
            "there was a knock to drop"
        );
        assert!(
            !delete(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("deletes again"),
            "nothing left to drop"
        );
    }
}
