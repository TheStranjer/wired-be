//! Client API filter endpoints: `POST` and `GET` of `/user/{userId}/filter`.
//!
//! A client uploads a filter once and passes the returned id to `/sync` and
//! `/messages`. A user may only upload and read their own filters, and an id
//! another account uploaded is as unknown as one nobody did.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        filter::{Filter, ids, parse_filter_id},
        json::MatrixJson,
    },
    models::matrix_filter,
    state::AppState,
};

/// The message of the `M_FORBIDDEN` answer to an upload for another user.
const CREATE_FOR_OTHER_MESSAGE: &str = "Cannot create filters for other users";
/// The message of the `M_FORBIDDEN` answer to a read of another user's filter.
const READ_OF_OTHER_MESSAGE: &str = "Cannot read filters of other users";

/// The filter area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/user/{user_id}/filter", post(create))
        .route("/v3/user/{user_id}/filter/{filter_id}", get(fetch))
}

/// Refuses `user_id` unless it is the caller's own Matrix user ID.
fn own_user(caller: &MatrixUser, user_id: &str, refusal: &str) -> Result<(), MatrixError> {
    if caller.user_id.as_str() == user_id {
        Ok(())
    } else {
        Err(MatrixError::forbidden(refusal))
    }
}

/// `POST /v3/user/{userId}/filter`: validates and stores a filter, answering its id.
///
/// Room and sender lists must hold real IDs, else `M_INVALID_PARAM`.
async fn create(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    own_user(&caller, &user_id, CREATE_FOR_OTHER_MESSAGE)?;
    let _valid = Filter::from_value(&body)?;
    ids::validate(&body)?;
    let filter_id = matrix_filter::insert(&state.db, caller.user.id, &body).await?;
    Ok(Json(json!({ "filter_id": filter_id.to_string() })))
}

/// `GET /v3/user/{userId}/filter/{filterId}`: the filter as it was uploaded.
async fn fetch(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, raw_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    own_user(&caller, &user_id, READ_OF_OTHER_MESSAGE)?;
    let filter_id = parse_filter_id(&raw_id)?;
    matrix_filter::get(&state.db, caller.user.id, filter_id)
        .await?
        .map(Json)
        .ok_or_else(|| MatrixError::not_found("No such filter"))
}
