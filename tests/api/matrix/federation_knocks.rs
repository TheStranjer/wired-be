//! A remote server knocks for a user on a room hosted here: `make_knock` and `send_knock`.

#![cfg(test)]

use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    matrix::{
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::FixedEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        room_version::SupportedRoomVersion,
    },
    models::{matrix_event, matrix_federation_outbox as outbox, matrix_room_state},
    state::AppState,
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::assert_errcode,
    matrix_federation::{FakeServer, FederatingApp, PduSpec, matrix_app_federating},
};

/// The server the fake remote users belong to.
const REMOTE: &str = "remote.test";
/// A user of the fake server.
const BOB: &str = "@bob:remote.test";
/// The creator of every local room; the app's server name is `test.example`.
const ALICE: &str = "@alice:test.example";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The instant every local event is stamped with.
const CLOCK: FixedEventClock = FixedEventClock(1_700_000_100_000);

/// The app, the fake server that knocks, and the database slot they use.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server whose users knock.
    remote: FakeServer,
}

/// A federating app and a trusted fake server.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    remote.trust(&fed.app).await;
    World {
        _db: db,
        fed,
        remote,
    }
}

/// A room of the app's server: events built and persisted by the real pipeline.
struct Local {
    /// The app state events are persisted through.
    state: AppState,
    /// The room ID.
    id: String,
    /// The room version.
    version: SupportedRoomVersion,
    /// The events, oldest first.
    events: Vec<Pdu>,
}

/// The JSON of `pdu`.
fn pdu_json(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

impl Local {
    /// A room Alice created, with the join rule `rule`.
    async fn create(world: &World, version: SupportedRoomVersion, rule: &str) -> Self {
        let create =
            build_create_event(world.fed.signing_key(), &CLOCK, version, ALICE, &json!({}))
                .expect("the create event builds");
        let mut room = Self {
            state: world.fed.state.clone(),
            id: create.room_id.clone(),
            version,
            events: Vec::new(),
        };
        room.persist(create).await;
        room.send(ALICE, MEMBER, Some(ALICE), &json!({"membership": "join"}))
            .await;
        let levels = if version.creates_room_id_from_hash() {
            json!({})
        } else {
            json!({"users": {ALICE: 100}})
        };
        room.send(ALICE, "m.room.power_levels", Some(""), &levels)
            .await;
        room.send(
            ALICE,
            "m.room.join_rules",
            Some(""),
            &json!({"join_rule": rule}),
        )
        .await;
        room
    }

    /// Persists `pdu` and checks that it was accepted.
    async fn persist(&mut self, pdu: Pdu) {
        let outcome = persist_event(&self.state, self.version, &pdu, PersistOptions::default())
            .await
            .expect("the event persists");
        assert!(
            matches!(
                outcome,
                PersistOutcome::Persisted {
                    verdict: Verdict::Accepted,
                    ..
                }
            ),
            "{} is accepted: {outcome:?}",
            pdu.event_id
        );
        self.events.push(pdu);
    }

    /// `sender` sends an event, built and persisted as the server would.
    async fn send(&mut self, sender: &str, kind: &str, state_key: Option<&str>, content: &Value) {
        let pdu = build_event(
            &self.state,
            &CLOCK,
            &BuildRequest {
                room_id: &self.id,
                sender,
                event_type: kind,
                state_key,
                content,
                redacts: None,
            },
        )
        .await
        .expect("the event builds");
        self.persist(pdu).await;
    }

    /// The ID of the room's event of type `kind`.
    fn id_of(&self, kind: &str) -> String {
        self.events
            .iter()
            .find(|pdu| pdu_json(pdu)["type"] == kind)
            .unwrap_or_else(|| panic!("the room has a {kind} event"))
            .event_id
            .clone()
    }

    /// The room's last event.
    fn last(&self) -> &Pdu {
        self.events.last().expect("the room has events")
    }
}

/// `GET /v1/make_knock/{room}/{user}` offering `versions`, as the fake server.
async fn make_knock(
    world: &World,
    room_id: &str,
    user: &str,
    versions: &[&str],
) -> (StatusCode, Value) {
    let query: Vec<String> = versions
        .iter()
        .map(|version| format!("ver={version}"))
        .collect();
    let mut path = format!("/_matrix/federation/v1/make_knock/{room_id}/{user}");
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query.join("&"));
    }
    world
        .remote
        .request(&world.fed.app, "GET", &path, None)
        .await
}

