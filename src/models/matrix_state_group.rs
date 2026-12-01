//! Matrix state groups: room state stored as snapshots plus deltas.
//!
//! The state of a room at an event is a map `(event type, state key) -> event
//! id` ([`StateMap`]). Storing it whole per event is too big, so a state group
//! (`matrix_state_groups`) holds only the entries added or changed relative to
//! `prev_group`, and every so often a full snapshot (`prev_group` NULL) cuts
//! the chain: no chain is longer than [`MAX_DEPTH`] deltas. [`full_state`]
//! resolves a group with one recursive query; `matrix_event_state` links each
//! event to the groups before and after it. Shape follows Synapse's
//! `state_groups`, `state_groups_state` and `event_to_state_groups` tables.
//!
//! State never loses a key in Matrix (a key is overwritten, not deleted), so a
//! delta is a map of entries and has no way to remove one.

use std::collections::BTreeMap;

use ruma::{EventId, events::StateEventType};
use sqlx::{Connection as _, PgConnection, PgExecutor};

use crate::{
    error::{AppError, AppResult},
    matrix::state::{StateMap, diff_maps},
};

/// The most deltas a chain holds past its snapshot; the next group is a snapshot.
pub const MAX_DEPTH: i32 = 50;

/// [`store_delta`]: the room and depth of the group a delta builds on.
const PREV_GROUP_SQL: &str = "SELECT room_id, depth FROM matrix_state_groups WHERE id = $1";

/// [`store_delta`]: the new group's row.
const INSERT_GROUP_SQL: &str = "INSERT INTO matrix_state_groups (room_id, prev_group, depth)
     VALUES ($1, $2, $3)
  RETURNING id";

/// [`store_delta`]: the group's entries, from three parallel arrays.
const INSERT_ENTRIES_SQL: &str = "INSERT INTO matrix_state_group_entries
       (state_group, \"type\", state_key, event_id)
     SELECT $1::bigint, kind, state_key, event_id
       FROM unnest($2::text[], $3::text[], $4::text[]) AS entry(kind, state_key, event_id)";

/// [`full_state`]: walks `prev_group` links from `$1` and keeps, per key, the
/// entry of the group nearest to it.
const FULL_STATE_SQL: &str = "WITH RECURSIVE chain(id, prev_group, distance) AS (
    SELECT id, prev_group, 0 FROM matrix_state_groups WHERE id = $1
    UNION ALL
    SELECT groups.id, groups.prev_group, chain.distance + 1
      FROM matrix_state_groups AS groups
      JOIN chain ON groups.id = chain.prev_group
)
SELECT DISTINCT ON (entries.\"type\", entries.state_key)
       entries.\"type\", entries.state_key, entries.event_id
  FROM chain
  JOIN matrix_state_group_entries AS entries ON entries.state_group = chain.id
 ORDER BY entries.\"type\", entries.state_key, chain.distance";

/// [`state_for_event`]: the group before the event.
const STATE_BEFORE_SQL: &str = "SELECT state_before FROM matrix_event_state WHERE event_id = $1";

/// [`state_for_event`]: the group after the event.
const STATE_AFTER_SQL: &str = "SELECT state_after FROM matrix_event_state WHERE event_id = $1";

/// [`set_event_state`]: records an event's groups; the first record stays.
const SET_EVENT_STATE_SQL: &str =
    "INSERT INTO matrix_event_state (event_id, state_before, state_after)
     VALUES ($1, $2, $3)
ON CONFLICT (event_id) DO NOTHING";

/// [`groups_after`]: the group after each of the events in `$1`.
const GROUPS_AFTER_SQL: &str =
    "SELECT event_id, state_after FROM matrix_event_state WHERE event_id = ANY($1)";

/// [`entries_at`]: for each looked-up event, the entry of its key in the state
/// group after (`$4` true) or before the event, found by walking the group's chain.
const ENTRIES_AT_SQL: &str = "WITH RECURSIVE wanted AS (
    SELECT w.event_id, w.kind, w.state_key,
           CASE WHEN $4 THEN es.state_after ELSE es.state_before END AS grp
      FROM unnest($1::text[], $2::text[], $3::text[]) AS w(event_id, kind, state_key)
      JOIN matrix_event_state AS es ON es.event_id = w.event_id
), chain(event_id, kind, state_key, id, prev_group, distance) AS (
    SELECT wanted.event_id, wanted.kind, wanted.state_key, groups.id, groups.prev_group, 0
      FROM wanted
      JOIN matrix_state_groups AS groups ON groups.id = wanted.grp
    UNION ALL
    SELECT chain.event_id, chain.kind, chain.state_key, groups.id, groups.prev_group,
           chain.distance + 1
      FROM chain
      JOIN matrix_state_groups AS groups ON groups.id = chain.prev_group
)
SELECT wanted.event_id, found.event_id
  FROM wanted
  LEFT JOIN LATERAL (
        SELECT entries.event_id
          FROM chain
          JOIN matrix_state_group_entries AS entries
            ON entries.state_group = chain.id
           AND entries.\"type\" = chain.kind
           AND entries.state_key = chain.state_key
         WHERE chain.event_id = wanted.event_id
         ORDER BY chain.distance
         LIMIT 1
  ) AS found ON TRUE";

