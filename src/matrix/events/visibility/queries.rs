//! The lookups [`super`] batches: event state groups, event contents and room versions.

use std::collections::HashMap;

use sqlx::PgExecutor;

use crate::error::AppResult;

/// The state group before and after each event in `$1`.
const EVENT_GROUPS_SQL: &str = "SELECT event_id, state_before, state_after
       FROM matrix_event_state
      WHERE event_id = ANY($1::text[])";

/// The `membership` and `history_visibility` of the content of each event in `$1`.
const CONTENT_FACTS_SQL: &str = "SELECT event_id,
            json -> 'content' ->> 'membership',
            json -> 'content' ->> 'history_visibility'
       FROM matrix_events
      WHERE event_id = ANY($1::text[])";

/// The version of each room in `$1`.
const ROOM_VERSIONS_SQL: &str = "SELECT room_id, room_version
       FROM matrix_rooms
      WHERE room_id = ANY($1::text[])";

/// The state groups an event sits between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventGroups {
    /// The group of the room's state just before the event.
    pub(super) before: i64,
    /// The group of the room's state just after the event.
    pub(super) after: i64,
}

/// What an event's content says that visibility depends on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ContentFacts {
    /// `content.membership`, of an `m.room.member` event.
    pub(super) membership: Option<String>,
    /// `content.history_visibility`, of an `m.room.history_visibility` event.
    pub(super) history_visibility: Option<String>,
}

/// One row of the groups query.
type GroupRow = (String, i64, i64);

/// One row of the content query.
type FactsRow = (String, Option<String>, Option<String>);

/// The state groups around each of `event_ids` that has them recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn event_groups<'e, E: PgExecutor<'e>>(
    executor: E,
    event_ids: &[String],
) -> AppResult<HashMap<String, EventGroups>> {
    let rows = sqlx::query_as::<_, GroupRow>(EVENT_GROUPS_SQL)
        .bind(event_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(event_id, before, after)| (event_id, EventGroups { before, after }))
        .collect())
}

/// The visibility-relevant content of each of `event_ids` that is stored.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn content_facts<'e, E: PgExecutor<'e>>(
    executor: E,
    event_ids: &[String],
) -> AppResult<HashMap<String, ContentFacts>> {
    let rows = sqlx::query_as::<_, FactsRow>(CONTENT_FACTS_SQL)
        .bind(event_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(event_id, membership, history_visibility)| {
            (
                event_id,
                ContentFacts {
                    membership,
                    history_visibility,
                },
            )
        })
        .collect())
}

/// The version string of each of `room_ids` that is stored.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn room_versions<'e, E: PgExecutor<'e>>(
    executor: E,
    room_ids: &[String],
) -> AppResult<HashMap<String, String>> {
    let rows = sqlx::query_as::<_, (String, String)>(ROOM_VERSIONS_SQL)
        .bind(room_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}
