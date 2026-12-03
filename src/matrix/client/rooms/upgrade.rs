//! `POST /v3/rooms/{roomId}/upgrade`: replace a room with a new one of another version.
//!
//! The caller must be in the room and able to send `m.room.tombstone`. The
//! handler then, as Synapse's `upgrade_room` does:
//!
//! 1. builds the new room's `m.room.create` event, with a `predecessor` naming
//!    the old room (and the tombstone, except in v12), and the tombstone for
//!    the old room, which names the new one;
//! 2. makes the new room: the create event, the caller's join (with their
//!    profile, as createRoom's), the old room's power levels with the caller
//!    raised to send every copied event, then the name, topic, avatar, encryption, server ACL, join rules, guest
//!    access, history visibility and canonical alias the old room has;
//! 3. moves every local alias of the old room to the new one, and sends the
//!    old room an `m.room.canonical_alias` without the moved aliases (empty
//!    content when none remain) if the caller may send it there, skipping
//!    that silently otherwise;
//! 4. sends the tombstone in the old room;
//! 5. restricts the old room, raising `events_default` and `invite` to 50 (or
//!    one above `users_default`) when the caller's level allows it;
//! 6. puts the old room's own power levels in the new room if raising the
//!    caller changed them;
//! 7. copies the caller's push rules and tags of the old room to the new one,
//!    see [`upgrade_state`](crate::matrix::client::upgrade_state). Other local
//!    members get theirs when they join the new room.
//!
//! Members are not moved; clients follow the tombstone. A room in the
//! directory is published under the new ID and unpublished under the old one.
//! The new room's copied canonical alias stays, and is valid once its aliases
//! point at the new room. The events are not one transaction: an upgrade that
//! fails half way leaves the rooms as far as it got. Upgrades count against
//! the join bucket, [`MATRIX_JOIN`].

mod plan;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_aliases;
#[cfg(test)]
mod tests_user_state;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use self::plan::{COPIED_TYPES, NewLevels, POWER_LEVELS, TOMBSTONE};
use super::create::{persist_accepted, profiles::join_content};
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::{directory::alias, upgrade_state::copy_logged},
        error::MatrixError,
        events::{
            builder::{
                BuildRequest, CreateRequest, Pdu, build_create_event_in, build_event,
                room_version_of,
            },
            clock::{EventClock, SystemEventClock},
        },
        json::MatrixJson,
        rate_limit::{MATRIX_JOIN, matrix_rate_limit},
        room_version::{SupportedRoomVersion, random_room_id},
        signing,
    },
    models::{
        matrix_room::{self, NewMatrixRoom},
        matrix_room_alias, matrix_room_state,
    },
    state::AppState,
};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The routes of the upgrade endpoint.
///
/// `state` is handed to the rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new().route(
        "/v3/rooms/{room_id}/upgrade",
        post(upgrade).layer(matrix_rate_limit(state, MATRIX_JOIN)),
    )
}

/// The body of `POST /rooms/{roomId}/upgrade`.
#[derive(Debug, Deserialize)]
struct UpgradeBody {
    /// The version of the new room.
    new_version: String,
    /// The creators of the new room besides the caller; v12 only.
    #[serde(default)]
    additional_creators: Vec<String>,
}

/// What the upgrade reads from the room it replaces.
struct OldRoom {
    /// The room's version.
    version: SupportedRoomVersion,
    /// Whether the room is in the directory.
    is_public: bool,
    /// The content of the room's create event.
    create: Value,
    /// The room's creators, who have the power that comes with it.
    creators: Vec<String>,
    /// The content of the current power levels, if there are any.
    levels: Option<Map<String, Value>>,
    /// The current events of [`COPIED_TYPES`]: `(type, content)`.
    copied: Vec<(String, Value)>,
}

/// A room events are sent in as one user.
struct Room<'a> {
    /// The application state.
    state: &'a AppState,
    /// Where event timestamps come from.
    clock: &'a dyn EventClock,
    /// The room ID.
    id: &'a str,
    /// The room's version.
    version: SupportedRoomVersion,
    /// The sender of the events.
    user: &'a str,
}

impl Room<'_> {
    /// Builds, but does not send, a state event.
    async fn build(
        &self,
        kind: &str,
        state_key: &str,
        content: &Value,
    ) -> Result<Pdu, MatrixError> {
        let pdu = build_event(
            self.state,
            self.clock,
            &BuildRequest {
                room_id: self.id,
                sender: self.user,
                event_type: kind,
                state_key: Some(state_key),
                content,
                redacts: None,
            },
        )
        .await?;
        Ok(pdu)
    }

    /// Builds and persists a state event.
    async fn send(&self, kind: &str, state_key: &str, content: &Value) -> Result<(), MatrixError> {
        let pdu = self.build(kind, state_key, content).await?;
        persist_accepted(self.state, self.version, &pdu).await
    }
}

