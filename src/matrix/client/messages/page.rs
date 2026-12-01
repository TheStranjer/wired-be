//! The paging behind `GET /rooms/{roomId}/messages`.
//!
//! Events are walked in `(topological_ordering, stream_ordering)` order, one
//! database batch at a time. Each event is turned into its client form, run
//! through the request's event filter, and then through history visibility;
//! the walk goes on until `limit` events are left or history runs out, for at
//! most [`MAX_BATCHES`] batches.
//!
//! A position is always *between* events: a token never includes the event it
//! was made from, so the `end` of one page is the `start` of the next. A sync
//! token (a stream position) is first turned into the position of the last
//! event at or before it. Going backwards from a position also reaches the
//! events persisted before it at a greater depth, as a forked DAG has them.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use ruma::OwnedUserId;
use serde_json::Value;

use super::{lazy, maybe_backfill};
use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        client::rooms::members::{client_events, room_version_of},
        error::MatrixError,
        events::{
            aggregations::{Viewer, attach_bundle, bundled_for},
            visibility,
        },
        filter::Filter,
        ignored_users::{ignored_users, retain_visible},
        room_version::SupportedRoomVersion,
        sync::token::{StreamToken, TopologicalToken},
    },
    models::matrix_event::{self, Direction, MatrixEvent, TimelinePosition, TimelineQuery},
    state::AppState,
};

/// The most database batches one page reads while looking for visible events.
const MAX_BATCHES: usize = 5;

/// Before every event: where a forward walk from the start of the room begins.
const BEGINNING: TimelinePosition = TimelinePosition {
    topological_ordering: i64::MIN,
    stream_ordering: i64::MIN,
};

/// After every event: where a backward walk from the end of the room begins.
const END: TimelinePosition = TimelinePosition {
    topological_ordering: i64::MAX,
    stream_ordering: i64::MAX,
};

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

/// A `from` or `to` token of either kind.
enum Token {
    /// A `/messages` token, `t<topological>-<stream>`.
    Topological(TopologicalToken),
    /// A sync token, `s<rooms>_...`.
    Stream(Box<StreamToken>),
}

impl Token {
    /// The token `text` spells; `M_INVALID_PARAM` when it spells none.
    fn parse(text: &str) -> Result<Self, MatrixError> {
        if text.starts_with('t') {
            text.parse::<TopologicalToken>().map(Self::Topological)
        } else {
            text.parse::<StreamToken>()
                .map(|token| Self::Stream(Box::new(token)))
        }
    }
}

/// What the walk has gathered so far.
struct Collected {
    /// The events kept, in the order of the walk.
    chunk: Vec<Value>,
    /// The position after the last event the walk went over.
    next: TimelinePosition,
    /// Whether the walk stopped before the end of history.
    more: bool,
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
            self.next = position_of_event(row);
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
    to: Option<TimelinePosition>,
    /// The time the request was received, in milliseconds since the epoch.
    now_ms: i64,
    /// The users the caller ignores; their events are left out.
    ignored: &'a HashSet<OwnedUserId>,
}

impl Scan<'_> {
    /// Up to `count` stored events from `from`, in the order of the walk.
    async fn fetch(
        &self,
        from: TimelinePosition,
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
            client_events(self.state, self.caller, rows, self.version, self.now_ms).await?;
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

/// A position as a token.
///
/// A backfilled event has a negative stream position, which the token's
/// unsigned field holds as its two's complement, so that the token names the
/// event exactly and the next page does not repeat it.
fn token_of(position: TimelinePosition) -> TopologicalToken {
    TopologicalToken {
        topological: u64::try_from(position.topological_ordering).unwrap_or(0),
        stream: u64::from_ne_bytes(position.stream_ordering.to_ne_bytes()),
    }
}

/// The position a `/messages` token names.
fn position_of_token(token: TopologicalToken) -> TimelinePosition {
    TimelinePosition {
        topological_ordering: i64::try_from(token.topological).unwrap_or(i64::MAX),
        stream_ordering: i64::from_ne_bytes(token.stream.to_ne_bytes()),
    }
}

/// The position of a stored event.
const fn position_of_event(event: &MatrixEvent) -> TimelinePosition {
    TimelinePosition {
        topological_ordering: event.topological_ordering,
        stream_ordering: event.stream_ordering,
    }
}

/// The position `token` names in the room.
///
/// A sync token names the last event at or before its rooms position: with
/// `include_last` the position just after that event, otherwise its own.
async fn resolve(
    state: &AppState,
    room_id: &str,
    token: &Token,
    include_last: bool,
) -> Result<TimelinePosition, MatrixError> {
    let stream = match token {
        Token::Topological(topological) => return Ok(position_of_token(*topological)),
        Token::Stream(stream) => stream,
    };
    let at = i64::try_from(stream.rooms).unwrap_or(i64::MAX);
    let last = matrix_event::last_at_or_before(&state.db, room_id, at).await?;
    Ok(last.as_ref().map_or(BEGINNING, |event| {
        let position = position_of_event(event);
        if include_last {
            TimelinePosition {
                stream_ordering: position.stream_ordering.saturating_add(1),
                ..position
            }
        } else {
            position
        }
    }))
}

/// Where the walk of `request` starts and where it ends, if it has an end.
async fn bounds(
    state: &AppState,
    request: &Request<'_>,
) -> Result<(TimelinePosition, Option<TimelinePosition>), MatrixError> {
    let backwards = request.direction == Direction::Backwards;
    let from = match request.from {
        Some(text) => resolve(state, request.room_id, &Token::parse(text)?, backwards).await?,
        None if backwards => END,
        None => BEGINNING,
    };
    let to = if let Some(text) = request.to {
        Some(resolve(state, request.room_id, &Token::parse(text)?, false).await?)
    } else {
        None
    };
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
async fn collect(
    scan: &Scan<'_>,
    from: TimelinePosition,
    limit: usize,
) -> Result<Collected, MatrixError> {
    let mut found = Collected {
        chunk: Vec::new(),
        next: from,
        more: false,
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

/// Adds what a backfill brings to a backwards walk that ran out of local history.
///
/// The walk goes on from where it stopped, up to the room `limit` leaves.
/// When the page was already full, it only says that there may be more.
async fn extend_with_backfill(
    scan: &Scan<'_>,
    mut found: Collected,
) -> Result<Collected, MatrixError> {
    let end = token_of(found.next);
    if !maybe_backfill(scan.state, scan.request.room_id, &end).await {
        return Ok(found);
    }
    let left = scan.request.limit.saturating_sub(found.chunk.len());
    if left == 0 {
        found.more = true;
        return Ok(found);
    }
    let more = collect(scan, found.next, left).await?;
    found.chunk.extend(more.chunk);
    found.next = more.next;
    found.more = more.more;
    Ok(found)
}

/// Answers `request` for `caller`, who the handler has checked may read the room.
pub(super) async fn run(
    state: &AppState,
    caller: &MatrixUser,
    request: &Request<'_>,
) -> Result<Page, MatrixError> {
    let version = room_version_of(state, request.room_id).await?;
    let (from, to) = bounds(state, request).await?;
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
    if request.direction == Direction::Backwards && !found.more && request.to.is_none() {
        found = extend_with_backfill(&scan, found).await?;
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
        end: has_end.then(|| end.to_string()),
        chunk: found.chunk,
        state: lazy_members,
        start,
    })
}