/// One row of the state query: `(type, state key, event id)`.
type EntryRow = (String, String, String);

/// The state entry [`entries_at`] looks up for an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryLookup<'a> {
    /// The event whose surrounding state is read.
    pub event_id: &'a str,
    /// The event type of the entry.
    pub kind: &'a str,
    /// The state key of the entry.
    pub state_key: &'a str,
}

/// Which side of an event [`state_for_event`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateAt {
    /// The room's state just before the event.
    Before,
    /// The room's state just after the event, which includes a state event.
    After,
}

/// Stores a state group holding `changes` on top of `prev_group`; returns its ID.
///
/// With `prev_group` `None`, or when the chain would pass [`MAX_DEPTH`] deltas,
/// the group is a full snapshot (`prev_group` NULL, depth 0) holding the
/// previous state with `changes` applied. Otherwise it is a delta one deeper
/// than `prev_group`. The writes run in one transaction (a savepoint when
/// `conn` is already in one).
///
/// # Errors
///
/// [`AppError::Internal`] when `prev_group` does not exist or belongs to
/// another room; any database failure arrives as [`AppError::Database`].
pub async fn store_delta(
    conn: &mut PgConnection,
    room_id: &str,
    prev_group: Option<i64>,
    changes: &StateMap,
) -> AppResult<i64> {
    let mut tx = conn.begin().await?;
    let group = write_group(&mut tx, room_id, prev_group, changes).await?;
    tx.commit().await?;
    Ok(group)
}

/// [`store_delta`]'s body: picks snapshot or delta, then writes the rows.
async fn write_group(
    conn: &mut PgConnection,
    room_id: &str,
    prev_group: Option<i64>,
    changes: &StateMap,
) -> AppResult<i64> {
    let mut snapshot = None;
    let mut link = None;
    if let Some(prev) = prev_group {
        let depth = prev_depth(&mut *conn, room_id, prev).await?;
        if depth >= MAX_DEPTH {
            let mut full = full_state(&mut *conn, prev).await?;
            full.extend(
                changes
                    .iter()
                    .map(|(key, event_id)| (key.clone(), event_id.clone())),
            );
            snapshot = Some(full);
        } else {
            link = Some((prev, depth.saturating_add(1)));
        }
    }
    let (prev_column, depth_column) = link.unzip();
    let group = sqlx::query_scalar::<_, i64>(INSERT_GROUP_SQL)
        .bind(room_id)
        .bind(prev_column)
        .bind(depth_column.unwrap_or(0))
        .fetch_one(&mut *conn)
        .await?;
    insert_entries(&mut *conn, group, snapshot.as_ref().unwrap_or(changes)).await?;
    Ok(group)
}

