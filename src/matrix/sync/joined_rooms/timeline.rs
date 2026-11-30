//! The timeline of one joined room: the newest visible events of a range.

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
