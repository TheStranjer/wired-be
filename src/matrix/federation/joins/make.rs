//! `GET /v1/make_join/{roomId}/{userId}`: a join template for a user of the caller.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use ruma::{OwnedEventId, OwnedUserId, UserId, events::StateEventType};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::warn;
use url::form_urlencoded;

use super::{
    MEMBER, check_room_id, require_full_state, resident_version,
    restricted::{Joining, authorising_user},
};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::choose_prevs,
            clock::{EventClock as _, SystemEventClock},
        },
        federation::{acl, auth::FederationOrigin},
        room_version::{SupportedRoomVersion, event_id_for},
        signing::to_canonical_object,
        state::{
            StateMap,
            authorize::{AuthEvent, AuthFailure, AuthTarget, auth_events_for, check_auth},
        },
    },
    models::matrix_room_state,
    state::AppState,
};

/// The room version a server that sends no `ver` supports, per the spec.
const DEFAULT_VERSION: &str = "1";

/// The message of the 403 answered to a server that asks for a user of another server.
const NOT_YOUR_USER_MESSAGE: &str = "The join must be sent by the server of the user";

/// The room versions the caller offered with `ver`, or the spec's default when it sent none.
pub(in crate::matrix::federation) fn offered_versions(query: Option<&str>) -> Vec<String> {
    let given: Vec<String> = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(name, _)| name == "ver")
        .map(|(_, version)| version.into_owned())
        .collect();
    if given.is_empty() {
        vec![DEFAULT_VERSION.to_owned()]
    } else {
        given
    }
}

/// The user `user_id` names, who must belong to the caller's server.
fn joiner(user_id: &str, origin: &str) -> Result<OwnedUserId, MatrixError> {
    let user = UserId::parse(user_id)
        .map_err(|_invalid| MatrixError::invalid_param("The user ID is not valid"))?;
    if user.server_name().as_str() == origin {
        Ok(user)
    } else {
        Err(MatrixError::forbidden(NOT_YOUR_USER_MESSAGE))
    }
}

/// The 403 or 500 a failed authorisation is answered with.
pub(in crate::matrix::federation) fn auth_error(failure: &AuthFailure) -> MatrixError {
    if failure.is_internal() {
        warn!(
            reason = failure.reason(),
            "a join template could not be checked"
        );
        MatrixError::unknown("Internal server error")
    } else {
        MatrixError::forbidden(failure.reason())
    }
}

/// The room's current state, as a map to event IDs.
pub(in crate::matrix::federation) async fn current_state(
    db: &PgPool,
    room_id: &str,
) -> Result<StateMap, MatrixError> {
    let entries = matrix_room_state::current_state_entries(db, room_id).await?;
    let mut state = StateMap::new();
    for (kind, state_key, event_id) in entries {
        let id = OwnedEventId::try_from(event_id.as_str()).map_err(|source| {
            AppError::Internal(format!("stored event id {event_id} is invalid: {source}"))
        })?;
        let _old: Option<OwnedEventId> = state.insert((StateEventType::from(kind), state_key), id);
    }
    Ok(state)
}

/// The content of the join: `join_authorised_via_users_server` when a local user vouches.
fn join_content(authoriser: Option<&str>) -> Value {
    authoriser.map_or_else(
        || json!({"membership": "join"}),
        |user| json!({"membership": "join", "join_authorised_via_users_server": user}),
    )
}

/// The unsigned join event the user would send, built on the room's current state.
async fn template(
    state: &AppState,
    joining: &Joining<'_>,
    authoriser: Option<&str>,
    current: &StateMap,
) -> Result<Value, MatrixError> {
    let content = join_content(authoriser);
    let user = joining.user;
    let target = AuthTarget {
        event_type: MEMBER,
        sender: user,
        state_key: Some(user.as_str()),
        content: &content,
    };
    let auth_events: Vec<String> = auth_events_for(joining.version, &target, current)
        .map_err(|failure| auth_error(&failure))?
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    let prevs = choose_prevs(&state.db, joining.room_id).await?;
    Ok(json!({
        "auth_events": auth_events,
        "content": content,
        "depth": prevs.depth,
        "origin_server_ts": SystemEventClock.now_ms(),
        "prev_events": prevs.ids,
        "room_id": joining.room_id,
        "sender": user.as_str(),
        "state_key": user.as_str(),
        "type": MEMBER,
    }))
}