/// The `make_knock` template of `user` for `room`, which must be given.
async fn template_for(world: &World, room: &Local, user: &str) -> Value {
    let versions = ["7", "8", "9", "10", "11", "12"];
    let (status, body) = make_knock(world, &room.id, user, &versions).await;
    assert_eq!(status, StatusCode::OK, "make_knock answered {body}");
    body["event"].clone()
}

/// The event IDs of `field` of `template`.
fn ids(template: &Value, field: &str) -> Vec<String> {
    template[field]
        .as_array()
        .unwrap_or_else(|| panic!("{field} is a list"))
        .iter()
        .map(|id| id.as_str().expect("an event id").to_owned())
        .collect()
}

/// The event `fake` signs from a `make_knock` `template`, with `content` instead of the template's.
fn signed(
    fake: &FakeServer,
    version: SupportedRoomVersion,
    template: &Value,
    content: Value,
) -> Pdu {
    fake.pdu(
        version,
        &PduSpec {
            room_id: template["room_id"].as_str(),
            sender: template["sender"].as_str().expect("a sender"),
            event_type: MEMBER,
            state_key: template["state_key"].as_str(),
            content,
            prev_events: ids(template, "prev_events"),
            auth_events: ids(template, "auth_events"),
            depth: template["depth"].as_i64().expect("a depth"),
        },
    )
}

/// The knock `fake` signs from a `make_knock` `template`.
fn signed_knock(fake: &FakeServer, version: SupportedRoomVersion, template: &Value) -> Pdu {
    signed(fake, version, template, template["content"].clone())
}

/// `PUT /v1/send_knock/{room}/{eventId}` with `body`, as the fake server.
async fn send_knock(
    world: &World,
    room_id: &str,
    event_id: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let path = format!("/_matrix/federation/v1/send_knock/{room_id}/{event_id}");
    world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(body))
        .await
}

/// The room's forward extremities.
async fn extremities(world: &World, room: &Local) -> Vec<String> {
    matrix_event::forward_extremities(&world.fed.app.pool, &room.id)
        .await
        .expect("the extremities read")
}

/// Whether the event `id` is stored.
async fn is_stored(world: &World, id: &str) -> bool {
    matrix_event::get(&world.fed.app.pool, id)
        .await
        .expect("the event reads")
        .is_some()
}

/// The template has the shape of a knock the room would accept, and nothing is stored.
#[tokio::test]
async fn make_knock_builds_an_unsigned_template() {
    let world = world().await;
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;

    let (status, body) = make_knock(&world, &room.id, BOB, &["10", "11"]).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body["room_version"], json!("11"), "the room's version");
    let event = &body["event"];
    assert_eq!(event["type"], json!(MEMBER), "a membership event");
    assert_eq!(event["sender"], json!(BOB), "sent by the knocker");
    assert_eq!(event["state_key"], json!(BOB), "about the knocker");
    assert_eq!(event["room_id"], json!(room.id), "in the room");
    assert_eq!(
        event["content"],
        json!({"membership": "knock"}),
        "a plain knock"
    );
    assert_eq!(
        event["prev_events"],
        json!([room.last().event_id]),
        "after the last event"
    );
    assert_eq!(event["depth"], json!(room.last().depth + 1), "one deeper");
    assert!(
        event["origin_server_ts"].as_i64().is_some_and(|ts| ts > 0),
        "stamped: {event}"
    );
    let auth: BTreeSet<String> = ids(event, "auth_events").into_iter().collect();
    let wanted: BTreeSet<String> = ["m.room.create", "m.room.power_levels", "m.room.join_rules"]
        .into_iter()
        .map(|kind| room.id_of(kind))
        .collect();
    assert_eq!(auth, wanted, "the create, power levels and join rules");
    assert!(
        event.get("signatures").is_none() && event.get("hashes").is_none(),
        "the template is not hashed or signed: {event}"
    );
    assert_eq!(
        extremities(&world, &room).await,
        [room.last().event_id.clone()],
        "nothing was stored"
    );
}

