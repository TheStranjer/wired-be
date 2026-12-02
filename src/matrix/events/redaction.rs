//! Who may redact what: the room-version and power-level rules of redactions.
//!
//! A redaction is an `m.room.redaction` event naming its target: in the
//! top-level `redacts` field in room version 10, in `content.redacts` from
//! version 11 on ([`target_of`]). From room version 3 on its authorisation is
//! the ordinary event rules (ruma's `special_case_room_redaction` is only set
//! for versions 1 and 2), so the room's `redact` power level is checked when
//! the redaction is *applied*: a redaction takes effect when the sender is on
//! the same server as the target's sender, or has at least the room's
//! `redact` level ([`can_redact_others`]). A client's request is stricter, as
//! in Synapse: without that level a user may redact only their own events.
//! Nobody may redact the room's create event ([`is_protected`]).
//! Shape follows Synapse's `check_redaction` and `handle_new_client_event`.

use ruma::OwnedEventId;
use serde_json::Value;
use sqlx::PgExecutor;

use crate::{
    error::AppResult,
    matrix::{push::evaluate::power::Power, room_version::SupportedRoomVersion},
    models::matrix_room_state,
};

/// The `m.room.redaction` event type.
pub const REDACTION: &str = "m.room.redaction";
/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The `m.room.power_levels` event type.
pub const POWER_LEVELS: &str = "m.room.power_levels";
/// The `redact` level of a room whose power levels do not set one.
const DEFAULT_REDACT_LEVEL: i64 = 50;

/// The ID of the event the redaction `pdu` of a room of version `version` names.
///
/// Versions 3 to 10 read the top-level `redacts`, later versions `content.redacts`.
/// `None` when it is absent or not an event ID.
#[must_use]
pub fn target_of(version: SupportedRoomVersion, pdu: &Value) -> Option<&str> {
    let named = if version.redacts_at_top_level() {
        pdu.get("redacts")
    } else {
        pdu.get("content")
            .and_then(|content| content.get("redacts"))
    };
    named
        .and_then(Value::as_str)
        .filter(|id| OwnedEventId::try_from(*id).is_ok())
}

/// Whether an event of type `kind` can never be redacted: the create event.
#[must_use]
pub fn is_protected(kind: &str) -> bool {
    kind == CREATE
}

/// Whether two user IDs are on the same server.
#[must_use]
pub fn same_server(first: &str, second: &str) -> bool {
    match (first.split_once(':'), second.split_once(':')) {
        (Some((_, one)), Some((_, other))) => one == other,
        _ => false,
    }
}

/// A power level written as a number or as a numeric string.
fn level_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// The level needed to redact other users' events, from the power-levels `content`.
#[must_use]
pub fn redact_level(levels: Option<&Value>) -> i64 {
    levels
        .and_then(|content| content.get("redact"))
        .and_then(level_of)
        .unwrap_or(DEFAULT_REDACT_LEVEL)
}

/// Whether `sender` has the power to redact events of other users in `room_id`.
///
/// `levels` is the content of the `m.room.power_levels` event to judge by
/// (`None` for a room without one: only the creator has power). The room's
/// create event, read from its current state, decides who the creators are:
/// in version 12 they have unlimited power.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn can_redact_others<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    sender: &str,
    levels: Option<&Value>,
) -> AppResult<bool> {
    let create = matrix_room_state::current_state_event(executor, room_id, CREATE, "").await?;
    let created = create.as_ref().and_then(|event| {
        event
            .json
            .get("content")
            .map(|content| (event.sender.as_str(), content))
    });
    let power = Power::from_state(sender, created, levels);
    Ok(power.sender_level >= redact_level(levels))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A syntactically valid event ID.
    const TARGET: &str = "$abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

    #[test]
    fn versions_three_to_ten_read_the_top_level_redacts() {
        let pdu = json!({"redacts": TARGET, "content": {"redacts": "$other"}});
        let in_content = json!({"content": {"redacts": TARGET}});
        for version in SupportedRoomVersion::ALL
            .into_iter()
            .filter(|version| version.has_creator_field())
        {
            assert_eq!(target_of(version, &pdu), Some(TARGET), "{version:?}");
            assert_eq!(
                target_of(version, &in_content),
                None,
                "{version:?} ignores content.redacts"
            );
        }
    }

    #[test]
    fn a_v3_redaction_may_name_a_standard_base64_target() {
        let pdu = json!({"redacts": "$ab+/cd+/ef"});
        assert_eq!(
            target_of(SupportedRoomVersion::V3, &pdu),
            Some("$ab+/cd+/ef"),
            "`+` and `/` are fine"
        );
    }

    #[test]
    fn later_versions_read_content_redacts() {
        let pdu = json!({"redacts": "$other", "content": {"redacts": TARGET}});
        for version in [SupportedRoomVersion::V11, SupportedRoomVersion::V12] {
            assert_eq!(target_of(version, &pdu), Some(TARGET), "{version:?}");
        }
        let top_level = json!({"redacts": TARGET, "content": {}});
        assert_eq!(
            target_of(SupportedRoomVersion::V11, &top_level),
            None,
            "v11 ignores the top-level redacts"
        );
    }

    #[test]
    fn a_target_that_is_no_event_id_is_none() {
        for bad in [json!("nope"), json!(4), json!(null)] {
            let pdu = json!({"content": {"redacts": bad}});
            assert_eq!(target_of(SupportedRoomVersion::V11, &pdu), None, "{bad}");
        }
        assert_eq!(target_of(SupportedRoomVersion::V11, &json!({})), None);
    }

    #[test]
    fn only_the_create_event_is_protected() {
        assert!(is_protected("m.room.create"));
        assert!(!is_protected("m.room.message"));
        assert!(!is_protected("m.room.power_levels"));
    }

    #[test]
    fn servers_are_compared_by_user_id_host() {
        assert!(same_server("@a:x.test", "@b:x.test"), "same host");
        assert!(!same_server("@a:x.test", "@b:y.test"), "other host");
        assert!(!same_server("a", "@b:y.test"), "no host");
    }

    #[test]
    fn redact_level_is_read_or_fifty() {
        assert_eq!(redact_level(None), 50, "no power levels");
        assert_eq!(redact_level(Some(&json!({}))), 50, "not set");
        assert_eq!(redact_level(Some(&json!({"redact": 10}))), 10, "number");
        assert_eq!(redact_level(Some(&json!({"redact": "75"}))), 75, "string");
        assert_eq!(redact_level(Some(&json!({"redact": "x"}))), 50, "junk");
    }
}
