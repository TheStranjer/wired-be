//! `GET /v1/make_knock/{roomId}/{userId}`: a knock template for a user of the caller.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use ruma::{OwnedUserId, UserId};
use serde_json::{Value, json};

use crate::{
    matrix::{
        error::MatrixError,
        events::{
            builder::choose_prevs,
            clock::{EventClock as _, SystemEventClock},
        },
        federation::{
            acl,
            auth::FederationOrigin,
            joins::{
                check_room_id,
                make::{auth_error, check_template, current_state, offered_versions},
                resident_version,
            },
        },
        room_version::SupportedRoomVersion,
        state::{
            StateMap,
            authorize::{AuthTarget, auth_events_for},
        },
    },
    models::matrix_room_state,
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The `m.room.join_rules` event type.
const JOIN_RULES: &str = "m.room.join_rules";

/// The join rules that let a user knock.
const KNOCKABLE: [&str; 2] = ["knock", "knock_restricted"];

/// The message of the 403 answered to a server that asks for a user of another server.
const NOT_YOUR_USER_MESSAGE: &str = "The knock must be sent by the server of the user";

/// The message of the 403 answered for a room that takes no knocks.
const NOT_KNOCKABLE_MESSAGE: &str = "You don't have permission to knock";

/// The user `user_id` names, who must belong to the caller's server.
fn knocker(user_id: &str, origin: &str) -> Result<OwnedUserId, MatrixError> {
    let user = UserId::parse(user_id)
        .map_err(|_invalid| MatrixError::invalid_param("The user ID is not valid"))?;
    if user.server_name().as_str() == origin {
        Ok(user)
    } else {
        Err(MatrixError::forbidden(NOT_YOUR_USER_MESSAGE))
    }
}

/// Whether the content of a `m.room.join_rules` event lets users knock.
fn takes_knocks(content: &Value) -> bool {
    content
        .get("join_rule")
        .and_then(Value::as_str)
        .is_some_and(|rule| KNOCKABLE.contains(&rule))
}

/// Checks that the room's join rule is `knock` or `knock_restricted`.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when it is not.
async fn require_knockable(state: &AppState, room_id: &str) -> Result<(), MatrixError> {
    let rules = matrix_room_state::current_state_event(&state.db, room_id, JOIN_RULES, "").await?;
    if rules.is_some_and(|event| event.json.get("content").is_some_and(takes_knocks)) {
        Ok(())
    } else {
        Err(MatrixError::forbidden(NOT_KNOCKABLE_MESSAGE))
    }
}

/// The unsigned knock the user would send, built on the room's current state.
async fn template(
    state: &AppState,
    room_id: &str,
    user: &UserId,
    version: SupportedRoomVersion,
    current: &StateMap,
) -> Result<Value, MatrixError> {
    let content = json!({"membership": "knock"});
    let target = AuthTarget {
        event_type: MEMBER,
        sender: user,
        state_key: Some(user.as_str()),
        content: &content,
    };
    let auth_events: Vec<String> = auth_events_for(version, &target, current)
        .map_err(|failure| auth_error(&failure))?
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    let prevs = choose_prevs(&state.db, room_id).await?;
    Ok(json!({
        "auth_events": auth_events,
        "content": content,
        "depth": prevs.depth,
        "origin_server_ts": SystemEventClock.now_ms(),
        "prev_events": prevs.ids,
        "room_id": room_id,
        "sender": user.as_str(),
        "state_key": user.as_str(),
        "type": MEMBER,
    }))
}

/// `GET /v1/make_knock/{roomId}/{userId}`: the template of a knock of `userId`.
///
/// The user must belong to the calling server, and the room version must be
/// among the `ver` ones the caller supports. A room that takes no knocks, and
/// a user the auth rules keep from knocking (banned, joined or invited
/// already), are 403 `M_FORBIDDEN`. Nothing is stored.
pub(super) async fn make_knock(
    State(state): State<AppState>,
    Path((room_id, user_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    check_room_id(&room_id)?;
    acl::require(&state, &room_id, origin.as_str()).await?;
    let user = knocker(&user_id, origin.as_str())?;
    let version = resident_version(&state, &room_id).await?;
    if !offered_versions(query.as_deref())
        .iter()
        .any(|offered| offered == version.as_str())
    {
        return Err(MatrixError::incompatible_room_version(
            "Your homeserver does not support the features required to knock on this room",
            version.as_str(),
        ));
    }
    require_knockable(&state, &room_id).await?;
    let current = current_state(&state.db, &room_id).await?;
    let event = template(&state, &room_id, &user, version, &current).await?;
    check_template(&state, version, &event, &current).await?;
    Ok(Json(json!({
        "event": event,
        "room_version": version.as_str(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a user of the caller's server may knock.
    #[test]
    fn the_knocker_must_be_of_the_origin() {
        let own = knocker("@bob:remote.test", "remote.test").expect("their own user");
        assert_eq!(own.as_str(), "@bob:remote.test", "the user is returned");
        let other = knocker("@bob:other.test", "remote.test").expect_err("another server's user");
        assert_eq!(other.errcode, "M_FORBIDDEN", "refused");
        let invalid = knocker("bob", "remote.test").expect_err("not a user ID");
        assert_eq!(invalid.errcode, "M_INVALID_PARAM", "malformed");
    }

    /// Only the `knock` and `knock_restricted` rules take knocks.
    #[test]
    fn only_knock_rules_take_knocks() {
        for (rule, expected) in [
            ("knock", true),
            ("knock_restricted", true),
            ("public", false),
            ("invite", false),
            ("restricted", false),
            ("private", false),
        ] {
            assert_eq!(
                takes_knocks(&json!({"join_rule": rule})),
                expected,
                "{rule}"
            );
        }
        assert!(!takes_knocks(&json!({})), "no rule");
        assert!(!takes_knocks(&json!({"join_rule": 1})), "not a string");
    }
}
