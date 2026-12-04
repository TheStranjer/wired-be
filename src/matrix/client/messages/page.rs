//! The paging behind `GET /rooms/{roomId}/messages`.
//!
//! Events are walked in `(topological_ordering, stream_ordering)` order, one
//! database batch at a time. Each event is turned into its client form, run
//! through the request's event filter, and then through history visibility;
//! the walk goes on until `limit` events are left or history runs out, for at
//! most [`MAX_BATCHES`] batches.
//!
//! Tokens follow Synapse's (`storage/databases/main/stream.py`). A token is a
//! position *between* events: `t<T>-<S>` sits just after the event at
//! `(T, S)`, so a backwards page takes the events at or before it and a
//! forwards page those after it. The token after a backwards page is just
//! below its last event, `(T, S - 1)`; after a forwards page it is the last
//! event's own `(T, S)`. Either way the `end` of one page is the `start` of
//! the next, no page repeats an earlier one, and every walk ends. A sync token
//! (a stream position `N`) bounds `stream_ordering` alone: going backwards the
//! events with `stream_ordering <= N`, going forwards those above it, still in
//! topological order.
//!
//! A backwards page without a `to` that is not full, or whose events skip
//! depths ([`has_holes`]), may have crossed history this server lacks. As
//! Synapse's `get_messages`, when a backward extremity is within reach of the
//! `from` position the room is backfilled, and if that brought anything the
//! page is read again from the same `from`.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use ruma::OwnedUserId;
use serde_json::Value;

use super::{lazy, maybe_backfill};
use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        client::rooms::members::{room_version_of, timeline_events},
        error::MatrixError,
        events::{
            aggregations::{Viewer, attach_bundle, bundled_for},
            visibility,
        },
        federation::backfill::{depth_at_stream, hole_within_reach},
        filter::Filter,
        ignored_users::{ignored_users, retain_visible},
        room_version::SupportedRoomVersion,
        sync::token::{StreamToken, TopologicalToken},
    },
    models::matrix_event::{
        self, Direction, MatrixEvent, TimelineBound, TimelinePosition, TimelineQuery,
    },
    state::AppState,
};

/// The most database batches one page reads while looking for visible events.
const MAX_BATCHES: usize = 5;

/// A step between two depths of a page larger than this is a big hole.
const BIG_GAP: i64 = 2;

/// A page that skips depths more often than this is backfilled.
const TOO_MANY_GAPS: usize = 3;

/// Before every event: where a forward walk from the start of the room begins.
const BEGINNING: TimelineBound = TimelineBound::Position(TimelinePosition {
    topological_ordering: i64::MIN,
    stream_ordering: i64::MIN,
});

/// After every event: where a backward walk from the end of the room begins.
const END: TimelineBound = TimelineBound::Position(TimelinePosition {
    topological_ordering: i64::MAX,
    stream_ordering: i64::MAX,
});

/// What one `/messages` request asks for, after its parameters were read.
pub(super) struct Request<'a> {
    /// The room to read.
    pub(super) room_id: &'a str,
    /// Which way to walk.
    pub(super) direction: Direction,
    /// The `from` token, if the client sent one.
    pub(super) from: Option<&'a str>,
    /// The `to` token, if the client sent one.
    pub(super) to: Option<&'a str>,
    /// The most events to return.
    pub(super) limit: usize,
    /// The filter of the events and of the members sent with them.
    pub(super) filter: &'a Filter,
}

/// The answer to a request, before it is written as JSON.
pub(super) struct Page {
    /// The events, in the order of the walk, as clients get them.
    pub(super) chunk: Vec<Value>,
    /// The member events lazy loading adds; `None` when it is not asked for.
    pub(super) state: Option<Vec<Value>>,
    /// The token the page starts at.
    pub(super) start: String,
    /// The token to continue from; `None` only for an empty page with nothing more to come.
    ///
    /// Like Synapse, a page that holds events always has one, even at the end
    /// of history; the request that follows it gets an empty chunk.
    pub(super) end: Option<String>,
}