/// The depth of group `prev`, which must exist in `room_id`.
async fn prev_depth(conn: &mut PgConnection, room_id: &str, prev: i64) -> AppResult<i32> {
    let found = sqlx::query_as::<_, (String, i32)>(PREV_GROUP_SQL)
        .bind(prev)
        .fetch_optional(&mut *conn)
        .await?;
    match found {
        Some((room, depth)) if room == room_id => Ok(depth),
        Some(_) => Err(AppError::Internal(format!(
            "state group {prev} belongs to another room than {room_id}"
        ))),
        None => Err(AppError::Internal(format!(
            "state group {prev} does not exist"
        ))),
    }
}

/// Writes `entries` as the rows of `group`.
async fn insert_entries(conn: &mut PgConnection, group: i64, entries: &StateMap) -> AppResult<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let kinds: Vec<String> = entries.keys().map(|(kind, _)| kind.to_string()).collect();
    let state_keys: Vec<&str> = entries.keys().map(|(_, key)| key.as_str()).collect();
    let event_ids: Vec<&str> = entries.values().map(|event_id| event_id.as_str()).collect();
    sqlx::query(INSERT_ENTRIES_SQL)
        .bind(group)
        .bind(kinds)
        .bind(state_keys)
        .bind(event_ids)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// The whole state of `group`, its snapshot and every delta applied.
///
/// One recursive query walks the chain; a nearer group's entry wins over a
/// farther one's. A group that does not exist, or has no entries, is the empty
/// map.
///
/// # Errors
///
/// [`AppError::Internal`] when a stored event ID does not parse; any database
/// failure arrives as [`AppError::Database`].
pub async fn full_state<'e, E: PgExecutor<'e>>(executor: E, group: i64) -> AppResult<StateMap> {
    let rows = sqlx::query_as::<_, EntryRow>(FULL_STATE_SQL)
        .bind(group)
        .fetch_all(executor)
        .await?;
    rows.into_iter()
        .map(|(kind, state_key, event_id)| {
            let parsed = EventId::parse(&event_id).map_err(|source| {
                AppError::Internal(format!("stored event id {event_id} is invalid: {source}"))
            })?;
            Ok::<_, AppError>(((StateEventType::from(kind), state_key), parsed))
        })
        .collect()
}

