//! `GET /v1/hierarchy/{roomId}`: one room of a space tree, for another server.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        client::rooms::hierarchy::summary::{Local, Requester, local_summary},
        error::MatrixError,
        federation::{acl, auth::FederationOrigin},
    },
    state::AppState,
};

/// The most children of one space the answer describes.
const MAX_CHILDREN: usize = 1000;
/// The message of the 404 for a room the caller may not know.
const NOT_FOUND_MESSAGE: &str = "Room is unknown or not accessible to your server";

/// The query string of `GET /v1/hierarchy/{roomId}`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct HierarchyQuery {
    /// Only the children marked `suggested`.
    suggested_only: Option<bool>,
}

/// `GET /v1/hierarchy/{roomId}`: the room, its children the caller may see, and the ones it may not.
///
/// A room this server is not in, or one the calling server may not see, is 404
/// `M_NOT_FOUND`. It may see a room that is public, knockable or
/// world-readable, one it has a member joined or invited in, and a restricted
/// room when it has a joined member in one of the rooms allowed. The `room` is the summary the client endpoint gives, with
/// the room's `m.space.child` events as `children_state`; a room that is not
/// a space has none, and so no `children`. Each child this server holds is in
/// `children` when the calling server may see it and in `inaccessible_children`
/// when it may not; a child on another server is left out. The answer is not paginated.
pub(super) async fn hierarchy(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    query: Result<Query<HierarchyQuery>, QueryRejection>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let suggested_only = query.suggested_only.unwrap_or(false);
    acl::require(&state, &room_id, origin.as_str()).await?;
    let requester = Requester::Server(origin.as_str());
    let root = match local_summary(&state, requester, &room_id, suggested_only).await? {
        Local::Visible(summary) => summary,
        Local::NotHere | Local::Hidden => return Err(MatrixError::not_found(NOT_FOUND_MESSAGE)),
    };
    let mut children = Vec::new();
    let mut inaccessible = Vec::new();
    for link in root.children.iter().take(MAX_CHILDREN) {
        match local_summary(&state, requester, &link.room_id, suggested_only).await? {
            Local::Visible(summary) => children.push(summary.json),
            Local::Hidden => inaccessible.push(link.room_id.clone()),
            Local::NotHere => {}
        }
    }
    Ok(Json(json!({
        "room": root.json,
        "children": children,
        "inaccessible_children": inaccessible,
    })))
}
