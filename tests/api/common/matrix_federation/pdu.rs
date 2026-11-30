//! The fields of a PDU a test chooses, and signing them as the fake server.

use ruma::CanonicalJsonValue;
use serde_json::{Value, json};
use wired_be::matrix::{
    events::builder::Pdu,
    room_version::{SupportedRoomVersion, event_id_for},
    signing::{hash_and_sign_event, to_canonical_object},
    signing_key::ServerSigningKey,
};

/// What a test decides about a PDU; the fake server adds the hashes, signature and ID.
#[derive(Clone, Debug)]
pub struct PduSpec<'a> {
    /// The room. `None` only for the create event of a v12 room, which has no `room_id`.
    pub room_id: Option<&'a str>,
    /// The sending user.
    pub sender: &'a str,
    /// The event type.
    pub event_type: &'a str,
    /// The state key; `None` for a non-state event.
    pub state_key: Option<&'a str>,
    /// The event content.
    pub content: Value,
    /// The `prev_events`.
    pub prev_events: Vec<String>,
    /// The `auth_events`.
    pub auth_events: Vec<String>,
    /// The `depth`.
    pub depth: i64,
}

/// Hashes and signs `spec` as `key`'s server, stamped `origin_server_ts`.
///
/// The PDU's event ID is its reference hash; for a v12 create event the room
/// ID comes from that hash too.
pub(super) fn sign_pdu(
    key: &ServerSigningKey,
    origin_server_ts: i64,
    version: SupportedRoomVersion,
    spec: &PduSpec<'_>,
) -> Pdu {
    let mut object = to_canonical_object(&json!({
        "auth_events": spec.auth_events,
        "content": spec.content,
        "depth": spec.depth,
        "origin_server_ts": origin_server_ts,
        "prev_events": spec.prev_events,
        "sender": spec.sender,
        "type": spec.event_type,
    }))
    .expect("the PDU fields are canonical JSON");
    for (field, value) in [("room_id", spec.room_id), ("state_key", spec.state_key)] {
        if let Some(text) = value {
            let _previous = object.insert(
                field.to_owned(),
                CanonicalJsonValue::String(text.to_owned()),
            );
        }
    }
    hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut object,
        &version.room_version_id(),
    )
    .expect("the fake server signs the PDU");
    let event_id = event_id_for(&object, version).expect("the PDU has a reference hash");
    let room_id = spec.room_id.map_or_else(
        || {
            version
                .room_id_for(&key.server_name, &object)
                .expect("a v12 create event names its room")
        },
        ToOwned::to_owned,
    );
    Pdu {
        event_id,
        room_id,
        version,
        depth: spec.depth,
        prev_events: spec.prev_events.clone(),
        auth_events: spec.auth_events.clone(),
        json: object,
    }
}
