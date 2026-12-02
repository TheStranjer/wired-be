//! Queueing typing, receipts and presence for the services that ask for ephemeral data.
//!
//! A service asks with `receive_ephemeral` or
//! `de.sorunome.msc2409.push_ephemeral` (and needs a `url`). Typing and
//! receipts go to the services that follow the room (see
//! [`interest`](super::interest)), presence to those with a user in their
//! namespaces who shares a room with the user it is about. Private receipts
//! are never pushed. A waiting typing or presence item is replaced by a newer
//! one of the same room or user. Failures are logged, never returned: this is
//! best effort and must not fail what caused it.

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::warn;

use super::{AppService, AppServiceRegistry, interest::RoomFacts, send::schedule};
use crate::{
    error::AppResult,
    matrix::ephemeral::typing::typing_since,
    models::{
        matrix_appservice_outbox::{self as outbox, KIND_EPHEMERAL},
        matrix_presence,
    },
    state::AppState,
};

/// A public read receipt that moved.
#[derive(Clone, Copy, Debug)]
pub struct ReadReceipt<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The reader.
    pub user_id: &'a str,
    /// The event read.
    pub event_id: &'a str,
    /// The thread, if the receipt is threaded.
    pub thread_id: Option<&'a str>,
    /// When it was read, in milliseconds since the epoch.
    pub ts: i64,
}

/// The services of `registry` that are pushed ephemeral data.
pub(super) fn listeners(registry: &AppServiceRegistry) -> Vec<&AppService> {
    registry
        .services()
        .iter()
        .filter(|service| {
            service.url.is_some()
                && (service.receive_ephemeral.get() || service.push_ephemeral.get())
        })
        .collect()
}

/// Whether any service of `registry` is pushed ephemeral data.
#[must_use]
pub fn wanted(registry: &AppServiceRegistry) -> bool {
    !listeners(registry).is_empty()
}

/// The IDs of the listeners that follow the room `room_id`.
async fn followers(
    db: &PgPool,
    registry: &AppServiceRegistry,
    room_id: &str,
) -> AppResult<Vec<String>> {
    let services = listeners(registry);
    if services.is_empty() {
        return Ok(Vec::new());
    }
    let room = RoomFacts::load(db, room_id).await?;
    Ok(services
        .into_iter()
        .filter(|service| service.follows_room(&room))
        .map(|service| service.id.clone())
        .collect())
}

/// Queues `item` for each service of `ids` and makes sure each has a send job.
async fn queue(db: &PgPool, ids: &[String], item: &Value) -> AppResult<()> {
    outbox::insert(db, ids, KIND_EPHEMERAL, item).await?;
    for id in ids {
        schedule(db, id).await?;
    }
    Ok(())
}

/// Queues the `m.typing` of `room_id` as it is now.
async fn queue_typing(db: &PgPool, registry: &AppServiceRegistry, room_id: &str) -> AppResult<()> {
    let ids = followers(db, registry, room_id).await?;
    if ids.is_empty() {
        return Ok(());
    }
    let (events, _position) = typing_since(db, &[room_id.to_owned()], 0, Utc::now()).await?;
    let Some((_room, mut item)) = events.into_iter().next() else {
        return Ok(());
    };
    if let Some(fields) = item.as_object_mut() {
        let _previous = fields.insert("room_id".to_owned(), json!(room_id));
    }
    outbox::delete_superseded(db, &ids, ("m.typing", "room_id", room_id)).await?;
    queue(db, &ids, &item).await
}

/// Called when the users typing in `room_id` changed.
pub async fn typing_changed(state: &AppState, room_id: &str) {
    let Some(matrix) = state.matrix.as_deref() else {
        return;
    };
    if let Err(error) = queue_typing(&state.db, &matrix.app_services, room_id).await {
        warn!(%error, room_id, "could not queue typing for the application services");
    }
}

/// The EDU-shaped `m.receipt` of one public read receipt.
fn receipt_item(receipt: &ReadReceipt<'_>) -> Value {
    let data = receipt
        .thread_id
        .filter(|thread_id| !thread_id.is_empty())
        .map_or_else(
            || json!({ "ts": receipt.ts }),
            |thread_id| json!({ "ts": receipt.ts, "thread_id": thread_id }),
        );
    let event_id = receipt.event_id;
    let user_id = receipt.user_id;
    json!({
        "type": "m.receipt",
        "room_id": receipt.room_id,
        "content": { event_id: { "m.read": { user_id: data } } },
    })
}

/// Queues `receipt` for the services that follow its room.
async fn queue_receipt(
    db: &PgPool,
    registry: &AppServiceRegistry,
    receipt: &ReadReceipt<'_>,
) -> AppResult<()> {
    let ids = followers(db, registry, receipt.room_id).await?;
    if ids.is_empty() {
        return Ok(());
    }
    queue(db, &ids, &receipt_item(receipt)).await
}

/// Called when a public read receipt moved.
pub async fn receipt_changed(state: &AppState, receipt: ReadReceipt<'_>) {
    let Some(matrix) = state.matrix.as_deref() else {
        return;
    };
    if let Err(error) = queue_receipt(&state.db, &matrix.app_services, &receipt).await {
        warn!(
            %error,
            room_id = receipt.room_id,
            "could not queue a receipt for the application services"
        );
    }
}

/// Queues `user`'s presence for the services with a user who shares a room with them.
async fn queue_presence(
    db: &PgPool,
    registry: &AppServiceRegistry,
    user: &str,
    content: &Value,
) -> AppResult<()> {
    let services = listeners(registry);
    if services.is_empty() {
        return Ok(());
    }
    let mates = matrix_presence::room_mates(db, user).await?;
    let ids: Vec<String> = services
        .into_iter()
        .filter(|service| mates.iter().any(|mate| service.is_interested_in_user(mate)))
        .map(|service| service.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let item = json!({ "type": "m.presence", "sender": user, "content": content });
    outbox::delete_superseded(db, &ids, ("m.presence", "sender", user)).await?;
    queue(db, &ids, &item).await
}

/// Called when `user`'s presence changed to the `m.presence` content `content`.
pub async fn presence_changed(
    db: &PgPool,
    registry: &AppServiceRegistry,
    user: &str,
    content: &Value,
) {
    if let Err(error) = queue_presence(db, registry, user, content).await {
        warn!(%error, user, "could not queue presence for the application services");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receipt_item_is_edu_shaped() {
        let mut receipt = ReadReceipt {
            room_id: "!r:x",
            user_id: "@u:x",
            event_id: "$e",
            thread_id: None,
            ts: 5,
        };
        assert_eq!(
            receipt_item(&receipt),
            json!({
                "type": "m.receipt",
                "room_id": "!r:x",
                "content": {"$e": {"m.read": {"@u:x": {"ts": 5}}}},
            })
        );
        receipt.thread_id = Some("main");
        assert_eq!(
            receipt_item(&receipt)["content"]["$e"]["m.read"]["@u:x"],
            json!({"ts": 5, "thread_id": "main"})
        );
    }
}
