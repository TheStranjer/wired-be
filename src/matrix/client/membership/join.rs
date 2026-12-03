//! `POST /v3/rooms/{roomId}/join` and `POST /v3/join/{roomIdOrAlias}`.
//!
//! The body may be empty, as in Synapse; its keys other than `reason` go into
//! the join event's content too (never `membership`, and the profile's
//! `displayname` and `avatar_url` only where the body sets none). A number
//! in the body that canonical JSON cannot hold is 400 `M_BAD_JSON`.
//!
//! A room this server is in gets a join event built and persisted for the
//! caller, with the caller's current display name and avatar in its content;
//! the auth rules (join rules, bans, invites) decide it and a refusal is 403
//! `M_FORBIDDEN` with the reason. A caller who is joined already gets the
//! room ID back without a new event, unless their profile changed, in which
//! case a new join event carries the new profile. "In" the room means that a
//! local user is joined, the state is complete here and the caller's invite is
//! no longer an outlier, or that the caller is joined already; see the
//! `residency` submodule.
//!
//! A room whose join rule is `restricted` or `knock_restricted` lets in a
//! caller who is joined to one of the rooms its `allow` list names; the join
//! event then names, as `join_authorised_via_users_server`, a local member
//! with the power to invite. A caller who is invited joins without the field.
//! When no local member can authorise but another server's can, the join goes
//! through those servers, as for a room this server is not in. A caller in
//! none of the allowed rooms, or a room where no member can authorise, gets
//! 403 `M_FORBIDDEN`; so does a join through the state endpoint that needs
//! another server. Membership of an allowed room is read from this server's
//! own copy of it, so an allowed room on another server that this server is
//! in counts like a local one; an allowed room this server is not in counts
//! as a room the caller is not in.
//!
//! Any other room is joined through the servers that have it, by
//! [`remote_join::join_remote`]: the servers of the `via` and `server_name`
//! query parameters, then the server of whoever invited the caller, then those
//! of a partial-state room, then the alias's, then the one the room ID names.
//! A join that takes longer than a minute carries on as a job and the request
//! answers 500 `M_UNKNOWN`; asking again waits for the same job.
//!
//! Once the caller is in, a room whose create event names a `predecessor` the
//! caller was joined to gets the caller's push rules and tags of that room,
//! see [`upgrade_state`](crate::matrix::client::upgrade_state).
//!
//! An alias is looked up here when it is this server's (`matrix_room_aliases`)
//! and on its server otherwise (`/query/directory`, answers remembered for 5
//! minutes); an alias nobody holds, or whose server cannot be reached, is 404
//! `M_NOT_FOUND`. The servers the lookup lists are tried for the join after the
//! ones the client named.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::form_urlencoded;

use super::{
    residency::{join_via, joins_here},
    send_membership,
};
use crate::{
    matrix::{
        appservice::query,
        auth::{MatrixUser, deny_if_suspended},
        client::{
            content::check_object_numbers,
            directory::alias,
            profile::{LocalProfile, local_profile},
            upgrade_state::copy_after_join,
        },
        error::MatrixError,
        events::{
            builder::room_version_of,
            clock::{EventClock, SystemEventClock},
        },
        federation::{
            joins::restricted::{Joining, Voucher, voucher},
            remote_join::{self, RemoteJoin},
        },
        json::MatrixJsonOrEmpty,
    },
    models::matrix_room_state::{self, MatrixMembership},
    state::AppState,
};

/// The message of the 403 for a restricted room where no local user can authorise a join.
const NO_AUTHORISER_MESSAGE: &str = "no local user can authorise this join";
/// The message of the 403 for a join of a room this server is not in.
const NOT_IN_ROOM_MESSAGE: &str = "This server is not in the room";