/// The bound a `from` or `to` token names; `M_INVALID_PARAM` when it spells none.
///
/// A `/messages` token `t<topological>-<stream>` is a position; a sync token
/// `s<rooms>_...` is a stream position that bounds `stream_ordering` alone.
fn parse_bound(text: &str) -> Result<TimelineBound, MatrixError> {
    if text.starts_with('t') {
        let token = text.parse::<TopologicalToken>()?;
        Ok(TimelineBound::Position(TimelinePosition::from(token)))
    } else {
        let token = text.parse::<StreamToken>()?;
        Ok(TimelineBound::Stream(
            i64::try_from(token.rooms).unwrap_or(i64::MAX),
        ))
    }
}

/// The token text of `bound`.
fn token_of(bound: TimelineBound) -> String {
    match bound {
        TimelineBound::Position(position) => TopologicalToken::from(position).to_string(),
        TimelineBound::Stream(rooms) => StreamToken {
            rooms: u64::try_from(rooms).unwrap_or(0),
            ..StreamToken::default()
        }
        .to_string(),
    }
}

/// The position a walk going `direction` is at once it went over `event`.
///
/// As Synapse's `generate_next_token`: going backwards it is just below the
/// event (its stream ordering less one), so the next page starts with the
/// event before it; going forwards it is the event's own position.
const fn past(event: &MatrixEvent, direction: Direction) -> TimelineBound {
    let stream_ordering = match direction {
        Direction::Backwards => event.stream_ordering.saturating_sub(1),
        Direction::Forwards => event.stream_ordering,
    };
    TimelineBound::Position(TimelinePosition {
        topological_ordering: event.topological_ordering,
        stream_ordering,
    })
}

/// What the walk has gathered so far.
struct Collected {
    /// The way the walk goes.
    direction: Direction,
    /// The events kept, in the order of the walk.
    chunk: Vec<Value>,
    /// The position past the last event the walk went over; its start before any.
    next: TimelineBound,
    /// Whether the walk stopped before the end of history.
    more: bool,
    /// The depth of every event the walk went over, kept or not.
    depths: Vec<i64>,
}

impl Collected {
    /// Takes the events `shown` from one batch of `rows`; true once the walk is over.
    ///
    /// The walk is over when `limit` events are kept or the batch was the
    /// last one (`has_more` is false).
    fn take(
        &mut self,
        rows: &[MatrixEvent],
        shown: Vec<Option<Value>>,
        has_more: bool,
        limit: usize,
    ) -> bool {
        for (index, (row, event)) in rows.iter().zip(shown).enumerate() {
            self.next = past(row, self.direction);
            self.depths.push(row.depth);
            self.chunk.extend(event);
            if self.chunk.len() >= limit {
                self.more = has_more || index + 1 < rows.len();
                return true;
            }
        }
        self.more = has_more;
        !has_more
    }
}

/// Everything one walk reads from.
struct Scan<'a> {
    /// The application state.
    state: &'a AppState,
    /// The caller, whose visibility applies.
    caller: &'a MatrixUser,
    /// The request being answered.
    request: &'a Request<'a>,
    /// The version of the room.
    version: SupportedRoomVersion,
    /// Where the walk stops, if the client said.
    to: Option<TimelineBound>,
    /// The time the request was received, in milliseconds since the epoch.
    now_ms: i64,
    /// The users the caller ignores; their events are left out.
    ignored: &'a HashSet<OwnedUserId>,
}