/// A `knock_restricted` room takes knocks too.
#[tokio::test]
async fn make_knock_serves_a_knock_restricted_room() {
    let world = world().await;
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock_restricted").await;

    let template = template_for(&world, &room, BOB).await;

    assert_eq!(
        template["content"],
        json!({"membership": "knock"}),
        "a knock"
    );
}

/// A room that does not take knocks refuses the template, whatever its other rules.
#[tokio::test]
async fn make_knock_refuses_a_room_that_takes_no_knocks() {
    let world = world().await;
    for rule in ["public", "invite"] {
        let room = Local::create(&world, SupportedRoomVersion::DEFAULT, rule).await;

        let answer = make_knock(&world, &room.id, BOB, &["11"]).await;

        assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
}

/// Another server's user, a banned or joined user, an old caller and an unknown room are refused.
#[tokio::test]
async fn make_knock_refuses_what_may_not_knock() {
    let world = world().await;
    let mut room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;

    let not_theirs = make_knock(&world, &room.id, "@mallory:other.test", &["11"]).await;
    assert_errcode(&not_theirs, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let invalid = make_knock(&world, &room.id, "bob", &["11"]).await;
    assert_errcode(&invalid, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let old = make_knock(&world, &room.id, BOB, &["9"]).await;
    assert_errcode(&old, StatusCode::BAD_REQUEST, "M_INCOMPATIBLE_ROOM_VERSION");
    assert_eq!(old.1["room_version"], json!("11"), "the version is named");

    let unknown = make_knock(&world, "!nothing:test.example", BOB, &["11"]).await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    room.send(ALICE, MEMBER, Some(BOB), &json!({"membership": "ban"}))
        .await;
    let banned = make_knock(&world, &room.id, BOB, &["11"]).await;
    assert_errcode(&banned, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let dave = "@dave:remote.test";
    let mut joined = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    joined
        .send(ALICE, MEMBER, Some(dave), &json!({"membership": "invite"}))
        .await;
    joined
        .send(dave, MEMBER, Some(dave), &json!({"membership": "join"}))
        .await;
    let member = make_knock(&world, &joined.id, dave, &["11"]).await;
    assert_errcode(&member, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A signed knock is persisted, answered with the stripped state, and shows as a membership.
#[tokio::test]
async fn send_knock_persists_the_knock_and_returns_the_room_state() {
    let world = world().await;
    let mut room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    room.send(ALICE, "m.room.name", Some(""), &json!({"name": "A room"}))
        .await;
    let template = template_for(&world, &room, BOB).await;
    let knock = signed_knock(&world.remote, room.version, &template);

    let (status, body) = send_knock(&world, &room.id, &knock.event_id, &pdu_json(&knock)).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let state = body["knock_room_state"].as_array().expect("a list");
    let types: Vec<&str> = state
        .iter()
        .map(|event| event["type"].as_str().expect("a type"))
        .collect();
    assert_eq!(
        types,
        ["m.room.create", "m.room.join_rules", "m.room.name"],
        "the create event and the stripped state"
    );
    assert!(
        state.iter().all(|event| event["signatures"].is_object()
            && event["hashes"].is_object()
            && event["origin_server_ts"].is_i64()
            && event["auth_events"].is_array()
            && event.get("unsigned").is_none()
            && event["room_id"] == json!(room.id)),
        "full PDUs: {body}"
    );
    let pool = &world.fed.app.pool;
    let stored = matrix_event::get(pool, &knock.event_id)
        .await
        .expect("the event reads")
        .expect("the knock is stored");
    assert!(
        stored.rejected_reason.is_none() && !stored.soft_failed,
        "it was accepted"
    );
    let member = matrix_room_state::membership_of(pool, &room.id, BOB)
        .await
        .expect("the membership reads")
        .expect("Bob has a membership");
    assert_eq!(member.membership, "knock", "Bob is knocking");
    let knocking = matrix_room_state::members(pool, &room.id, "knock")
        .await
        .expect("the members read");
    assert_eq!(
        knocking
            .iter()
            .map(|row| row.user_id.as_str())
            .collect::<Vec<_>>(),
        [BOB],
        "the member list shows the knock"
    );
    assert_eq!(
        extremities(&world, &room).await,
        [knock.event_id],
        "the knock is the extremity"
    );
}

/// Every supported room version can be knocked on.
#[tokio::test]
async fn every_room_version_can_be_knocked_on() {
    let world = world().await;
    // Knocking starts in room version 7.
    for version in [
        SupportedRoomVersion::V7,
        SupportedRoomVersion::V8,
        SupportedRoomVersion::V9,
        SupportedRoomVersion::V10,
        SupportedRoomVersion::V11,
        SupportedRoomVersion::V12,
    ] {
        let room = Local::create(&world, version, "knock").await;
        let template = template_for(&world, &room, BOB).await;
        let knock = signed_knock(&world.remote, version, &template);

        let (status, body) = send_knock(&world, &room.id, &knock.event_id, &pdu_json(&knock)).await;

        assert_eq!(status, StatusCode::OK, "{version:?} answered {body}");
        assert_eq!(
            body["knock_room_state"][0]["type"],
            json!("m.room.create"),
            "{version:?} leads with the create event"
        );
    }
}

/// Anything but a knock is a 400 and is not stored.
#[tokio::test]
async fn send_knock_refuses_events_that_are_not_knocks() {
    let world = world().await;
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let template = template_for(&world, &room, BOB).await;
    let fake = &world.remote;
    let mut events = Vec::new();
    for membership in ["join", "leave", "invite"] {
        let content = json!({"membership": membership});
        events.push(signed(fake, room.version, &template, content));
    }
    events.push(signed(
        fake,
        room.version,
        &template,
        json!({"body": "bzz"}),
    ));
    for (kind, content) in [
        (
            "m.room.message",
            json!({"body": "bzz", "msgtype": "m.text"}),
        ),
        (MEMBER, json!({"body": "bzz"})),
    ] {
        events.push(fake.pdu(
            room.version,
            &PduSpec {
                room_id: template["room_id"].as_str(),
                sender: BOB,
                event_type: kind,
                state_key: None,
                content,
                prev_events: ids(&template, "prev_events"),
                auth_events: ids(&template, "auth_events"),
                depth: template["depth"].as_i64().expect("a depth"),
            },
        ));
    }

    for event in &events {
        let answer = send_knock(&world, &room.id, &event.event_id, &pdu_json(event)).await;
        assert_errcode(&answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
        assert!(
            !is_stored(&world, &event.event_id).await,
            "{} was not stored",
            event.event_id
        );
    }
}

/// A knock of another server's user, a wrong event ID and a wrong signer are refused and not stored.
#[tokio::test]
async fn forged_knocks_are_refused() {
    let world = world().await;
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let template = template_for(&world, &room, BOB).await;
    let other = FakeServer::new("other.test");
    other.trust(&world.fed.app).await;

    let mut forged_template = template.clone();
    forged_template["sender"] = json!("@mallory:other.test");
    forged_template["state_key"] = json!("@mallory:other.test");
    let forged = signed_knock(&world.remote, room.version, &forged_template);
    let forged_answer = send_knock(&world, &room.id, &forged.event_id, &pdu_json(&forged)).await;
    assert_errcode(&forged_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let wrong_signer = signed_knock(&other, room.version, &template);
    let signer_answer = send_knock(
        &world,
        &room.id,
        &wrong_signer.event_id,
        &pdu_json(&wrong_signer),
    )
    .await;
    assert_errcode(&signer_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let genuine = signed_knock(&world.remote, room.version, &template);
    let id_answer = send_knock(&world, &room.id, "$wrong", &pdu_json(&genuine)).await;
    assert_errcode(&id_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    for pdu in [&forged, &wrong_signer, &genuine] {
        assert!(
            !is_stored(&world, &pdu.event_id).await,
            "{} was not stored",
            pdu.event_id
        );
    }
}

/// A knock the room no longer allows is refused with 403 and not stored.
#[tokio::test]
async fn a_knock_the_rules_refuse_is_forbidden() {
    let world = world().await;
    let mut room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let knock = signed_knock(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );
    room.send(ALICE, MEMBER, Some(BOB), &json!({"membership": "ban"}))
        .await;

    let answer = send_knock(&world, &room.id, &knock.event_id, &pdu_json(&knock)).await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert!(
        !is_stored(&world, &knock.event_id).await,
        "the refused knock was not stored"
    );
}

/// A knock in a room whose rule changed to one that takes no knocks is refused with 403.
#[tokio::test]
async fn a_knock_on_a_room_that_closed_to_knocks_is_forbidden() {
    let world = world().await;
    let mut room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let knock = signed_knock(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );
    room.send(
        ALICE,
        "m.room.join_rules",
        Some(""),
        &json!({"join_rule": "invite"}),
    )
    .await;

    let answer = send_knock(&world, &room.id, &knock.event_id, &pdu_json(&knock)).await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A room this server is not in cannot be knocked on through it.
#[tokio::test]
async fn send_knock_to_an_unknown_room_is_not_found() {
    let world = world().await;
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let knock = signed_knock(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );

    let answer = send_knock(
        &world,
        "!nothing:test.example",
        &knock.event_id,
        &pdu_json(&knock),
    )
    .await;

    assert_errcode(&answer, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// The event IDs queued for `destination`, oldest first.
async fn queued_for(world: &World, destination: &str) -> Vec<String> {
    outbox::next_batch(&world.fed.app.pool, destination, 100, 100)
        .await
        .expect("the outbox reads")
        .into_iter()
        .filter_map(|row| row.payload.as_str().map(str::to_owned))
        .collect()
}

/// A knock through `send_knock` is queued for the room's other servers, not for its origin.
#[tokio::test]
async fn send_knock_forwards_the_knock_to_the_other_servers_but_not_the_origin() {
    let world = world().await;
    let mut room = Local::create(&world, SupportedRoomVersion::DEFAULT, "knock").await;
    let erin = "@erin:third.test";
    room.send(ALICE, MEMBER, Some(erin), &json!({"membership": "invite"}))
        .await;
    room.send(erin, MEMBER, Some(erin), &json!({"membership": "join"}))
        .await;
    let template = template_for(&world, &room, BOB).await;
    let knock = signed_knock(&world.remote, room.version, &template);
    let mut expected = queued_for(&world, "third.test").await;
    expected.push(knock.event_id.clone());

    let (status, body) = send_knock(&world, &room.id, &knock.event_id, &pdu_json(&knock)).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        queued_for(&world, "third.test").await,
        expected,
        "the other remote server is sent the knock after what it was sent before"
    );
    assert!(
        queued_for(&world, REMOTE).await.is_empty(),
        "the origin is not sent its own knock"
    );
    assert!(
        queued_for(&world, "test.example").await.is_empty(),
        "nor is our own server"
    );
}
