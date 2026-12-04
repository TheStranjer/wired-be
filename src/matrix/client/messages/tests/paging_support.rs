//! Fixtures of the `/messages` tests: a room written the way the persist
//! pipeline will write it, the accounts of its people, and a request helper.

use axum::{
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
    matrix::{client::messages::router, state::StateMap},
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

/// The room every test uses, as a path segment.
const ROOM_PATH: &str = "%21room%3Ahome.test";
/// The room every test uses.
pub(super) const ROOM: &str = "!room:home.test";

/// An event to store in a [`Timeline`].
pub(super) struct Draft<'a> {
    /// The event's name; its ID is `$` and the name.
    pub(super) name: &'a str,
    /// The event type.
    pub(super) kind: &'a str,
    /// The state key; `None` for an event that is not a state event.
    pub(super) key: Option<&'a str>,
    /// The sender's Matrix user ID.
    pub(super) sender: &'a str,
    /// The event's content.
    pub(super) content: Value,
}

/// Where a stored event goes in the timeline.
#[derive(Clone, Copy, Default)]
struct Placement {
    /// The topological ordering; after the last event when `None`.
    depth: Option<i64>,
    /// Whether the event takes a backfill (negative) stream ordering.
    backfilled: bool,
}

/// A room written event by event, with its state groups and current state.
pub(super) struct Timeline {
    /// The test database pool.
    pool: PgPool,
    /// The state group after the last event.
    group: i64,
    /// The next event's timestamp, also used as its topological ordering.
    ts: i64,
}

impl Timeline {
    /// A new, empty room created by `creator`.
    pub(super) async fn new(pool: &PgPool, creator: &str) -> Self {
        let _unused = sqlx::query(
            "INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, '11', $2)",
        )
        .bind(ROOM)
        .bind(creator)
        .execute(pool)
        .await
        .expect("the room inserts");
        let mut conn = pool.acquire().await.expect("a connection");
        let group = matrix_state_group::store_delta(&mut conn, ROOM, None, &StateMap::new())
            .await
            .expect("the empty group stores");
        Self {
            pool: pool.clone(),
            group,
            ts: 1_000,
        }
    }

    /// Stores one event with the room's current state as its state before.
    async fn insert(&mut self, draft: &Draft<'_>) -> MatrixEvent {
        self.insert_at(draft, Placement::default()).await
    }