impl Scan<'_> {
    /// Up to `count` stored events from `from`, in the order of the walk.
    async fn fetch(
        &self,
        from: TimelineBound,
        count: usize,
    ) -> Result<Vec<MatrixEvent>, MatrixError> {
        let query = TimelineQuery {
            room_id: self.request.room_id,
            direction: self.request.direction,
            from,
            to: self.to,
            limit: i64::try_from(count).unwrap_or(i64::MAX),
        };
        Ok(matrix_event::timeline_page(&self.state.db, &query).await?)
    }

    /// For each of `rows`, its client form if the filter and visibility let it through.
    async fn shown(&self, rows: &[MatrixEvent]) -> Result<Vec<Option<Value>>, MatrixError> {
        let timeline = &self.request.filter.room.timeline;
        let rendered =
            timeline_events(self.state, self.caller, rows, self.version, self.now_ms).await?;
        let events: Vec<Option<Value>> = rendered
            .into_iter()
            .map(|event| timeline.matches(&event).then_some(event))
            .collect();
        let candidates: Vec<MatrixEvent> = rows
            .iter()
            .zip(&events)
            .filter(|(_, event)| event.is_some())
            .map(|(row, _)| row.clone())
            .collect();
        let visible = self.visible(candidates).await?;
        let allowed: Vec<&str> = visible.iter().map(|row| row.event_id.as_str()).collect();
        let ids: Vec<String> = allowed.iter().map(|id| (*id).to_owned()).collect();
        let bundles = self.bundles(&ids).await?;
        Ok(rows
            .iter()
            .zip(events)
            .map(|(row, event)| event.filter(|_| allowed.contains(&row.event_id.as_str())))
            .map(|found| {
                found.map(|mut event| {
                    attach_bundle(&mut event, &bundles);
                    event
                })
            })
            .collect())
    }

    /// The bundled aggregations of the events `ids`, in one read for the batch.
    async fn bundles(&self, ids: &[String]) -> Result<HashMap<String, Value>, MatrixError> {
        let mut conn = self.state.db.acquire().await.map_err(AppError::from)?;
        let viewer = Viewer::from(self.caller);
        Ok(bundled_for(&mut conn, viewer, ids, self.now_ms).await?)
    }

    /// The events of `candidates` the caller may see by history visibility.
    async fn visible(&self, candidates: Vec<MatrixEvent>) -> Result<Vec<MatrixEvent>, MatrixError> {
        let mut conn = self.state.db.acquire().await.map_err(AppError::from)?;
        let user_id = self.caller.user_id.as_str();
        let visible = visibility::filter_for_user(&mut conn, user_id, candidates).await?;
        Ok(retain_visible(self.ignored, user_id, visible))
    }
}

/// Where the walk of `request` starts and where it ends, if it has an end.
fn bounds(request: &Request<'_>) -> Result<(TimelineBound, Option<TimelineBound>), MatrixError> {
    let from = match request.from {
        Some(text) => parse_bound(text)?,
        None if request.direction == Direction::Backwards => END,
        None => BEGINNING,
    };
    let to = request.to.map(parse_bound).transpose()?;
    Ok((from, to))
}

/// The `start` of a request without a `from`: the room's end or its beginning.
async fn default_start(
    state: &AppState,
    room_id: &str,
    direction: Direction,
) -> Result<String, MatrixError> {
    let rooms = match direction {
        Direction::Backwards => matrix_event::max_stream_ordering(&state.db, room_id)
            .await?
            .map_or(0, |ordering| u64::try_from(ordering).unwrap_or(0)),
        Direction::Forwards => 0,
    };
    Ok(StreamToken {
        rooms,
        ..StreamToken::default()
    }
    .to_string())
}

/// Walks the room from `from` until `limit` events are kept or history runs out.
///
/// Each batch goes on from the position past the last event of the one
/// before, so a walk that started from a sync token reads on in topological
/// order, as the next request would.
async fn collect(
    scan: &Scan<'_>,
    from: TimelineBound,
    limit: usize,
) -> Result<Collected, MatrixError> {
    let mut found = Collected {
        direction: scan.request.direction,
        chunk: Vec::new(),
        next: from,
        more: false,
        depths: Vec::new(),
    };
    for _ in 0..MAX_BATCHES {
        let mut rows = scan.fetch(found.next, limit.saturating_add(1)).await?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        let shown = scan.shown(&rows).await?;
        if found.take(&rows, shown, has_more, limit) {
            break;
        }
    }
    Ok(found)
}