/// The body of the join endpoints, which may be empty.
///
/// Like Synapse, every key of the body goes into the join event's content,
/// except the ones the server decides, see [`join_fields`].
#[derive(Debug, Default, Deserialize)]
pub(in crate::matrix::client) struct JoinBody {
    /// Why the user joins, copied into the event.
    reason: Option<String>,
    /// Every other key of the body.
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl JoinBody {
    /// The join body made of the `content` of a member event.
    ///
    /// # Errors
    ///
    /// 400 `M_BAD_JSON` when `reason` is not a string.
    pub(in crate::matrix::client) fn from_content(
        content: &Map<String, Value>,
    ) -> Result<Self, MatrixError> {
        let mut body = content.clone();
        let _membership = body.remove("membership");
        serde_json::from_value(Value::Object(body))
            .map_err(|error| MatrixError::bad_json(&format!("Invalid join content: {error}")))
    }
}

/// The content keys of a join that the client cannot set.
const SERVER_DECIDED_KEYS: [&str; 3] = [
    "membership",
    "join_authorised_via_users_server",
    "third_party_signed",
];

/// `POST /v3/rooms/{roomId}/join`: `{room_id}` once the caller is in the room.
pub(super) async fn join_by_room_id(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    RawQuery(query): RawQuery,
    MatrixJsonOrEmpty(body): MatrixJsonOrEmpty<JoinBody>,
) -> Result<Json<Value>, MatrixError> {
    join(&state, &caller, &room_id, query.as_deref(), body).await
}

/// `POST /v3/join/{roomIdOrAlias}`: `{room_id}` once the caller is in the room.
pub(super) async fn join_by_id_or_alias(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
    MatrixJsonOrEmpty(body): MatrixJsonOrEmpty<JoinBody>,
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

/// Where a join is headed: the room, and the servers that may have it.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::matrix::client) struct Destination {
    /// The room ID.
    pub(in crate::matrix::client) room_id: String,
    /// The servers the client or the alias lookup named, in order.
    pub(in crate::matrix::client) via: Vec<String>,
    /// The server of the alias the client joined by, if any.
    pub(super) alias_server: Option<String>,
}

/// The 404 for an alias nobody holds.
fn unknown_alias(alias: &str) -> MatrixError {
    MatrixError::not_found(&format!("Room alias {alias} not found"))
}

/// Resolves `target`, an alias, to a room and the servers it lists.
///
/// This server's own aliases are in the database, and a missing one of an
/// application service's namespace is asked of it ([`query::alias`]); another
/// server's are asked of that server, which needs federation.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a malformed alias, 404 `M_NOT_FOUND` for one
/// nobody holds or whose server cannot be asked.
async fn resolve_alias(
    state: &AppState,
    target: &str,
    via: Vec<String>,
) -> Result<Destination, MatrixError> {
    let parsed = alias::parse(target)?;
    let server = parsed.server.to_owned();
    if server == state.config.matrix.server_name {
        let row = query::alias(state, target)
            .await?
            .ok_or_else(|| unknown_alias(target))?;
        return Ok(Destination {
            room_id: row.room_id,
            via,
            alias_server: None,
        });
    }
    let matrix = state
        .matrix
        .as_deref()
        .filter(|_| state.config.matrix.federation.get())
        .ok_or_else(|| unknown_alias(target))?;
    let found = remote_join::resolve_alias(matrix, target, &server).await?;
    Ok(Destination {
        room_id: found.room_id,
        via: via.into_iter().chain(found.servers).collect(),
        alias_server: Some(server),
    })
}

/// Reads where `target`, a room ID or an alias, leads.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when it is neither; see [`resolve_alias`].
pub(in crate::matrix::client) async fn destination(
    state: &AppState,
    target: &str,
    query: Option<&str>,
) -> Result<Destination, MatrixError> {
    let via = via_servers(query);
    if target.starts_with('#') {
        resolve_alias(state, target, via).await
    } else if target.starts_with('!') {
        Ok(Destination {
            room_id: target.to_owned(),
            via,
            alias_server: None,
        })
    } else {
        Err(MatrixError::invalid_param(
            "Expected a room ID or a room alias",
        ))
    }
}

/// Whether the caller's joined membership already carries `profile`.
fn profile_unchanged(row: &MatrixMembership, profile: &LocalProfile) -> bool {
    row.membership == "join"
        && row.display_name.as_deref() == Some(profile.displayname.as_str())
        && row.avatar_url == profile.avatar_url
}

/// The fields of the caller's join event content.
///
/// Starts from the `extra` keys of the request body, without the ones the
/// server decides. The `displayname` and `avatar_url` of the profile fill in
/// only where the body set none, and `membership` is always `join`.
fn join_fields(
    profile: LocalProfile,
    reason: Option<String>,
    extra: Map<String, Value>,
) -> Map<String, Value> {
    let mut content = extra;
    for key in SERVER_DECIDED_KEYS {
        let _removed = content.remove(key);
    }
    let _membership = content.insert("membership".to_owned(), Value::from("join"));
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

/// The content of the caller's join event.
fn join_content(profile: LocalProfile, reason: Option<String>, extra: Map<String, Value>) -> Value {
    Value::Object(join_fields(profile, reason, extra))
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
    check_object_numbers(&body.extra)?;
    let Destination {
        room_id,
        via,
        alias_server,
    } = destination(state, target, query).await?;
    let user_id = caller.user_id.as_str();
    let existing = matrix_room_state::membership_of(&state.db, &room_id, user_id).await?;
    let here = joins_here(state, &room_id, existing.as_ref()).await?;
    let profile = local_profile(state, user_id).await?;
    let remote = if here {
        let local = LocalJoin {
            clock: &SystemEventClock,
            caller,
            room_id: &room_id,
            existing: existing.as_ref(),
            profile,
        };
        let Some(elsewhere) = join_in_room(state, local, body).await? else {
            return Ok(Json(json!({ "room_id": room_id })));
        };
        RemoteJoin {
            user_id: user_id.to_owned(),
            room_id,
            via: elsewhere.servers,
            alias_server: None,
            named_by_client: false,
            content: elsewhere.content,
        }
    } else {
        let own = &state.config.matrix.server_name;
        let named_by_client = via.iter().any(|server| server != own);
        RemoteJoin {
            user_id: user_id.to_owned(),
            via: join_via(state, &room_id, existing.as_ref(), via).await?,
            room_id,
            alias_server,
            named_by_client,
            content: join_fields(profile, body.reason, Map::new()),
        }
    };
    let joined = remote_join::join_remote(state, remote).await?;
    copy_after_join(state, user_id, &joined).await;
    Ok(Json(json!({ "room_id": joined })))
}

/// A join this server is in the room for but cannot authorise: others are to be asked.
struct Elsewhere {
    /// The servers with a member who may invite.
    servers: Vec<String>,
    /// The content of the join event to send them.
    content: Map<String, Value>,
}

/// A join of a room this server is in.
struct LocalJoin<'a> {
    /// What stamps the join event.
    clock: &'a dyn EventClock,
    /// The user who joins.
    caller: &'a MatrixUser,
    /// The room.
    room_id: &'a str,
    /// The caller's membership of the room now, if any.
    existing: Option<&'a MatrixMembership>,
    /// The caller's profile.
    profile: LocalProfile,
}

/// Sends the caller's join event for a room this server is in.
///
/// Nothing is sent for a caller who is joined with the same profile already,
/// nor for a restricted room where only another server's member can authorise
/// the join: that returns the [`Elsewhere`] to join through.
async fn join_in_room(
    state: &AppState,
    join: LocalJoin<'_>,
    body: JoinBody,
) -> Result<Option<Elsewhere>, MatrixError> {
    let LocalJoin {
        clock,
        caller,
        room_id,
        existing,
        profile,
    } = join;
    if body.extra.is_empty() && existing.is_some_and(|row| profile_unchanged(row, &profile)) {
        return Ok(None);
    }
    let authoriser = match authoriser_for(state, room_id, caller, existing).await? {
        Authority::Here(authoriser) => authoriser,
        Authority::Elsewhere(servers) => {
            let content = join_fields(profile, body.reason, Map::new());
            return Ok(Some(Elsewhere { servers, content }));
        }
    };
    let content = with_authoriser(join_content(profile, body.reason, body.extra), authoriser);
    let user_id = caller.user_id.as_str();
    send_membership(state, clock, room_id, user_id, &content).await?;
    copy_after_join(state, user_id, room_id).await;
    Ok(None)
}

/// Joins the caller to `room_id`, a room this server is in already.
///
/// A room this server is not in is not joined here.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when this server is not in the room or cannot authorise
/// the join, or the room's rules refuse it; see [`join_in_room`].
pub(in crate::matrix::client) async fn join_here(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    room_id: &str,
    body: JoinBody,
) -> Result<(), MatrixError> {
    let existing =
        matrix_room_state::membership_of(&state.db, room_id, caller.user_id.as_str()).await?;
    if !joins_here(state, room_id, existing.as_ref()).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    let profile = local_profile(state, caller.user_id.as_str()).await?;
    let local = LocalJoin {
        clock,
        caller,
        room_id,
        existing: existing.as_ref(),
        profile,
    };
    if join_in_room(state, local, body).await?.is_some() {
        return Err(MatrixError::forbidden(NO_AUTHORISER_MESSAGE));
    }
    Ok(())
}

/// Who can authorise a join of a room this server is in.
enum Authority {
    /// This server: the join names the local user, if it needs one.
    Here(Option<String>),
    /// Only these other servers.
    Elsewhere(Vec<String>),
}

/// Who vouches for the caller's join of a restricted room, if a voucher is needed.
///
/// A caller who is invited or banned needs none: the invite carries the join,
/// and the auth rules refuse a ban.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room is restricted and the caller is in none of
/// the rooms it allows, or when no user on any server can authorise the join.
async fn authoriser_for(
    state: &AppState,
    room_id: &str,
    caller: &MatrixUser,
    existing: Option<&MatrixMembership>,
) -> Result<Authority, MatrixError> {
    let membership = existing.map(|row| row.membership.as_str());
    if membership == Some("ban") {
        return Ok(Authority::Here(None));
    }
    let version = room_version_of(&state.db, room_id).await?;
    let joining = Joining {
        room_id,
        user: &caller.user_id,
        version,
        membership,
    };
    match voucher(state, &joining).await? {
        Voucher::NotNeeded => Ok(Authority::Here(None)),
        Voucher::User(user) => Ok(Authority::Here(Some(user))),
        Voucher::Nobody(servers) if servers.is_empty() => {
            Err(MatrixError::forbidden(NO_AUTHORISER_MESSAGE))
        }
        Voucher::Nobody(servers) => Ok(Authority::Elsewhere(servers)),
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
    fn the_unknown_alias_error_names_the_alias() {
        let error = unknown_alias("#room:remote.test");
        assert_eq!(error.status.as_u16(), 404, "status");
        assert_eq!(error.errcode, "M_NOT_FOUND", "errcode");
        assert!(error.error.contains("#room:remote.test"), "the message");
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
            Map::new(),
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
            Map::new(),
        );
        assert_eq!(
            bare,
            json!({"membership": "join", "displayname": "Bob"}),
            "no avatar, no reason"
        );
    }

    #[test]
    fn body_keys_reach_the_content_but_not_the_ones_the_server_decides() {
        let extra = json!({
            "foo": "bar",
            "membership": "ban",
            "join_authorised_via_users_server": "@x:y.test",
            "third_party_signed": {"a": 1},
            "displayname": "Custom",
        });
        let content = join_content(
            LocalProfile {
                displayname: "Alice".to_owned(),
                avatar_url: Some("mxc://a.test/x".to_owned()),
            },
            None,
            extra.as_object().cloned().unwrap_or_default(),
        );
        assert_eq!(
            content,
            json!({
                "foo": "bar",
                "membership": "join",
                "displayname": "Custom",
                "avatar_url": "mxc://a.test/x",
            }),
            "foo kept, membership forced, the body's displayname wins, the avatar fills in"
        );
    }

    #[test]
    fn the_body_splits_into_reason_and_extra_keys() {
        let body: JoinBody =
            serde_json::from_value(json!({"reason": "hi", "foo": "bar"})).expect("a join body");
        assert_eq!(body.reason.as_deref(), Some("hi"), "reason");
        assert_eq!(body.extra.get("foo"), Some(&json!("bar")), "extra");
        assert!(!body.extra.contains_key("reason"), "reason is not extra");
    }
}