    /// Stores one event where `placement` says.
    async fn insert_at(&mut self, draft: &Draft<'_>, placement: Placement) -> MatrixEvent {
        let Placement { depth, backfilled } = placement;
        let (name, kind, key, sender) = (draft.name, draft.kind, draft.key, draft.sender);
        let content = &draft.content;
        self.ts += 1;
        let id = format!("${name}");
        let mut pdu = json!({
            "type": kind,
            "room_id": ROOM,
            "sender": sender,
            "origin_server_ts": self.ts,
            "content": content,
        });
        if let (Some(key), Some(map)) = (key, pdu.as_object_mut()) {
            drop(map.insert("state_key".to_owned(), json!(key)));
        }
        let new = NewMatrixEvent {
            event_id: &id,
            room_id: ROOM,
            kind,
            state_key: key,
            sender,
            origin_server_ts: self.ts,
            depth: depth.unwrap_or(self.ts),
            topological_ordering: depth.unwrap_or(self.ts),
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = self.pool.acquire().await.expect("a connection");
        let stored = if backfilled {
            matrix_event::insert_backfilled(&mut conn, &new).await
        } else {
            matrix_event::insert(&mut conn, &new).await
        };
        stored
            .expect("the event inserts")
            .expect("the event is new")
    }

    /// Stores a state event and moves the room's state to it.
    pub(super) async fn state(&mut self, draft: &Draft<'_>) -> MatrixEvent {
        let (name, kind) = (draft.name, draft.kind);
        let key = draft.key.expect("a state event has a state key");
        let event = self.insert(draft).await;
        let id = format!("${name}");
        let mut conn = self.pool.acquire().await.expect("a connection");
        let changes = StateMap::from([(
            (StateEventType::from(kind), key.to_owned()),
            EventId::parse(&id).expect("a valid event id"),
        )]);
        let after = matrix_state_group::store_delta(&mut conn, ROOM, Some(self.group), &changes)
            .await
            .expect("the group stores");
        matrix_state_group::set_event_state(&mut *conn, &id, self.group, after)
            .await
            .expect("the state links");
        self.group = after;
        let slot = [StateChange {
            kind,
            state_key: key,
            event_id: Some(&id),
        }];
        apply_current_state_delta(&mut conn, ROOM, &slot)
            .await
            .expect("the delta applies");
        event
    }

    /// Stores the membership event of `user`, sent by `sender`.
    pub(super) async fn member(
        &mut self,
        name: &str,
        user: &str,
        sender: &str,
        membership: &str,
    ) -> MatrixEvent {
        let draft = Draft {
            name,
            kind: "m.room.member",
            key: Some(user),
            sender,
            content: json!({"membership": membership, "displayname": name}),
        };
        self.state(&draft).await
    }

    /// Stores a text message `name` from `sender`; its body is `name`.
    pub(super) async fn message(&mut self, name: &str, sender: &str) -> MatrixEvent {
        let draft = Draft {
            name,
            kind: "m.room.message",
            key: None,
            sender,
            content: json!({"msgtype": "m.text", "body": name}),
        };
        let event = self.insert(&draft).await;
        let mut conn = self.pool.acquire().await.expect("a connection");
        matrix_state_group::set_event_state(&mut *conn, &event.event_id, self.group, self.group)
            .await
            .expect("the state links");
        event
    }

    /// Stores a text message `name` from `sender` at topological ordering `depth`.
    ///
    /// The depth need not follow the stream order: a fork persisted out of
    /// order, or a gap filled later, puts an event at any depth.
    pub(super) async fn message_at(&mut self, name: &str, sender: &str, depth: i64) -> MatrixEvent {
        let placement = Placement {
            depth: Some(depth),
            backfilled: false,
        };
        self.message_placed(name, sender, placement).await
    }

    /// Stores a backfilled text message, at a negative stream ordering and `depth`.
    pub(super) async fn backfilled_at(
        &mut self,
        name: &str,
        sender: &str,
        depth: i64,
    ) -> MatrixEvent {
        let placement = Placement {
            depth: Some(depth),
            backfilled: true,
        };
        self.message_placed(name, sender, placement).await
    }

    /// Stores a text message where `placement` says.
    async fn message_placed(
        &mut self,
        name: &str,
        sender: &str,
        placement: Placement,
    ) -> MatrixEvent {
        let draft = Draft {
            name,
            kind: "m.room.message",
            key: None,
            sender,
            content: json!({"msgtype": "m.text", "body": name}),
        };
        let event = self.insert_at(&draft, placement).await;
        let mut conn = self.pool.acquire().await.expect("a connection");
        matrix_state_group::set_event_state(&mut *conn, &event.event_id, self.group, self.group)
            .await
            .expect("the state links");
        event
    }

    /// Marks the stored event `event_id` as soft-failed.
    pub(super) async fn soft_fail(&self, event_id: &str) {
        let _unused =
            sqlx::query("UPDATE matrix_events SET soft_failed = true WHERE event_id = $1")
                .bind(event_id)
                .execute(&self.pool)
                .await
                .expect("the update runs");
    }

    /// Marks the stored event `event_id` as an outlier.
    pub(super) async fn make_outlier(&self, event_id: &str) {
        let _unused = sqlx::query("UPDATE matrix_events SET outlier = true WHERE event_id = $1")
            .bind(event_id)
            .execute(&self.pool)
            .await
            .expect("the update runs");
    }

    /// Marks the stored event `event_id` as rejected.
    pub(super) async fn reject(&self, event_id: &str) {
        let _unused = sqlx::query(
            "UPDATE matrix_events SET rejected_reason = 'failed auth' WHERE event_id = $1",
        )
        .bind(event_id)
        .execute(&self.pool)
        .await
        .expect("the update runs");
    }
}

/// A Matrix account: its access token and its `WiredBE` user ID.
pub(super) struct Account {
    /// The bearer token.
    pub(super) token: String,
    /// The account's row ID.
    pub(super) id: Uuid,
}

/// Issues an access token for `user_id` and returns it with its row ID.
async fn issue_token(pool: &PgPool, user_id: Uuid) -> (String, Uuid) {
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
    .expect("app");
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
    .expect("token");
    (token.token, token.id)
}

/// A Matrix account named `nickname`.
async fn account(pool: &PgPool, nickname: &str) -> Account {
    let user = local_user(pool, nickname).await;
    let (token, token_id) = issue_token(pool, user.id).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Account { token, id: user.id }
}

/// The people of the tests and the state they talk to.
pub(super) struct World {
    /// The state under test.
    pub(super) state: AppState,
    /// Alice, who creates the room.
    pub(super) alice: Account,
    /// Bob.
    pub(super) bob: Account,
    /// Carol.
    pub(super) carol: Account,
    /// Erin, who is never in the room.
    pub(super) erin: Account,
}

impl World {
    /// The accounts, on a database `pool`.
    pub(super) async fn new(pool: &PgPool) -> Self {
        Self {
            state: app_state(pool),
            alice: account(pool, "alice").await,
            bob: account(pool, "bob").await,
            carol: account(pool, "carol").await,
            erin: account(pool, "erin").await,
        }
    }

