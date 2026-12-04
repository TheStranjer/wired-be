//! Fixtures the history endpoint tests share: callers, a room's timeline and requests.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use ruma::{EventId, events::StateEventType};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::{
    matrix::{client::messages::router, state::StateMap, sync::token::TopologicalToken},
    models::{
        matrix_account, matrix_device,
        matrix_event::{self, MatrixEvent, NewMatrixEvent},
        matrix_room_state::{StateChange, apply_current_state_delta},
        matrix_state_group,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// The room most tests use.
pub(in crate::matrix::client) const ROOM: &str = "!history:example.test";

/// The timestamp of a timeline's first event, in milliseconds.
pub(in crate::matrix::client) const START_TS: i64 = 1_700_000_000_000;

/// The milliseconds between the timestamps of consecutive events.
pub(in crate::matrix::client) const TS_STEP: i64 = 1_000;

/// A user who can call the Matrix API.
#[derive(Clone, Debug)]
pub(in crate::matrix::client) struct Caller {
    /// The access token string.
    pub(in crate::matrix::client) token: String,
    /// The Matrix user ID.
    pub(in crate::matrix::client) mxid: String,
    /// The account's primary key.
    pub(in crate::matrix::client) id: Uuid,
}

/// A user named `nickname` with a Matrix account and a token bound to a device.
pub(in crate::matrix::client) async fn caller(
    pool: &PgPool,
    state: &AppState,
    nickname: &str,
) -> Caller {
    let user = local_user(pool, nickname).await;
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token fixture inserts");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("the device inserts");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("the token binds");
    assert!(bound, "the token was bound");
    Caller {
        token: token.token,
        mxid: format!("@{nickname}:{}", state.config.matrix.server_name),
        id: user.id,
    }
}

/// The fields that make up one event of a [`Timeline`].
#[derive(Clone, Debug)]
pub(in crate::matrix::client) struct Spec<'a> {
    /// The event's name, its ID without the `$`.
    pub(in crate::matrix::client) name: &'a str,
    /// The event type.
    pub(in crate::matrix::client) kind: &'a str,
    /// The state key; `None` for a non-state event.
    pub(in crate::matrix::client) state_key: Option<&'a str>,
    /// The sender's user ID.
    pub(in crate::matrix::client) sender: &'a str,
    /// The event content.
    pub(in crate::matrix::client) content: Value,
}

/// A room timeline written the way the persist pipeline will: events, state
/// groups, the event-to-state links and the current-state tables.
#[derive(Debug)]
pub(in crate::matrix::client) struct Timeline {
    /// The test database pool.
    pool: PgPool,
    /// The room.
    room: String,
    /// The current state.
    state: StateMap,
    /// The state group after the last event.
    group: i64,
    /// The next event's `origin_server_ts`.
    clock: i64,
    /// The depth of the last event.
    depth: i64,
}

impl Timeline {
    /// A new room of version 11 with an empty state, created by `creator`.
    pub(in crate::matrix::client) async fn new(pool: &PgPool, room: &str, creator: &str) -> Self {
        sqlx::query(
            "INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)",
        )
        .bind(room)
        .bind("11")
        .bind(creator)
        .execute(pool)
        .await
        .map(drop)
        .expect("the room inserts");
        let mut conn = pool.acquire().await.expect("a connection");
        let group = matrix_state_group::store_delta(&mut conn, room, None, &StateMap::new())
            .await
            .expect("the empty group stores");
        Self {
            pool: pool.clone(),
            room: room.to_owned(),
            state: StateMap::new(),
            group,
            clock: START_TS,
            depth: 0,
        }
    }

