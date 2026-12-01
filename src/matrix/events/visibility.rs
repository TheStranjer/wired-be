//! History visibility: which stored events a user, or a remote server, may see.
//!
//! A room's `m.room.history_visibility` (`world_readable`, `shared`,
//! `invited` or `joined`, default `shared`) and the viewer's membership decide
//! it, both read from the room state *at the event* (see
//! [`matrix_state_group`]). A state event is judged by the state after it, so
//! a user's own join, leave or ban is judged as what it makes them; any other
//! event by the state before it. The rules, for a user:
//!
//! - `world_readable`: always visible;
//! - `shared`: visible when the user was joined at the event or is joined now;
//! - `invited`: visible when the user was joined or invited at the event;
//! - `joined`: visible only when the user was joined at the event.
//!
//! So an event sent while the user was banned, had left or was never in the
//! room is hidden, except under `world_readable` and for `shared` when the
//! user has since joined. A user always sees their own `m.room.member` events,
//! so a rejected invite or a ban still shows up in their sync.
//!
//! A server sees what any of its users could (federation "Room history
//! visibility"): the same rules over the users of that server. An event it may
//! not see is not dropped but returned redacted by the room version's
//! algorithm, as Synapse does, so the remote can still link the event graph.
//!
//! Events whose state was never recorded (outliers) count as `shared` with no
//! memberships: only a currently joined viewer sees them. State lookups are
//! batched: events sharing a state group share one state load, and the member
//! and visibility events those states name are read in one query.

mod queries;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};

use ruma::events::StateEventType;
use sqlx::PgConnection;

use self::queries::{ContentFacts, EventGroups};
use crate::{
    error::{AppError, AppResult},
    matrix::{room_version::SupportedRoomVersion, signing, state::StateMap},
    models::{matrix_event::MatrixEvent, matrix_room_state, matrix_state_group},
};

/// The state key of the room's visibility event.
const NO_STATE_KEY: &str = "";

/// The room's `m.room.history_visibility` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HistoryVisibility {
    /// Anyone may read the history.
    WorldReadable,
    /// Members, now or then, may read the history; the default.
    #[default]
    Shared,
    /// Only what was sent while the viewer was invited or joined.
    Invited,
    /// Only what was sent while the viewer was joined.
    Joined,
}

impl HistoryVisibility {
    /// The setting named by a `history_visibility` content value.
    ///
    /// Unknown or missing values are the default, `shared`.
    fn parse(value: Option<&str>) -> Self {
        value.map_or(Self::Shared, |text| match text {
            "world_readable" => Self::WorldReadable,
            "invited" => Self::Invited,
            "joined" => Self::Joined,
            _ => Self::Shared,
        })
    }
}

/// What the room state at one event says about who may see the event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EventView {
    /// The room's history visibility then.
    visibility: HistoryVisibility,
    /// The memberships then of the users asked about (`join`, `invite`, ...).
    memberships: Vec<String>,
}

/// The events of one state group that visibility reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct GroupEvents {
    /// The `m.room.history_visibility` event, if the state has one.
    history: Option<String>,
    /// The `m.room.member` events of the users asked about.
    members: Vec<String>,
}

/// Whether a user may see an event under `visibility`.
///
/// `membership` is the user's membership at the event; `joined_now` whether
/// the user is joined to the event's room now.
fn user_may_see(visibility: HistoryVisibility, membership: Option<&str>, joined_now: bool) -> bool {
    match visibility {
        HistoryVisibility::WorldReadable => true,
        HistoryVisibility::Shared => membership == Some("join") || joined_now,
        HistoryVisibility::Invited => matches!(membership, Some("join" | "invite")),
        HistoryVisibility::Joined => membership == Some("join"),
    }
}

/// Whether a server may see an event under `visibility`.
///
/// `memberships` are those of the server's users at the event; `present_now`
/// is whether the server has a joined user in the event's room now.
fn server_may_see(
    visibility: HistoryVisibility,
    memberships: &[String],
    present_now: bool,
) -> bool {
    let any_is = |wanted: &[&str]| {
        memberships
            .iter()
            .any(|membership| wanted.contains(&membership.as_str()))
    };
    match visibility {
        HistoryVisibility::WorldReadable => true,
        HistoryVisibility::Shared => any_is(&["join"]) || present_now,
        HistoryVisibility::Invited => any_is(&["join", "invite"]),
        HistoryVisibility::Joined => any_is(&["join"]),
    }
}

