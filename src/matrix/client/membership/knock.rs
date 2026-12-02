//! `POST /v3/knock/{roomIdOrAlias}`: asking to join a room that takes knocks.
//!
//! The body may be empty; its `reason`, if any, goes into the event. The
//! answer is `{room_id}`.
//!
//! A room this server is in gets a knock event built and persisted for the
//! caller, with the caller's display name and avatar in its content; the auth
//! rules decide it, so a room whose join rule is not `knock` or
//! `knock_restricted`, and a caller who is banned, invited or joined already,
//! are refused with 403 `M_FORBIDDEN`.
//!
//! A room this server is not in is knocked on through the servers that have
//! it, by [`knock_remote`]: the servers of the `via` and `server_name` query
//! parameters, then the alias's, then the one the room ID names. The knock is
//! kept as an outlier with the stripped state the resident server answered
//! with.
//!
//! The knock is the caller's membership `knock` and shows in `rooms.knock` of
//! their `/sync`. Rescinding it is `POST /v3/rooms/{roomId}/leave`, accepting
//! it an invite and denying it a kick.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use serde_json::{Map, Value, json};

use super::{
    Change,
    join::{Destination, destination},
    reason_of, send_membership,
};
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::profile::{LocalProfile, local_profile},
        error::MatrixError,
        events::clock::{EventClock, SystemEventClock},
        federation::knocks::remote::{KnockRequest, knock_remote},
        json::MatrixJsonOrEmpty,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The message of the 403 for a knock on a room this server is not in, through the state endpoint.
const NOT_IN_ROOM_MESSAGE: &str = "This server is not in the room";
/// The message of the 403 for a knock sent on behalf of another user.
const KNOCK_FOR_OTHER_MESSAGE: &str = "You cannot knock on behalf of another user";

/// The content keys of a knock that the client cannot set.
const SERVER_DECIDED_KEYS: [&str; 2] = ["membership", "join_authorised_via_users_server"];

/// The fields of the caller's knock event content.
///
/// Starts from the `extra` keys, without the ones the server decides. The
/// `displayname` and `avatar_url` of the profile fill in only where `extra`
/// set none, and `membership` is always `knock`.
fn knock_fields(
    profile: LocalProfile,
    reason: Option<String>,
    extra: Map<String, Value>,
) -> Map<String, Value> {
    let mut content = extra;
    for key in SERVER_DECIDED_KEYS {
        let _removed = content.remove(key);
    }
    let _membership = content.insert("membership".to_owned(), Value::from("knock"));
    if !content.contains_key("displayname") {
        content.extend([("displayname".to_owned(), Value::from(profile.displayname))]);
    }
    if let Some(avatar) = profile.avatar_url
        && !content.contains_key("avatar_url")
    {
        content.extend([("avatar_url".to_owned(), Value::from(avatar))]);
    }
    if let Some(reason) = reason {
        content.extend([("reason".to_owned(), Value::from(reason))]);
    }
    content
}

/// Whether a local user is joined to the room, so this server holds it.
async fn server_is_in(state: &AppState, room_id: &str) -> Result<bool, MatrixError> {
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    Ok(servers
        .iter()
        .any(|server| *server == state.config.matrix.server_name))
}

/// Sends the caller's knock event for a room this server is in.
async fn knock_in_room(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    room_id: &str,
    content: Map<String, Value>,
) -> Result<(), MatrixError> {
    send_membership(
        state,
        clock,
        room_id,
        caller.user_id.as_str(),
        &Value::Object(content),
    )
    .await
}

/// `POST /v3/knock/{roomIdOrAlias}`: `{room_id}` once the caller's knock is stored.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room's rules refuse the knock or a server of
/// another room refused it, 404 `M_NOT_FOUND` when no server could take it,
/// 400 `M_UNSUPPORTED_ROOM_VERSION` for a room of a version this server does
/// not run.
pub(super) async fn knock(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
    MatrixJsonOrEmpty(body): MatrixJsonOrEmpty<Map<String, Value>>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let reason = reason_of(&body)?;
    let Destination {
        room_id,
        via,
        alias_server,
    } = destination(&state, &target, query.as_deref()).await?;
    let user_id = caller.user_id.as_str();
    let profile = local_profile(&state, user_id).await?;
    let content = knock_fields(profile, reason, Map::new());
    if server_is_in(&state, &room_id).await? {
        knock_in_room(&state, &SystemEventClock, &caller, &room_id, content).await?;
        return Ok(Json(json!({ "room_id": room_id })));
    }
    let request = KnockRequest {
        user_id: user_id.to_owned(),
        room_id,
        via,
        alias_server,
        content,
    };
    let knocked = knock_remote(&state, request).await?;
    Ok(Json(json!({ "room_id": knocked })))
}

/// Knocks the caller on `change.room_id`, a room this server is in, for the state endpoint.
///
/// The `extra` fields go into the event content. A room this server is not in
/// is not knocked on here.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the knock is for another user, this server is not in
/// the room, or the room's rules refuse the knock.
pub(in crate::matrix::client) async fn knock_here(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    if change.sender != change.target {
        return Err(MatrixError::forbidden(KNOCK_FOR_OTHER_MESSAGE));
    }
    if !server_is_in(state, change.room_id).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    let profile = local_profile(state, change.target).await?;
    let reason = change.reason.map(str::to_owned);
    let content = knock_fields(profile, reason, extra);
    knock_in_room(state, clock, caller, change.room_id, content).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile of Alice, with an avatar.
    fn alice() -> LocalProfile {
        LocalProfile {
            displayname: "Alice".to_owned(),
            avatar_url: Some("mxc://a.test/x".to_owned()),
        }
    }

    #[test]
    fn the_knock_content_carries_the_profile_and_reason() {
        let content = knock_fields(alice(), Some("let me in".to_owned()), Map::new());
        assert_eq!(
            Value::Object(content),
            json!({
                "membership": "knock",
                "displayname": "Alice",
                "avatar_url": "mxc://a.test/x",
                "reason": "let me in",
            }),
            "everything set"
        );
        let bare = knock_fields(
            LocalProfile {
                displayname: "Bob".to_owned(),
                avatar_url: None,
            },
            None,
            Map::new(),
        );
        assert_eq!(
            Value::Object(bare),
            json!({"membership": "knock", "displayname": "Bob"}),
            "no avatar, no reason"
        );
    }

    #[test]
    fn body_keys_reach_the_content_but_not_the_ones_the_server_decides() {
        let extra = json!({
            "foo": "bar",
            "membership": "join",
            "join_authorised_via_users_server": "@x:y.test",
            "displayname": "Custom",
        });
        let content = knock_fields(
            alice(),
            None,
            extra.as_object().cloned().unwrap_or_default(),
        );
        assert_eq!(
            Value::Object(content),
            json!({
                "foo": "bar",
                "membership": "knock",
                "displayname": "Custom",
                "avatar_url": "mxc://a.test/x",
            }),
            "foo kept, membership forced, the extra displayname wins, the avatar fills in"
        );
    }
}
