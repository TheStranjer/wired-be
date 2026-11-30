//! A room owned by the fake server, which a test grows event by event.

use std::collections::HashMap;

use ruma::{OwnedEventId, UserId, events::StateEventType};
use serde_json::{Value, json};
use wired_be::matrix::{
    events::builder::Pdu,
    room_version::{SupportedRoomVersion, random_room_id},
    state::{
        StateMap,
        authorize::{AuthEvent, AuthFailure, AuthTarget, auth_events_for, check_auth_with},
    },
};

use super::{FakeServer, PduSpec};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";

/// A room whose events the fake server signed, with the state they make.
///
/// [`FakeServer::make_room`] starts it with the create event, the creator's
/// join, the power levels and the join rules (public). Every event it adds
/// follows the one before it, so the room has one forward extremity.
#[derive(Clone, Debug)]
pub struct FakeRoom {
    /// The server that owns and signs the room.
    pub server: FakeServer,
    /// The room ID; `!` and the create event's hash in v12.
    pub room_id: String,
    /// The room version.
    pub version: SupportedRoomVersion,
    /// Every event, oldest first.
    pub events: Vec<Pdu>,
    /// The current state: `(type, state key)` to the event that holds it.
    pub state: StateMap,
}

/// The `(type, state key)` of a state event and the ID of the event that holds it.
type StateEntry = ((StateEventType, String), OwnedEventId);

/// The state entry a state event sets, or `None` for any other event.
fn state_entry(pdu: &Pdu) -> Option<StateEntry> {
    let json = serde_json::to_value(&pdu.json).ok()?;
    let kind = json.get("type")?.as_str()?;
    let key = json.get("state_key")?.as_str()?;
    let id = OwnedEventId::try_from(pdu.event_id.as_str()).ok()?;
    Some(((StateEventType::from(kind), key.to_owned()), id))
}

/// `pdu` in the form the authorisation rules read.
fn auth_event(pdu: &Pdu) -> Result<AuthEvent, AuthFailure> {
    let json = serde_json::to_value(&pdu.json)
        .map_err(|err| AuthFailure::rejected(format!("the PDU is not JSON: {err}")))?;
    AuthEvent::from_pdu(&pdu.event_id, &json, false)
}

/// Checks `pdu` against `state`, reading the events it names from `events`.
fn check_against(
    version: SupportedRoomVersion,
    pdu: &Pdu,
    state: &StateMap,
    events: &[Pdu],
) -> Result<(), AuthFailure> {
    let known = events
        .iter()
        .map(|stored| -> Result<(OwnedEventId, AuthEvent), AuthFailure> {
            let id = OwnedEventId::try_from(stored.event_id.as_str()).map_err(|err| {
                AuthFailure::rejected(format!("bad event id {}: {err}", stored.event_id))
            })?;
            Ok((id, auth_event(stored)?))
        })
        .collect::<Result<HashMap<_, _>, AuthFailure>>()?;
    check_auth_with(version, &auth_event(pdu)?, state, &known)
}

/// The `m.room.power_levels` content of a new room: the creator may do anything.
///
/// In v12 the creators have infinite power and must not be listed.
fn power_levels(version: SupportedRoomVersion, creator: &str) -> Value {
    let users = if version.creates_room_id_from_hash() {
        json!({})
    } else {
        json!({ (creator): 100 })
    };
    json!({
        "users": users,
        "users_default": 0,
        "events": {},
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "redact": 50,
        "invite": 0,
    })
}

impl FakeRoom {
    /// The room `creator` creates on `server`: the four events a room starts with.
    ///
    /// # Panics
    ///
    /// If `creator` is not a user ID or an event cannot be signed or authorised.
    pub(super) fn create(server: FakeServer, version: SupportedRoomVersion, creator: &str) -> Self {
        let room_id = (!version.creates_room_id_from_hash()).then(|| random_room_id(server.name()));
        let content = if version == SupportedRoomVersion::V10 {
            json!({"room_version": version.as_str(), "creator": creator})
        } else {
            json!({"room_version": version.as_str()})
        };
        let create = server.pdu(
            version,
            &PduSpec {
                room_id: room_id.as_deref(),
                sender: creator,
                event_type: CREATE,
                state_key: Some(""),
                content,
                prev_events: Vec::new(),
                auth_events: Vec::new(),
                depth: 1,
            },
        );
        let mut room = Self {
            server,
            room_id: create.room_id.clone(),
            version,
            events: Vec::new(),
            state: StateMap::new(),
        };
        room.append(create);
        let _join = room.send(creator, "m.room.member", Some(creator), &membership("join"));
        let _levels = room.send(
            creator,
            "m.room.power_levels",
            Some(""),
            &power_levels(version, creator),
        );
        let _rules = room.send(
            creator,
            "m.room.join_rules",
            Some(""),
            &json!({"join_rule": "public"}),
        );
        room
    }

