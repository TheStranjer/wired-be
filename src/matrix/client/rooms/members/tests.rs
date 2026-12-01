//! Tests of the member listing endpoints, through the area's router.

mod partial;

use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use ruma::EventId;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;
use crate::{
    matrix::state::StateMap,
    models::{
        matrix_account, matrix_device,
        matrix_event::NewMatrixEvent,
        matrix_room_state::{StateChange, apply_current_state_delta},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
    test_support::app_state,
};

/// The room every test uses, as a path segment.
const ROOM_PATH: &str = "%21room%3Ahome.test";
/// The room every test uses.
const ROOM: &str = "!room:home.test";
/// A user of another server, invited to the room.
const EVE: &str = "@eve:remote.test";

/// One event to store in a [`Timeline`].
struct Spec<'a> {
    /// The event's name, its ID without the `$`.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key.
    key: &'a str,
    /// The sender's user ID.
    sender: &'a str,
    /// The event content.
    content: Value,
}

/// A room written the way the persist pipeline will: events, groups and current state.
struct Timeline {
    /// The test database pool.
    pool: PgPool,
    /// The state group after the last event.
    group: i64,
    /// The next event's timestamp.
    ts: i64,
}

impl Timeline {
    /// A new, empty room.
    async fn new(pool: &PgPool, creator: &str) -> Self {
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

    /// Stores a state event and moves the room's state to it.
    async fn state(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        self.ts += 1;
        let id = format!("${}", spec.name);
        let pdu = json!({
            "type": spec.kind,
            "room_id": ROOM,
            "sender": spec.sender,
            "state_key": spec.key,
            "origin_server_ts": self.ts,
            "content": spec.content,
        });
        let new = NewMatrixEvent {
            event_id: &id,
            room_id: ROOM,
            kind: spec.kind,
            state_key: Some(spec.key),
            sender: spec.sender,
            origin_server_ts: self.ts,
            depth: self.ts,
            topological_ordering: self.ts,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = self.pool.acquire().await.expect("a connection");
        let event = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts")
            .expect("the event is new");
        let changes = StateMap::from([(
            (StateEventType::from(spec.kind), spec.key.to_owned()),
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
            kind: spec.kind,
            state_key: spec.key,
            event_id: Some(&id),
        }];
        apply_current_state_delta(&mut conn, ROOM, &slot)
            .await
            .expect("the delta applies");
        event
    }

    /// Stores a membership event of `user` with only a `membership`, sent by `sender`.
    async fn plain(
        &mut self,
        name: &str,
        user: &str,
        sender: &str,
        membership: &str,
    ) -> MatrixEvent {
        self.member(name, user, sender, json!({"membership": membership}))
            .await
    }

    /// Stores the membership event of `user`, sent by `sender`.
    async fn member(
        &mut self,
        name: &str,
        user: &str,
        sender: &str,
        content: Value,
    ) -> MatrixEvent {
        self.state(&Spec {
            name,
            kind: "m.room.member",
            key: user,
            sender,
            content,
        })
        .await
    }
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

/// A Matrix account named `nickname`; returns its access token.
async fn account(pool: &PgPool, nickname: &str) -> String {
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
    token
}

/// The test room's story, and the tokens of the people in it.
struct World {
    /// The state under test.
    state: AppState,
    /// Alice's token: creator, joined throughout.
    alice: String,
    /// Bob's token: joins, stays.
    bob: String,
    /// Carol's token: joins, then leaves.
    carol: String,
    /// Dave's token: only invited.
    dave: String,
    /// Erin's token: never in the room.
    erin: String,
    /// The stream position of the create event.
    created: u64,
    /// The stream position of Alice's join.
    alice_joined: u64,
    /// The stream position of Bob's join.
    bob_joined: u64,
    /// The stream position of Carol's leave.
    carol_left: u64,
    /// The stream position of the last event.
    last: u64,
}

/// A stream position as the token type holds it.
fn position(event: &MatrixEvent) -> u64 {
    u64::try_from(event.stream_ordering).expect("a position")
}

/// The sync token whose rooms position is `rooms`.
fn token_at(rooms: u64) -> StreamToken {
    StreamToken {
        rooms,
        ..StreamToken::default()
    }
}

/// The stream positions of the events the tests point at.
struct Positions {
    /// The position of the create event.
    created: u64,
    /// The position of Alice's join.
    alice_joined: u64,
    /// The position of Bob's join.
    bob_joined: u64,
    /// The position of Carol's leave.
    carol_left: u64,
    /// The position of the last event.
    last: u64,
}

/// Writes the test room's events, with `visibility` set before anyone joins.
async fn write_room(pool: &PgPool, server: &str, visibility: Option<&str>) -> Positions {
    let who = |name: &str| format!("@{name}:{server}");
    let mut room = Timeline::new(pool, &who("alice")).await;
    let create = room
        .state(&Spec {
            name: "create",
            kind: "m.room.create",
            key: "",
            sender: &who("alice"),
            content: json!({"room_version": "11"}),
        })
        .await;
    if let Some(setting) = visibility {
        let _history = room
            .state(&Spec {
                name: "history",
                kind: "m.room.history_visibility",
                key: "",
                sender: &who("alice"),
                content: json!({"history_visibility": setting}),
            })
            .await;
    }
    let alice_join = room
        .member(
            "alice_join",
            &who("alice"),
            &who("alice"),
            json!({"membership": "join", "displayname": "Alice"}),
        )
        .await;
    let bob_join = room
        .member(
            "bob_join",
            &who("bob"),
            &who("bob"),
            json!({"membership": "join", "displayname": "Bob", "avatar_url": "mxc://a/b"}),
        )
        .await;
    let carol = who("carol");
    let alice = who("alice");
    let _carol_join = room.plain("carol_join", &carol, &carol, "join").await;
    let carol_leave = room.plain("carol_leave", &carol, &carol, "leave").await;
    let _dave_invite = room
        .plain("dave_invite", &who("dave"), &alice, "invite")
        .await;
    let eve_invite = room.plain("eve_invite", EVE, &alice, "invite").await;
    Positions {
        created: position(&create),
        alice_joined: position(&alice_join),
        bob_joined: position(&bob_join),
        carol_left: position(&carol_leave),
        last: position(&eve_invite),
    }
}

impl World {
    /// Writes the room and the accounts of its people.
    ///
    /// Alice creates and joins, Bob and Carol join, Carol leaves, then Dave
    /// and Eve are invited. `visibility` is a history visibility set before
    /// anyone joins.
    async fn build(pool: &PgPool, visibility: Option<&str>) -> Self {
        let state = app_state(pool);
        let alice = account(pool, "alice").await;
        let bob = account(pool, "bob").await;
        let carol = account(pool, "carol").await;
        let dave = account(pool, "dave").await;
        let erin = account(pool, "erin").await;
        let server = state.config.matrix.server_name.clone();
        let positions = write_room(pool, &server, visibility).await;
        Self {
            state,
            alice,
            bob,
            carol,
            dave,
            erin,
            created: positions.created,
            alice_joined: positions.alice_joined,
            bob_joined: positions.bob_joined,
            carol_left: positions.carol_left,
            last: positions.last,
        }
    }

    /// The Matrix user ID of the local account `name`.
    fn who(&self, name: &str) -> String {
        format!("@{name}:{}", self.state.config.matrix.server_name)
    }

    /// `GET`s `path` of the test room with `token`; an empty token sends none.
    async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        let mut builder = Request::get(format!("/v3/rooms/{ROOM_PATH}/{path}"));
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

    /// The pairs `members` lists for `token` with `query` appended; asserts a 200.
    async fn members_of(&self, token: &str, query: &str) -> Vec<(String, String)> {
        let (status, body) = self.get(token, &format!("members{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Self::listed(&body)
    }

    /// The sorted `(user ID, membership)` pairs a `members` answer lists.
    fn listed(body: &Value) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = body["chunk"]
            .as_array()
            .expect("a chunk")
            .iter()
            .map(|event| {
                (
                    event["state_key"].as_str().unwrap_or_default().to_owned(),
                    event["content"]["membership"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        pairs.sort();
        pairs
    }

    /// The sorted pairs for `(name, membership)` entries; a name with `@` is a full user ID.
    fn expected(&self, entries: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = entries
            .iter()
            .map(|(name, membership)| {
                let id = if name.starts_with('@') {
                    (*name).to_owned()
                } else {
                    self.who(name)
                };
                (id, (*membership).to_owned())
            })
            .collect();
        pairs.sort();
        pairs
    }
}

/// Asserts a refusal's status and `errcode`.
fn assert_rejected(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// A joined caller lists every member event, in client format.
#[tokio::test]
async fn a_joined_caller_lists_the_current_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let (status, body) = world.get(&world.alice, "members").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        World::listed(&body),
        world.expected(&[
            ("alice", "join"),
            ("bob", "join"),
            ("carol", "leave"),
            ("dave", "invite"),
            (EVE, "invite"),
        ]),
        "every membership"
    );
    let bob = body["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .find(|event| event["state_key"] == world.who("bob"))
        .expect("Bob's event");
    assert_eq!(bob["event_id"], "$bob_join", "event id");
    assert_eq!(bob["type"], "m.room.member", "type");
    assert_eq!(bob["room_id"], ROOM, "room id");
    assert_eq!(bob["sender"], world.who("bob"), "sender");
    assert_eq!(bob["content"]["displayname"], "Bob", "content");
    assert!(bob["unsigned"]["age"].is_number(), "unsigned age");
}

/// `membership` keeps only the matching members.
#[tokio::test]
async fn membership_keeps_the_matching_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    assert_eq!(
        world.members_of(&world.alice, "?membership=join").await,
        world.expected(&[("alice", "join"), ("bob", "join")]),
        "joined only"
    );
    assert!(
        world
            .members_of(&world.alice, "?membership=ban")
            .await
            .is_empty(),
        "nobody is banned"
    );
}

/// `not_membership` drops the matching members, and combines with `membership`.
#[tokio::test]
async fn not_membership_drops_the_matching_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    assert_eq!(
        world.members_of(&world.alice, "?not_membership=join").await,
        world.expected(&[("carol", "leave"), ("dave", "invite"), (EVE, "invite")]),
        "everyone not joined"
    );
    assert_eq!(
        world
            .members_of(&world.alice, "?membership=leave&not_membership=join")
            .await,
        world.expected(&[("carol", "leave")]),
        "both filters"
    );
    assert!(
        world
            .members_of(&world.alice, "?membership=join&not_membership=join")
            .await
            .is_empty(),
        "contradictory filters"
    );
}

/// `at` returns the list as it was at that stream position.
#[tokio::test]
async fn at_returns_an_older_list() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let token = token_at(world.bob_joined);
    assert_eq!(
        world
            .members_of(&world.alice, &format!("?at={token}"))
            .await,
        world.expected(&[("alice", "join"), ("bob", "join")]),
        "as of Bob's join"
    );

    let topological = TopologicalToken {
        topological: 1,
        stream: world.carol_left,
    };
    assert_eq!(
        world
            .members_of(&world.bob, &format!("?at={topological}"))
            .await,
        world.expected(&[("alice", "join"), ("bob", "join"), ("carol", "leave")]),
        "a /messages token reads its stream position"
    );

    let future = token_at(world.last.saturating_add(100));
    assert_eq!(
        world
            .members_of(&world.alice, &format!("?at={future}"))
            .await
            .len(),
        5,
        "a later token is the present"
    );
}

/// `at` a token before any membership (a timeline that begins at the create event) lists the founder.
#[tokio::test]
async fn at_the_start_of_the_room_lists_the_founding_member() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let start = TopologicalToken {
        topological: 1,
        stream: world.created,
    };
    assert_eq!(
        world
            .members_of(&world.alice, &format!("?at={start}"))
            .await,
        world.expected(&[("alice", "join")]),
        "the state after the create event has no members, so the first membership answers"
    );
    assert!(
        world
            .members_of(&world.alice, &format!("?at={start}&membership=leave"))
            .await
            .is_empty(),
        "the filters still apply"
    );

    let sync = token_at(world.created);
    assert_eq!(
        world.members_of(&world.alice, &format!("?at={sync}")).await,
        world.expected(&[("alice", "join")]),
        "a sync token at the create event is the same point"
    );
}

/// A former member sees the list as of leaving, whatever `at` says.
#[tokio::test]
async fn a_former_member_sees_the_list_as_of_leaving() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;
    let expected = world.expected(&[("alice", "join"), ("bob", "join"), ("carol", "leave")]);

    assert_eq!(
        world.members_of(&world.carol, "").await,
        expected,
        "without at"
    );

    let future = token_at(world.last.saturating_add(100));
    assert_eq!(
        world
            .members_of(&world.carol, &format!("?at={future}"))
            .await,
        expected,
        "a later at is capped"
    );

    assert_eq!(
        world.members_of(&world.carol, "?membership=join").await,
        world.expected(&[("alice", "join"), ("bob", "join")]),
        "the filters apply to the old list"
    );
}

/// A former member may not read the list from before they joined.
#[tokio::test]
async fn a_former_member_cannot_read_before_joining() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let token = token_at(world.bob_joined);
    let result = world
        .get(&world.carol, &format!("members?at={token}"))
        .await;

    assert_rejected(&result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// History visibility applies to `at`: a late joiner of a `joined` room cannot read back.
#[tokio::test]
async fn at_obeys_history_visibility() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), Some("joined")).await;

    let early = token_at(world.alice_joined);
    let result = world.get(&world.bob, &format!("members?at={early}")).await;
    assert_rejected(&result, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let (status, body) = world.get(&world.bob, "members").await;
    assert_eq!(status, StatusCode::OK, "the present is readable: {body}");
}

/// Anyone not, and never, joined is refused.
#[tokio::test]
async fn a_non_member_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    for (who, token) in [("invited", &world.dave), ("stranger", &world.erin)] {
        for path in ["members", "joined_members"] {
            let result = world.get(token, path).await;
            assert_eq!(result.0, StatusCode::FORBIDDEN, "{who} on {path}");
            assert_eq!(result.1["errcode"], "M_FORBIDDEN", "{who} on {path}");
        }
    }
}

/// `joined_members` maps each joined user to their profile.
#[tokio::test]
async fn joined_members_lists_the_joined_users() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;
    let alice = world.who("alice");
    let bob = world.who("bob");

    let (status, body) = world.get(&world.bob, "joined_members").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"joined": {
            alice: {"display_name": "Alice", "avatar_url": null},
            bob: {"display_name": "Bob", "avatar_url": "mxc://a/b"},
        }}),
        "only the joined, with their profile"
    );
}

