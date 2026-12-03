//! Rooms joined with partial state: the flag, the servers to ask, and the events held back.
//!
//! A room joined with `omit_members=true` has `matrix_rooms.partial_state`
//! set until its resync has fetched the members the join left out.
//! `matrix_partial_state_servers` holds the `servers_in_room` of the join
//! answer meanwhile, and `matrix_partial_state_pending` the events other
//! servers pushed that the room's rules refused for want of those members.
//! `matrix_partial_state_completed` keeps when each room was completed, as a
//! position of the rooms stream, for `/sync` to send the room again.

use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};

use crate::{error::AppResult, matrix::state::StateMap};

/// [`mark`]: sets the flag.
const MARK_SQL: &str = "UPDATE matrix_rooms SET partial_state = true WHERE room_id = $1";

/// [`mark`]: records the servers in `$2`.
const ADD_SERVERS_SQL: &str = "INSERT INTO matrix_partial_state_servers (room_id, server)
     SELECT $1::text, server FROM unnest($2::text[]) AS named(server)
ON CONFLICT DO NOTHING";

/// [`is_partial`]: the flag, false for an unknown room.
const IS_PARTIAL_SQL: &str = "SELECT COALESCE(
    (SELECT partial_state FROM matrix_rooms WHERE room_id = $1), false)";

/// [`servers`]: the servers named by the join.
const SERVERS_SQL: &str = "SELECT server FROM matrix_partial_state_servers
     WHERE room_id = $1
  ORDER BY server COLLATE \"C\"";

/// [`finish`]: clears the flag.
const CLEAR_SQL: &str = "UPDATE matrix_rooms SET partial_state = false WHERE room_id = $1";

/// [`finish`]: forgets the servers.
const FORGET_SERVERS_SQL: &str = "DELETE FROM matrix_partial_state_servers WHERE room_id = $1";

/// [`queue_pdu`]: holds an event back.
const QUEUE_SQL: &str = "INSERT INTO matrix_partial_state_pending (room_id, origin, pdu)
     VALUES ($1, $2, $3)";

/// [`pending`]: the events held back for a room, oldest first.
const PENDING_SQL: &str = "SELECT id, origin, pdu FROM matrix_partial_state_pending
     WHERE room_id = $1
  ORDER BY id";

/// [`forget_pending`]: drops one held-back event.
const FORGET_PENDING_SQL: &str = "DELETE FROM matrix_partial_state_pending WHERE id = $1";

/// [`record_completion`]: the position is a new value of the events' sequence.
const RECORD_COMPLETION_SQL: &str = "INSERT INTO matrix_partial_state_completed
       (room_id, stream_ordering)
     VALUES ($1, nextval(pg_get_serial_sequence('matrix_events', 'stream_ordering')))
ON CONFLICT (room_id) DO UPDATE SET stream_ordering = EXCLUDED.stream_ordering";

/// [`completed_between`]: which of the rooms in `$1` were completed in `($2, $3]`.
const COMPLETED_BETWEEN_SQL: &str = "SELECT room_id FROM matrix_partial_state_completed
     WHERE room_id = ANY($1::text[]) AND stream_ordering > $2 AND stream_ordering <= $3
  ORDER BY room_id";

/// An event held back while a room's state was partial.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct PendingPdu {
    /// The row's ID; events are reprocessed in this order.
    pub id: i64,
    /// The server that pushed the event.
    pub origin: String,
    /// The PDU as the server sent it.
    pub pdu: Value,
}

/// Marks `room_id` partial and records the `servers` that are in it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn mark(pool: &PgPool, room_id: &str, servers: &[String]) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(MARK_SQL)
        .bind(room_id)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    sqlx::query(ADD_SERVERS_SQL)
        .bind(room_id)
        .bind(servers)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    tx.commit().await?;
    Ok(())
}

/// Whether only part of the state of `room_id` is known; false for an unknown room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn is_partial<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<bool> {
    let partial = sqlx::query_scalar::<_, bool>(IS_PARTIAL_SQL)
        .bind(room_id)
        .fetch_one(executor)
        .await?;
    Ok(partial)
}

/// The servers the join named as being in `room_id`, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn servers<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<Vec<String>> {
    let found = sqlx::query_scalar::<_, String>(SERVERS_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(found)
}