    /// The Matrix user ID of the local account `name`.
    pub(super) fn who(&self, name: &str) -> String {
        format!("@{name}:{}", self.state.config.matrix.server_name)
    }

    /// A room created and joined by Alice, with `visibility` set before she joins.
    pub(super) async fn room(&self, pool: &PgPool, visibility: Option<&str>) -> Timeline {
        let alice = self.who("alice");
        let mut room = Timeline::new(pool, &alice).await;
        let create = Draft {
            name: "create",
            kind: "m.room.create",
            key: Some(""),
            sender: &alice,
            content: json!({"room_version": "11"}),
        };
        let _create = room.state(&create).await;
        if let Some(setting) = visibility {
            let history = Draft {
                name: "history",
                kind: "m.room.history_visibility",
                key: Some(""),
                sender: &alice,
                content: json!({"history_visibility": setting}),
            };
            let _history = room.state(&history).await;
        }
        let _join = room.member("alice_join", &alice, &alice, "join").await;
        room
    }

    /// `GET`s the messages of the test room with `token` and `query`; an empty token sends none.
    pub(super) async fn get(&self, token: &str, query: &str) -> (StatusCode, Value) {
        self.fetch(token, &format!("/v3/rooms/{ROOM_PATH}/messages?{query}"))
            .await
    }

    /// The body of a 200 answer to the `/context` of event `$name` with `query`.
    pub(super) async fn context(&self, token: &str, name: &str, query: &str) -> Value {
        let uri = format!("/v3/rooms/{ROOM_PATH}/context/%24{name}?{query}");
        let (status, body) = self.fetch(token, &uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Every page of a backwards walk from `from`, `limit` events at a time.
    ///
    /// It stops at the page without an `end`, and fails if none comes.
    pub(super) async fn walk_back(&self, from: Option<&str>, limit: usize) -> Vec<Value> {
        let mut query = format!("dir=b&limit={limit}");
        if let Some(token) = from {
            query = format!("{query}&from={}", encode(token));
        }
        let mut pages = Vec::new();
        for _ in 0..40 {
            let body = self.ok(&self.alice.token, &query).await;
            let end = body["end"].as_str().map(encode);
            pages.push(body);
            let Some(next) = end else {
                return pages;
            };
            query = format!("dir=b&limit={limit}&from={next}");
        }
        panic!("the walk never ended: {pages:?}");
    }

    /// `GET`s `uri` with `token`; an empty token sends none.
    async fn fetch(&self, token: &str, uri: &str) -> (StatusCode, Value) {
        let mut builder = Request::get(uri);
        if !token.is_empty() {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router()
            .with_state(self.state.clone())
            .oneshot(builder.body(Body::empty()).expect("a request"))
            .await
            .expect("a response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("a body")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The body of a 200 answer to `query`.
    pub(super) async fn ok(&self, token: &str, query: &str) -> Value {
        let (status, body) = self.get(token, query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

/// The event IDs of a response's `chunk`, without their `$`.
pub(super) fn chunk_ids(body: &Value) -> Vec<String> {
    event_ids(&body["chunk"])
}

/// The events of all of `pages`, in order, without their `$`.
pub(super) fn walked(pages: &[Value]) -> Vec<String> {
    pages.iter().flat_map(chunk_ids).collect()
}

/// The event IDs of a response's `state`, without their `$`.
pub(super) fn state_ids(body: &Value) -> Vec<String> {
    event_ids(&body["state"])
}

/// The IDs of the events in the JSON array `events`, without their `$`.
fn event_ids(events: &Value) -> Vec<String> {
    events
        .as_array()
        .expect("an array of events")
        .iter()
        .map(|event| {
            let id = event["event_id"].as_str().expect("an event id");
            id.trim_start_matches('$').to_owned()
        })
        .collect()
}

/// `text` as a query string value.
pub(super) fn encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}
