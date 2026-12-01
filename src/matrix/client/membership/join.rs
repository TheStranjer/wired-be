//! `POST /v3/rooms/{roomId}/join` and `POST /v3/join/{roomIdOrAlias}`.
//!
//! A room this server is in gets a join event built and persisted for the
//! caller, with the caller's current display name and avatar in its content;
//! the auth rules (join rules, bans, invites) decide it and a refusal is 403
//! `M_FORBIDDEN` with the reason. A caller who is joined already gets the
//! room ID back without a new event, unless their profile changed, in which
//! case a new join event carries the new profile.
//!
//! A room whose join rule is `restricted` or `knock_restricted` lets in a
//! caller who is joined to one of the rooms its `allow` list names; the join
//! event then names, as `join_authorised_via_users_server`, a local member
//! with the power to invite. A caller who is invited joins without the field.
//! A caller in none of the allowed rooms, or a room where no local member can
//! authorise, gets 403 `M_FORBIDDEN`. Allowed rooms this server is not in
//! count as rooms the caller is not in, so they answer 403 as well; joining
//! through them needs federation.
//!
//! A room this server is not in goes to [`join_remote`], which answers 404
//! `M_NOT_FOUND` until joining over federation exists. An alias goes to
//! [`resolve_alias`], which answers 404 until an alias module exists. The
//! `via` and `server_name` query parameters name the servers to try; both are
//! read, and only the remote join hook uses them.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::debug;
use url::form_urlencoded;

use super::send_membership;
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::profile::{LocalProfile, local_profile},
        error::MatrixError,
        events::builder::room_version_of,
        federation::joins::restricted::{Joining, Voucher, voucher},
        json::MatrixJson,
    },
    models::matrix_room_state::{self, MatrixMembership},
    state::AppState,
};

/// The message of the 403 for a restricted room where no local user can authorise a join.
const NO_AUTHORISER_MESSAGE: &str = "no local user can authorise this join";

/// The body of the join endpoints.
#[derive(Debug, Default, Deserialize)]
pub(super) struct JoinBody {
    /// Why the user joins, copied into the event.
    reason: Option<String>,
}

/// `POST /v3/rooms/{roomId}/join`: `{room_id}` once the caller is in the room.
pub(super) async fn join_by_room_id(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    RawQuery(query): RawQuery,
    MatrixJson(body): MatrixJson<JoinBody>,
) -> Result<Json<Value>, MatrixError> {
    join(&state, &caller, &room_id, query.as_deref(), body).await
}

/// `POST /v3/join/{roomIdOrAlias}`: `{room_id}` once the caller is in the room.
pub(super) async fn join_by_id_or_alias(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
    MatrixJson(body): MatrixJson<JoinBody>,
) -> Result<Json<Value>, MatrixError> {
    join(&state, &caller, &target, query.as_deref(), body).await
}

/// The servers the `via` and `server_name` query parameters name, in order.
fn via_servers(query: Option<&str>) -> Vec<String> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(name, _)| name == "via" || name == "server_name")
        .map(|(_, server)| server.into_owned())
        .collect()
}

/// Resolves `alias` to a room ID.
///
/// There is no alias module yet, so every alias is unknown.
///
/// # Errors
///
/// 404 `M_NOT_FOUND`, always.
fn resolve_alias(alias: &str) -> Result<String, MatrixError> {
    Err(MatrixError::not_found(&format!(
        "Room alias {alias} not found"
    )))
}

/// Joins a room this server is not in, by asking the servers in `via`.
///
/// Joining over federation is not implemented yet, so no room is found.
///
/// # Errors
///
/// 404 `M_NOT_FOUND`, always.
fn join_remote(room_id: &str, via: &[String]) -> Result<String, MatrixError> {
    debug!(room_id, ?via, "remote joins are not implemented");
    Err(MatrixError::not_found(&format!(
        "Room {room_id} not found on this server"
    )))
}

/// Whether the room is one this server is in, so a join can be sent here.
///
/// True when a local user is joined, or when the caller holds an invite to a
/// room this server has a record of.
async fn server_is_in(
    state: &AppState,
    room_id: &str,
    existing: Option<&MatrixMembership>,
) -> Result<bool, MatrixError> {
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    if servers
        .iter()
        .any(|server| *server == state.config.matrix.server_name)
    {
        return Ok(true);
    }
    let invited = existing.is_some_and(|row| row.membership == "invite");
    Ok(invited
        && matrix_room_state::room_version(&state.db, room_id)
            .await?
            .is_some())
}

/// Whether the caller's joined membership already carries `profile`.
fn profile_unchanged(row: &MatrixMembership, profile: &LocalProfile) -> bool {
    row.membership == "join"
        && row.display_name.as_deref() == Some(profile.displayname.as_str())
        && row.avatar_url == profile.avatar_url
}

