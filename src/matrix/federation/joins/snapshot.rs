//! The room state a `send_join` answers with: which events, and their auth chain.
//!
//! The state is the state before the join. A caller that sets `omit_members`
//! gets a reduced answer: the member events are left out, except the ones the
//! join needs for its authorisation (the joiner's current membership and its
//! `auth_events`) and, for a room with no name or canonical alias, the first
//! few joined or invited members, which a client shows as the room's title.
//! Events that are in `state` are then left out of the auth chain.

use std::collections::BTreeSet;

use ruma::{OwnedEventId, events::StateEventType};
use tracing::warn;

use crate::{
    matrix::{
        error::MatrixError,
        events::builder::Pdu,
        state::{
            StateMap,
            auth_chain::{AuthWalkError, auth_chain_ids},
        },
    },
    models::matrix_room_state::{self, MatrixMembership},
    state::AppState,
};

/// How many members a room without a name or alias gets to show as its title.
const HERO_COUNT: usize = 5;

/// The IDs of the events of a `send_join` answer, each sorted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    /// The state events to send.
    pub(super) state_ids: Vec<String>,
    /// The auth chain events to send.
    pub(super) chain_ids: Vec<String>,
}

/// What a `send_join` answer is about: the join, and the state before it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Join<'a> {
    /// The join event.
    pub(super) pdu: &'a Pdu,
    /// The joining user, the join's state key.
    pub(super) user: &'a str,
    /// The room state before the join.
    pub(super) before: &'a StateMap,
}

/// The 500 a failed auth chain walk is answered with.
fn chain_failure(err: &AuthWalkError) -> MatrixError {
    match err {
        AuthWalkError::TooLarge { .. } => {
            MatrixError::unknown("The auth chain is too large to serve")
        }
        AuthWalkError::InvalidEventId(_) | AuthWalkError::Database(_) => {
            warn!(error = %err, "an auth chain could not be read");
            MatrixError::unknown("Internal server error")
        }
    }
}

/// `ids` as parsed event IDs; one that does not parse is skipped.
fn parsed(ids: &[String]) -> Vec<OwnedEventId> {
    ids.iter()
        .filter_map(|id| OwnedEventId::try_from(id.as_str()).ok())
        .collect()
}

/// The membership events of the first [`HERO_COUNT`] joined or invited members, joiner aside.
///
/// A member counts only if the state before the join holds their current
/// membership event. The first are the ones who have been there longest.
async fn heroes(state: &AppState, join: &Join<'_>) -> Result<Vec<OwnedEventId>, MatrixError> {
    let room_id = join.pdu.room_id.as_str();
    let mut members: Vec<MatrixMembership> =
        matrix_room_state::members(&state.db, room_id, "join").await?;
    members.extend(matrix_room_state::members(&state.db, room_id, "invite").await?);
    members.sort_by_key(|member| member.stream_ordering);
    Ok(members
        .into_iter()
        .filter(|member| member.user_id != join.user)
        .filter_map(|member| {
            let slot = (StateEventType::RoomMember, member.user_id);
            join.before
                .get(&slot)
                .filter(|id| id.as_str() == member.event_id)
                .cloned()
        })
        .take(HERO_COUNT)
        .collect())
}

/// Whether the state before the join has a name or a canonical alias.
fn has_title(before: &StateMap) -> bool {
    [StateEventType::RoomName, StateEventType::RoomCanonicalAlias]
        .into_iter()
        .any(|kind| before.contains_key(&(kind, String::new())))
}

/// The state events a caller that omits members is sent.
async fn reduced_state(
    state: &AppState,
    join: &Join<'_>,
) -> Result<BTreeSet<OwnedEventId>, MatrixError> {
    let mut kept: BTreeSet<OwnedEventId> = join
        .before
        .iter()
        .filter(|(key, _)| key.0 != StateEventType::RoomMember)
        .map(|(_, id)| id.clone())
        .collect();
    let own = (StateEventType::RoomMember, join.user.to_owned());
    kept.extend(join.before.get(&own).cloned());
    let in_state: BTreeSet<&OwnedEventId> = join.before.values().collect();
    kept.extend(
        parsed(&join.pdu.auth_events)
            .into_iter()
            .filter(|id| in_state.contains(id)),
    );
    if !has_title(join.before) {
        kept.extend(heroes(state, join).await?);
    }
    Ok(kept)
}

/// The events to answer a `send_join` with.
///
/// With `omit_members` the state is reduced (see the module docs) and the
/// auth chain leaves out what the state already holds. The auth chain always
/// includes the join's own `auth_events`.
///
/// # Errors
///
/// 500 `M_UNKNOWN` when the auth chain is too large or cannot be read.
pub(super) async fn snapshot(
    state: &AppState,
    join: &Join<'_>,
    omit_members: bool,
) -> Result<Snapshot, MatrixError> {
    let sent: BTreeSet<OwnedEventId> = if omit_members {
        reduced_state(state, join).await?
    } else {
        join.before.values().cloned().collect()
    };
    let mut seeds: Vec<OwnedEventId> = sent.iter().cloned().collect();
    seeds.extend(parsed(&join.pdu.auth_events));
    let chain = auth_chain_ids(&state.db, &join.pdu.room_id, &seeds)
        .await
        .map_err(|err| chain_failure(&err))?;
    let mut chain_ids: BTreeSet<String> = chain.iter().map(ToString::to_string).collect();
    chain_ids.extend(join.pdu.auth_events.iter().cloned());
    let state_ids: BTreeSet<String> = sent.iter().map(ToString::to_string).collect();
    if omit_members {
        chain_ids.retain(|id| !state_ids.contains(id));
    }
    Ok(Snapshot {
        state_ids: state_ids.into_iter().collect(),
        chain_ids: chain_ids.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An event ID from a number.
    fn event(n: u32) -> OwnedEventId {
        OwnedEventId::try_from(format!("$event{n}:example.test").as_str()).expect("an event id")
    }

    /// A room with a name has a title; one without has not.
    #[test]
    fn a_name_or_an_alias_is_a_title() {
        let mut before = StateMap::new();
        assert!(!has_title(&before), "an empty room has no title");
        let _member = before.insert(
            (StateEventType::RoomMember, "@a:x.test".to_owned()),
            event(1),
        );
        assert!(!has_title(&before), "a member is no title");
        let _name = before.insert((StateEventType::RoomName, String::new()), event(2));
        assert!(has_title(&before), "a name is a title");
        let mut aliased = StateMap::new();
        let _alias = aliased.insert(
            (StateEventType::RoomCanonicalAlias, String::new()),
            event(3),
        );
        assert!(has_title(&aliased), "an alias is a title");
    }

    /// Event IDs that do not parse are skipped.
    #[test]
    fn unparseable_ids_are_skipped() {
        let ids = vec!["$ok:example.test".to_owned(), "nonsense".to_owned()];
        assert_eq!(parsed(&ids).len(), 1, "one id is usable");
    }
}