/// The room's state before or after `event_id`.
///
/// `None` when no state was recorded for the event (see [`set_event_state`]).
///
/// # Errors
///
/// As [`full_state`].
pub async fn state_for_event(
    conn: &mut PgConnection,
    event_id: &str,
    at: StateAt,
) -> AppResult<Option<StateMap>> {
    let sql = match at {
        StateAt::Before => STATE_BEFORE_SQL,
        StateAt::After => STATE_AFTER_SQL,
    };
    let group = sqlx::query_scalar::<_, i64>(sql)
        .bind(event_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(group_id) = group else {
        return Ok(None);
    };
    let state = full_state(&mut *conn, group_id).await?;
    Ok(Some(state))
}

/// The state group after each of `event_ids`, keyed by event ID.
///
/// An event with no recorded state is absent from the answer.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn groups_after<'e, E: PgExecutor<'e>>(
    executor: E,
    event_ids: &[String],
) -> AppResult<BTreeMap<String, i64>> {
    let rows = sqlx::query_as::<_, (String, i64)>(GROUPS_AFTER_SQL)
        .bind(event_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The event each lookup's state key holds in the state around its event.
///
/// One query for the whole batch. An event whose state is not recorded is
/// absent from the answer; an event whose state has no such entry maps to
/// `None`. At most one lookup per event ID is meaningful.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn entries_at<'e, E: PgExecutor<'e>>(
    executor: E,
    lookups: &[EntryLookup<'_>],
    at: StateAt,
) -> AppResult<BTreeMap<String, Option<String>>> {
    if lookups.is_empty() {
        return Ok(BTreeMap::new());
    }
    let after = matches!(at, StateAt::After);
    let event_ids: Vec<&str> = lookups.iter().map(|lookup| lookup.event_id).collect();
    let kinds: Vec<&str> = lookups.iter().map(|lookup| lookup.kind).collect();
    let state_keys: Vec<&str> = lookups.iter().map(|lookup| lookup.state_key).collect();
    let rows = sqlx::query_as::<_, (String, Option<String>)>(ENTRIES_AT_SQL)
        .bind(event_ids)
        .bind(kinds)
        .bind(state_keys)
        .bind(after)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Records the state groups before and after `event_id`.
///
/// An event whose state is already recorded keeps it.
///
/// # Errors
///
/// Any database failure, including a group that does not exist, arrives as
/// [`AppError::Database`].
pub async fn set_event_state<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
    state_before: i64,
    state_after: i64,
) -> AppResult<()> {
    sqlx::query(SET_EVENT_STATE_SQL)
        .bind(event_id)
        .bind(state_before)
        .bind(state_after)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The keys added or changed going from state group `from` to state group `to`.
///
/// Each entry is as `to` has it. Keys only `from` has are not reported, since
/// state never loses a key.
///
/// # Errors
///
/// As [`full_state`].
pub async fn diff(conn: &mut PgConnection, from: i64, to: i64) -> AppResult<StateMap> {
    let before = full_state(&mut *conn, from).await?;
    let after = full_state(&mut *conn, to).await?;
    Ok(diff_maps(&before, &after))
}

#[cfg(test)]
mod tests {
    use ruma::OwnedEventId;
    use sqlx::PgPool;

    use super::*;

    /// A room ID the tests share.
    const ROOM: &str = "!room:example.test";

    /// An event ID from a number.
    fn event(number: u32) -> OwnedEventId {
        EventId::parse(format!("$event{number}:example.test")).expect("a valid event id")
    }

    /// A state map from `(type, state key, event number)` triples.
    fn map(entries: &[(&str, &str, u32)]) -> StateMap {
        entries
            .iter()
            .map(|(kind, key, number)| {
                (
                    (StateEventType::from(*kind), (*key).to_owned()),
                    event(*number),
                )
            })
            .collect()
    }

    /// Stores a group in `room` and returns its ID.
    async fn store_in(
        pool: &PgPool,
        room: &str,
        prev: Option<i64>,
        changes: &StateMap,
    ) -> AppResult<i64> {
        let mut conn = pool.acquire().await.expect("a connection");
        store_delta(&mut conn, room, prev, changes).await
    }

    /// Stores a group in the shared room and returns its ID.
    async fn store(pool: &PgPool, prev: Option<i64>, changes: &StateMap) -> i64 {
        store_in(pool, ROOM, prev, changes)
            .await
            .expect("the group stores")
    }

    /// The `(prev_group, depth)` of a stored group.
    async fn shape(pool: &PgPool, group: i64) -> (Option<i64>, i32) {
        sqlx::query_as::<_, (Option<i64>, i32)>(
            "SELECT prev_group, depth FROM matrix_state_groups WHERE id = $1",
        )
        .bind(group)
        .fetch_one(pool)
        .await
        .expect("the group reads")
    }

    /// The number of entry rows of a stored group.
    async fn entry_rows(pool: &PgPool, group: i64) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM matrix_state_group_entries WHERE state_group = $1",
        )
        .bind(group)
        .fetch_one(pool)
        .await
        .expect("the entries count")
    }

    #[tokio::test]
    async fn a_chain_of_deltas_resolves_to_the_whole_state() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let snapshot = store(
            &pool,
            None,
            &map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]),
        )
        .await;
        let first = store(&pool, Some(snapshot), &map(&[("m.room.name", "", 3)])).await;
        let second = store(
            &pool,
            Some(first),
            &map(&[
                ("m.room.member", "@a:example.test", 4),
                ("m.room.topic", "", 5),
            ]),
        )
        .await;

        assert_eq!(
            shape(&pool, snapshot).await,
            (None, 0),
            "a snapshot has no parent"
        );
        assert_eq!(
            shape(&pool, first).await,
            (Some(snapshot), 1),
            "a delta is one deeper"
        );
        assert_eq!(shape(&pool, second).await, (Some(first), 2), "and so on");
        assert_eq!(
            entry_rows(&pool, first).await,
            1,
            "a delta stores only its changes"
        );
        assert_eq!(
            full_state(&pool, snapshot).await.expect("resolves"),
            map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]),
            "the snapshot alone"
        );
        assert_eq!(
            full_state(&pool, first).await.expect("resolves"),
            map(&[("m.room.create", "", 1), ("m.room.name", "", 3)]),
            "the nearer entry wins"
        );
        assert_eq!(
            full_state(&pool, second).await.expect("resolves"),
            map(&[
                ("m.room.create", "", 1),
                ("m.room.member", "@a:example.test", 4),
                ("m.room.name", "", 3),
                ("m.room.topic", "", 5),
            ]),
            "the whole chain"
        );
    }

    #[tokio::test]
    async fn the_chain_is_cut_by_a_snapshot_past_fifty_deltas() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let mut group = store(&pool, None, &map(&[("m.room.create", "", 1)])).await;
        for step in 1..=50_u32 {
            group = store(
                &pool,
                Some(group),
                &map(&[("m.room.topic", "", 100 + step)]),
            )
            .await;
        }
        let (prev, depth) = shape(&pool, group).await;
        assert!(
            prev.is_some(),
            "the fiftieth delta still links to its parent"
        );
        assert_eq!(depth, MAX_DEPTH, "its depth is the cap");

        let snapshot = store(&pool, Some(group), &map(&[("m.room.name", "", 7)])).await;
        assert_eq!(
            shape(&pool, snapshot).await,
            (None, 0),
            "the next group is a snapshot"
        );
        assert_eq!(
            entry_rows(&pool, snapshot).await,
            3,
            "holding the whole state"
        );
        assert_eq!(
            full_state(&pool, snapshot).await.expect("resolves"),
            map(&[
                ("m.room.create", "", 1),
                ("m.room.name", "", 7),
                ("m.room.topic", "", 150)
            ]),
            "the old state with the change applied"
        );

        let after = store(&pool, Some(snapshot), &map(&[("m.room.topic", "", 8)])).await;
        assert_eq!(
            shape(&pool, after).await,
            (Some(snapshot), 1),
            "deltas count from it"
        );
    }

    #[tokio::test]
    async fn diff_reports_what_changes_in_each_direction() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let base = store(
            &pool,
            None,
            &map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]),
        )
        .await;
        let next = store(
            &pool,
            Some(base),
            &map(&[("m.room.name", "", 3), ("m.room.topic", "", 4)]),
        )
        .await;
        let mut conn = pool.acquire().await.expect("a connection");

        assert_eq!(
            diff(&mut conn, base, next).await.expect("diffs"),
            map(&[("m.room.name", "", 3), ("m.room.topic", "", 4)]),
            "forward: the changed and the added key"
        );
        assert_eq!(
            diff(&mut conn, next, base).await.expect("diffs"),
            map(&[("m.room.name", "", 2)]),
            "backward: the old value of the changed key, nothing for the added one"
        );
        assert!(
            diff(&mut conn, next, next).await.expect("diffs").is_empty(),
            "a group differs from itself in nothing"
        );
    }

    #[tokio::test]
    async fn an_empty_room_has_empty_state() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let empty = store(&pool, None, &StateMap::new()).await;
        let child = store(&pool, Some(empty), &StateMap::new()).await;
        let mut conn = pool.acquire().await.expect("a connection");

        assert!(
            full_state(&pool, empty).await.expect("resolves").is_empty(),
            "no entries"
        );
        assert!(
            full_state(&pool, child).await.expect("resolves").is_empty(),
            "an empty delta"
        );
        assert_eq!(
            shape(&pool, child).await,
            (Some(empty), 1),
            "which is still a delta"
        );
        assert!(
            full_state(&pool, -1).await.expect("resolves").is_empty(),
            "a group that does not exist"
        );
        assert!(
            diff(&mut conn, empty, child)
                .await
                .expect("diffs")
                .is_empty(),
            "nothing changes between empty groups"
        );
        let added = store(&pool, Some(empty), &map(&[("m.room.create", "", 1)])).await;
        assert_eq!(
            diff(&mut conn, empty, added).await.expect("diffs"),
            map(&[("m.room.create", "", 1)]),
            "everything is new against an empty room"
        );
    }

    #[tokio::test]
    async fn a_missing_or_foreign_parent_is_an_error() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let group = store(&pool, None, &map(&[("m.room.create", "", 1)])).await;

        let missing = store_in(&pool, ROOM, Some(group + 1000), &StateMap::new()).await;
        assert!(
            matches!(missing, Err(AppError::Internal(_))),
            "no such parent"
        );
        let foreign = store_in(&pool, "!other:example.test", Some(group), &StateMap::new()).await;
        assert!(
            matches!(foreign, Err(AppError::Internal(_))),
            "a parent of another room"
        );
        let rows = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_state_groups")
            .fetch_one(&pool)
            .await
            .expect("groups count");
        assert_eq!(rows, 1, "a failed store leaves no group behind");
    }

    #[tokio::test]
    async fn state_for_event_reads_either_side_of_an_event() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let before = store(&pool, None, &map(&[("m.room.create", "", 1)])).await;
        let after = store(&pool, Some(before), &map(&[("m.room.name", "", 2)])).await;
        set_event_state(&pool, "$named", before, after)
            .await
            .expect("state records");
        set_event_state(&pool, "$named", after, after)
            .await
            .expect("a second record is ignored");
        let mut conn = pool.acquire().await.expect("a connection");

        assert_eq!(
            state_for_event(&mut conn, "$named", StateAt::Before)
                .await
                .expect("reads"),
            Some(map(&[("m.room.create", "", 1)])),
            "the state before the event"
        );
        assert_eq!(
            state_for_event(&mut conn, "$named", StateAt::After)
                .await
                .expect("reads"),
            Some(map(&[("m.room.create", "", 1), ("m.room.name", "", 2)])),
            "the state after it"
        );
        assert_eq!(
            state_for_event(&mut conn, "$unknown", StateAt::After)
                .await
                .expect("reads"),
            None,
            "an event with no recorded state"
        );
    }

    #[tokio::test]
    async fn entries_at_finds_the_entries_of_many_events_in_one_read() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let first = store(
            &pool,
            None,
            &map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]),
        )
        .await;
        let second = store(&pool, Some(first), &map(&[("m.room.name", "", 3)])).await;
        let third = store(&pool, Some(second), &map(&[("m.room.topic", "", 4)])).await;
        set_event_state(&pool, "$renamed", first, second)
            .await
            .expect("state records");
        set_event_state(&pool, "$topic", second, third)
            .await
            .expect("state records");
        let lookups = [
            EntryLookup {
                event_id: "$renamed",
                kind: "m.room.name",
                state_key: "",
            },
            EntryLookup {
                event_id: "$topic",
                kind: "m.room.topic",
                state_key: "",
            },
            EntryLookup {
                event_id: "$unrecorded",
                kind: "m.room.name",
                state_key: "",
            },
        ];

        let before = entries_at(&pool, &lookups, StateAt::Before)
            .await
            .expect("reads");
        assert_eq!(
            before.get("$renamed"),
            Some(&Some("$event2:example.test".to_owned())),
            "the entry of the snapshot before the rename"
        );
        assert_eq!(
            before.get("$topic"),
            Some(&None),
            "no topic before the topic event"
        );
        assert_eq!(
            before.get("$unrecorded"),
            None,
            "an event without recorded state is absent"
        );

        let after = entries_at(&pool, &lookups, StateAt::After)
            .await
            .expect("reads");
        assert_eq!(
            after.get("$renamed"),
            Some(&Some("$event3:example.test".to_owned())),
            "the delta's entry after the rename"
        );
        assert_eq!(
            after.get("$topic"),
            Some(&Some("$event4:example.test".to_owned())),
            "the entry the topic event wrote"
        );
        assert!(
            entries_at(&pool, &[], StateAt::After)
                .await
                .expect("reads")
                .is_empty(),
            "no lookups, no answers"
        );
    }
}
