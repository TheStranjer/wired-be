//! `GET /v1/hierarchy/{roomId}`: one room of a space tree, for another server.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        client::rooms::hierarchy::summary::{Local, Requester, Summary, local_summary},
        error::MatrixError,
        federation::{acl, auth::FederationOrigin},
    },
    state::AppState,
};

/// The most children of one space the answer describes.
const MAX_CHILDREN: usize = 1000;
/// The `room_type` of a space.
const SPACE: &str = "m.space";
/// The message of the 404 for a room the caller may not know.
const NOT_FOUND_MESSAGE: &str = "Room is unknown or not accessible to your server";

/// The query string of `GET /v1/hierarchy/{roomId}`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct HierarchyQuery {
    /// Only the children marked `suggested`.
    suggested_only: Option<bool>,
}

/// Whether the summary says the room is a space.
fn is_space(summary: &Summary) -> bool {
    summary.json.get("room_type").and_then(Value::as_str) == Some(SPACE)
}

/// The summary of `room`, as the spec has it for a room that is not a space: no children.
fn without_children(mut summary: Summary) -> Summary {
    if let Some(fields) = summary.json.as_object_mut() {
        fields.extend([("children_state".to_owned(), json!([]))]);
    }
    summary.children.clear();
    summary
}

/// `GET /v1/hierarchy/{roomId}`: the room, its children the caller may see, and the ones it may not.
///
/// A room this server is not in, or one the calling server may not see (it
/// has no member in it and it is neither public nor restricted), is 404
/// `M_NOT_FOUND`. The `room` is the summary the client endpoint gives, with
/// the room's `m.space.child` events as `children_state`; a room that is not
/// a space has none. Each child this server holds is in `children` when the
/// calling server may see it and in `inaccessible_children` when it may not;
/// a child on another server is left out. The answer is not paginated.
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
    let root = if is_space(&root) {
        root
    } else {
        without_children(root)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A summary with `room_type` and one child link.
    fn summary(room_type: Option<&str>) -> Summary {
        Summary {
            json: json!({
                "room_id": "!s:x.test",
                "room_type": room_type,
                "children_state": [{"type": "m.space.child"}],
            }),
            children: crate::matrix::client::rooms::hierarchy::children::from_stripped(
                &[json!({
                    "type": "m.space.child",
                    "state_key": "!c:x.test",
                    "content": {"via": ["x.test"]},
                    "sender": "@a:x.test",
                    "origin_server_ts": 1,
                })],
                false,
            ),
        }
    }

    #[test]
    fn only_a_space_keeps_its_children() {
        assert!(is_space(&summary(Some("m.space"))), "a space");
        assert!(!is_space(&summary(None)), "a plain room");
        assert!(!is_space(&summary(Some("m.other"))), "another type");

        let plain = without_children(summary(None));
        assert_eq!(plain.json["children_state"], json!([]), "no state");
        assert!(plain.children.is_empty(), "no links");
        assert_eq!(plain.json["room_id"], json!("!s:x.test"), "the rest stays");
    }
}
