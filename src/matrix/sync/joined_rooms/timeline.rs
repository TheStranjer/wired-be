//! The timeline of one joined room: the newest visible events of a range.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError, events::visibility::filter_for_user, ignored_users::retain_visible,
        sync::context::SyncContext,
    },
    models::{
        matrix_event::MatrixEvent,
        matrix_event_stream::{StreamRange, events_in_range},
    },
};

/// The most database batches one timeline reads while looking for visible events.
const MAX_BATCHES: usize = 8;

/// How many events [`left_out`] reads in one database batch.
const PROBE_BATCH: usize = 50;

/// A room's timeline in a sync response.
#[derive(Clone, Debug, Default)]
pub(in crate::matrix::sync) struct Timeline {
    /// The events, oldest first: visible to the user and passing the timeline filter.
    pub(in crate::matrix::sync) events: Vec<MatrixEvent>,
    /// Whether there are more such events before the first one, in the range.
    pub(in crate::matrix::sync) limited: bool,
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

/// The newest events of `range` that the user may see and the timeline filter lets through.
///
/// At most the filter's `limit` of them, oldest first. It reads the range
/// newest first in batches, since history visibility and the filter can hide
/// any event, and stops when it has one more than the limit (so `limited` is
/// known), the range is used up or [`MAX_BATCHES`] batches were read.
pub(in crate::matrix::sync) async fn gather(
    ctx: &SyncContext<'_>,
    range: &StreamRange<'_>,
) -> Result<Timeline, MatrixError> {
    let filter = &ctx.filter.room.timeline;
    let limit = filter.limit();
    let batch = limit.saturating_add(1);
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    let mut kept: Vec<MatrixEvent> = Vec::new();
    let mut upper = range.up_to;
    let mut limited = true;
    for _ in 0..MAX_BATCHES {
        let window = StreamRange {
            up_to: upper,
            ..*range
        };
        let rows = events_in_range(
            &mut *conn,
            &window,
            i64::try_from(batch).unwrap_or(i64::MAX),
        )
        .await?;
        let exhausted = rows.len() < batch;
        let oldest = rows.last().map(|row| row.stream_ordering);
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
        upper = next.saturating_sub(1);
    }
    kept.reverse();
    Ok(Timeline {
        events: kept,
        limited,
    })
}

/// Whether the user may see an event of `range` before the timeline that it does not carry.
///
/// The timeline filter does not count: an event of a type the filter drops
/// is left out, so a room joined since the client's position, whose history
/// the client has never had, is `limited` unless the timeline starts with the
/// room's first visible event. With an empty timeline every visible event of
/// the range counts. It gives up after [`MAX_BATCHES`] batches and says yes.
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
    let mut upper = timeline
        .events
        .first()
        .map_or(range.up_to, |first| first.stream_ordering.saturating_sub(1));
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    for _ in 0..MAX_BATCHES {
        let window = StreamRange {
            up_to: upper,
            ..*range
        };
        let rows = events_in_range(
            &mut *conn,
            &window,
            i64::try_from(PROBE_BATCH).unwrap_or(i64::MAX),
        )
        .await?;
        let exhausted = rows.len() < PROBE_BATCH;
        let oldest = rows.last().map(|row| row.stream_ordering);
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
        upper = next.saturating_sub(1);
    }
    Ok(true)
}
