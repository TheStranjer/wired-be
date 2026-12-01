//! Carrying a user's per-room settings into the room that replaces another.
//!
//! The spec asks the server to copy "some of the user's personalized
//! settings such as notifications, tags, etc." when a user joins the
//! replacement room of an upgrade. [`copy_user_state_on_room_upgrade`] copies
//! what the user has for the old room to the new one, as Synapse's
//! `copy_user_state_on_room_upgrade` does:
//!
//! - their push rules about the old room (see [`rules::copy_for_new_room`]):
//!   a `room` rule whose ID is the old room, and an `override` or `underride`
//!   rule with a `room_id` condition on it;
//! - their `m.tag` room account data.
//!
//! Nothing the user already has for the new room is overwritten: an existing
//! rule keeps its place and a tag with a name the new room has keeps its
//! content, so calling it again does nothing. It runs for the upgrading user
//! when `POST /rooms/{roomId}/upgrade` ends, and through [`copy_after_join`]
//! for every local user who joins a room whose `m.room.create` names a
//! `predecessor` they were joined to: by the join endpoints, local or remote,
//! and for the creator of a room made with a `predecessor` in
//! `creation_content` (a manual upgrade). A failure to copy is logged and
//! never fails the join or the upgrade.

pub mod rules;

use ruma::OwnedUserId;
use serde_json::Value;
use tracing::warn;
use uuid::Uuid;

use crate::{
    error::AppError,
    matrix::{
        client::membership,
        error::MatrixError,
        sync::account_data::{
            AccountDataKey, TAG_TYPE, notify_user, stored_content, tags_of, update_tags,
        },
    },
    models::{
        matrix_account,
        matrix_push_rule::{
            self, Kind,
            change::{Position, place_rule},
        },
        matrix_room_state,
    },
    state::AppState,
};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";

/// The room the `m.room.create` event `create` names as its `predecessor`.
#[must_use]
pub fn predecessor_room(create: &Value) -> Option<&str> {
    create
        .get("content")?
        .get("predecessor")?
        .get("room_id")?
        .as_str()
}

/// A database failure in Matrix's shape.
fn database(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// Copies the push rules of `user_id` (the account's row ID) about `old_room` to `new_room`.
///
/// Returns whether any rule was written.
async fn copy_rules(
    state: &AppState,
    user_id: Uuid,
    old_room: &str,
    new_room: &str,
) -> Result<bool, MatrixError> {
    let stored = matrix_push_rule::rules_for(&state.db, user_id).await?;
    let mut taken: Vec<(String, String)> = stored
        .iter()
        .map(|rule| (rule.kind.clone(), rule.rule_id.clone()))
        .collect();
    let mut wrote = false;
    for rule in &stored {
        let Some(kind) = Kind::parse(&rule.kind) else {
            continue;
        };
        let Some(copy) = rules::copy_for_new_room(kind, rule, old_room, new_room) else {
            continue;
        };
        let key = (copy.kind.clone(), copy.rule_id.clone());
        if taken.contains(&key) {
            continue;
        }
        taken.push(key);
        if place_rule(&state.db, user_id, kind, &copy, Position::Default).await? {
            wrote = true;
        }
    }
    Ok(wrote)
}

/// Copies the `m.tag` tags of `user` in `old_room` that `new_room` has no tag of that name for.
async fn copy_tags(
    state: &AppState,
    user: &str,
    old_room: &str,
    new_room: &str,
) -> Result<(), MatrixError> {
    let key = AccountDataKey {
        user_id: user,
        room_id: Some(old_room),
        event_type: TAG_TYPE,
    };
    let Some(content) = stored_content(&state.db, &key).await.map_err(database)? else {
        return Ok(());
    };
    let tags = tags_of(&content);
    if tags.is_empty() {
        return Ok(());
    }
    update_tags(state, user, new_room, move |existing| {
        for (name, extra) in tags {
            let _kept = existing.entry(name).or_insert(extra);
        }
    })
    .await
    .map_err(database)
}

/// Copies what `user` has for `old_room` (push rules and tags) to `new_room`.
///
/// Nothing the user has for the new room is overwritten. A user of another
/// server, and an account without a Matrix identity, have nothing here and
/// are left alone.
///
/// # Errors
///
/// 500 `M_UNKNOWN` for a database failure; what was copied before it stays.
pub async fn copy_user_state_on_room_upgrade(
    state: &AppState,
    user: &str,
    old_room: &str,
    new_room: &str,
) -> Result<(), MatrixError> {
    let Ok(target) = OwnedUserId::try_from(user) else {
        return Ok(());
    };
    if !membership::is_local(state, &target) {
        return Ok(());
    }
    let Some(account) = matrix_account::get_by_localpart(&state.db, target.localpart()).await?
    else {
        return Ok(());
    };
    if copy_rules(state, account.user_id, old_room, new_room).await? {
        notify_user(state, user);
    }
    copy_tags(state, user, old_room, new_room).await
}

/// [`copy_user_state_on_room_upgrade`], logging a failure instead of returning it.
pub async fn copy_logged(state: &AppState, user: &str, old_room: &str, new_room: &str) {
    if let Err(error) = copy_user_state_on_room_upgrade(state, user, old_room, new_room).await {
        warn!(
            user,
            old_room,
            new_room,
            error = %error,
            "could not copy a user's room settings to the upgraded room"
        );
    }
}

/// The room `new_room`'s create event names as predecessor, when `user` was joined to it.
async fn joined_predecessor(
    state: &AppState,
    user: &str,
    new_room: &str,
) -> Result<Option<String>, MatrixError> {
    let Some(create) =
        matrix_room_state::current_state_event(&state.db, new_room, CREATE, "").await?
    else {
        return Ok(None);
    };
    let Some(old_room) = predecessor_room(&create.json) else {
        return Ok(None);
    };
    if !matrix_room_state::ever_joined(&state.db, old_room, user).await? {
        return Ok(None);
    }
    Ok(Some(old_room.to_owned()))
}

/// Copies `user`'s settings for the predecessor of `new_room`, after `user` joined it.
///
/// Does nothing unless the room's create event names a `predecessor` the
/// user was joined to. A failure is logged, see [`copy_logged`].
pub async fn copy_after_join(state: &AppState, user: &str, new_room: &str) {
    match joined_predecessor(state, user, new_room).await {
        Ok(Some(old_room)) => copy_logged(state, user, &old_room, new_room).await,
        Ok(None) => {}
        Err(error) => warn!(
            user,
            new_room,
            error = %error,
            "could not read the predecessor of a joined room"
        ),
    }
}
