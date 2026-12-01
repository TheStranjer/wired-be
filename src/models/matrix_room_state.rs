//! A Matrix room's current state and memberships, kept denormalised.
//!
//! Almost every request asks "who is in this room?" or "which rooms is this
//! user in?", and resolving that from state groups each time is too slow. So
//! `matrix_current_state` holds the event that fills each `(type, state_key)`
//! slot of a room now, and `matrix_memberships` holds one row per member,
//! read from the `m.room.member` event in that slot. Shape follows Synapse's
//! `current_state_events` and `roommember` storage.
//!
//! [`apply_current_state_delta`] updates both tables from a state delta on the
//! caller's connection. Members are stored as text user IDs: remote users have
//! no `users` row.

use std::collections::BTreeMap;

use sqlx::{FromRow, PgConnection, PgExecutor};

use crate::error::AppResult;
use crate::models::matrix_event::MatrixEvent;

/// The event type whose state events are memberships.
const MEMBER_TYPE: &str = "m.room.member";

/// [`apply_current_state_delta`]: removes the slots in `$2` (types) and `$3`
/// (state keys).
const DELETE_STATE_SQL: &str = "DELETE FROM matrix_current_state
      WHERE room_id = $1
        AND (\"type\", state_key) IN (SELECT * FROM unnest($2::text[], $3::text[]))";

/// [`apply_current_state_delta`]: points the slots in `$2` and `$3` at the
/// events in `$4`.
const UPSERT_STATE_SQL: &str =
    "INSERT INTO matrix_current_state (room_id, \"type\", state_key, event_id)
     SELECT $1::text, slot.kind, slot.state_key, slot.event_id
       FROM unnest($2::text[], $3::text[], $4::text[])
            AS slot(kind, state_key, event_id)
ON CONFLICT (room_id, \"type\", state_key) DO UPDATE SET event_id = EXCLUDED.event_id";

/// [`apply_current_state_delta`]: removes the members in `$2`.
const DELETE_MEMBERS_SQL: &str = "DELETE FROM matrix_memberships
      WHERE room_id = $1 AND user_id = ANY($2::text[])";

/// [`apply_current_state_delta`]: stores the members described by the stored
/// `m.room.member` events in `$2`.
///
/// An event that is not stored, belongs to another room, has no state key or
/// has no `membership` in its content yields no row.
const UPSERT_MEMBERS_SQL: &str = "INSERT INTO matrix_memberships
       (room_id, user_id, membership, event_id, stream_ordering, sender,
        display_name, avatar_url)
     SELECT $1::text, e.state_key, e.json -> 'content' ->> 'membership', e.event_id,
            e.stream_ordering, e.sender, e.json -> 'content' ->> 'displayname',
            e.json -> 'content' ->> 'avatar_url'
       FROM matrix_events e
      WHERE e.event_id = ANY($2::text[])
        AND e.room_id = $1
        AND e.\"type\" = 'm.room.member'
        AND e.state_key IS NOT NULL
        AND e.json -> 'content' ->> 'membership' IS NOT NULL
ON CONFLICT (room_id, user_id) DO UPDATE SET
       membership = EXCLUDED.membership,
       event_id = EXCLUDED.event_id,
       stream_ordering = EXCLUDED.stream_ordering,
       sender = EXCLUDED.sender,
       display_name = EXCLUDED.display_name,
       avatar_url = EXCLUDED.avatar_url,
       forgotten = matrix_memberships.forgotten
                   AND matrix_memberships.event_id = EXCLUDED.event_id";

/// [`rooms_for_user`]: the rooms where the user has this membership, leaving
/// out the ones the user forgot.
const ROOMS_FOR_USER_SQL: &str = "SELECT room_id FROM matrix_memberships
     WHERE user_id = $1 AND membership = $2 AND NOT forgotten
  ORDER BY room_id";

/// [`forget_room`]: marks a left room as forgotten.
const FORGET_ROOM_SQL: &str = "UPDATE matrix_memberships SET forgotten = TRUE
     WHERE room_id = $1 AND user_id = $2 AND membership IN ('leave', 'ban')";

/// [`members`]: the room's members with this membership.
const MEMBERS_SQL: &str = "SELECT * FROM matrix_memberships
     WHERE room_id = $1 AND membership = $2
  ORDER BY user_id";

/// [`joined_servers`]: the server part (after the first `:`) of each joined
/// member's user ID, once each.
const JOINED_SERVERS_SQL: &str = "SELECT server FROM (
    SELECT DISTINCT substr(user_id, strpos(user_id, ':') + 1) AS server
      FROM matrix_memberships
     WHERE room_id = $1 AND membership = 'join'
) AS servers
ORDER BY server COLLATE \"C\"";

/// [`current_state_event`]: the event in one slot of a room's current state.
const CURRENT_STATE_EVENT_SQL: &str = "SELECT e.* FROM matrix_current_state c
       JOIN matrix_events e ON e.event_id = c.event_id
      WHERE c.room_id = $1 AND c.\"type\" = $2 AND c.state_key = $3";

/// [`current_state_entries`]: every slot of a room's current state.
const CURRENT_STATE_ENTRIES_SQL: &str = "SELECT \"type\", state_key, event_id
       FROM matrix_current_state
      WHERE room_id = $1
   ORDER BY \"type\", state_key";

/// [`is_joined`]: whether the user's membership row says `join`.
const IS_JOINED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_memberships
     WHERE room_id = $1 AND user_id = $2 AND membership = 'join'
)";

