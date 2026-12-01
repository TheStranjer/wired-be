//! Reading the hits a user may see, page after page.
//!
//! The database returns the events that match, best or newest first. What the
//! caller may see is decided afterwards, event by event (history visibility,
//! ignored users, the filter's senders and types), so filling a page means
//! reading batch after batch until enough hits pass, the hits run out or
//! [`SCAN_CAP`] have been looked at.

use std::collections::HashSet;

use ruma::OwnedUserId;
use sqlx::PgConnection;

use crate::{
    error::AppResult,
    matrix::{
        client::messages::context::filter_view, events::visibility::filter_for_user,
        filter::EventFilter, ignored_users::hides_event,
    },
    models::matrix_event_search::{self, Cursor, Hit, Page, Ranking, Search},
};

/// How many hits one read of the database fetches.
const BATCH: i64 = 100;

/// [`BATCH`] as a length, to tell a short, last batch from a full one.
const BATCH_LEN: usize = 100;

/// The most hits one request looks at before it stops filling its page.
const SCAN_CAP: usize = 10_000;

/// What a page of results is read from, and which hits it keeps.
#[derive(Clone, Copy, Debug)]
pub(super) struct Read<'a> {
    /// The user searching.
    pub(super) user_id: &'a str,
    /// What to look for and where.
    pub(super) search: Search<'a>,
    /// The order of the hits.
    pub(super) ranking: Ranking,
    /// The filter's senders and types.
    pub(super) filter: &'a EventFilter,
    /// The users the caller ignores; their events are skipped.
    pub(super) ignored: &'a HashSet<OwnedUserId>,
    /// The most hits to return.
    pub(super) limit: usize,
}

/// The hits of a page.
#[derive(Clone, Debug)]
pub(super) struct Found {
    /// The hits the user may see, in order.
    pub(super) hits: Vec<Hit>,
    /// Where the next page starts; `None` when there are no more hits.
    pub(super) next: Option<Cursor>,
}

/// For each hit of `batch`, whether the user may be shown it.
async fn passing(conn: &mut PgConnection, read: &Read<'_>, batch: &[Hit]) -> AppResult<Vec<bool>> {
    let events = batch.iter().map(|hit| hit.event.clone()).collect();
    let visible: HashSet<String> = filter_for_user(conn, read.user_id, events)
        .await?
        .into_iter()
        .map(|event| event.event_id)
        .collect();
    Ok(batch
        .iter()
        .map(|hit| {
            visible.contains(&hit.event.event_id)
                && !hides_event(read.ignored, read.user_id, &hit.event)
                && read.filter.matches(&filter_view(&hit.event))
        })
        .collect())
}

/// The page of hits `read` asks for, after `after`.
///
/// # Errors
///
/// [`AppError::Internal`](crate::error::AppError) when a stored state
/// references an invalid event ID; any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub(super) async fn collect(
    conn: &mut PgConnection,
    read: &Read<'_>,
    after: Option<Cursor>,
) -> AppResult<Found> {
    let mut hits = Vec::new();
    let mut cursor = after;
    let mut looked_at = 0_usize;
    let mut exhausted = read.limit == 0;
    while hits.len() < read.limit && looked_at < SCAN_CAP && !exhausted {
        let page = Page {
            ranking: read.ranking,
            after: cursor,
            limit: BATCH,
        };
        let batch = matrix_event_search::hits(&mut *conn, &read.search, &page).await?;
        exhausted = batch.len() < BATCH_LEN;
        let keep = passing(conn, read, &batch).await?;
        for (hit, kept) in batch.into_iter().zip(keep) {
            cursor = Some(hit.cursor());
            looked_at = looked_at.saturating_add(1);
            if kept {
                hits.push(hit);
            }
            if hits.len() >= read.limit {
                break;
            }
        }
    }
    let more = read.limit > 0 && (hits.len() >= read.limit || !exhausted);
    Ok(Found {
        hits,
        next: cursor.filter(|_cursor| more),
    })
}