/// The server name of a user ID (`@local:server`), if it has one.
fn server_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// Whether `event` is `user_id`'s own `m.room.member` event.
fn is_own_membership(event: &MatrixEvent, user_id: &str) -> bool {
    event.kind == "m.room.member" && event.state_key.as_deref() == Some(user_id)
}

/// The state group whose state judges `event`, if one is recorded.
fn event_group(event: &MatrixEvent, groups: &HashMap<String, EventGroups>) -> Option<i64> {
    let around = groups.get(&event.event_id)?;
    Some(if event.state_key.is_some() {
        around.after
    } else {
        around.before
    })
}

/// The visibility and member events of `state`, for the users `wanted` accepts.
fn group_events<F: Fn(&str) -> bool>(state: &StateMap, wanted: &F) -> GroupEvents {
    let history = state
        .get(&(
            StateEventType::RoomHistoryVisibility,
            NO_STATE_KEY.to_owned(),
        ))
        .map(ToString::to_string);
    let members = state
        .iter()
        .filter(|((kind, state_key), _)| *kind == StateEventType::RoomMember && wanted(state_key))
        .map(|(_, event_id)| event_id.to_string())
        .collect();
    GroupEvents { history, members }
}

/// What a group's visibility and member events say, given their contents.
fn resolve(group: &GroupEvents, facts: &HashMap<String, ContentFacts>) -> EventView {
    let visibility = HistoryVisibility::parse(
        group
            .history
            .as_ref()
            .and_then(|event_id| facts.get(event_id))
            .and_then(|content| content.history_visibility.as_deref()),
    );
    let memberships = group
        .members
        .iter()
        .filter_map(|event_id| facts.get(event_id)?.membership.clone())
        .collect();
    EventView {
        visibility,
        memberships,
    }
}

/// The [`EventView`] of every event, in order, for the users `wanted` accepts.
///
/// Each distinct state group is loaded once, however many events share it.
async fn load_views<F: Fn(&str) -> bool>(
    conn: &mut PgConnection,
    events: &[MatrixEvent],
    wanted: F,
) -> AppResult<Vec<EventView>> {
    let ids: Vec<String> = events.iter().map(|event| event.event_id.clone()).collect();
    let groups = queries::event_groups(&mut *conn, &ids).await?;
    let distinct: BTreeSet<i64> = events
        .iter()
        .filter_map(|event| event_group(event, &groups))
        .collect();
    let mut by_group: HashMap<i64, GroupEvents> = HashMap::with_capacity(distinct.len());
    for group in distinct {
        let state = matrix_state_group::full_state(&mut *conn, group).await?;
        by_group.extend([(group, group_events(&state, &wanted))]);
    }
    let fact_ids: Vec<String> = by_group
        .values()
        .flat_map(|group| group.history.iter().chain(&group.members))
        .cloned()
        .collect::<HashSet<String>>()
        .into_iter()
        .collect();
    let facts = queries::content_facts(&mut *conn, &fact_ids).await?;
    let resolved: HashMap<i64, EventView> = by_group
        .iter()
        .map(|(group, contents)| (*group, resolve(contents, &facts)))
        .collect();
    Ok(events
        .iter()
        .map(|event| {
            event_group(event, &groups)
                .and_then(|group| resolved.get(&group))
                .cloned()
                .unwrap_or_default()
        })
        .collect())
}

/// The events of `events` that `user_id` may see, in their order.
///
/// See the module docs for the rules. The user's own `m.room.member` events
/// are always kept.
///
/// # Errors
///
/// [`AppError::Internal`] when a stored state references an invalid event ID;
/// any database failure arrives as [`AppError::Database`].
pub async fn filter_for_user(
    conn: &mut PgConnection,
    user_id: &str,
    events: Vec<MatrixEvent>,
) -> AppResult<Vec<MatrixEvent>> {
    if events.is_empty() {
        return Ok(events);
    }
    let views = load_views(&mut *conn, &events, |member| member == user_id).await?;
    let joined_rooms: HashSet<String> =
        matrix_room_state::rooms_for_user(&mut *conn, user_id, "join")
            .await?
            .into_iter()
            .collect();
    Ok(events
        .into_iter()
        .zip(views)
        .filter(|(event, view)| {
            is_own_membership(event, user_id)
                || user_may_see(
                    view.visibility,
                    view.memberships.first().map(String::as_str),
                    joined_rooms.contains(&event.room_id),
                )
        })
        .map(|(event, _)| event)
        .collect())
}