/// [`all_members`]: every membership row of the room, whatever its membership.
const ALL_MEMBERS_SQL: &str = "SELECT * FROM matrix_memberships
     WHERE room_id = $1
  ORDER BY user_id";

/// [`membership_of`]: one user's membership row in the room.
const MEMBERSHIP_OF_SQL: &str = "SELECT * FROM matrix_memberships
     WHERE room_id = $1 AND user_id = $2";

/// [`ever_joined`]: whether a stored `join` event of the user exists in the room.
const EVER_JOINED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_events
     WHERE room_id = $1
       AND \"type\" = 'm.room.member'
       AND state_key = $2
       AND json -> 'content' ->> 'membership' = 'join'
       AND NOT outlier
       AND rejected_reason IS NULL
)";

/// [`room_version`]: the version a room was created with.
const ROOM_VERSION_SQL: &str = "SELECT room_version FROM matrix_rooms WHERE room_id = $1";

/// One row of `matrix_memberships`: a user's current membership of a room.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct MatrixMembership {
    /// The room.
    pub room_id: String,
    /// The member's user ID; a remote user has no `users` row.
    pub user_id: String,
    /// `join`, `invite`, `leave`, `ban` or `knock`.
    pub membership: String,
    /// The `m.room.member` event the row was read from.
    pub event_id: String,
    /// That event's `stream_ordering`.
    pub stream_ordering: i64,
    /// That event's sender: the member themself, or whoever invited, kicked or
    /// banned them.
    pub sender: String,
    /// The `displayname` in the event's content, if any.
    pub display_name: Option<String>,
    /// The `avatar_url` in the event's content, if any.
    pub avatar_url: Option<String>,
    /// Whether the user forgot the room after leaving it.
    pub forgotten: bool,
}

/// One slot of a room's current state in a delta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateChange<'a> {
    /// The event type.
    pub kind: &'a str,
    /// The state key.
    pub state_key: &'a str,
    /// The event that now fills the slot; `None` empties it.
    pub event_id: Option<&'a str>,
}

