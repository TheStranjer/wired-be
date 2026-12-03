//! Synapse's `send_server_notice` admin endpoint.
//!
//! `POST /_synapse/admin/v1/send_server_notice` and `PUT
//! /_synapse/admin/v1/send_server_notice/{txnId}` send `content` to a local
//! user as the server-notices account, in the user's notices room (see
//! [`crate::matrix::server_notices`]). The body is `user_id`, `content` and
//! optionally `type` (`m.room.message` by default) and `state_key`; the answer
//! is `{"event_id": ...}`. The caller is a Matrix access token of a `WiredBE`
//! admin. `PUT` is idempotent per admin and transaction ID.
//!
//! Reference: Synapse's `SendServerNoticeServlet` in
//! `rest/admin/server_notice_servlet.py`.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        client::content::check_numbers,
        error::MatrixError,
        json::MatrixJson,
        server_notices::{Notice, NoticeTxn, send_notice},
    },
    state::AppState,
};

/// The event type of a notice that names none.
const DEFAULT_TYPE: &str = "m.room.message";
/// What a caller who is not an admin is told.
const NOT_ADMIN: &str = "You are not a server admin";

/// The body of `send_server_notice`.
#[derive(Debug, Deserialize)]
struct NoticeBody {
    /// The local user the notice is for.
    user_id: Option<String>,
    /// The event content.
    content: Option<Value>,
    /// The event type; `m.room.message` when absent.
    #[serde(rename = "type")]
    kind: Option<String>,
    /// The state key, which makes the notice a state event.
    state_key: Option<String>,
}

/// The `send_server_notice` routes.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/v1/send_server_notice", post(post_notice))
        .route("/admin/v1/send_server_notice/{txn_id}", put(put_notice))
}

/// The 400 `M_MISSING_PARAM` for a field the body lacks.
fn missing(name: &str) -> MatrixError {
    MatrixError::missing_param(&format!("Missing params: {name}"))
}

/// Sends the notice `body` describes on behalf of `caller`, who must be an admin.
///
/// The body arrives as the extractor's result so that a caller who is not an
/// admin is refused before anything is said about the body, as in Synapse.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` for a caller who is not an admin, then the body's own
/// rejection (see [`MatrixJson`]), 400 `M_MISSING_PARAM` for a body without
/// `user_id` or `content`, 400 `M_BAD_JSON` for content that is no object or
/// holds a number canonical JSON cannot, otherwise as [`send_notice`].
async fn send(
    state: &AppState,
    caller: &MatrixUser,
    body: Result<MatrixJson<NoticeBody>, MatrixError>,
    txn_id: Option<&str>,
) -> Result<Json<Value>, MatrixError> {
    if !caller.user.is_admin.get() {
        return Err(MatrixError::forbidden(NOT_ADMIN));
    }
    let MatrixJson(body) = body?;
    let user_id = body.user_id.ok_or_else(|| missing("user_id"))?;
    let content = body.content.ok_or_else(|| missing("content"))?;
    if !content.is_object() {
        return Err(MatrixError::bad_json("content must be a JSON object"));
    }
    check_numbers(&content)?;
    let notice = Notice {
        user_id: &user_id,
        event_type: body.kind.as_deref().unwrap_or(DEFAULT_TYPE),
        state_key: body.state_key.as_deref(),
        content: &content,
    };
    let sender = format!("admin:{}", caller.user_id);
    let txn = txn_id.map(|id| NoticeTxn {
        sender: &sender,
        id,
    });
    let event_id = send_notice(state, &notice, txn.as_ref()).await?;
    Ok(Json(json!({ "event_id": event_id })))
}

/// `POST /admin/v1/send_server_notice`: sends a notice.
async fn post_notice(
    State(state): State<AppState>,
    caller: MatrixUser,
    body: Result<MatrixJson<NoticeBody>, MatrixError>,
) -> Result<Json<Value>, MatrixError> {
    send(&state, &caller, body, None).await
}

/// `PUT /admin/v1/send_server_notice/{txnId}`: sends a notice once per transaction ID.
async fn put_notice(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(txn_id): Path<String>,
    body: Result<MatrixJson<NoticeBody>, MatrixError>,
) -> Result<Json<Value>, MatrixError> {
    send(&state, &caller, body, Some(&txn_id)).await
}
