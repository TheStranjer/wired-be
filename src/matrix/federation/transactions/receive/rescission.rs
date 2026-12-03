//! The one PDU taken for a room this server is not in: a rescinded invite.
//!
//! A user of another server who invited a local user can withdraw the invite
//! by sending the invitee's `leave`. This server has no state of the room to
//! authorise it against, so, as Synapse does, it takes the PDU only when all
//! of these hold:
//!
//! - it is an `m.room.member` leave of a local user, sent by someone else;
//! - the user's membership of the room is `invite`;
//! - that invite is among the leave's `auth_events`;
//! - the leave and the invite have the same sender.
//!
//! A room admin could rescind an invite too, but there is no telling who is
//! one. The format and signatures are checked as for any PDU. The leave is
//! stored as an outlier, becomes the user's membership, the stored invite is
//! dropped and the user's waiting `/sync` is woken.
//!
//! Reference: Synapse `federation_event.py` (`on_receive_pdu`).

use serde_json::Value;

use super::{Ctx, Ended, Handled, ended, not_in_room, read, verified};
use crate::{
    matrix::{
        federation::leaves::{
            reject::{OutOfBandLeave, record_leave},
            remote::stub_room_version,
        },
        room_version::SupportedRoomVersion,
        state_handle::MatrixState,
        sync::notifier::Wakeup,
    },
    models::{matrix_invite_room_state, matrix_room_state},
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// What a PDU that could rescind an invite says.
#[derive(Debug, PartialEq, Eq)]
struct Leave<'v> {
    /// The local user who is made to leave.
    target: &'v str,
    /// Who sent the leave.
    sender: &'v str,
    /// The events the leave names as authorising it.
    auth_events: Vec<&'v str>,
}

/// `raw` as the leave of a user of the server `own` sent by someone else, if it is one.
fn parse<'v>(raw: &'v Value, own: &str) -> Option<Leave<'v>> {
    let text = |name: &str| raw.get(name).and_then(Value::as_str);
    let membership = raw.pointer("/content/membership").and_then(Value::as_str);
    if text("type") != Some(MEMBER) || membership != Some("leave") {
        return None;
    }
    let (target, sender) = (text("state_key")?, text("sender")?);
    let (_localpart, server) = target.split_once(':')?;
    if target == sender || server != own {
        return None;
    }
    let auth_events = raw
        .get("auth_events")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    Some(Leave {
        target,
        sender,
        auth_events,
    })
}

/// Whether `leave` rescinds the invite its target has to `room_id` now.
async fn rescinds(state: &AppState, room_id: &str, leave: &Leave<'_>) -> Result<bool, Ended> {
    let row = read(matrix_room_state::membership_of(&state.db, room_id, leave.target).await)?;
    Ok(row.is_some_and(|current| {
        current.membership == "invite"
            && current.sender == leave.sender
            && leave.auth_events.contains(&current.event_id.as_str())
    }))
}

/// The version of the room: the stored one, else the one the invite's stripped state names.
async fn version_of(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<SupportedRoomVersion, Ended> {
    if let Some(name) = read(matrix_room_state::room_version(&state.db, room_id).await)? {
        return SupportedRoomVersion::parse(&name)
            .map_err(|_unsupported| ended("rejected", "the room has an unsupported version"));
    }
    let invite = read(matrix_invite_room_state::get(&state.db, room_id, user_id).await)?;
    Ok(invite.map_or(SupportedRoomVersion::DEFAULT, |stub| {
        stub_room_version(&stub.invite_room_state)
    }))
}

/// The room version to take `raw` with when it rescinds an invite, else `None`.
pub(super) async fn candidate(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
    raw: &Value,
) -> Result<Option<SupportedRoomVersion>, Ended> {
    let Some(leave) = parse(raw, &matrix.signing_key.server_name) else {
        return Ok(None);
    };
    if !rescinds(state, room_id, &leave).await? {
        return Ok(None);
    }
    version_of(state, room_id, leave.target).await.map(Some)
}

/// Checks the format and signatures of the rescission `raw`, then records it.
///
/// The invite is looked at again, since this runs under the room's lock and
/// an earlier PDU may have ended it.
pub(super) async fn process(ctx: &Ctx<'_>, raw: &Value) -> Handled {
    let pdu = verified(ctx, raw).await?;
    let leave = parse(raw, &ctx.matrix.signing_key.server_name).ok_or_else(not_in_room)?;
    if !rescinds(ctx.state, ctx.room_id, &leave).await? {
        return Err(not_in_room());
    }
    let departure = OutOfBandLeave {
        room_id: ctx.room_id,
        user_id: leave.target,
        sender: leave.sender,
        pdu: &pdu,
    };
    read(record_leave(ctx.state, &departure).await)?;
    ctx.matrix.notifier.notify(Wakeup {
        users: vec![leave.target.to_owned()],
        rooms: Vec::new(),
    });
    Ok(ended("rescinded", ""))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A rescission of `@alice:x.test`'s invite by `@bob:remote.test`.
    fn rescission() -> Value {
        json!({
            "type": "m.room.member",
            "sender": "@bob:remote.test",
            "state_key": "@alice:x.test",
            "content": {"membership": "leave"},
            "auth_events": ["$create", "$invite"],
        })
    }

    /// A leave of a local user by someone else is read.
    #[test]
    fn a_leave_of_a_local_user_by_another_is_read() {
        assert_eq!(
            parse(&rescission(), "x.test"),
            Some(Leave {
                target: "@alice:x.test",
                sender: "@bob:remote.test",
                auth_events: vec!["$create", "$invite"],
            }),
            "read"
        );
    }

    /// Anything else cannot rescind an invite.
    #[test]
    fn other_events_are_not_rescissions() {
        let changed = |field: &str, value: Value| {
            let mut raw = rescission();
            raw[field] = value;
            raw
        };
        let others = [
            changed("type", json!("m.room.message")),
            changed("content", json!({"membership": "ban"})),
            changed("state_key", Value::Null),
            changed("state_key", json!("alice")),
            changed("state_key", json!("@carol:remote.test")),
            changed("sender", json!("@alice:x.test")),
            changed("sender", Value::Null),
            changed("auth_events", Value::Null),
        ];
        for raw in others {
            assert_eq!(parse(&raw, "x.test"), None, "not a rescission: {raw}");
        }
    }
}