/// Applies a state delta to a room's current state and memberships.
///
/// Runs on the caller's connection, so a transaction makes both tables change
/// together. Each change fills or empties one `(type, state_key)` slot; when
/// a slot appears more than once the last change wins. For `m.room.member`
/// slots the membership row is rebuilt from the stored event (its content is
/// read from `matrix_events`, so persist the events first) or removed when the
/// slot is emptied. Applying the same delta again changes nothing.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn apply_current_state_delta(
    conn: &mut PgConnection,
    room_id: &str,
    changes: &[StateChange<'_>],
) -> AppResult<()> {
    let slots: BTreeMap<(&str, &str), Option<&str>> = changes
        .iter()
        .map(|change| ((change.kind, change.state_key), change.event_id))
        .collect();
    let mut set = Slots::default();
    let mut cleared = Slots::default();
    let mut member_events: Vec<&str> = Vec::new();
    let mut cleared_members: Vec<&str> = Vec::new();
    for (&(kind, state_key), &event_id) in &slots {
        if let Some(event) = event_id {
            set.push(kind, state_key, event);
            if kind == MEMBER_TYPE {
                member_events.push(event);
            }
        } else {
            cleared.push(kind, state_key, "");
            if kind == MEMBER_TYPE {
                cleared_members.push(state_key);
            }
        }
    }

    sqlx::query(DELETE_STATE_SQL)
        .bind(room_id)
        .bind(&cleared.kinds)
        .bind(&cleared.state_keys)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(UPSERT_STATE_SQL)
        .bind(room_id)
        .bind(&set.kinds)
        .bind(&set.state_keys)
        .bind(&set.event_ids)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(DELETE_MEMBERS_SQL)
        .bind(room_id)
        .bind(&cleared_members)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(UPSERT_MEMBERS_SQL)
        .bind(room_id)
        .bind(&member_events)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Parallel columns of state slots, bound as `unnest` arrays.
#[derive(Default)]
struct Slots<'a> {
    /// The event types.
    kinds: Vec<&'a str>,
    /// The state keys.
    state_keys: Vec<&'a str>,
    /// The event IDs.
    event_ids: Vec<&'a str>,
}

impl<'a> Slots<'a> {
    /// Appends one slot.
    fn push(&mut self, kind: &'a str, state_key: &'a str, event_id: &'a str) {
        self.kinds.push(kind);
        self.state_keys.push(state_key);
        self.event_ids.push(event_id);
    }
}

/// The IDs of the rooms where `user_id` has `membership`, sorted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn rooms_for_user<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    membership: &str,
) -> AppResult<Vec<String>> {
    let rooms = sqlx::query_scalar::<_, String>(ROOMS_FOR_USER_SQL)
        .bind(user_id)
        .bind(membership)
        .fetch_all(executor)
        .await?;
    Ok(rooms)
}

/// Marks the room as forgotten by `user_id`, who must have left or been banned.
///
/// Returns whether a row changed; `false` for a user who is joined, invited,
/// knocking or has no row. Forgetting twice changes nothing the second time
/// but still returns `true`. A new member event for the user clears the flag.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn forget_room<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    let changed = sqlx::query(FORGET_ROOM_SQL)
        .bind(room_id)
        .bind(user_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(changed > 0)
}

/// The room's members with `membership`, sorted by user ID.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn members<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    membership: &str,
) -> AppResult<Vec<MatrixMembership>> {
    let rows = sqlx::query_as::<_, MatrixMembership>(MEMBERS_SQL)
        .bind(room_id)
        .bind(membership)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The distinct server names of the room's joined members, sorted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn joined_servers<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Vec<String>> {
    let servers = sqlx::query_scalar::<_, String>(JOINED_SERVERS_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(servers)
}

/// The event filling one slot of the room's current state, or `None`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn current_state_event<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    kind: &str,
    state_key: &str,
) -> AppResult<Option<MatrixEvent>> {
    let found = sqlx::query_as::<_, MatrixEvent>(CURRENT_STATE_EVENT_SQL)
        .bind(room_id)
        .bind(kind)
        .bind(state_key)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// Whether the room's current history visibility is `world_readable`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn is_world_readable<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<bool> {
    let event = current_state_event(executor, room_id, "m.room.history_visibility", "").await?;
    Ok(event.is_some_and(|stored| {
        stored
            .json
            .pointer("/content/history_visibility")
            .and_then(serde_json::Value::as_str)
            == Some("world_readable")
    }))
}

