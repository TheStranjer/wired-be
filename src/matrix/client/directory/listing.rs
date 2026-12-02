//! Whether a room is published in the room directory: `/directory/list/room/{roomId}`.
//!
//! Anyone may read the flag. Setting it takes the power to send
//! `m.room.canonical_alias` in the room, or a `WiredBE` admin.

use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::alias;
use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, json::MatrixJson},
    models::{
        matrix_public_room::{self, Listing},
        matrix_room,
        user::admin::Role,
    },
    state::AppState,
};

/// The body of `PUT /directory/list/room/{roomId}`.
#[derive(Debug, Deserialize)]
pub(super) struct VisibilityBody {
    /// `public` or `private`; `public` when absent.
    visibility: Option<String>,
}

/// The 404 for a room this server does not know.
fn unknown_room(room_id: &str) -> MatrixError {
    MatrixError::not_found(&format!("Unknown room {room_id}"))
}

/// What `visibility` asks for: `true` to publish the room.
fn wants_public(visibility: Option<&str>) -> Result<bool, MatrixError> {
    match visibility {
        None | Some("public") => Ok(true),
        Some("private") => Ok(false),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Unknown visibility {other}: use public or private"
        ))),
    }
}

/// `GET /v3/directory/list/room/{roomId}`: whether the room is published.
pub(super) async fn get_visibility(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let public = matrix_room::is_public(&state.db, &room_id)
        .await?
        .ok_or_else(|| unknown_room(&room_id))?;
    let visibility = if public { "public" } else { "private" };
    Ok(Json(json!({ "visibility": visibility })))
}

/// `PUT /v3/directory/list/room/{roomId}`: publishes the room or takes it out.
pub(super) async fn set_visibility(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<VisibilityBody>,
) -> Result<Json<Value>, MatrixError> {
    let public = wants_public(body.visibility.as_deref())?;
    if matrix_room::is_public(&state.db, &room_id).await?.is_none() {
        return Err(unknown_room(&room_id));
    }
    let allowed = Role::Admin.holds(&caller.user)
        || alias::can_send_state(
            &state,
            &room_id,
            caller.user_id.as_str(),
            alias::CANONICAL_ALIAS,
        )
        .await?;
    if !allowed {
        return Err(MatrixError::forbidden(
            "You don't have permission to change the room's directory visibility",
        ));
    }
    let _changed = matrix_room::set_public(&state.db, &room_id, public).await?;
    Ok(Json(json!({})))
}

/// The body of `PUT /directory/list/appservice/{networkId}/{roomId}`.
#[derive(Debug, Deserialize)]
pub(super) struct AppServiceVisibilityBody {
    /// `public` or `private`.
    visibility: String,
}

/// `PUT /v3/directory/list/appservice/{networkId}/{roomId}`: lists a room under a network.
///
/// Only for an application service, which edits its own lists: anyone else is
/// 403 `M_FORBIDDEN`. An unknown room is 404 `M_NOT_FOUND`.
pub(super) async fn set_appservice_visibility(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((network_id, room_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<AppServiceVisibilityBody>,
) -> Result<Json<Value>, MatrixError> {
    let Some(appservice_id) = caller.app_service.as_deref() else {
        return Err(MatrixError::forbidden(
            "Only appservices can edit the appservice published room list",
        ));
    };
    let public = wants_public(Some(&body.visibility))?;
    if matrix_room::is_public(&state.db, &room_id).await?.is_none() {
        return Err(unknown_room(&room_id));
    }
    let listing = Listing {
        appservice: appservice_id,
        network: &network_id,
        room: &room_id,
    };
    matrix_public_room::set_listed(&state.db, &listing, public).await?;
    Ok(Json(json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_words_are_read() {
        assert!(wants_public(None).expect("default"), "public by default");
        assert!(wants_public(Some("public")).expect("public"), "public");
        assert!(!wants_public(Some("private")).expect("private"), "private");
        let err = wants_public(Some("hidden")).expect_err("refused");
        assert_eq!(err.errcode(), "M_INVALID_PARAM", "an unknown word");
    }
}