/// The user IDs of `additional_creators` other than `caller`, once each.
///
/// Only v12 has additional creators: for older versions the list is ignored.
fn extra_creators(
    body: &UpgradeBody,
    caller: &str,
    version: SupportedRoomVersion,
) -> Result<Vec<String>, MatrixError> {
    let mut found: Vec<String> = Vec::new();
    for id in &body.additional_creators {
        OwnedUserId::try_from(id.as_str())
            .map(drop)
            .map_err(|_invalid| {
                MatrixError::invalid_param(&format!("Invalid user ID in additional_creators: {id}"))
            })?;
        if id != caller && !found.contains(id) {
            found.push(id.clone());
        }
    }
    if version == SupportedRoomVersion::V12 {
        Ok(found)
    } else {
        Ok(Vec::new())
    }
}

/// The content of the tombstone that points at `new_room_id`.
fn tombstone_content(new_room_id: &str) -> Value {
    json!({
        "body": "This room has been replaced",
        "replacement_room": new_room_id,
    })
}

/// The content of the current state event in a slot of the room, if there is one.
async fn current_content(
    state: &AppState,
    room_id: &str,
    kind: &str,
) -> Result<Option<Value>, MatrixError> {
    let event = matrix_room_state::current_state_event(&state.db, room_id, kind, "").await?;
    Ok(event.and_then(|found| found.json.get("content").cloned()))
}

/// Reads the room to replace, and checks that `user` may replace it.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for an unknown room; 403 `M_FORBIDDEN` when `user` is
/// not in the room or cannot send a tombstone there.
async fn load_old_room(
    state: &AppState,
    room_id: &str,
    user: &str,
) -> Result<OldRoom, MatrixError> {
    let create = matrix_room_state::current_state_event(&state.db, room_id, CREATE, "")
        .await?
        .ok_or_else(|| MatrixError::not_found("Unknown room"))?;
    if !matrix_room_state::is_joined(&state.db, room_id, user).await? {
        return Err(MatrixError::forbidden("You are not in this room"));
    }
    let version = room_version_of(&state.db, room_id).await?;
    let canonical = signing::to_canonical_object(&create.json)
        .map_err(|_invalid| MatrixError::unknown("The room's create event is malformed"))?;
    let creators = version.creators(&canonical);
    let levels = current_content(state, room_id, POWER_LEVELS)
        .await?
        .and_then(|content| content.as_object().cloned());
    let sender = plan::sender_level(levels.as_ref(), version, &creators, user);
    if sender < plan::required_level(levels.as_ref(), TOMBSTONE) {
        return Err(MatrixError::forbidden(
            "You don't have permission to upgrade the room",
        ));
    }
    let mut copied = Vec::new();
    for kind in COPIED_TYPES {
        if let Some(content) = current_content(state, room_id, kind).await? {
            copied.push((kind.to_owned(), content));
        }
    }
    Ok(OldRoom {
        version,
        is_public: matrix_room::is_public(&state.db, room_id)
            .await?
            .unwrap_or(false),
        create: create.json,
        creators,
        levels,
        copied,
    })
}

/// One upgrade in progress.
struct Upgrade<'a> {
    /// The application state.
    state: &'a AppState,
    /// Where event timestamps come from.
    clock: &'a dyn EventClock,
    /// The upgrading user.
    user: &'a str,
    /// The version of the new room.
    version: SupportedRoomVersion,
    /// The creators of the new room besides `user`.
    extras: Vec<String>,
    /// The room being replaced, as an event sender sees it.
    old: Room<'a>,
    /// What was read from the room being replaced.
    old_room: OldRoom,
}

