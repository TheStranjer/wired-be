//! Auth events selection: which current-state events authorise a new event.
//!
//! Follows the federation spec's "Auth events selection": the create event
//! (not in room version 12, where the room ID implies it), the power levels,
//! the sender's membership and, for a membership event, the target's
//! membership, the join rules, a third-party invite and the member that
//! authorised a restricted join.
//!
//! NOTE: `auth_events_for` in `src/matrix/state/authorize.rs` is meant to be
//! the shared implementation. It had not landed when this was written, so the
//! selection lives here; switch the builder to that function when it exists.

use serde_json::Value;
use sqlx::PgPool;

use crate::{
    error::AppResult, matrix::room_version::SupportedRoomVersion, models::matrix_room_state,
};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The `m.room.power_levels` event type.
const POWER_LEVELS: &str = "m.room.power_levels";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The `m.room.join_rules` event type.
const JOIN_RULES: &str = "m.room.join_rules";
/// The `m.room.third_party_invite` event type.
const THIRD_PARTY_INVITE: &str = "m.room.third_party_invite";

/// The event whose auth events are being chosen.
#[derive(Clone, Copy, Debug)]
pub struct AuthSelection<'a> {
    /// The room version, which decides whether the create event is selected.
    pub version: SupportedRoomVersion,
    /// The event's type.
    pub event_type: &'a str,
    /// The event's state key; `None` for a non-state event.
    pub state_key: Option<&'a str>,
    /// The user ID that sends the event.
    pub sender: &'a str,
    /// The event's content.
    pub content: &'a Value,
}

/// The string at `path` below `value`, if every step exists.
fn str_at<'v>(value: &'v Value, path: &[&str]) -> Option<&'v str> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
        .and_then(Value::as_str)
}

/// The `(type, state key)` slots of the current state that authorise `selection`.
///
/// In the order the spec lists them, without repeats.
#[must_use]
pub fn auth_state_keys(selection: &AuthSelection<'_>) -> Vec<(String, String)> {
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut add = |kind: &str, state_key: &str| {
        let slot = (kind.to_owned(), state_key.to_owned());
        if !keys.contains(&slot) {
            keys.push(slot);
        }
    };
    if !selection.version.creates_room_id_from_hash() {
        add(CREATE, "");
    }
    add(POWER_LEVELS, "");
    add(MEMBER, selection.sender);
    if selection.event_type == MEMBER {
        if let Some(target) = selection.state_key {
            add(MEMBER, target);
        }
        let membership = str_at(selection.content, &["membership"]);
        if matches!(membership, Some("join" | "invite" | "knock")) {
            add(JOIN_RULES, "");
        }
        if membership == Some("invite")
            && let Some(token) = str_at(
                selection.content,
                &["third_party_invite", "signed", "token"],
            )
        {
            add(THIRD_PARTY_INVITE, token);
        }
        if membership == Some("join")
            && let Some(user) = str_at(selection.content, &["join_authorised_via_users_server"])
        {
            add(MEMBER, user);
        }
    }
    keys
}

/// The IDs of the room's current state events that authorise `selection`.
///
/// A slot with no event is skipped. The order is [`auth_state_keys`]'s.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn select_auth_events(
    pool: &PgPool,
    room_id: &str,
    selection: &AuthSelection<'_>,
) -> AppResult<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    for (kind, state_key) in auth_state_keys(selection) {
        if let Some(event) =
            matrix_room_state::current_state_event(pool, room_id, &kind, &state_key).await?
        {
            ids.push(event.event_id);
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The slots as `(type, key)` string pairs, for comparing.
    fn pairs(keys: &[(String, String)]) -> Vec<(&str, &str)> {
        keys.iter()
            .map(|(kind, key)| (kind.as_str(), key.as_str()))
            .collect()
    }

    /// A message selects the create, power levels and the sender's membership.
    #[test]
    fn a_message_selects_create_power_levels_and_sender() {
        let content = json!({"body": "hi"});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V11,
            event_type: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            content: &content,
        });
        assert_eq!(
            pairs(&keys),
            [
                ("m.room.create", ""),
                ("m.room.power_levels", ""),
                ("m.room.member", "@alice:example.test"),
            ],
            "the three always-selected slots"
        );
    }

    /// Room version 12 leaves the create event out.
    #[test]
    fn v12_leaves_the_create_event_out() {
        let content = json!({"body": "hi"});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V12,
            event_type: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            content: &content,
        });
        assert_eq!(
            pairs(&keys),
            [
                ("m.room.power_levels", ""),
                ("m.room.member", "@alice:example.test"),
            ],
            "no create event in v12"
        );
    }

    /// A join selects the target's membership (once, when it is the sender) and the join rules.
    #[test]
    fn a_join_selects_join_rules_and_the_target() {
        let content = json!({"membership": "join"});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V10,
            event_type: "m.room.member",
            state_key: Some("@bob:example.test"),
            sender: "@bob:example.test",
            content: &content,
        });
        assert_eq!(
            pairs(&keys),
            [
                ("m.room.create", ""),
                ("m.room.power_levels", ""),
                ("m.room.member", "@bob:example.test"),
                ("m.room.join_rules", ""),
            ],
            "sender and target are one slot"
        );
    }

    /// A restricted join also selects the member that authorised it.
    #[test]
    fn a_restricted_join_selects_the_authorising_member() {
        let content = json!({"membership": "join", "join_authorised_via_users_server": "@carol:example.test"});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V11,
            event_type: "m.room.member",
            state_key: Some("@bob:example.test"),
            sender: "@bob:example.test",
            content: &content,
        });
        assert_eq!(
            pairs(&keys).last(),
            Some(&("m.room.member", "@carol:example.test")),
            "the authorising user's member event comes last"
        );
    }

    /// An invite selects the target, the join rules and a third-party invite by token.
    #[test]
    fn an_invite_selects_target_rules_and_third_party_invite() {
        let content = json!({
            "membership": "invite",
            "third_party_invite": {"signed": {"token": "abc"}},
        });
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V11,
            event_type: "m.room.member",
            state_key: Some("@bob:example.test"),
            sender: "@alice:example.test",
            content: &content,
        });
        assert_eq!(
            pairs(&keys),
            [
                ("m.room.create", ""),
                ("m.room.power_levels", ""),
                ("m.room.member", "@alice:example.test"),
                ("m.room.member", "@bob:example.test"),
                ("m.room.join_rules", ""),
                ("m.room.third_party_invite", "abc"),
            ],
            "every slot an invite with a third-party invite needs"
        );
    }

    /// A leave selects the target's membership but not the join rules.
    #[test]
    fn a_leave_does_not_select_join_rules() {
        let content = json!({"membership": "leave"});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V11,
            event_type: "m.room.member",
            state_key: Some("@bob:example.test"),
            sender: "@alice:example.test",
            content: &content,
        });
        assert!(
            !pairs(&keys).contains(&("m.room.join_rules", "")),
            "a kick does not need the join rules"
        );
        assert!(
            pairs(&keys).contains(&("m.room.member", "@bob:example.test")),
            "the target's membership is selected"
        );
    }

    /// A member event with no membership selects no join rules.
    #[test]
    fn a_member_event_without_membership_selects_only_the_basics() {
        let content = json!({});
        let keys = auth_state_keys(&AuthSelection {
            version: SupportedRoomVersion::V11,
            event_type: "m.room.member",
            state_key: Some("@bob:example.test"),
            sender: "@bob:example.test",
            content: &content,
        });
        assert_eq!(keys.len(), 3, "create, power levels and the one member");
    }
}
