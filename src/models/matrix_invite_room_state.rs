//! The `matrix_invite_room_state` table: invites to rooms this server is not in.
//!
//! A server that is not in a room has none of its events, so an invite of a
//! local user is kept as the stub the inviting server sent. [`upsert`] stores
//! one, [`get`] reads it and [`delete`] drops it when the invite is rejected
//! or accepted.

use serde_json::Value;
use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// [`get`]: the invite of one user to one room.
const GET_SQL: &str = "SELECT room_id, user_id, sender, event_id, invite_room_state
       FROM matrix_invite_room_state
      WHERE room_id = $1 AND user_id = $2";

/// [`upsert`]: stores the invite, replacing an earlier one for the same room and user.
const UPSERT_SQL: &str = "INSERT INTO matrix_invite_room_state
       (room_id, user_id, sender, event_id, invite_room_state)
     VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (room_id, user_id) DO UPDATE SET
       sender = EXCLUDED.sender,
       event_id = EXCLUDED.event_id,
       invite_room_state = EXCLUDED.invite_room_state";

/// [`delete`]: drops the invite.
const DELETE_SQL: &str = "DELETE FROM matrix_invite_room_state WHERE room_id = $1 AND user_id = $2";

/// One row of `matrix_invite_room_state`: a local user's invite to a remote room.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct RemoteInvite {
    /// The room the user is invited to.
    pub room_id: String,
    /// The invited local user.
    pub user_id: String,
    /// The user that sent the invite; their server is the inviting server.
    pub sender: String,
    /// The invite's `m.room.member` event.
    pub event_id: String,
    /// The stripped state events that came with the invite.
    pub invite_room_state: Value,
}

impl RemoteInvite {
    /// The server that sent the invite: the part of `sender` after the first `:`.
    #[must_use]
    pub fn inviting_server(&self) -> Option<&str> {
        self.sender
            .split_once(':')
            .map(|(_, server)| server)
            .filter(|server| !server.is_empty())
    }
}

/// The invite of `user_id` to `room_id`, or `None` when there is none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Option<RemoteInvite>> {
    let invite = sqlx::query_as::<_, RemoteInvite>(GET_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(invite)
}

/// Stores `invite`, replacing the invite of the same user to the same room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert<'e, E: PgExecutor<'e>>(executor: E, invite: &RemoteInvite) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(&invite.room_id)
        .bind(&invite.user_id)
        .bind(&invite.sender)
        .bind(&invite.event_id)
        .bind(&invite.invite_room_state)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Drops the invite of `user_id` to `room_id`; whether there was one.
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

    /// An invite of `@bob:here.test` from `@alice:there.test`.
    fn invite() -> RemoteInvite {
        RemoteInvite {
            room_id: "!room:there.test".to_owned(),
            user_id: "@bob:here.test".to_owned(),
            sender: "@alice:there.test".to_owned(),
            event_id: "$invite".to_owned(),
            invite_room_state: json!([{"type": "m.room.name", "content": {"name": "x"}}]),
        }
    }

    /// The inviting server is the part of the sender after the colon.
    #[test]
    fn the_inviting_server_is_the_senders() {
        assert_eq!(invite().inviting_server(), Some("there.test"));
        let broken = RemoteInvite {
            sender: "alice".to_owned(),
            ..invite()
        };
        assert_eq!(broken.inviting_server(), None, "no server part");
    }

    /// An invite is stored, replaced and dropped.
    #[tokio::test]
    async fn an_invite_round_trips() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool();
        let stored = invite();
        assert_eq!(
            get(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("lookup"),
            None,
            "nothing stored yet"
        );
        upsert(pool, &stored).await.expect("stores");
        let newer = RemoteInvite {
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
            "there was an invite to drop"
        );
        assert!(
            !delete(pool, &stored.room_id, &stored.user_id)
                .await
                .expect("deletes again"),
            "nothing left to drop"
        );
    }
}