    /// Stores the event `spec` and returns its row.
    async fn insert(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        let sent_at = self.clock;
        self.clock += TS_STEP;
        self.depth += 1;
        let mut pdu = json!({
            "type": spec.kind,
            "room_id": self.room,
            "sender": spec.sender,
            "origin_server_ts": sent_at,
            "content": spec.content,
        });
        if let (Some(key), Some(object)) = (spec.state_key, pdu.as_object_mut()) {
            object.extend([("state_key".to_owned(), Value::from(key))]);
        }
        let id = format!("${}", spec.name);
        let new = NewMatrixEvent {
            event_id: &id,
            room_id: &self.room,
            kind: spec.kind,
            state_key: spec.state_key,
            sender: spec.sender,
            origin_server_ts: sent_at,
            depth: self.depth,
            topological_ordering: self.depth,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = self.pool.acquire().await.expect("a connection");
        matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts")
            .expect("the event is new")
    }

    /// Stores a state event: a new group after the current one.
    pub(in crate::matrix::client) async fn state(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        let event = self.insert(spec).await;
        let key = (
            StateEventType::from(spec.kind),
            spec.state_key.unwrap_or_default().to_owned(),
        );
        let named = EventId::parse(&event.event_id).expect("a valid event id");
        let changes = StateMap::from([(key, named)]);
        let mut conn = self.pool.acquire().await.expect("a connection");
        let after =
            matrix_state_group::store_delta(&mut conn, &self.room, Some(self.group), &changes)
                .await
                .expect("the group stores");
        matrix_state_group::set_event_state(&mut *conn, &event.event_id, self.group, after)
            .await
            .expect("the state links");
        self.group = after;
        self.state.extend(changes);
        self.sync_current().await;
        event
    }

    /// Stores a text message `name` from `sender` in the current state.
    pub(in crate::matrix::client) async fn message(
        &mut self,
        name: &str,
        sender: &str,
    ) -> MatrixEvent {
        let spec = Spec {
            name,
            kind: "m.room.message",
            state_key: None,
            sender,
            content: json!({"msgtype": "m.text", "body": name}),
        };
        self.event(&spec).await
    }

    /// Stores the non-state event `spec` in the current state.
    pub(in crate::matrix::client) async fn event(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        let event = self.insert(spec).await;
        matrix_state_group::set_event_state(&self.pool, &event.event_id, self.group, self.group)
            .await
            .expect("the state links");
        event
    }

    /// Sets `user`'s membership to `membership`, the change made by `user` itself.
    pub(in crate::matrix::client) async fn member(
        &mut self,
        name: &str,
        user: &str,
        membership: &str,
    ) -> MatrixEvent {
        self.state(&Spec {
            name,
            kind: "m.room.member",
            state_key: Some(user),
            sender: user,
            content: json!({"membership": membership}),
        })
        .await
    }

    /// Sets the room's history visibility to `setting`, sent by `sender`.
    pub(in crate::matrix::client) async fn visibility(
        &mut self,
        name: &str,
        sender: &str,
        setting: &str,
    ) -> MatrixEvent {
        self.state(&Spec {
            name,
            kind: "m.room.history_visibility",
            state_key: Some(""),
            sender,
            content: json!({"history_visibility": setting}),
        })
        .await
    }

    /// Writes the whole current state to the current-state tables.
    async fn sync_current(&self) {
        let slots: Vec<(String, String, String)> = self
            .state
            .iter()
            .map(|((kind, key), id)| (kind.to_string(), key.clone(), id.to_string()))
            .collect();
        let changes: Vec<StateChange<'_>> = slots
            .iter()
            .map(|(kind, key, id)| StateChange {
                kind,
                state_key: key,
                event_id: Some(id.as_str()),
            })
            .collect();
        let mut tx = self.pool.begin().await.expect("a transaction");
        apply_current_state_delta(&mut tx, &self.room, &changes)
            .await
            .expect("the delta applies");
        tx.commit().await.expect("the transaction commits");
    }
}

/// `text` percent-encoded for a query string.
pub(in crate::matrix::client) fn encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// Sends a `GET` of `path` (with its query) to `/_matrix/client`, with `token` when given.
pub(in crate::matrix::client) async fn get(
    state: &AppState,
    path: &str,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let mut builder = Request::get(format!("/_matrix/client{path}"));
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder.body(Body::empty()).expect("the request is valid");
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

/// Asserts a Matrix error answer's status and `errcode`.
pub(in crate::matrix::client) fn assert_error(
    answer: &(StatusCode, Value),
    status: StatusCode,
    errcode: &str,
) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
}

/// The `event_id` of each event of the JSON list `events`.
pub(in crate::matrix::client) fn ids(events: &Value) -> Vec<String> {
    events.as_array().map_or_default(|list| {
        list.iter()
            .filter_map(|event| event["event_id"].as_str().map(str::to_owned))
            .collect()
    })
}

/// Three users and a room they share, with its first events stored.
#[derive(Debug)]
pub(in crate::matrix::client) struct Scene {
    /// The state the requests run against.
    pub(in crate::matrix::client) state: AppState,
    /// The room's creator, joined from the start.
    pub(in crate::matrix::client) alice: Caller,
    /// A user who may join later.
    pub(in crate::matrix::client) bob: Caller,
    /// Another user who may join later.
    pub(in crate::matrix::client) carol: Caller,
    /// The room's timeline: `$create` and `$alice_join` are stored.
    pub(in crate::matrix::client) timeline: Timeline,
}

/// A [`Scene`] over `pool`.
pub(in crate::matrix::client) async fn scene(pool: &PgPool) -> Scene {
    let state = app_state(pool);
    let alice = caller(pool, &state, "hist_alice").await;
    let bob = caller(pool, &state, "hist_bob").await;
    let carol = caller(pool, &state, "hist_carol").await;
    let mut timeline = Timeline::new(pool, ROOM, &alice.mxid).await;
    let _create = timeline
        .state(&Spec {
            name: "create",
            kind: "m.room.create",
            state_key: Some(""),
            sender: &alice.mxid,
            content: json!({"room_version": "11"}),
        })
        .await;
    let _join = timeline.member("alice_join", &alice.mxid, "join").await;
    Scene {
        state,
        alice,
        bob,
        carol,
        timeline,
    }
}

/// The `/messages` token of the position of `event`: just after it.
pub(in crate::matrix::client) fn token_of(event: &MatrixEvent) -> String {
    token_offset(event, 0, 0)
}

/// The `/messages` token just below `event`, what a backwards page ending on it hands out.
pub(in crate::matrix::client) fn token_below(event: &MatrixEvent) -> String {
    token_offset(event, 0, 1)
}

/// The `/messages` token of `event`'s position less `depth` and `stream`.
pub(in crate::matrix::client) fn token_offset(
    event: &MatrixEvent,
    depth: i64,
    stream: i64,
) -> String {
    TopologicalToken {
        topological: u64::try_from(event.topological_ordering - depth).expect("a positive depth"),
        stream: u64::try_from(event.stream_ordering - stream).expect("a positive stream ordering"),
    }
    .to_string()
}
