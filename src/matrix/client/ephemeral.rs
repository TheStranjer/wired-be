//! Client API ephemeral event endpoints.
//!
//! Holds `POST /rooms/{roomId}/receipt/{receiptType}/{eventId}` and
//! `POST /rooms/{roomId}/read_markers`; the logic is in
//! [`receipts`]. Will also hold typing
//! notifications (`/rooms/{roomId}/typing/{userId}`) and presence
//! (`/presence/{userId}/status`).

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        ephemeral::receipts::{self, ReadMarkers, ReceiptRequest},
        error::MatrixError,
        json::MatrixJson,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The body of `POST /rooms/{roomId}/receipt/{receiptType}/{eventId}`.
#[derive(Debug, Default, Deserialize)]
struct ReceiptBody {
    /// The thread the receipt is for: `main` or a thread root's event ID.
    #[serde(default)]
    thread_id: Option<String>,
}

/// The ephemeral area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/rooms/{room_id}/receipt/{receipt_type}/{event_id}",
            post(post_receipt),
        )
        .route("/v3/rooms/{room_id}/read_markers", post(post_read_markers))
}

/// `POST /v3/rooms/{roomId}/receipt/{receiptType}/{eventId}`: sets one receipt.
async fn post_receipt(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, receipt_type, event_id)): Path<(String, String, String)>,
    MatrixJson(body): MatrixJson<ReceiptBody>,
) -> Result<Json<Value>, MatrixError> {
    let request = ReceiptRequest {
        room_id: &room_id,
        user_id: caller.user_id.as_str(),
        receipt_type: &receipt_type,
        event_id: &event_id,
        thread_id: body.thread_id.as_deref(),
    };
    receipts::set_receipt(&state, &request).await?;
    Ok(Json(json!({})))
}

/// `POST /v3/rooms/{roomId}/read_markers`: sets the fully-read marker and receipts.
async fn post_read_markers(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(markers): MatrixJson<ReadMarkers>,
) -> Result<Json<Value>, MatrixError> {
    receipts::set_read_markers(&state, &room_id, caller.user_id.as_str(), &markers).await?;
    Ok(Json(json!({})))
}
