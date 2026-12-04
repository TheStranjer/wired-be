//! The timeline of one room in a sync response: its newest visible events.
//!
//! As Synapse's `_load_filtered_recents`, the order the events are read in
//! depends on what the client has:
//!
//! - An incremental timeline ([`Order::Stream`]) is the newest events of the
//!   stream range `(after, up_to]`, by `stream_ordering`: what the room gained
//!   since the client's position, in the order this server persisted it.
//! - A room seen for the first time ([`Order::Topological`]: an initial sync, a
//!   room newly joined, a room sent afresh) is a historical section of the
//!   room: the newest events by `(topological_ordering, stream_ordering)` among
//!   those persisted up to `up_to`. An event of another DAG fork that was
//!   persisted late sits at its depth, not at the end. Backfilled events count.
//!
//! Either way the events are filtered, checked for history visibility and
//! ignored senders, and returned oldest first.

use std::collections::HashSet;

use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError, events::visibility::filter_for_user, ignored_users::retain_visible,
        sync::context::SyncContext,
    },
    models::{
        matrix_event::{MatrixEvent, TimelinePosition},
        matrix_event_stream::{
            StreamRange, TopologicalWindow, events_in_range, events_topological_before,
        },
    },
};

/// The most database batches one timeline reads while looking for visible events.
const MAX_BATCHES: usize = 8;

/// How many events [`left_out`] reads in one database batch.
const PROBE_BATCH: usize = 50;

/// The order a timeline reads its room's events in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::matrix::sync) enum Order {
    /// By `stream_ordering`, within the range: an incremental timeline.
    #[default]
    Stream,
    /// By `(topological_ordering, stream_ordering)`, up to the range's end: a room seen afresh.
    ///
    /// The range's start is not a bound.
    Topological,
}

/// A room's timeline in a sync response.
#[derive(Clone, Debug, Default)]
pub(in crate::matrix::sync) struct Timeline {
    /// The events, oldest first: visible to the user and passing the timeline filter.
    pub(in crate::matrix::sync) events: Vec<MatrixEvent>,
    /// Whether there are more such events before the first one, in the range.
    pub(in crate::matrix::sync) limited: bool,
    /// The order the events were read in, which decides the `prev_batch`.
    pub(in crate::matrix::sync) order: Order,
}

/// The fields of `row` that an event filter reads, as a client-format event.
fn probe(row: &MatrixEvent) -> Value {
    let content = row
        .json
        .pointer("/content/url")
        .map_or_else(|| json!({}), |url| json!({ "url": url }));
    json!({
        "type": row.kind,
        "sender": row.sender,
        "room_id": row.room_id,
        "content": content,
    })
}

/// The position of `row`, where the next, older batch starts below.
const fn position_of(row: &MatrixEvent) -> TimelinePosition {
    TimelinePosition {
        topological_ordering: row.topological_ordering,
        stream_ordering: row.stream_ordering,
    }
}

/// Up to `size` events of `range` in `order`, newest first, all older than `below` when given.
async fn read_batch(
    conn: &mut PgConnection,
    (range, order): (&StreamRange<'_>, Order),
    below: Option<TimelinePosition>,
    size: usize,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let limit = i64::try_from(size).unwrap_or(i64::MAX);
    let rows = match order {
        Order::Stream => {
            let window = StreamRange {
                up_to: below.map_or(range.up_to, |at| at.stream_ordering.saturating_sub(1)),
                ..*range
            };
            events_in_range(&mut *conn, &window, limit).await?
        }
        Order::Topological => {
            let window = TopologicalWindow {
                room_id: range.room_id,
                up_to: range.up_to,
                before: below,
            };
            events_topological_before(&mut *conn, &window, limit).await?
        }
    };
    Ok(rows)
}

/// The newest events of `range` in `order` that the user may see and the filter lets through.
///
/// At most the filter's `limit` of them, oldest first. It reads the range
/// newest first in batches, since history visibility and the filter can hide
/// any event, and stops when it has one more than the limit (so `limited` is
/// known), the range is used up or [`MAX_BATCHES`] batches were read.
pub(in crate::matrix::sync) async fn gather(
    ctx: &SyncContext<'_>,
    range: &StreamRange<'_>,
    order: Order,
) -> Result<Timeline, MatrixError> {
    let filter = &ctx.filter.room.timeline;
    let limit = filter.limit();
    let batch = limit.saturating_add(1);
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    let mut kept: Vec<MatrixEvent> = Vec::new();
    let mut below = None;
    let mut limited = true;
    for _ in 0..MAX_BATCHES {
        let rows = read_batch(&mut conn, (range, order), below, batch).await?;
        let exhausted = rows.len() < batch;
        let oldest = rows.last().map(position_of);
        let candidates: Vec<MatrixEvent> = rows
            .into_iter()
            .filter(|row| filter.matches(&probe(row)))
            .collect();
        let visible = filter_for_user(&mut conn, ctx.user_id, candidates).await?;
        kept.extend(retain_visible(ctx.ignored, ctx.user_id, visible));
        if kept.len() > limit {
            kept.truncate(limit);
            break;
        }
        let Some(next) = oldest.filter(|_| !exhausted) else {
            limited = false;
            break;
        };
        below = Some(next);
    }
    kept.reverse();
    Ok(Timeline {
        events: kept,
        limited,
        order,
    })
}

/// Whether the user may see an event of `range` before the timeline that it does not carry.
///
/// "Before" is in the timeline's own order. The timeline filter does not
/// count: an event of a type the filter drops is left out, so a room joined
/// since the client's position, whose history the client has never had, is
/// `limited` unless the timeline starts with the room's first visible event.
/// With an empty timeline every visible event of the range counts. It gives up
/// after [`MAX_BATCHES`] batches and says yes.
pub(in crate::matrix::sync) async fn left_out(
    ctx: &SyncContext<'_>,
    range: &StreamRange<'_>,
    timeline: &Timeline,
) -> Result<bool, MatrixError> {
    let in_timeline: HashSet<&str> = timeline
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    let mut below = timeline.events.first().map(position_of);
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    for _ in 0..MAX_BATCHES {
        let source = (range, timeline.order);
        let rows = read_batch(&mut conn, source, below, PROBE_BATCH).await?;
        let exhausted = rows.len() < PROBE_BATCH;
        let oldest = rows.last().map(position_of);
        let others: Vec<MatrixEvent> = rows
            .into_iter()
            .filter(|row| !in_timeline.contains(row.event_id.as_str()))
            .collect();
        let visible = filter_for_user(&mut conn, ctx.user_id, others).await?;
        if !retain_visible(ctx.ignored, ctx.user_id, visible).is_empty() {
            return Ok(true);
        }
        let Some(next) = oldest.filter(|_| !exhausted) else {
            return Ok(false);
        };
        below = Some(next);
    }
    Ok(true)
}
