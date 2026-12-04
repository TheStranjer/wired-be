//! The hand-off of a received PDU to whatever stores it.

use std::fmt;

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use crate::{
    matrix::{
        room_version::{SupportedRoomVersion, event_id_for},
        signing::to_canonical_object,
    },
    state::AppState,
};

/// What the sender is told of one PDU: its event ID and `{}` or an error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PduOutcome {
    /// The event ID, hashed per the room's version.
    pub event_id: String,
    /// `Err` with the reason when the PDU failed a check made before it is
    /// processed (server ACL, format, signatures), else `Ok`, as Synapse
    /// answers: what processing decides is logged, not told.
    pub result: Result<(), String>,
}

/// Takes the PDUs of a transaction, one by one.
pub trait PduHandler: fmt::Debug + Send + Sync {
    /// Handles `pdu`, which `origin` sent.
    ///
    /// The event ID comes from hashing the PDU per its room's version, which
    /// only the handler knows, so it returns the ID with the result. `None`
    /// is for a PDU left out of the answer, as Synapse does: one so malformed
    /// that it has no ID, or one of a room this server is not in or whose
    /// version it does not support. `state` is the application state, for
    /// the database and the federation client.
    fn handle_pdu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        pdu: &'a Value,
    ) -> BoxFuture<'a, Option<PduOutcome>>;
}

/// A handler that accepts every PDU and stores nothing.
///
/// It cannot look up a room's version, so it hashes as the default room
/// version. The real handler is
/// [`ReceivingPduHandler`](super::receive::ReceivingPduHandler).
#[derive(Clone, Copy, Debug)]
pub struct AcceptingPduHandler;

impl PduHandler for AcceptingPduHandler {
    fn handle_pdu<'a>(
        &'a self,
        _state: &'a AppState,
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
    use crate::config::Config;

    /// A PDU gets an ID and is accepted.
    #[tokio::test]
    async fn an_event_is_accepted_under_its_hash() {
        let state = AppState::lazy_for_tests(Config::for_tests());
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
            .handle_pdu(&state, "a.test", &pdu)
            .await
            .expect("an event has an ID");
        assert!(outcome.event_id.starts_with('$'), "a reference hash");
        assert_eq!(outcome.result, Ok(()), "accepted");
    }

    /// Something that is not an object has no ID.
    #[tokio::test]
    async fn a_non_object_has_no_id() {
        let state = AppState::lazy_for_tests(Config::for_tests());
        assert_eq!(
            AcceptingPduHandler
                .handle_pdu(&state, "a.test", &json!(7))
                .await,
            None,
            "left out"
        );
    }
}