/// The rooms of `events` where `server_name` has a joined user now.
async fn rooms_with_server(
    conn: &mut PgConnection,
    server_name: &str,
    events: &[MatrixEvent],
) -> AppResult<HashSet<String>> {
    let rooms: BTreeSet<&str> = events.iter().map(|event| event.room_id.as_str()).collect();
    let mut present = HashSet::with_capacity(rooms.len());
    for room in rooms {
        let servers = matrix_room_state::joined_servers(&mut *conn, room).await?;
        if servers.iter().any(|server| server == server_name) {
            present.extend([room.to_owned()]);
        }
    }
    Ok(present)
}

/// `event` with its PDU redacted by the algorithm of its room's version.
fn redacted(mut event: MatrixEvent, versions: &HashMap<String, String>) -> AppResult<MatrixEvent> {
    let room = event.room_id.clone();
    let raw = versions
        .get(&room)
        .ok_or_else(|| AppError::Internal(format!("room {room} has no stored version")))?;
    let version = SupportedRoomVersion::parse(raw)
        .map_err(|err| AppError::Internal(format!("room {room} has an unusable version: {err}")))?;
    let pdu = signing::to_canonical_object(&event.json).map_err(|err| {
        AppError::Internal(format!("event {} is not a PDU: {err}", event.event_id))
    })?;
    let pruned = signing::redact(&pdu, &version.room_version_id()).map_err(|err| {
        AppError::Internal(format!(
            "event {} cannot be redacted: {err}",
            event.event_id
        ))
    })?;
    event.json = serde_json::to_value(&pruned).map_err(|err| {
        AppError::Internal(format!(
            "redacted event {} is not JSON: {err}",
            event.event_id
        ))
    })?;
    Ok(event)
}

/// Whether `server_name` may see each of `events`, in order.
async fn server_verdicts(
    conn: &mut PgConnection,
    server_name: &str,
    events: &[MatrixEvent],
) -> AppResult<Vec<bool>> {
    let views = load_views(&mut *conn, events, |member| {
        server_of(member) == Some(server_name)
    })
    .await?;
    let present = rooms_with_server(&mut *conn, server_name, events).await?;
    Ok(events
        .iter()
        .zip(&views)
        .map(|(event, view)| {
            server_may_see(
                view.visibility,
                &view.memberships,
                present.contains(&event.room_id),
            )
        })
        .collect())
}

/// The IDs of the events of `events` that `server_name` may see unredacted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn server_visible_ids(
    conn: &mut PgConnection,
    server_name: &str,
    events: &[MatrixEvent],
) -> AppResult<HashSet<String>> {
    if events.is_empty() {
        return Ok(HashSet::new());
    }
    let verdicts = server_verdicts(conn, server_name, events).await?;
    Ok(events
        .iter()
        .zip(verdicts)
        .filter(|(_, seen)| *seen)
        .map(|(event, _)| event.event_id.clone())
        .collect())
}

/// Every event of `events`, in order, redacted where `server_name` may not see it.
///
/// A server sees an event when any of its users could (see the module docs).
/// The rest are returned redacted, not dropped.
///
/// # Errors
///
/// [`AppError::Internal`] when an event that needs redacting belongs to a room
/// with no stored or no supported version, or its PDU cannot be redacted; any
/// database failure arrives as [`AppError::Database`].
pub async fn filter_for_server(
    conn: &mut PgConnection,
    server_name: &str,
    events: Vec<MatrixEvent>,
) -> AppResult<Vec<MatrixEvent>> {
    if events.is_empty() {
        return Ok(events);
    }
    let verdicts = server_verdicts(&mut *conn, server_name, &events).await?;
    let hidden_rooms: Vec<String> = events
        .iter()
        .zip(&verdicts)
        .filter(|(_, seen)| !**seen)
        .map(|(event, _)| event.room_id.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let versions = if hidden_rooms.is_empty() {
        HashMap::new()
    } else {
        queries::room_versions(&mut *conn, &hidden_rooms).await?
    };
    events
        .into_iter()
        .zip(verdicts)
        .map(|(event, seen)| {
            if seen {
                Ok(event)
            } else {
                redacted(event, &versions)
            }
        })
        .collect()
}
