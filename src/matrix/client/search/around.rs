//! The events around a result: its context.
//!
//! The neighbours are the room's events just before and after the result in
//! the topological order, the ones the caller may see, as `/context` returns
//! them: `events_before` nearest first, `events_after` oldest first. `start`
//! and `end` are `/messages` tokens at the far end of each side.

use std::collections::{BTreeMap, HashSet};

use ruma::OwnedUserId;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use super::request::Neighbours;
use crate::{
    error::AppResult,
    matrix::client::messages::{
        context::side_token,
        scan::{self, Found, Walk},
    },
    models::{matrix_event::MatrixEvent, matrix_room_state, matrix_timeline::Order},
};

/// The events on both sides of a result.
#[derive(Clone, Debug)]
pub(super) struct Around {
    /// The events before the result, nearest first.
    pub(super) before: Found,
    /// The events after the result, oldest first.
    pub(super) after: Found,
}

impl Around {
    /// The events of both sides, the nearer-first side before the other.
    pub(super) fn events(&self) -> impl Iterator<Item = &MatrixEvent> {
        self.before.events.iter().chain(&self.after.events)
    }
}

/// Reads the events around `event` that `user_id` may see.
///
/// # Errors
///
/// [`AppError::Internal`](crate::error::AppError) when a stored state
/// references an invalid event ID; any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub(super) async fn of(
    conn: &mut PgConnection,
    user_id: &str,
    ignored: &HashSet<OwnedUserId>,
    event: &MatrixEvent,
    wanted: Neighbours,
) -> AppResult<Around> {
    let side = |order: Order, want: usize| Walk {
        room_id: &event.room_id,
        order,
        from: order.position_of(event),
        want,
        ignored,
    };
    let before = scan::collect(
        conn,
        user_id,
        side(Order::TopologicalBefore, wanted.before),
        |_event| true,
    )
    .await?;
    let after = scan::collect(
        conn,
        user_id,
        side(Order::TopologicalAfter, wanted.after),
        |_event| true,
    )
    .await?;
    Ok(Around { before, after })
}

/// The `start` and `end` tokens of the context of `event`.
pub(super) fn tokens(around: &Around, event: &MatrixEvent) -> (String, String) {
    (
        side_token(&around.before, Order::TopologicalBefore, event),
        side_token(&around.after, Order::TopologicalAfter, event),
    )
}

/// The profiles of the senders of `event` and its neighbours, by user ID.
///
/// A sender who has no membership row of the room is left out, and so is a
/// field the member has not set.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn profiles(
    conn: &mut PgConnection,
    event: &MatrixEvent,
    around: &Around,
) -> AppResult<Value> {
    let senders: HashSet<&str> = std::iter::once(event)
        .chain(around.events())
        .map(|neighbour| neighbour.sender.as_str())
        .collect();
    let mut found = BTreeMap::new();
    for sender in senders {
        let Some(member) =
            matrix_room_state::membership_of(&mut *conn, &event.room_id, sender).await?
        else {
            continue;
        };
        let mut profile = Map::new();
        for (key, value) in [
            ("displayname", member.display_name),
            ("avatar_url", member.avatar_url),
        ] {
            if let Some(text) = value {
                drop(profile.insert(key.to_owned(), Value::String(text)));
            }
        }
        drop(found.insert(sender.to_owned(), Value::Object(profile)));
    }
    Ok(Value::Object(found.into_iter().collect()))
}