/// Whether events at `depths` skip enough of them to suggest history is missing.
///
/// As Synapse: any step of more than [`BIG_GAP`], or more than
/// [`TOO_MANY_GAPS`] steps of more than one.
fn has_holes(depths: &[i64]) -> bool {
    let mut sorted = depths.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let gaps: Vec<i64> = sorted
        .iter()
        .zip(sorted.iter().skip(1))
        .map(|(low, high)| high.saturating_sub(*low))
        .filter(|step| *step > 1)
        .collect();
    gaps.len() > TOO_MANY_GAPS || gaps.iter().any(|step| *step > BIG_GAP)
}

/// The depth a walk from `from` starts at.
///
/// A sync token, and the room's end, name no depth: it is looked up by stream
/// position.
async fn depth_of(scan: &Scan<'_>, from: TimelineBound) -> Result<i64, MatrixError> {
    let stream = match from {
        TimelineBound::Position(position) if position.topological_ordering < i64::MAX => {
            return Ok(position.topological_ordering);
        }
        TimelineBound::Position(_) => i64::MAX,
        TimelineBound::Stream(stream) => stream,
    };
    Ok(depth_at_stream(&scan.state.db, scan.request.room_id, stream).await?)
}

/// Backfills what the backwards page `found` is missing and reads it again from `from`.
///
/// `found` is the answer when it is full without holes, when no backward
/// extremity is within reach, or when the backfill brought nothing.
async fn backfilled(
    scan: &Scan<'_>,
    from: TimelineBound,
    found: Collected,
) -> Result<Collected, MatrixError> {
    let limit = scan.request.limit;
    if found.chunk.len() >= limit && !has_holes(&found.depths) {
        return Ok(found);
    }
    let room_id = scan.request.room_id;
    let depth = depth_of(scan, from).await?;
    if !hole_within_reach(&scan.state.db, room_id, depth, limit).await?
        || !maybe_backfill(scan.state, room_id, depth).await
    {
        return Ok(found);
    }
    collect(scan, from, limit).await
}

/// Answers `request` for `caller`, who the handler has checked may read the room.
pub(super) async fn run(
    state: &AppState,
    caller: &MatrixUser,
    request: &Request<'_>,
) -> Result<Page, MatrixError> {
    let version = room_version_of(state, request.room_id).await?;
    let (from, to) = bounds(request)?;
    let start = match request.from {
        Some(text) => text.to_owned(),
        None => default_start(state, request.room_id, request.direction).await?,
    };
    if request.limit == 0 {
        return Ok(Page {
            chunk: Vec::new(),
            state: None,
            end: Some(start.clone()),
            start,
        });
    }
    let ignored = ignored_users(&state.db, caller.user_id.as_str()).await?;
    let scan = Scan {
        state,
        caller,
        request,
        version,
        to,
        now_ms: Utc::now().timestamp_millis(),
        ignored: &ignored,
    };
    let mut found = collect(&scan, from, request.limit).await?;
    if request.direction == Direction::Backwards && request.to.is_none() {
        found = backfilled(&scan, from, found).await?;
    }
    let end = token_of(found.next);
    let loader = lazy::Lazy {
        state,
        caller,
        version,
        filter: &request.filter.room.timeline,
    };
    let lazy_members = loader.members_for(&found.chunk).await?;
    let has_end = found.more || !found.chunk.is_empty();
    Ok(Page {
        end: has_end.then_some(end),
        chunk: found.chunk,
        state: lazy_members,
        start,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neighbouring and equal depths are one chain.
    #[test]
    fn contiguous_depths_have_no_holes() {
        assert!(!has_holes(&[]), "an empty page");
        assert!(!has_holes(&[7]), "one event");
        assert!(!has_holes(&[9, 8, 8, 7]), "a fork at one depth");
    }

    /// Synapse's thresholds on the steps between depths.
    #[test]
    fn a_big_step_or_many_small_ones_are_holes() {
        assert!(!has_holes(&[1, 3, 5, 7]), "three steps of two");
        assert!(has_holes(&[1, 3, 5, 7, 9]), "four steps of two");
        assert!(has_holes(&[29, 8, 7]), "one big step");
        assert!(has_holes(&[1, 4]), "a step of three");
    }
}
