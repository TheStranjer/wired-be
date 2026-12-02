//! `m.room.member` set through the state endpoint.
//!
//! The `membership` of the body picks the same code as the dedicated
//! membership endpoints: `invite` invites, `ban` bans, `leave` of the caller
//! leaves and `leave` of anyone else kicks (or unbans, for a banned target),
//! `join` of the caller joins a room this server is in, and `knock` of the
//! caller knocks on one. Joining or knocking for someone else is 403. The other keys of the body go into the event's
//! content, as the membership endpoints do.

use ruma::OwnedUserId;
use serde_json::{Map, Value};

use super::Slot;
use crate::{
    matrix::{
        auth::MatrixUser,
        client::membership::{self, Change, JoinBody},
        error::MatrixError,
        events::clock::EventClock,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The message of the 403 for a join of someone else.
const JOIN_FOR_OTHER_MESSAGE: &str = "You cannot join on behalf of another user";

/// The `membership` of a member event's `content`, which must be a known value.
fn membership_in(content: &Map<String, Value>) -> Result<&str, MatrixError> {
    match content.get("membership").and_then(Value::as_str) {
        Some(value @ ("invite" | "ban" | "leave" | "join" | "knock")) => Ok(value),
        Some(_) => Err(MatrixError::bad_json("`membership` is not a valid value")),
        None => Err(MatrixError::bad_json("`membership` must be a string")),
    }
}

/// The keys of a member event's `content` other than `membership` and `reason`.
fn extra_keys(content: &Map<String, Value>) -> Map<String, Value> {
    content
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "membership" | "reason"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Changes the membership of the slot's user as the caller, and returns the new event's ID.
///
/// `clock` stamps the event this server builds; one that ends a remote invite
/// or knock goes through the other server and keeps its own time.
///
/// # Errors
///
/// 400 `M_BAD_JSON` for a `membership` that is missing or unknown, 400
/// `M_INVALID_PARAM` for a state key that is no user ID, 403 `M_FORBIDDEN`
/// for a change the membership endpoints or the auth rules refuse.
pub(super) async fn change_membership(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    slot: &Slot<'_>,
    content: &Map<String, Value>,
) -> Result<String, MatrixError> {
    let kind = membership_in(content)?;
    let reason = membership::reason_of(content)?;
    let target = OwnedUserId::try_from(slot.state_key).map_err(|_malformed| {
        MatrixError::invalid_param("The state key is not a valid Matrix user ID")
    })?;
    let change = Change {
        room_id: slot.room_id,
        sender: caller.user_id.as_str(),
        target: target.as_str(),
        reason: reason.as_deref(),
    };
    let own = change.sender == change.target;
    let extra = extra_keys(content);
    match kind {
        "invite" => membership::invite_with(state, clock, &change, &target, extra).await?,
        "ban" => membership::ban(state, clock, &change, extra).await?,
        "leave" if own => membership::leave_room(state, clock, caller, &change, extra).await?,
        "leave" => membership::remove(state, clock, &change, extra).await?,
        "join" if own => {
            let body = JoinBody::from_content(content)?;
            membership::join_here(state, clock, caller, slot.room_id, body).await?;
        }
        "join" => return Err(MatrixError::forbidden(JOIN_FOR_OTHER_MESSAGE)),
        _ => membership::knock_here(state, clock, caller, &change, extra).await?,
    }
    matrix_room_state::current_state_event(&state.db, slot.room_id, slot.kind, slot.state_key)
        .await?
        .map(|event| event.event_id)
        .ok_or_else(|| MatrixError::unknown("The member event was not stored"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `value` as a JSON object.
    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn the_membership_must_be_a_known_string() {
        for good in ["invite", "ban", "leave", "join", "knock"] {
            let content = object(&json!({ "membership": good }));
            assert_eq!(membership_in(&content).ok(), Some(good), "{good}");
        }
        for bad in [
            json!({}),
            json!({"membership": 1}),
            json!({"membership": "banana"}),
            json!({"membership": null}),
        ] {
            let error = membership_in(&object(&bad)).expect_err("refused");
            assert_eq!(error.status.as_u16(), 400, "{bad}");
            assert_eq!(error.errcode, "M_BAD_JSON", "{bad}");
        }
    }

    #[test]
    fn the_extra_keys_leave_out_membership_and_reason() {
        let content = object(&json!({
            "membership": "ban",
            "reason": "spam",
            "foo": "bar",
            "displayname": "X",
        }));
        assert_eq!(
            Value::Object(extra_keys(&content)),
            json!({"foo": "bar", "displayname": "X"}),
        );
    }
}