/// `joined_members` needs the caller joined now: a former member is refused.
#[tokio::test]
async fn joined_members_refuses_a_former_member() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let result = world.get(&world.carol, "joined_members").await;

    assert_rejected(&result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A bad or early `at`, a repeated parameter and a missing token are Matrix errors.
#[tokio::test]
async fn bad_requests_are_matrix_errors() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let garbage = world.get(&world.alice, "members?at=banana").await;
    assert_rejected(&garbage, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let twice = world.get(&world.alice, "members?at=s1&at=s2").await;
    assert_rejected(&twice, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let before_everything = world.get(&world.alice, "members?at=s0").await;
    assert_rejected(&before_everything, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let anonymous = world.get("", "members").await;
    assert_rejected(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// A redacted member event is listed in its redacted form, with the redaction.
#[tokio::test]
async fn a_redacted_member_event_carries_its_redaction() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;
    let sender = world.who("alice");
    let pdu = json!({
        "type": "m.room.redaction",
        "room_id": ROOM,
        "sender": sender,
        "origin_server_ts": 5_000,
        "content": {},
        "redacts": "$bob_join",
    });
    let redaction = NewMatrixEvent {
        event_id: "$redaction",
        room_id: ROOM,
        kind: "m.room.redaction",
        state_key: None,
        sender: &sender,
        origin_server_ts: 5_000,
        depth: 5_000,
        topological_ordering: 5_000,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = db.pool().acquire().await.expect("a connection");
    let _stored = matrix_event::insert(&mut conn, &redaction)
        .await
        .expect("the redaction inserts");
    let _updated = sqlx::query(
        "UPDATE matrix_events SET redacted_by = '$redaction' WHERE event_id = '$bob_join'",
    )
    .execute(&mut *conn)
    .await
    .expect("the redaction is recorded");

    let (status, body) = world.get(&world.alice, "members?membership=join").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let bob = body["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .find(|event| event["state_key"] == world.who("bob"))
        .expect("Bob's event");
    assert_eq!(
        bob["content"],
        json!({"membership": "join"}),
        "pruned content"
    );
    assert_eq!(
        bob["unsigned"]["redacted_because"]["event_id"], "$redaction",
        "the redaction"
    );
}
