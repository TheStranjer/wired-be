//! Walking a room's timeline for the events a user may see.
//!
//! A page of the timeline holds events the user may not see (history
//! visibility) or the client's filter drops, so filling a request means
//! reading page after page until enough events pass, the room runs out or
//! [`SCAN_CAP`] events have been looked at.

use std::collections::HashSet;

use ruma::OwnedUserId;
use sqlx::PgConnection;

use crate::{
    error::AppResult,
    matrix::{events::visibility::filter_for_user, ignored_users::hides_event},
    models::{
        matrix_event::MatrixEvent,
        matrix_timeline::{self, Order, Position},
    },
};

/// How many events one read of the timeline fetches.
const BATCH: i64 = 100;

/// [`BATCH`] as a length, to tell a short, last page from a full one.
const BATCH_LEN: usize = 100;

/// The most events a walk looks at before it gives up on filling its request.
const SCAN_CAP: usize = 10_000;

/// Where a walk starts, which way it goes and how many events it wants.
#[derive(Clone, Copy, Debug)]
pub(in crate::matrix::client) struct Walk<'a> {
    /// The room to walk.
    pub(in crate::matrix::client) room_id: &'a str,
    /// The order to walk in, and the way along it.
    pub(in crate::matrix::client) order: Order,
    /// The position to start from; the walk is strictly beyond it.
    pub(in crate::matrix::client) from: Position,
    /// The most events to return.
    pub(in crate::matrix::client) want: usize,
    /// The users the caller ignores; their events are skipped.
    pub(in crate::matrix::client) ignored: &'a HashSet<OwnedUserId>,
}

/// What a walk found.
#[derive(Clone, Debug)]
pub(in crate::matrix::client) struct Found {
    /// The events that passed, nearest to the start first.
    pub(in crate::matrix::client) events: Vec<MatrixEvent>,
    /// The position of the last event looked at, whether it passed or not.
    ///
    /// `None` when the walk looked at nothing. Walking on from here skips what
    /// this walk already ruled out.
    pub(in crate::matrix::client) edge: Option<Position>,
}

/// The IDs of the events of `page` that `user_id` may see.
async fn visible_ids(
    conn: &mut PgConnection,
    user_id: &str,
    page: &[MatrixEvent],
) -> AppResult<HashSet<String>> {
    let visible = filter_for_user(conn, user_id, page.to_vec()).await?;
    Ok(visible.into_iter().map(|event| event.event_id).collect())
}

/// The events of `request` that `user_id` may see and `accept` takes.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError);
/// an unusable stored state as [`AppError::Internal`](crate::error::AppError).
pub(in crate::matrix::client) async fn collect<F: Fn(&MatrixEvent) -> bool>(
    conn: &mut PgConnection,
    user_id: &str,
    request: Walk<'_>,
    accept: F,
) -> AppResult<Found> {
    let mut events = Vec::new();
    let mut cursor = request.from;
    let mut edge = None;
    let mut looked_at = 0_usize;
    while events.len() < request.want && looked_at < SCAN_CAP {
        let page = matrix_timeline::page(&mut *conn, request.room_id, request.order, cursor, BATCH)
            .await?;
        let last_page = page.len() < BATCH_LEN;
        let visible = visible_ids(&mut *conn, user_id, &page).await?;
        for event in page {
            cursor = request.order.position_of(&event);
            edge = Some(cursor);
            looked_at = looked_at.saturating_add(1);
            let passes = visible.contains(&event.event_id)
                && !hides_event(request.ignored, user_id, &event)
                && accept(&event);
            if passes {
                events.push(event);
            }
            if events.len() >= request.want {
                break;
            }
        }
        if last_page {
            break;
        }
    }
    Ok(Found { events, edge })
}
