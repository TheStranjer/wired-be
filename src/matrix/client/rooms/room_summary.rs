//! `GET /v1/room_summary/{roomIdOrAlias}`: a preview of one room.
//!
//! The room is looked up like a `/join` target (a room ID, or an alias that is
//! resolved here or on its server) and described as the space hierarchy
//! describes one room, under the same rules of who may see it
//! (`hierarchy::summary`). A room this server is not in is asked of the `via`
//! servers over federation. The answer has no `children_state`, names
//! `allowed_room_ids` only for a restricted join rule, and carries the
//! caller's `membership` (`leave` when there is none).
//!
//! An access token is required, although the spec lets a server accept
//! requests without one. A room that is unknown, or that the caller may not
//! see, is 404 `M_NOT_FOUND`.
//!
//! The endpoint is also served at the unstable path of MSC3266 that Nheko uses.
//!
//! Spec: client-server API, `GET /room_summary/{roomIdOrAlias}` (v1.15).

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    routing::get,
};
use serde_json::{Map, Value};

use super::hierarchy::summary::single_summary;
use crate::{
    matrix::{
        auth::MatrixUser,
        client::membership::{Destination, destination},
        error::MatrixError,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The message of the 404 for a room that is unknown or hidden from the caller.
const NOT_FOUND_MESSAGE: &str = "Room not found or is not accessible";

/// The room summary area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/room_summary/{room_id_or_alias}", get(room_summary))
        .route(
            "/unstable/im.nheko.summary/rooms/{room_id_or_alias}/summary",
            get(room_summary),
        )
}

/// `GET /v1/room_summary/{roomIdOrAlias}`.
async fn room_summary(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, MatrixError> {
    let Destination { room_id, via, .. } = destination(&state, &target, query.as_deref()).await?;
    let user_id = caller.user_id.as_str();
    let Some(Value::Object(mut fields)) = single_summary(&state, user_id, &room_id, &via).await?
    else {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    };
    shape(&mut fields);
    let membership = matrix_room_state::membership_of(&state.db, &room_id, user_id)
        .await?
        .map_or_else(|| "leave".to_owned(), |row| row.membership);
    fields.extend([("membership".to_owned(), Value::String(membership))]);
    Ok(Json(Value::Object(fields)))
}

/// Cuts a hierarchy entry down to the fields of a room summary.
fn shape(fields: &mut Map<String, Value>) {
    let restricted = matches!(
        fields.get("join_rule").and_then(Value::as_str),
        Some("restricted" | "knock_restricted")
    );
    fields.retain(|name, _| match name.as_str() {
        "children_state" => false,
        "allowed_room_ids" => restricted,
        _ => true,
    });
}
