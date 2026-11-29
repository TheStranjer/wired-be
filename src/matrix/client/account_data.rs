//! Client API account data and tag endpoints.
//!
//! `PUT`/`GET /v3/user/{userId}/account_data/{type}`, the per-room variant
//! `/v3/user/{userId}/rooms/{roomId}/account_data/{type}`, and a room's tags:
//! `GET /v3/user/{userId}/rooms/{roomId}/tags` and `PUT`/`DELETE` of one tag.
//! A user reaches only their own data (403 `M_FORBIDDEN` otherwise), and a
//! tag is one entry of the room's `m.tag` account data. The storage and the
//! `/sync` side are in [`crate::matrix::sync::account_data`].

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        json::MatrixJson,
        sync::account_data::{
            AccountDataKey, TAG_TYPE, set_account_data, stored_content, tags_of, update_tags,
        },
    },
    state::AppState,
};

/// The account data types the server owns: clients may read but not write them.
const SERVER_MANAGED_TYPES: [&str; 2] = ["m.fully_read", "m.push_rules"];
/// The longest tag name the spec allows, in bytes.
const MAX_TAG_BYTES: usize = 255;
/// The longest room ID accepted, in bytes (the spec's cap on any identifier).
const MAX_ROOM_ID_BYTES: usize = 255;
/// The `M_FORBIDDEN` message for another user's data.
const OTHER_USER_MESSAGE: &str = "Cannot access account data of other users.";
/// The `M_NOT_FOUND` message for an entry that was never set.
const NOT_FOUND_MESSAGE: &str = "Account data not found";

/// The account-data area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/user/{user_id}/account_data/{event_type}",
            get(get_global).put(put_global),
        )
        .route(
            "/v3/user/{user_id}/rooms/{room_id}/account_data/{event_type}",
            get(get_room).put(put_room),
        )
        .route("/v3/user/{user_id}/rooms/{room_id}/tags", get(get_tags))
        .route(
            "/v3/user/{user_id}/rooms/{room_id}/tags/{tag}",
            put(put_tag).delete(delete_tag),
        )
}

/// A database failure in Matrix's shape: a 500 whose cause is only logged.
fn database(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// Refuses a request for `user_id` unless it is the caller's own account.
fn own_account(caller: &MatrixUser, user_id: &str) -> Result<(), MatrixError> {
    if caller.user_id.as_str() == user_id {
        Ok(())
    } else {
        Err(MatrixError::forbidden(OTHER_USER_MESSAGE))
    }
}

/// Refuses a `room_id` that cannot be a room ID: 400 `M_INVALID_PARAM`.
fn valid_room(room_id: &str) -> Result<(), MatrixError> {
    let named = room_id
        .strip_prefix('!')
        .is_some_and(|rest| !rest.is_empty());
    if named && room_id.len() <= MAX_ROOM_ID_BYTES {
        Ok(())
    } else {
        Err(MatrixError::invalid_param(&format!(
            "Invalid room ID '{room_id}'"
        )))
    }
}

/// Refuses an account data type the server manages: 405 `M_BAD_JSON`.
fn writable(event_type: &str) -> Result<(), MatrixError> {
    if SERVER_MANAGED_TYPES.contains(&event_type) {
        return Err(MatrixError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "M_BAD_JSON",
            &format!("Cannot set {event_type} through this API."),
        ));
    }
    Ok(())
}

/// `body` if it is a JSON object, else 400 `M_BAD_JSON`.
fn object_body(body: Value) -> Result<Value, MatrixError> {
    if body.is_object() {
        Ok(body)
    } else {
        Err(MatrixError::bad_json("Body must be a JSON object"))
    }
}

/// The stored content of `key`, or 404 `M_NOT_FOUND`.
async fn read(state: &AppState, key: &AccountDataKey<'_>) -> Result<Json<Value>, MatrixError> {
    stored_content(&state.db, key)
        .await
        .map_err(database)?
        .map(Json)
        .ok_or_else(|| MatrixError::not_found(NOT_FOUND_MESSAGE))
}

/// Stores a client's `body` under `key`, refusing the server-managed types.
async fn write(
    state: &AppState,
    key: &AccountDataKey<'_>,
    body: Value,
) -> Result<Json<Value>, MatrixError> {
    writable(key.event_type)?;
    let content = object_body(body)?;
    set_account_data(state, key, &content)
        .await
        .map_err(database)?;
    Ok(Json(json!({})))
}

/// `GET /user/{userId}/account_data/{type}`: the user's global entry.
async fn get_global(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, event_type)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    let key = AccountDataKey {
        user_id: &user_id,
        room_id: None,
        event_type: &event_type,
    };
    read(&state, &key).await
}

/// `PUT /user/{userId}/account_data/{type}`: sets the user's global entry.
async fn put_global(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, event_type)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    let key = AccountDataKey {
        user_id: &user_id,
        room_id: None,
        event_type: &event_type,
    };
    write(&state, &key, body).await
}

/// `GET /user/{userId}/rooms/{roomId}/account_data/{type}`: a room's entry.
async fn get_room(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, room_id, event_type)): Path<(String, String, String)>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    valid_room(&room_id)?;
    let key = AccountDataKey {
        user_id: &user_id,
        room_id: Some(&room_id),
        event_type: &event_type,
    };
    read(&state, &key).await
}

/// `PUT /user/{userId}/rooms/{roomId}/account_data/{type}`: sets a room's entry.
async fn put_room(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, room_id, event_type)): Path<(String, String, String)>,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    valid_room(&room_id)?;
    let key = AccountDataKey {
        user_id: &user_id,
        room_id: Some(&room_id),
        event_type: &event_type,
    };
    write(&state, &key, body).await
}

/// `GET /user/{userId}/rooms/{roomId}/tags`: the room's tags, `{}` if none.
async fn get_tags(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, room_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    valid_room(&room_id)?;
    let key = AccountDataKey {
        user_id: &user_id,
        room_id: Some(&room_id),
        event_type: TAG_TYPE,
    };
    let stored = stored_content(&state.db, &key).await.map_err(database)?;
    let tags = stored.as_ref().map_or_default(tags_of);
    Ok(Json(json!({ "tags": tags })))
}

/// `PUT /user/{userId}/rooms/{roomId}/tags/{tag}`: adds or replaces a tag.
async fn put_tag(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, room_id, tag)): Path<(String, String, String)>,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    valid_room(&room_id)?;
    if tag.len() > MAX_TAG_BYTES {
        return Err(MatrixError::invalid_param(
            "A tag name must not exceed 255 bytes",
        ));
    }
    let extra = object_body(body)?;
    update_tags(&state, &user_id, &room_id, |tags| {
        let _previous = tags.insert(tag, extra);
    })
    .await
    .map_err(database)?;
    Ok(Json(json!({})))
}

/// `DELETE /user/{userId}/rooms/{roomId}/tags/{tag}`: removes a tag.
async fn delete_tag(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((user_id, room_id, tag)): Path<(String, String, String)>,
) -> Result<Json<Value>, MatrixError> {
    own_account(&caller, &user_id)?;
    valid_room(&room_id)?;
    update_tags(&state, &user_id, &room_id, |tags| {
        let _removed = tags.remove(&tag);
    })
    .await
    .map_err(database)?;
    Ok(Json(json!({})))
}

#[cfg(test)]
mod tests;