/// Checks that the room's rules let the template's user in.
pub(in crate::matrix::federation) async fn check_template(
    state: &AppState,
    version: SupportedRoomVersion,
    template: &Value,
    current: &StateMap,
) -> Result<(), MatrixError> {
    let internal = |detail: String| MatrixError::from(AppError::Internal(detail));
    let object = to_canonical_object(template)
        .map_err(|source| internal(format!("the join template is not canonical: {source}")))?;
    let event_id = event_id_for(&object, version)
        .map_err(|source| internal(format!("the join template has no ID: {source}")))?;
    let event = AuthEvent::from_pdu(&event_id, template, false).map_err(|f| auth_error(&f))?;
    check_auth(version, &event, current, &state.db)
        .await
        .map_err(|failure| auth_error(&failure))
}

/// `GET /v1/make_join/{roomId}/{userId}`: the template of a join of `userId`.
///
/// The user must belong to the calling server, and the room version must be
/// among the `ver` ones the caller supports. A banned user, and one the join
/// rules refuse, are 403 `M_FORBIDDEN`. Nothing is stored.
pub(super) async fn make_join(
    State(state): State<AppState>,
    Path((room_id, user_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    check_room_id(&room_id)?;
    acl::require(&state, &room_id, origin.as_str()).await?;
    require_full_state(&state, &room_id, "make_join").await?;
    let user = joiner(&user_id, origin.as_str())?;
    let version = resident_version(&state, &room_id).await?;
    if !offered_versions(query.as_deref())
        .iter()
        .any(|offered| offered == version.as_str())
    {
        return Err(MatrixError::incompatible_room_version(
            "Your homeserver does not support the features required to join this room",
            version.as_str(),
        ));
    }
    let prior = matrix_room_state::membership_of(&state.db, &room_id, user.as_str()).await?;
    let membership = prior.as_ref().map(|row| row.membership.as_str());
    if membership == Some("ban") {
        return Err(MatrixError::forbidden("You are banned from this room"));
    }
    let joining = Joining {
        room_id: &room_id,
        user: &user,
        version,
        membership,
    };
    let authoriser = authorising_user(&state, &joining).await?;
    let current = current_state(&state.db, &room_id).await?;
    let event = template(&state, &joining, authoriser.as_deref(), &current).await?;
    check_template(&state, version, &event, &current).await?;
    Ok(Json(json!({
        "event": event,
        "room_version": version.as_str(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `ver` is offered, in order; the other parameters are ignored.
    #[test]
    fn every_ver_is_offered() {
        assert_eq!(
            offered_versions(Some("ver=10&other=x&ver=11")),
            ["10", "11"],
            "the repeated parameter"
        );
    }

    /// No `ver` means version 1, as the spec says.
    #[test]
    fn no_ver_means_version_one() {
        assert_eq!(offered_versions(None), ["1"], "no query");
        assert_eq!(offered_versions(Some("x=1")), ["1"], "no ver in the query");
    }

    /// Only a user of the caller's server may be joined.
    #[test]
    fn the_joiner_must_be_of_the_origin() {
        let own = joiner("@bob:remote.test", "remote.test").expect("their own user");
        assert_eq!(own.as_str(), "@bob:remote.test", "the user is returned");
        let other = joiner("@bob:other.test", "remote.test").expect_err("another server's user");
        assert_eq!(other.errcode, "M_FORBIDDEN", "refused");
        let invalid = joiner("bob", "remote.test").expect_err("not a user ID");
        assert_eq!(invalid.errcode, "M_INVALID_PARAM", "malformed");
    }

    /// An authorising user goes in the content only when there is one.
    #[test]
    fn the_authoriser_is_in_the_content_only_when_given() {
        assert_eq!(
            join_content(None),
            json!({"membership": "join"}),
            "a plain join"
        );
        assert_eq!(
            join_content(Some("@a:x.test")),
            json!({"membership": "join", "join_authorised_via_users_server": "@a:x.test"}),
            "a restricted join"
        );
    }
}
