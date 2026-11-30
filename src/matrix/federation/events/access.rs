//! Who may read a room's events and state over federation.

use sqlx::PgPool;

use crate::{
    error::AppResult,
    matrix::error::MatrixError,
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_room_state,
    },
};

/// The `m.room.history_visibility` event type.
const HISTORY_VISIBILITY: &str = "m.room.history_visibility";

/// The message of the 403 answered to a server that may not read the room.
const FORBIDDEN_MESSAGE: &str = "The requesting server is not in the room";

/// The message of the 404 answered for an event this server does not hold.
const UNKNOWN_EVENT_MESSAGE: &str = "Event not found";

/// Whether the room's current history visibility is `world_readable`.
async fn world_readable(db: &PgPool, room_id: &str) -> AppResult<bool> {
    let event = matrix_room_state::current_state_event(db, room_id, HISTORY_VISIBILITY, "").await?;
    Ok(event
        .and_then(|stored| {
            stored
                .json
                .get("content")?
                .get("history_visibility")?
                .as_str()
                .map(|setting| setting == "world_readable")
        })
        .unwrap_or(false))
}

/// Lets `origin` through when it has a member in the room or the room is world-readable.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` for any other server, including one asking about a room
/// this server does not know.
pub(super) async fn require_access(
    db: &PgPool,
    origin: &str,
    room_id: &str,
) -> Result<(), MatrixError> {
    let servers = matrix_room_state::joined_servers(db, room_id).await?;
    if servers.iter().any(|server| server == origin) || world_readable(db, room_id).await? {
        return Ok(());
    }
    Err(MatrixError::forbidden(FORBIDDEN_MESSAGE))
}

/// The accepted event `event_id`, or 404 `M_NOT_FOUND`.
///
/// With `room_id`, an event of another room counts as unknown too. An event
/// this server rejected is never served.
pub(super) async fn find_event(
    db: &PgPool,
    room_id: Option<&str>,
    event_id: &str,
) -> Result<MatrixEvent, MatrixError> {
    let found = matrix_event::get(db, event_id).await?;
    found
        .filter(|event| {
            event.rejected_reason.is_none() && room_id.is_none_or(|room| event.room_id == room)
        })
        .ok_or_else(|| MatrixError::not_found(UNKNOWN_EVENT_MESSAGE))
}
