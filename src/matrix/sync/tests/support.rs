//! Fixtures the sync tests share: users with devices, rooms built by the persist pipeline, requests.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::{
    matrix::{
        client::sync::router,
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::FixedEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
        push::actions::evaluate_event,
        room_version::SupportedRoomVersion,
    },
    models::{
        matrix_account, matrix_device,
        matrix_receipt::{self, NewReceipt},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// The instant every built event is stamped with.
const CLOCK: FixedEventClock = FixedEventClock(1_700_000_000_123);

/// The device a [`User`] signs in with.
pub(super) const DEVICE: &str = "DEVICE1";

/// A user who can call the Matrix API.
#[derive(Clone, Debug)]
pub(super) struct User {
    /// The access token.
    pub(super) token: String,
    /// The Matrix user ID.
    pub(super) mxid: String,
    /// The account's primary key.
    pub(super) id: Uuid,
}

/// A token of `user_id` bound to the device `device_id`.
async fn token_for(pool: &PgPool, user_id: Uuid, device_id: &str) -> String {
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app fixture inserts");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user_id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token fixture inserts");
    let _device = matrix_device::upsert(pool, user_id, device_id, None)
        .await
        .expect("the device inserts");
    let bound = matrix_device::bind_token(pool, user_id, device_id, token.id)
        .await
        .expect("the token binds");
    assert!(bound, "the token was bound");
    token.token
}

/// The same user signed in on another device.
pub(super) async fn other_device(pool: &PgPool, user: &User, device_id: &str) -> User {
    User {
        token: token_for(pool, user.id, device_id).await,
        ..user.clone()
    }
}

/// A state with Matrix running, and two users: Alice and Bob.
#[derive(Debug)]
pub(super) struct World {
    /// The state requests run against.
    pub(super) state: AppState,
    /// One user.
    pub(super) alice: User,
    /// Another user.
    pub(super) bob: User,
}

/// A user named `nickname` with a Matrix account and a token bound to [`DEVICE`].
async fn user(pool: &PgPool, state: &AppState, nickname: &str) -> User {
    let account = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, account.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    User {
        token: token_for(pool, account.id, DEVICE).await,
        mxid: format!("@{nickname}:{}", state.config.matrix.server_name),
        id: account.id,
    }
}

/// A [`World`] over `pool`.
pub(super) async fn world(pool: &PgPool) -> World {
    let state = with_matrix(app_state(pool), pool);
    let alice = user(pool, &state, "sync_alice").await;
    let bob = user(pool, &state, "sync_bob").await;
    World { state, alice, bob }
}

/// The type of an event and, for a state event, its state key.
#[derive(Clone, Copy, Debug)]
pub(super) struct Slot<'a> {
    /// The event type.
    pub(super) kind: &'a str,
    /// The state key; `None` for a non-state event.
    pub(super) state_key: Option<&'a str>,
}

impl<'a> Slot<'a> {
    /// The slot of a non-state event of type `kind`.
    pub(super) const fn event(kind: &'a str) -> Self {
        Self {
            kind,
            state_key: None,
        }
    }

    /// The slot of a state event of type `kind` with `state_key`.
    pub(super) const fn state(kind: &'a str, state_key: &'a str) -> Self {
        Self {
            kind,
            state_key: Some(state_key),
        }
    }
}

/// A room built by the persist pipeline.
#[derive(Clone, Debug)]
pub(super) struct Room {
    /// The room ID.
    pub(super) id: String,
    /// The IDs of the events that set the room up: create, Alice's join, power levels, join rules.
    pub(super) setup: Vec<String>,
}

impl World {
    /// Persists `pdu` and returns its event ID, checking it was accepted.
    pub(super) async fn accept(&self, pdu: &Pdu) -> String {
        let outcome = persist_event(
            &self.state,
            SupportedRoomVersion::V11,
            pdu,
            PersistOptions::default(),
        )
        .await
        .expect("the event persists");
        let PersistOutcome::Persisted {
            event_id, verdict, ..
        } = outcome
        else {
            panic!("the event was already known");
        };
        assert_eq!(verdict, Verdict::Accepted, "{event_id} is accepted");
        event_id
    }

    /// Builds an event as `sender` on the room's current extremities, without persisting it.
    pub(super) async fn build(
        &self,
        room: &Room,
        sender: &str,
        slot: Slot<'_>,
        content: &Value,
    ) -> Pdu {
        build_event(
            &self.state,
            &CLOCK,
            &BuildRequest {
                room_id: &room.id,
                sender,
                event_type: slot.kind,
                state_key: slot.state_key,
                content,
                redacts: None,
            },
        )
        .await
        .expect("the event builds")
    }

    /// Sends an event as `sender`, built the way the server builds one, and returns its ID.
    pub(super) async fn send(
        &self,
        room: &Room,
        sender: &str,
        slot: Slot<'_>,
        content: &Value,
    ) -> String {
        let pdu = self.build(room, sender, slot, content).await;
        self.accept(&pdu).await
    }

    /// A room Alice created and joined, with power levels and public join rules.
    pub(super) async fn room(&self) -> Room {
        let signing = &self
            .state
            .matrix
            .as_deref()
            .expect("Matrix is enabled")
            .signing_key;
        let create = build_create_event(
            signing,
            &CLOCK,
            SupportedRoomVersion::V11,
            &self.alice.mxid,
            &json!({}),
        )
        .expect("the create event builds");
        sqlx::query(
            "INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)",
        )
        .bind(&create.room_id)
        .bind("11")
        .bind(&self.alice.mxid)
        .execute(&self.state.db)
        .await
        .map(drop)
        .expect("the room inserts");
        let created = self.accept(&create).await;
        let mut room = Room {
            id: create.room_id.clone(),
            setup: vec![created],
        };
        let alice = self.alice.mxid.as_str();
        let joined = self.join(&room, alice).await;
        let power = self
            .send(
                &room,
                alice,
                Slot::state("m.room.power_levels", ""),
                &json!({"users": {alice: 100}}),
            )
            .await;
        let rules = self
            .send(
                &room,
                alice,
                Slot::state("m.room.join_rules", ""),
                &json!({"join_rule": "public"}),
            )
            .await;
        room.setup.extend([joined, power, rules]);
        room
    }