/// One slot of a room's current state: `(type, state key, event ID)`.
pub type CurrentStateEntry = (String, String, String);

/// Every slot of the room's current state, ordered by type and state key.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn current_state_entries<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Vec<CurrentStateEntry>> {
    let rows = sqlx::query_as::<_, CurrentStateEntry>(CURRENT_STATE_ENTRIES_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// Whether `user_id` is currently joined to the room.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn is_joined<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    let joined = sqlx::query_scalar::<_, bool>(IS_JOINED_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_one(executor)
        .await?;
    Ok(joined)
}

/// Every membership row of the room, of any membership, sorted by user ID.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn all_members<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Vec<MatrixMembership>> {
    let rows = sqlx::query_as::<_, MatrixMembership>(ALL_MEMBERS_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// `user_id`'s current membership row in the room, or `None` for no row.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn membership_of<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Option<MatrixMembership>> {
    let row = sqlx::query_as::<_, MatrixMembership>(MEMBERSHIP_OF_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Whether a stored, accepted `join` event of `user_id` exists in the room.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn ever_joined<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    let joined = sqlx::query_scalar::<_, bool>(EVER_JOINED_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_one(executor)
        .await?;
    Ok(joined)
}

/// The version string of the room, or `None` for an unknown room.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn room_version<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Option<String>> {
    let version = sqlx::query_scalar::<_, String>(ROOM_VERSION_SQL)
        .bind(room_id)
        .fetch_optional(executor)
        .await?;
    Ok(version)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use sqlx::PgPool;

    use super::*;
    use crate::models::matrix_event::{self, NewMatrixEvent};

    /// A room ID the tests share.
    const ROOM: &str = "!room:example.test";

    /// Stores an `m.room.member` event for `user` and returns its ID.
    async fn member_event(
        pool: &PgPool,
        event_id: &str,
        user: &str,
        sender: &str,
        content: &Value,
    ) -> String {
        let pdu = json!({"type": "m.room.member", "state_key": user, "content": content});
        let new = NewMatrixEvent {
            event_id,
            room_id: ROOM,
            kind: MEMBER_TYPE,
            state_key: Some(user),
            sender,
            origin_server_ts: 1_700_000_000_000,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut tx = pool.begin().await.expect("a transaction begins");
        let stored = matrix_event::insert(&mut tx, &new)
            .await
            .expect("the event inserts");
        tx.commit().await.expect("the transaction commits");
        stored.expect("the event was new").event_id
    }

    /// Stores the `$create` event of [`ROOM`], sent by `sender`.
    async fn create_event(pool: &PgPool, sender: &str) {
        let pdu = json!({"type": "m.room.create", "content": {}});
        let new = NewMatrixEvent {
            event_id: "$create",
            room_id: ROOM,
            kind: "m.room.create",
            state_key: Some(""),
            sender,
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut tx = pool.begin().await.expect("a transaction begins");
        let stored = matrix_event::insert(&mut tx, &new)
            .await
            .expect("the event inserts");
        tx.commit().await.expect("the transaction commits");
        assert!(stored.is_some(), "the create event is new");
    }

    /// Applies `changes` to [`ROOM`] in a transaction.
    async fn apply(pool: &PgPool, changes: &[StateChange<'_>]) {
        let mut tx = pool.begin().await.expect("a transaction begins");
        apply_current_state_delta(&mut tx, ROOM, changes)
            .await
            .expect("the delta applies");
        tx.commit().await.expect("the transaction commits");
    }

    /// A change that fills a member slot.
    const fn set_member<'a>(user: &'a str, event_id: &'a str) -> StateChange<'a> {
        StateChange {
            kind: MEMBER_TYPE,
            state_key: user,
            event_id: Some(event_id),
        }
    }

    /// The user IDs of `rows`.
    fn user_ids(rows: &[MatrixMembership]) -> Vec<&str> {
        rows.iter().map(|row| row.user_id.as_str()).collect()
    }

    #[tokio::test]
    async fn a_delta_with_joins_and_a_leave_fills_both_tables() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = "@alice:example.test";
        let bob = "@bob:example.test";
        let carol = "@carol:example.test";
        let joined = json!({
            "membership": "join",
            "displayname": "Alice",
            "avatar_url": "mxc://example.test/abc",
        });
        let e_alice = member_event(&pool, "$alice", alice, alice, &joined).await;
        let e_bob = member_event(&pool, "$bob", bob, bob, &json!({"membership": "join"})).await;
        let left_content = json!({"membership": "leave"});
        let e_carol = member_event(&pool, "$carol", carol, carol, &left_content).await;
        create_event(&pool, alice).await;

        apply(
            &pool,
            &[
                StateChange {
                    kind: "m.room.create",
                    state_key: "",
                    event_id: Some("$create"),
                },
                set_member(alice, &e_alice),
                set_member(bob, &e_bob),
                set_member(carol, &e_carol),
            ],
        )
        .await;

        let joined_members = members(&pool, ROOM, "join").await.expect("members read");
        assert_eq!(user_ids(&joined_members), [alice, bob], "the joined users");
        let first = joined_members.first().expect("alice is first");
        assert_eq!(first.event_id, "$alice", "the member event");
        assert_eq!(first.sender, alice, "the sender");
        assert_eq!(first.display_name.as_deref(), Some("Alice"), "the name");
        assert_eq!(first.avatar_url.as_deref(), Some("mxc://example.test/abc"));
        assert!(first.stream_ordering > 0, "the event's stream ordering");
        let second = joined_members.get(1).expect("bob is second");
        assert_eq!(second.display_name, None, "no display name in the content");
        assert_eq!(second.avatar_url, None, "no avatar in the content");

        let left = members(&pool, ROOM, "leave").await.expect("members read");
        assert_eq!(user_ids(&left), [carol], "the leaver is a leave row");
        assert!(is_joined(&pool, ROOM, alice).await.expect("reads"), "alice");
        assert!(
            !is_joined(&pool, ROOM, carol).await.expect("reads"),
            "carol"
        );
        assert!(
            !is_joined(&pool, ROOM, "@nobody:example.test")
                .await
                .expect("reads")
        );

        let create_now = current_state_event(&pool, ROOM, "m.room.create", "")
            .await
            .expect("state reads")
            .expect("the create event is current");
        assert_eq!(create_now.event_id, "$create", "the slot's event");
        let member_now = current_state_event(&pool, ROOM, MEMBER_TYPE, bob)
            .await
            .expect("state reads")
            .expect("bob's event is current");
        assert_eq!(member_now.event_id, "$bob", "the member slot's event");
        assert_eq!(
            current_state_event(&pool, ROOM, "m.room.name", "")
                .await
                .expect("state reads"),
            None,
            "an empty slot is None"
        );
    }

    #[tokio::test]
    async fn a_membership_change_replaces_the_row_and_the_slot() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = "@alice:example.test";
        let bob = "@bob:example.test";
        let invite = member_event(
            &pool,
            "$invite",
            bob,
            alice,
            &json!({"membership": "invite"}),
        )
        .await;
        apply(&pool, &[set_member(bob, &invite)]).await;
        let invited = members(&pool, ROOM, "invite").await.expect("members read");
        assert_eq!(user_ids(&invited), [bob], "bob is invited");
        assert_eq!(invited.first().map(|row| row.sender.as_str()), Some(alice));

        let join = member_event(
            &pool,
            "$join",
            bob,
            bob,
            &json!({"membership": "join", "displayname": "Bob"}),
        )
        .await;
        apply(&pool, &[set_member(bob, &join)]).await;

        assert!(
            members(&pool, ROOM, "invite")
                .await
                .expect("reads")
                .is_empty(),
            "no longer invited"
        );
        let joined = members(&pool, ROOM, "join").await.expect("members read");
        assert_eq!(user_ids(&joined), [bob], "now joined");
        let row = joined.first().expect("bob's row");
        assert_eq!(row.event_id, "$join", "the new event");
        assert_eq!(row.sender, bob, "the new sender");
        assert_eq!(row.display_name.as_deref(), Some("Bob"), "the new name");
        assert_eq!(
            rooms_for_user(&pool, bob, "join").await.expect("reads"),
            [ROOM],
            "the room is listed under the new membership"
        );
        assert!(
            rooms_for_user(&pool, bob, "invite")
                .await
                .expect("reads")
                .is_empty(),
            "and not under the old"
        );
        let current = current_state_event(&pool, ROOM, MEMBER_TYPE, bob)
            .await
            .expect("state reads")
            .expect("a current event");
        assert_eq!(current.event_id, "$join", "the slot moved to the new event");
    }

    #[tokio::test]
    async fn an_emptied_member_slot_removes_the_membership() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = "@bob:example.test";
        let join = member_event(&pool, "$join", bob, bob, &json!({"membership": "join"})).await;
        apply(&pool, &[set_member(bob, &join)]).await;
        assert!(is_joined(&pool, ROOM, bob).await.expect("reads"), "joined");

        apply(
            &pool,
            &[StateChange {
                kind: MEMBER_TYPE,
                state_key: bob,
                event_id: None,
            }],
        )
        .await;

        assert!(!is_joined(&pool, ROOM, bob).await.expect("reads"), "gone");
        assert_eq!(
            current_state_event(&pool, ROOM, MEMBER_TYPE, bob)
                .await
                .expect("state reads"),
            None,
            "the slot is empty"
        );
    }

    #[tokio::test]
    async fn remote_users_and_joined_servers() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let users = [
            ("$a", "@alice:example.test", "join"),
            ("$b", "@bob:example.test", "join"),
            ("$c", "@carol:remote.test:8448", "join"),
            ("$d", "@dave:[::1]:8448", "join"),
            ("$e", "@erin:gone.test", "leave"),
            ("$f", "@frank:invited.test", "invite"),
        ];
        let mut changes = Vec::new();
        for (event_id, user, membership) in users {
            let stored = member_event(
                &pool,
                event_id,
                user,
                user,
                &json!({"membership": membership}),
            )
            .await;
            changes.push((stored, user));
        }
        let deltas: Vec<StateChange<'_>> = changes
            .iter()
            .map(|pair| set_member(pair.1, &pair.0))
            .collect();
        apply(&pool, &deltas).await;

        assert_eq!(
            joined_servers(&pool, ROOM).await.expect("servers read"),
            ["[::1]:8448", "example.test", "remote.test:8448"],
            "distinct servers of joined members only, ports kept"
        );
        assert_eq!(
            rooms_for_user(&pool, "@carol:remote.test:8448", "join")
                .await
                .expect("reads"),
            [ROOM],
            "a remote user has rooms without a users row"
        );
        assert!(
            joined_servers(&pool, "!empty:example.test")
                .await
                .expect("servers read")
                .is_empty(),
            "an unknown room has no servers"
        );
    }

    #[tokio::test]
    async fn rooms_for_user_spans_rooms() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = "@bob:example.test";
        let join = member_event(&pool, "$join", bob, bob, &json!({"membership": "join"})).await;
        apply(&pool, &[set_member(bob, &join)]).await;
        let other_pdu = json!({"content": {"membership": "join"}});
        let other = NewMatrixEvent {
            event_id: "$other",
            room_id: "!a:example.test",
            kind: MEMBER_TYPE,
            state_key: Some(bob),
            sender: bob,
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &other_pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut tx = pool.begin().await.expect("a transaction begins");
        let stored = matrix_event::insert(&mut tx, &other)
            .await
            .expect("inserts");
        apply_current_state_delta(&mut tx, "!a:example.test", &[set_member(bob, "$other")])
            .await
            .expect("the delta applies");
        tx.commit().await.expect("the transaction commits");
        assert!(stored.is_some(), "the event is new");

        assert_eq!(
            rooms_for_user(&pool, bob, "join").await.expect("reads"),
            ["!a:example.test", ROOM],
            "both rooms, sorted"
        );
    }

    #[tokio::test]
    async fn reapplying_a_delta_changes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = "@alice:example.test";
        let bob = "@bob:example.test";
        let e_alice = member_event(
            &pool,
            "$alice",
            alice,
            alice,
            &json!({"membership": "join"}),
        )
        .await;
        let e_bob = member_event(&pool, "$bob", bob, bob, &json!({"membership": "leave"})).await;
        let delta = [
            set_member(alice, &e_alice),
            set_member(bob, &e_bob),
            StateChange {
                kind: MEMBER_TYPE,
                state_key: "@ghost:example.test",
                event_id: None,
            },
        ];

        apply(&pool, &delta).await;
        let first = (
            members(&pool, ROOM, "join").await.expect("reads"),
            members(&pool, ROOM, "leave").await.expect("reads"),
        );
        apply(&pool, &delta).await;
        let second = (
            members(&pool, ROOM, "join").await.expect("reads"),
            members(&pool, ROOM, "leave").await.expect("reads"),
        );

        assert_eq!(first, second, "the memberships are the same");
        assert_eq!(first.0.len(), 1, "one joined");
        assert_eq!(first.1.len(), 1, "one left");
        let state_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_current_state")
            .fetch_one(&pool)
            .await
            .expect("the count reads");
        assert_eq!(state_rows, 2, "no duplicate state rows");
    }

    #[tokio::test]
    async fn the_last_change_to_a_slot_wins_and_unstored_events_make_no_member() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = "@bob:example.test";
        let join = member_event(&pool, "$join", bob, bob, &json!({"membership": "join"})).await;

        apply(
            &pool,
            &[
                set_member(bob, "$missing"),
                set_member(bob, &join),
                set_member("@ghost:example.test", "$never_stored"),
            ],
        )
        .await;

        assert_eq!(
            user_ids(&members(&pool, ROOM, "join").await.expect("reads")),
            [bob],
            "the later change decided bob's row"
        );
        assert!(
            !is_joined(&pool, ROOM, "@ghost:example.test")
                .await
                .expect("reads"),
            "an event that is not stored yields no membership row"
        );
        assert!(
            current_state_event(&pool, ROOM, MEMBER_TYPE, "@ghost:example.test")
                .await
                .expect("state reads")
                .is_none(),
            "and no event to join to"
        );
    }

    #[tokio::test]
    async fn a_rolled_back_delta_leaves_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = "@bob:example.test";
        let join = member_event(&pool, "$join", bob, bob, &json!({"membership": "join"})).await;
        let mut tx = pool.begin().await.expect("a transaction begins");
        apply_current_state_delta(&mut tx, ROOM, &[set_member(bob, &join)])
            .await
            .expect("the delta applies");
        tx.rollback().await.expect("the transaction rolls back");

        assert!(
            !is_joined(&pool, ROOM, bob).await.expect("reads"),
            "no member"
        );
        assert_eq!(
            current_state_event(&pool, ROOM, MEMBER_TYPE, bob)
                .await
                .expect("state reads"),
            None,
            "no state"
        );
    }
}
