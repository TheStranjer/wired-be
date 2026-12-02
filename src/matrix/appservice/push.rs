//! Queueing room events for the application services interested in them.
//!
//! [`event_committed`] is called by the persist pipeline for a live event:
//! accepted, not an outlier, backfilled or soft-failed. [`invite_received`]
//! is called for a federated invite of a local user, which is stored as an
//! outlier outside the pipeline. A failure of either costs a log line; the
//! event is stored either way.

use chrono::Utc;
use serde_json::{Value, json};
use tracing::warn;

use super::{
    AppService, AppServiceRegistry,
    e2ee::{Membership, membership_changed},
    interest::{RoomFacts, named_aliases},
    send::schedule,
};
use crate::{
    error::{AppError, AppResult},
    matrix::events::{
        builder::Pdu,
        client_format::{SerializeContext, to_client_event},
    },
    models::matrix_appservice_outbox::{self as outbox, KIND_EVENT},
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// An event to push.
#[derive(Clone, Copy, Debug)]
pub struct Subject<'a> {
    /// Its room.
    pub room_id: &'a str,
    /// Its ID.
    pub event_id: &'a str,
    /// The PDU.
    pub json: &'a Value,
}

impl<'a> Subject<'a> {
    /// The string at `pointer` in the PDU.
    fn text(&self, pointer: &str) -> Option<&'a str> {
        self.json.pointer(pointer).and_then(Value::as_str)
    }

    /// Whether the event is a membership event.
    fn is_member(&self) -> bool {
        self.text("/type") == Some(MEMBER)
    }

    /// The membership change of a membership event.
    fn membership(&self) -> Option<Membership<'a>> {
        let target = self.text("/state_key").filter(|_| self.is_member())?;
        Some(Membership {
            room_id: self.room_id,
            event_id: self.event_id,
            target,
            joined: self.text("/content/membership") == Some("join"),
        })
    }

    /// The sender and, for a membership event, the target.
    fn users(&self) -> Vec<&'a str> {
        let target = self.text("/state_key").filter(|_| self.is_member());
        self.text("/sender").into_iter().chain(target).collect()
    }
}

/// The services events can be pushed to: those with a `url`.
fn pushable(registry: &AppServiceRegistry) -> Vec<&AppService> {
    registry
        .services()
        .iter()
        .filter(|service| service.url.is_some())
        .collect()
}

/// The IDs of the `services` that are sent `subject`, given its room.
fn interested(services: &[&AppService], room: &RoomFacts, subject: &Subject<'_>) -> Vec<String> {
    let users = subject.users();
    services
        .iter()
        .filter(|service| service.follows_event(room, &users))
        .map(|service| service.id.clone())
        .collect()
}

/// Queues `payload` for each service of `ids` and makes sure each has a send job.
async fn queue(state: &AppState, ids: &[String], payload: &Value) -> AppResult<()> {
    if ids.is_empty() {
        return Ok(());
    }
    outbox::insert(&state.db, ids, KIND_EVENT, payload).await?;
    for id in ids {
        schedule(&state.db, id).await?;
    }
    Ok(())
}

/// Queues a committed event, leaving out the services that had it as an outlier invite.
async fn queue_committed(
    state: &AppState,
    services: &[&AppService],
    subject: &Subject<'_>,
) -> AppResult<()> {
    let room = RoomFacts::load(&state.db, subject.room_id).await?;
    let mut ids = interested(services, &room, subject);
    if subject.is_member() && subject.text("/content/membership") == Some("invite") {
        let had = outbox::take_invite_pushes(&state.db, subject.event_id).await?;
        ids.retain(|id| !had.contains(id));
    }
    queue(state, &ids, &Value::String(subject.event_id.to_owned())).await
}

/// Queues the live event `subject` for the services of `registry` interested in it.
pub async fn event_committed(
    state: &AppState,
    registry: &AppServiceRegistry,
    subject: Subject<'_>,
) {
    let services = pushable(registry);
    if services.is_empty() {
        return;
    }
    if let Some(change) = subject.membership() {
        membership_changed(state, registry, change).await;
    }
    if let Err(error) = queue_committed(state, &services, &subject).await {
        warn!(
            %error,
            room_id = subject.room_id,
            event_id = subject.event_id,
            "could not queue an event for the application services"
        );
    }
}

/// The client form of the invite `pdu`, with the room's stripped state in `unsigned`.
fn invite_event(pdu: &Pdu, room_state: &[Value]) -> Value {
    let context = SerializeContext {
        event_id: &pdu.event_id,
        room_id: &pdu.room_id,
        room_version: pdu.version,
        now_ms: Utc::now().timestamp_millis(),
        requesting_device: None,
        transaction: None,
        previous_state: None,
        membership: None,
        redaction: None,
        bundled_aggregations: None,
    };
    let mut event = to_client_event(&pdu.json, context);
    if let Some(unsigned) = event
        .pointer_mut("/unsigned")
        .and_then(Value::as_object_mut)
    {
        let _previous = unsigned.insert("invite_room_state".to_owned(), json!(room_state));
    }
    event
}

/// Queues the outlier invite `pdu` for the interested ones of `services`.
async fn queue_invite(
    state: &AppState,
    services: &[&AppService],
    pdu: &Pdu,
    room_state: &[Value],
) -> AppResult<()> {
    let json = serde_json::to_value(&pdu.json)
        .map_err(|source| AppError::Internal(format!("the invite is not JSON: {source}")))?;
    let subject = Subject {
        room_id: &pdu.room_id,
        event_id: &pdu.event_id,
        json: &json,
    };
    let mut room = RoomFacts::load(&state.db, &pdu.room_id).await?;
    room.aliases.extend(
        room_state
            .iter()
            .filter(|event| {
                event.get("type").and_then(Value::as_str) == Some("m.room.canonical_alias")
            })
            .filter_map(|event| event.get("content"))
            .flat_map(named_aliases),
    );
    let ids = interested(services, &room, &subject);
    if ids.is_empty() {
        return Ok(());
    }
    outbox::record_invite_push(&state.db, &ids, &pdu.event_id).await?;
    queue(state, &ids, &invite_event(pdu, room_state)).await
}

/// Queues the federated invite `pdu`, with its stripped `room_state`, for interested services.
pub async fn invite_received(
    state: &AppState,
    registry: &AppServiceRegistry,
    pdu: &Pdu,
    room_state: &[Value],
) {
    let services = pushable(registry);
    if services.is_empty() {
        return;
    }
    if let Err(error) = queue_invite(state, &services, pdu, room_state).await {
        warn!(
            %error,
            room_id = %pdu.room_id,
            event_id = %pdu.event_id,
            "could not queue an invite for the application services"
        );
    }
}