    /// Has `member` join `room`; returns the join event's ID.
    pub(super) async fn join(&self, room: &Room, member: &str) -> String {
        self.send(
            room,
            member,
            Slot::state("m.room.member", member),
            &json!({"membership": "join"}),
        )
        .await
    }

    /// Has `sender` send a text message `body` to `room`; returns its event ID.
    pub(super) async fn message(&self, room: &Room, sender: &str, body: &str) -> String {
        self.send(
            room,
            sender,
            Slot::event("m.room.message"),
            &json!({"msgtype": "m.text", "body": body}),
        )
        .await
    }

    /// Sets the topic of `room` as Alice; returns the event's ID.
    pub(super) async fn topic(&self, room: &Room, topic: &str) -> String {
        self.send(
            room,
            &self.alice.mxid,
            Slot::state("m.room.topic", ""),
            &json!({"topic": topic}),
        )
        .await
    }
}

/// `GET /_matrix/client/v3/sync?{query}` as `who`.
pub(super) async fn sync(state: &AppState, who: &User, query: &str) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let request = Request::get(format!("/_matrix/client/v3/sync?{query}"))
        .header(AUTHORIZATION, format!("Bearer {}", who.token))
        .body(Body::empty())
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A successful sync of `who` from `since` (none for an initial sync) with `extra` parameters.
pub(super) async fn ok_sync(
    state: &AppState,
    who: &User,
    since: Option<&str>,
    extra: &str,
) -> Value {
    let query = since.map_or_else(
        || extra.to_owned(),
        |token| format!("{extra}&since={token}"),
    );
    let (status, body) = sync(state, who, &query).await;
    assert_eq!(status, StatusCode::OK, "sync answered {body}");
    body
}

/// The `next_batch` of a sync answer.
pub(super) fn next_batch(body: &Value) -> String {
    body["next_batch"]
        .as_str()
        .expect("a next_batch")
        .to_owned()
}

/// The `rooms.join` entry of `room`, `Null` when the answer has none.
pub(super) fn joined<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &body["rooms"]["join"][room.id.as_str()]
}

/// The event IDs of a list of events, in order.
pub(super) fn ids(events: &Value) -> Vec<String> {
    events
        .as_array()
        .expect("a list of events")
        .iter()
        .map(|event| event["event_id"].as_str().expect("an event id").to_owned())
        .collect()
}

/// The event IDs of the timeline of `room` in the answer.
pub(super) fn timeline_ids(body: &Value, room: &Room) -> Vec<String> {
    ids(&joined(body, room)["timeline"]["events"])
}

/// The event IDs of the state of `room` in the answer, sorted.
pub(super) fn state_ids(body: &Value, room: &Room) -> Vec<String> {
    let mut found = ids(&joined(body, room)["state"]["events"]);
    found.sort();
    found
}

/// The query parameter `filter` carrying the inline filter `filter`.
pub(super) fn filter_query(filter: &Value) -> String {
    let text: String =
        url::form_urlencoded::byte_serialize(filter.to_string().as_bytes()).collect();
    format!("filter={text}")
}

/// `names` sorted, for comparing with [`state_ids`].
pub(super) fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// Alice's room with Bob joined to it.
pub(super) async fn shared_room(world: &World) -> Room {
    let mut room = world.room().await;
    let joined = world.join(&room, &world.bob.mxid).await;
    room.setup.push(joined);
    room
}

/// Runs the push evaluation job of `event_id` and returns how many rows it stored.
pub(super) async fn push(world: &World, event_id: &str) -> usize {
    evaluate_event(&world.state, event_id)
        .await
        .expect("the push evaluation runs")
}

/// Has `user` read up to `event_id` in `room` with an unthreaded receipt of `receipt_type`.
pub(super) async fn read_to(
    world: &World,
    room: &Room,
    user: &User,
    receipt_type: &str,
    event_id: &str,
) {
    store_receipt(
        world,
        &NewReceipt {
            room_id: &room.id,
            user_id: &user.mxid,
            receipt_type,
            thread_id: "",
            event_id,
            ts: 1_700_000_000_000,
        },
    )
    .await;
}

/// Has `user` read up to `event_id` in the thread `thread_id` of `room` with an `m.read` receipt.
pub(super) async fn read_thread_to(
    world: &World,
    room: &Room,
    user: &User,
    thread_id: &str,
    event_id: &str,
) {
    store_receipt(
        world,
        &NewReceipt {
            room_id: &room.id,
            user_id: &user.mxid,
            receipt_type: "m.read",
            thread_id,
            event_id,
            ts: 1_700_000_000_000,
        },
    )
    .await;
}

/// Stores `receipt` and checks that it moved forwards.
async fn store_receipt(world: &World, receipt: &NewReceipt<'_>) {
    let moved = matrix_receipt::advance(&world.state.db, receipt)
        .await
        .expect("the receipt is stored");
    assert!(moved.is_some(), "the receipt moved forwards");
}

/// The `unread_notifications` of `room` in a sync answer.
pub(super) fn unread<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &joined(body, room)["unread_notifications"]
}

/// An `unread_notifications` object with the two counts.
pub(super) fn counts(notifications: i64, highlights: i64) -> Value {
    json!({"notification_count": notifications, "highlight_count": highlights})
}