impl Upgrade<'_> {
    /// The new room's create event and the old room's tombstone.
    ///
    /// The create event names the tombstone and the tombstone names the new
    /// room, so one of them is built from an ID chosen up front: the random
    /// room ID in v10 and v11, and in v12 the tombstone comes second, as the
    /// room ID is the hash of a create event that has no tombstone to name.
    async fn build_pair(&self) -> Result<(Pdu, Pdu), MatrixError> {
        let matrix = self
            .state
            .matrix
            .as_deref()
            .ok_or_else(|| MatrixError::unknown("Matrix is not enabled"))?;
        let key = &matrix.signing_key;
        let old_id = self.old.id;
        if self.version.creates_room_id_from_hash() {
            let content = plan::create_content(&self.old_room.create, old_id, None, &self.extras);
            let create = build_create_event_in(
                key,
                self.clock,
                &CreateRequest {
                    version: self.version,
                    creator: self.user,
                    content: &content,
                    room_id: None,
                },
            )?;
            let tombstone = self
                .old
                .build(TOMBSTONE, "", &tombstone_content(&create.room_id))
                .await?;
            return Ok((create, tombstone));
        }
        let new_id = random_room_id(&key.server_name);
        let tombstone = self
            .old
            .build(TOMBSTONE, "", &tombstone_content(&new_id))
            .await?;
        let content = plan::create_content(
            &self.old_room.create,
            old_id,
            Some(&tombstone.event_id),
            &[],
        );
        let create = build_create_event_in(
            key,
            self.clock,
            &CreateRequest {
                version: self.version,
                creator: self.user,
                content: &content,
                room_id: Some(&new_id),
            },
        )?;
        Ok((create, tombstone))
    }

    /// The new room, once its ID is known.
    fn new_room<'b>(&'b self, id: &'b str) -> Room<'b> {
        Room {
            state: self.state,
            clock: self.clock,
            id,
            version: self.version,
            user: self.user,
        }
    }

    /// The new room's creators, for its power levels.
    fn new_creators(&self) -> Vec<String> {
        let mut creators = vec![self.user.to_owned()];
        creators.extend(self.extras.iter().cloned());
        creators
    }

    /// The power levels the new room is made with, from the old room's.
    fn new_levels(&self) -> Option<NewLevels> {
        let levels = self.old_room.levels.as_ref()?;
        Some(plan::new_levels(
            levels,
            self.version,
            &self.new_creators(),
            self.user,
        ))
    }

    /// Writes the new room and sends everything but the final power levels.
    ///
    /// Returns the levels to put back afterwards, if they differ from the ones sent.
    async fn populate(&self, create: &Pdu) -> Result<Option<Value>, MatrixError> {
        matrix_room::insert(
            &self.state.db,
            &NewMatrixRoom {
                room_id: &create.room_id,
                room_version: self.version.as_str(),
                creator: self.user,
                is_public: self.old_room.is_public,
            },
        )
        .await?;
        persist_accepted(self.state, self.version, create).await?;
        let new = self.new_room(&create.room_id);
        let join = join_content(self.state, self.user).await?;
        new.send(MEMBER, self.user, &join).await?;
        let levels = self.new_levels();
        if let Some(sent) = &levels {
            new.send(POWER_LEVELS, "", &Value::Object(sent.initial.clone()))
                .await?;
        }
        for (kind, content) in &self.old_room.copied {
            new.send(kind, "", content).await?;
        }
        Ok(levels
            .filter(|found| found.initial != found.kept)
            .map(|found| Value::Object(found.kept)))
    }

    /// Raises `invite` and `events_default` in the old room, when the caller's level allows it.
    ///
    /// A caller who may not change the power levels, or not that high, leaves them as they are.
    async fn restrict_old_room(&self) -> Result<(), MatrixError> {
        let Some(levels) = &self.old_room.levels else {
            return Ok(());
        };
        let Some(content) = plan::restricted(levels) else {
            return Ok(());
        };
        let sender = plan::sender_level(
            Some(levels),
            self.old_room.version,
            &self.old_room.creators,
            self.user,
        );
        if sender < plan::required_level(Some(levels), POWER_LEVELS)
            || sender < plan::restricted_level(levels)
        {
            return Ok(());
        }
        self.old
            .send(POWER_LEVELS, "", &Value::Object(content))
            .await
    }

    /// Moves the old room's local aliases and directory listing to the new room.
    ///
    /// The old room's canonical alias drops the moved aliases when the caller
    /// may send it there, and is left alone otherwise.
    async fn move_aliases(&self, new_id: &str) -> Result<(), MatrixError> {
        let old_id = self.old.id;
        let moved = matrix_room_alias::move_all(&self.state.db, old_id, new_id).await?;
        if self.old_room.is_public {
            let _known = matrix_room::set_public(&self.state.db, old_id, false).await?;
        }
        if moved.is_empty()
            || !alias::can_send_state(self.state, old_id, self.user, alias::CANONICAL_ALIAS).await?
        {
            return Ok(());
        }
        alias::send_without(self.state, self.clock, old_id, &moved, self.user).await
    }

    /// Makes the new room, tombstones and restricts the old one, and returns the new room's ID.
    async fn run(&self) -> Result<String, MatrixError> {
        let (create, tombstone) = self.build_pair().await?;
        let restored = self.populate(&create).await?;
        self.move_aliases(&create.room_id).await?;
        persist_accepted(self.state, self.old_room.version, &tombstone).await?;
        self.restrict_old_room().await?;
        if let Some(kept) = restored {
            self.new_room(&create.room_id)
                .send(POWER_LEVELS, "", &kept)
                .await?;
        }
        copy_logged(self.state, self.user, self.old.id, &create.room_id).await;
        Ok(create.room_id)
    }
}

/// `POST /v3/rooms/{roomId}/upgrade`: the replacement room's ID.
async fn upgrade(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<UpgradeBody>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let user = caller.user_id.as_str();
    let version = SupportedRoomVersion::parse(&body.new_version)?;
    let extras = extra_creators(&body, user, version)?;
    let old_room = load_old_room(&state, &room_id, user).await?;
    let clock = SystemEventClock;
    let job = Upgrade {
        state: &state,
        clock: &clock,
        user,
        version,
        extras,
        old: Room {
            state: &state,
            clock: &clock,
            id: &room_id,
            version: old_room.version,
            user,
        },
        old_room,
    };
    let replacement = job.run().await?;
    Ok(Json(json!({ "replacement_room": replacement })))
}