/// The content of the caller's join event.
fn join_content(profile: LocalProfile, reason: Option<String>) -> Value {
    let mut content = Map::new();
    content.extend([
        ("membership".to_owned(), Value::from("join")),
        ("displayname".to_owned(), Value::from(profile.displayname)),
    ]);
    if let Some(avatar) = profile.avatar_url {
        content.extend([("avatar_url".to_owned(), Value::from(avatar))]);
    }
    if let Some(reason) = reason {
        content.extend([("reason".to_owned(), Value::from(reason))]);
    }
    Value::Object(content)
}

/// Joins the caller to `target`, a room ID or an alias.
async fn join(
    state: &AppState,
    caller: &MatrixUser,
    target: &str,
    query: Option<&str>,
    body: JoinBody,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(caller)?;
    let via = via_servers(query);
    let room_id = if target.starts_with('#') {
        resolve_alias(target)?
    } else if target.starts_with('!') {
        target.to_owned()
    } else {
        return Err(MatrixError::invalid_param(
            "Expected a room ID or a room alias",
        ));
    };
    let user_id = caller.user_id.as_str();
    let existing = matrix_room_state::membership_of(&state.db, &room_id, user_id).await?;
    if !server_is_in(state, &room_id, existing.as_ref()).await? {
        let remote = join_remote(&room_id, &via)?;
        return Ok(Json(json!({ "room_id": remote })));
    }
    let profile = local_profile(state, user_id).await?;
    if existing
        .as_ref()
        .is_some_and(|row| profile_unchanged(row, &profile))
    {
        return Ok(Json(json!({ "room_id": room_id })));
    }
    let authoriser = authoriser_for(state, &room_id, caller, existing.as_ref()).await?;
    let content = with_authoriser(join_content(profile, body.reason), authoriser);
    send_membership(state, &room_id, user_id, &content).await?;
    Ok(Json(json!({ "room_id": room_id })))
}

/// The local user who vouches for the caller's join of a restricted room, if one is needed.
///
/// A caller who is invited or banned gets none: the invite carries the join,
/// and the auth rules refuse a ban.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room is restricted and the caller is in none of
/// the rooms it allows, or when no local user can authorise the join.
async fn authoriser_for(
    state: &AppState,
    room_id: &str,
    caller: &MatrixUser,
    existing: Option<&MatrixMembership>,
) -> Result<Option<String>, MatrixError> {
    let membership = existing.map(|row| row.membership.as_str());
    if membership == Some("ban") {
        return Ok(None);
    }
    let version = room_version_of(&state.db, room_id).await?;
    let joining = Joining {
        room_id,
        user: &caller.user_id,
        version,
        membership,
    };
    match voucher(state, &joining).await? {
        Voucher::NotNeeded => Ok(None),
        Voucher::User(user) => Ok(Some(user)),
        Voucher::Nobody => Err(MatrixError::forbidden(NO_AUTHORISER_MESSAGE)),
    }
}

/// Adds `join_authorised_via_users_server` to the join `content` when there is an `authoriser`.
fn with_authoriser(mut content: Value, authoriser: Option<String>) -> Value {
    if let (Some(user), Some(object)) = (authoriser, content.as_object_mut()) {
        let _previous = object.insert(
            "join_authorised_via_users_server".to_owned(),
            Value::from(user),
        );
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn via_and_server_name_are_both_read_in_order() {
        assert_eq!(
            via_servers(Some("via=a.test&server_name=b.test&x=1&via=c.test")),
            ["a.test", "b.test", "c.test"],
            "every named server"
        );
        assert!(via_servers(None).is_empty(), "no query, no servers");
    }

    #[test]
    fn an_alias_and_a_remote_room_are_not_found() {
        let alias = resolve_alias("#room:remote.test").expect_err("no alias module");
        assert_eq!(alias.status.as_u16(), 404, "alias status");
        let remote = join_remote("!room:remote.test", &[]).expect_err("no remote joins");
        assert_eq!(remote.status.as_u16(), 404, "remote status");
    }

    #[test]
    fn the_authoriser_is_added_to_the_content_only_when_there_is_one() {
        let content = json!({"membership": "join"});
        assert_eq!(
            with_authoriser(content.clone(), Some("@a:x.test".to_owned())),
            json!({"membership": "join", "join_authorised_via_users_server": "@a:x.test"}),
            "named"
        );
        assert_eq!(with_authoriser(content.clone(), None), content, "none");
    }

    #[test]
    fn the_join_content_carries_the_profile_and_reason() {
        let with_all = join_content(
            LocalProfile {
                displayname: "Alice".to_owned(),
                avatar_url: Some("mxc://a.test/x".to_owned()),
            },
            Some("hello".to_owned()),
        );
        assert_eq!(
            with_all,
            json!({
                "membership": "join",
                "displayname": "Alice",
                "avatar_url": "mxc://a.test/x",
                "reason": "hello",
            }),
            "everything set"
        );
        let bare = join_content(
            LocalProfile {
                displayname: "Bob".to_owned(),
                avatar_url: None,
            },
            None,
        );
        assert_eq!(
            bare,
            json!({"membership": "join", "displayname": "Bob"}),
            "no avatar, no reason"
        );
    }
}
