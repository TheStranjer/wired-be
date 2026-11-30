//! The hand-off of a received PDU to whatever stores it.

use std::fmt;

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use crate::matrix::{
    room_version::{SupportedRoomVersion, event_id_for},
    signing::to_canonical_object,
};

/// What became of one PDU: its event ID and whether it was accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PduOutcome {
    /// The event ID, hashed per the room's version.
    pub event_id: String,
    /// `Ok` when the PDU was accepted, else the reason it was not.
    pub result: Result<(), String>,
}

/// Takes the PDUs of a transaction, one by one.
pub trait PduHandler: fmt::Debug + Send + Sync {
    /// Handles `pdu`, which `origin` sent.
    ///
    /// The event ID comes from hashing the PDU per its room's version, which
    /// only the handler knows, so it returns the ID with the result. `None`
    /// is for a PDU so malformed that it has no ID: it is left out of the
    /// answer, as Synapse does.
    fn handle_pdu<'a>(
        &'a self,
        origin: &'a str,
        pdu: &'a Value,
    ) -> BoxFuture<'a, Option<PduOutcome>>;
}

/// The handler until PDUs are persisted: accepts every PDU and stores nothing.
///
/// It cannot look up a room's version, so it hashes as the default room
/// version; the handler that replaces it names the right ID.
#[derive(Clone, Copy, Debug)]
pub struct AcceptingPduHandler;

impl PduHandler for AcceptingPduHandler {
    fn handle_pdu<'a>(
        &'a self,
        _origin: &'a str,
        pdu: &'a Value,
    ) -> BoxFuture<'a, Option<PduOutcome>> {
        let outcome = to_canonical_object(pdu)
            .ok()
            .and_then(|object| event_id_for(&object, SupportedRoomVersion::DEFAULT).ok())
            .map(|event_id| PduOutcome {
                event_id,
                result: Ok(()),
            });
        Box::pin(ready(outcome))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A PDU gets an ID and is accepted.
    #[tokio::test]
    async fn an_event_is_accepted_under_its_hash() {
        let pdu = json!({
            "type": "m.room.message",
            "room_id": "!r:a.test",
            "sender": "@a:a.test",
            "content": {"body": "hi"},
            "origin_server_ts": 1,
            "depth": 1,
            "prev_events": [],
            "auth_events": [],
        });
        let outcome = AcceptingPduHandler
            .handle_pdu("a.test", &pdu)
            .await
            .expect("an event has an ID");
        assert!(outcome.event_id.starts_with('$'), "a reference hash");
        assert_eq!(outcome.result, Ok(()), "accepted");
    }

    /// Something that is not an object has no ID.
    #[tokio::test]
    async fn a_non_object_has_no_id() {
        assert_eq!(
            AcceptingPduHandler.handle_pdu("a.test", &json!(7)).await,
            None,
            "left out"
        );
    }
}
