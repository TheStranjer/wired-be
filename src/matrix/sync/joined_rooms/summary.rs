//! The `summary` of one joined room: member counts and heroes to name it by.
//!
//! A client that loads members lazily has no member list to count or to name
//! an unnamed room from, so the server sends `m.joined_member_count`,
//! `m.invited_member_count` and, only while the room has neither a name nor a
//! canonical alias, `m.heroes`: up to five members other than the user. The
//! summary is sent when the room is sent whole or when it may have changed
//! since the client's position: a membership was written, or the name or
//! canonical alias changed (which decides whether heroes are sent).

use serde_json::{Map, Value, json};

use crate::{
    matrix::{error::MatrixError, sync::context::SyncContext},
    models::{
        matrix_event::MatrixEvent,
        matrix_room_state::current_state_event,
        matrix_room_summary::{counts, heroes, membership_changed},
    },
};

/// The state events that name a room, with the pointer to the field that holds the name.
const NAMING: [(&str, &str); 2] = [
    ("m.room.name", "/content/name"),
    ("m.room.canonical_alias", "/content/alias"),
];

/// What [`build`] needs to know about the room.
#[derive(Clone, Copy, Debug)]
pub(super) struct SummaryRequest<'a> {
    /// The room.
    pub(super) room_id: &'a str,
    /// The stream position the client has seen of the room.
    pub(super) after: i64,
    /// The last stream position of the response.
    pub(super) up_to: i64,
    /// Whether the room is sent whole.
    pub(super) fresh: bool,
    /// The room's timeline in this response.
    pub(super) timeline: &'a [MatrixEvent],
    /// The room's state events in this response.
    pub(super) state: &'a [MatrixEvent],
}

/// Whether any of `events` is one that can name a room.
fn touches_naming(events: &[MatrixEvent]) -> bool {
    events
        .iter()
        .any(|event| NAMING.iter().any(|(kind, _)| event.kind == *kind))
}

/// Whether the room has a name or a canonical alias now.
async fn is_named(ctx: &SyncContext<'_>, room_id: &str) -> Result<bool, MatrixError> {
    for (kind, pointer) in NAMING {
        let event = current_state_event(&ctx.state.db, room_id, kind, "").await?;
        let named = event.is_some_and(|event| {
            event
                .json
                .pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        });
        if named {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The room's `summary`, or `None` when the client has an up-to-date one.
pub(super) async fn build(
    ctx: &SyncContext<'_>,
    request: &SummaryRequest<'_>,
) -> Result<Option<Value>, MatrixError> {
    let db = &ctx.state.db;
    let changed = request.fresh
        || touches_naming(request.timeline)
        || touches_naming(request.state)
        || membership_changed(db, request.room_id, request.after, request.up_to).await?;
    if !changed {
        return Ok(None);
    }
    let total = counts(db, request.room_id).await?;
    let mut summary = Map::new();
    drop(summary.insert("m.joined_member_count".to_owned(), json!(total.joined)));
    drop(summary.insert("m.invited_member_count".to_owned(), json!(total.invited)));
    if !is_named(ctx, request.room_id).await? {
        let names = heroes(db, request.room_id, ctx.user_id).await?;
        drop(summary.insert("m.heroes".to_owned(), json!(names)));
    }
    Ok(Some(Value::Object(summary)))
}