    /// Adds `pdu` to the events and, when it is a state event, to the state.
    fn append(&mut self, pdu: Pdu) {
        if let Some((key, id)) = state_entry(&pdu) {
            self.state.extend([(key, id)]);
        }
        self.events.push(pdu);
    }

    /// The event `sender` would send next: after the last event, authorised by the current state.
    ///
    /// It is signed but not added to the room, and not checked.
    ///
    /// # Panics
    ///
    /// If `sender` is not a user ID or the event cannot be signed.
    #[must_use]
    pub fn build(
        &self,
        sender: &str,
        event_type: &str,
        state_key: Option<&str>,
        content: &Value,
    ) -> Pdu {
        let user = UserId::parse(sender).expect("the sender is a user id");
        let auth_events: Vec<String> = auth_events_for(
            self.version,
            &AuthTarget {
                event_type,
                sender: &user,
                state_key,
                content,
            },
            &self.state,
        )
        .expect("the auth events of the event can be selected")
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
        let last = self
            .events
            .last()
            .expect("a room starts with its create event");
        self.server.pdu(
            self.version,
            &PduSpec {
                room_id: Some(&self.room_id),
                sender,
                event_type,
                state_key,
                content: content.clone(),
                prev_events: vec![last.event_id.clone()],
                auth_events,
                depth: last.depth.saturating_add(1),
            },
        )
    }

    /// Whether the room's current state allows `pdu`.
    ///
    /// # Errors
    ///
    /// The authorisation failure, with the rule that broke.
    pub fn check(&self, pdu: &Pdu) -> Result<(), AuthFailure> {
        check_against(self.version, pdu, &self.state, &self.events)
    }

    /// Checks every event against the state before it, from the empty room.
    ///
    /// This does not trust the state the room tracked while it grew.
    ///
    /// # Errors
    ///
    /// The first event the rules refuse, with the reason.
    pub fn replay_check(&self) -> Result<(), AuthFailure> {
        let mut state = StateMap::new();
        for pdu in &self.events {
            check_against(self.version, pdu, &state, &self.events)?;
            if let Some((key, id)) = state_entry(pdu) {
                state.extend([(key, id)]);
            }
        }
        Ok(())
    }

    /// `sender` sends an event, which is added to the room.
    ///
    /// # Panics
    ///
    /// If the room's state does not allow the event; a test that wants an
    /// event the room refuses uses [`build`](Self::build) and [`check`](Self::check).
    pub fn send(
        &mut self,
        sender: &str,
        event_type: &str,
        state_key: Option<&str>,
        content: &Value,
    ) -> &Pdu {
        let pdu = self.build(sender, event_type, state_key, content);
        if let Err(failure) = self.check(&pdu) {
            panic!("the room refuses its own {event_type} event: {failure}");
        }
        self.append(pdu);
        self.events.last().expect("the event was just added")
    }

    /// `sender` says `body` in the room.
    ///
    /// # Panics
    ///
    /// As [`send`](Self::send): when `sender` may not speak.
    pub fn message(&mut self, sender: &str, body: &str) -> &Pdu {
        self.send(
            sender,
            "m.room.message",
            None,
            &json!({"msgtype": "m.text", "body": body}),
        )
    }

    /// `user` joins the room.
    ///
    /// # Panics
    ///
    /// As [`send`](Self::send): when the join rules refuse `user`.
    pub fn join(&mut self, user: &str) -> &Pdu {
        self.send(user, "m.room.member", Some(user), &membership("join"))
    }

    /// Every event as the JSON a federation request carries, oldest first.
    ///
    /// # Panics
    ///
    /// Never: a PDU is always JSON.
    #[must_use]
    pub fn pdus(&self) -> Vec<Value> {
        self.events
            .iter()
            .map(|pdu| serde_json::to_value(&pdu.json).expect("a PDU is JSON"))
            .collect()
    }
}

/// The content of a membership event.
fn membership(state: &str) -> Value {
    json!({"membership": state})
}