/// Clears the flag of `room_id` and forgets its servers.
///
/// Runs on the caller's connection, so a transaction makes both change together.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn finish(conn: &mut PgConnection, room_id: &str) -> AppResult<()> {
    sqlx::query(CLEAR_SQL)
        .bind(room_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(FORGET_SERVERS_SQL)
        .bind(room_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Holds back `pdu`, which `origin` pushed to `room_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn queue_pdu<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    origin: &str,
    pdu: &Value,
) -> AppResult<()> {
    sqlx::query(QUEUE_SQL)
        .bind(room_id)
        .bind(origin)
        .bind(pdu)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The events held back for `room_id`, oldest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn pending<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Vec<PendingPdu>> {
    let held = sqlx::query_as::<_, PendingPdu>(PENDING_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(held)
}

/// Drops the held-back event `id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn forget_pending<'e, E: PgExecutor<'e>>(executor: E, id: i64) -> AppResult<()> {
    sqlx::query(FORGET_PENDING_SQL)
        .bind(id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// [`join_groups`]: the state groups before and after an event.
const EVENT_GROUPS_SQL: &str =
    "SELECT state_before, state_after FROM matrix_event_state WHERE event_id = $1";

/// [`lock_room`]: the room's persist lock, the one the write step takes.
const LOCK_ROOM_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

/// [`complete_groups`]: adds the entries in `$2` to group `$1`; a slot the group holds is kept.
const FILL_GROUP_SQL: &str = "INSERT INTO matrix_state_group_entries
       (state_group, \"type\", state_key, event_id)
     SELECT $1::bigint, entry.kind, entry.state_key, entry.event_id
       FROM unnest($2::text[], $3::text[], $4::text[])
            AS entry(kind, state_key, event_id)
ON CONFLICT DO NOTHING";

/// [`complete_groups`]: adds the entries in `$3` to every snapshot group
/// after group `$2` that a live event of room `$1` has before or after it.
const FILL_SNAPSHOTS_SQL: &str = "INSERT INTO matrix_state_group_entries
       (state_group, \"type\", state_key, event_id)
     SELECT g.id, entry.kind, entry.state_key, entry.event_id
       FROM matrix_state_groups g
      CROSS JOIN unnest($3::text[], $4::text[], $5::text[])
            AS entry(kind, state_key, event_id)
      WHERE g.room_id = $1 AND g.prev_group IS NULL AND g.id > $2
        AND EXISTS (
            SELECT 1 FROM matrix_event_state s
              JOIN matrix_events e ON e.event_id = s.event_id
             WHERE e.room_id = $1 AND e.stream_ordering > 0 AND NOT e.outlier
               AND (s.state_before = g.id OR s.state_after = g.id))
ON CONFLICT DO NOTHING";

/// The state groups before and after an event: `(before, after)`.
pub type EventGroups = (i64, i64);

/// The state groups before and after `event_id`, or `None` when none are recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn join_groups<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
) -> AppResult<Option<EventGroups>> {
    let groups = sqlx::query_as::<_, EventGroups>(EVENT_GROUPS_SQL)
        .bind(event_id)
        .fetch_optional(executor)
        .await?;
    Ok(groups)
}

/// Takes the room's persist lock until the transaction `conn` is in ends.
///
/// It is the lock the persist pipeline's write step holds, so the room's
/// state does not move while the caller works on it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn lock_room(conn: &mut PgConnection, room_id: &str) -> AppResult<()> {
    sqlx::query(LOCK_ROOM_SQL)
        .bind(room_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Adds `missing` to the state of the join and of everything built on it.
///
/// `groups` are the groups before and after the join. The entries go into
/// the group before it, which every later delta chain starts from, and into
/// each snapshot group a later live event has (a chain cut at its maximum
/// depth copies the partial state). A slot a group holds already is kept: it
/// was set by an event after the join.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn complete_groups(
    conn: &mut PgConnection,
    room_id: &str,
    groups: EventGroups,
    missing: &StateMap,
) -> AppResult<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let (before, after) = groups;
    let kinds: Vec<String> = missing.keys().map(|(kind, _)| kind.to_string()).collect();
    let state_keys: Vec<&str> = missing.keys().map(|(_, key)| key.as_str()).collect();
    let event_ids: Vec<&str> = missing.values().map(|event_id| event_id.as_str()).collect();
    sqlx::query(FILL_GROUP_SQL)
        .bind(before)
        .bind(&kinds)
        .bind(&state_keys)
        .bind(&event_ids)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(FILL_SNAPSHOTS_SQL)
        .bind(room_id)
        .bind(after)
        .bind(&kinds)
        .bind(&state_keys)
        .bind(&event_ids)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Records that the state of `room_id` was completed now, at a new position of the rooms stream.
///
/// The position comes from the sequence of `matrix_events.stream_ordering`,
/// so it is after every position a sync has handed out, even when no event
/// was stored since. Call it last in the transaction that completes the
/// state, so little can pass it before the commit. A later completion of the
/// same room replaces the position.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_completion<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<()> {
    sqlx::query(RECORD_COMPLETION_SQL)
        .bind(room_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The rooms of `room_ids` whose state was completed in the stream positions `(after, up_to]`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn completed_between<'e, E: PgExecutor<'e>>(
    executor: E,
    room_ids: &[String],
    after: i64,
    up_to: i64,
) -> AppResult<Vec<String>> {
    let rooms = sqlx::query_scalar::<_, String>(COMPLETED_BETWEEN_SQL)
        .bind(room_ids)
        .bind(after)
        .bind(up_to)
        .fetch_all(executor)
        .await?;
    Ok(rooms)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::models::matrix_room::{self, NewMatrixRoom};

    /// The room the tests use.
    const ROOM: &str = "!room:remote.test";

    /// Names `servers` as owned strings.
    fn names(servers: &[&str]) -> Vec<String> {
        servers.iter().map(|name| (*name).to_owned()).collect()
    }

    /// Records the room, not partial.
    async fn record(pool: &PgPool) {
        matrix_room::insert(
            pool,
            &NewMatrixRoom {
                room_id: ROOM,
                room_version: "11",
                creator: "@a:remote.test",
                is_public: false,
            },
        )
        .await
        .expect("the room inserts");
    }

    #[tokio::test]
    async fn mark_sets_the_flag_and_finish_clears_it_with_the_servers() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        record(db.pool()).await;
        assert!(!is_partial(db.pool(), ROOM).await.expect("reads"), "full");

        mark(db.pool(), ROOM, &names(&["b.test", "a.test", "b.test"]))
            .await
            .expect("marks");

        assert!(is_partial(db.pool(), ROOM).await.expect("reads"), "partial");
        assert_eq!(
            servers(db.pool(), ROOM).await.expect("reads"),
            names(&["a.test", "b.test"]),
            "each server once, sorted"
        );

        let mut conn = db.pool().acquire().await.expect("a connection");
        finish(&mut conn, ROOM).await.expect("finishes");

        assert!(!is_partial(db.pool(), ROOM).await.expect("reads"), "full");
        assert!(
            servers(db.pool(), ROOM).await.expect("reads").is_empty(),
            "the servers are forgotten"
        );
    }

    #[tokio::test]
    async fn an_unknown_room_is_not_partial() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        assert!(
            !is_partial(db.pool(), "!none:remote.test")
                .await
                .expect("reads"),
            "unknown"
        );
    }

    #[tokio::test]
    async fn completions_are_found_by_position_and_a_later_one_replaces_the_earlier() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let rooms = names(&[ROOM, "!other:remote.test", "!never:remote.test"]);

        record_completion(db.pool(), ROOM).await.expect("records");
        record_completion(db.pool(), "!other:remote.test")
            .await
            .expect("records");

        let positions: Vec<i64> = sqlx::query_scalar(
            "SELECT stream_ordering FROM matrix_partial_state_completed
              ORDER BY stream_ordering",
        )
        .fetch_all(db.pool())
        .await
        .expect("reads");
        let [first, second] = positions[..] else {
            panic!("two completions: {positions:?}");
        };
        assert!(first < second, "each takes a new position");
        assert_eq!(
            completed_between(db.pool(), &rooms, first, second)
                .await
                .expect("reads"),
            names(&["!other:remote.test"]),
            "after the first position, up to the second"
        );
        assert_eq!(
            completed_between(db.pool(), &names(&[ROOM]), 0, second)
                .await
                .expect("reads"),
            names(&[ROOM]),
            "only the rooms asked about"
        );

        record_completion(db.pool(), ROOM).await.expect("records");

        assert!(
            completed_between(db.pool(), &names(&[ROOM]), 0, second)
                .await
                .expect("reads")
                .is_empty(),
            "the earlier position is gone"
        );
        assert_eq!(
            completed_between(db.pool(), &rooms, second, i64::MAX)
                .await
                .expect("reads"),
            names(&[ROOM]),
            "the room has the new one"
        );
    }

    #[tokio::test]
    async fn held_back_events_come_oldest_first_and_go_one_by_one() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        queue_pdu(db.pool(), ROOM, "a.test", &json!({"n": 1}))
            .await
            .expect("queues");
        queue_pdu(db.pool(), ROOM, "b.test", &json!({"n": 2}))
            .await
            .expect("queues");
        queue_pdu(db.pool(), "!other:remote.test", "c.test", &json!({"n": 3}))
            .await
            .expect("queues");

        let held = pending(db.pool(), ROOM).await.expect("reads");

        let origins: Vec<&str> = held.iter().map(|item| item.origin.as_str()).collect();
        assert_eq!(origins, ["a.test", "b.test"], "this room's, oldest first");
        assert_eq!(
            held.first().map(|item| item.pdu.clone()),
            Some(json!({"n": 1}))
        );

        let first = held.first().expect("one").id;
        forget_pending(db.pool(), first).await.expect("forgets");

        let rest = pending(db.pool(), ROOM).await.expect("reads");
        assert_eq!(rest.len(), 1, "one left");
    }
}
