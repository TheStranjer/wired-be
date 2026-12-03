//! A remote server joins a user to a room hosted here: `make_join` and `send_join`.

#![cfg(test)]

use std::collections::BTreeSet;

use axum::http::StatusCode;
use ruma::signatures::{PublicKeyMap, PublicKeySet};
use serde_json::{Value, json};
use wired_be::{
    matrix::{
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::FixedEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::keyring::PublicKey,
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{Outcome, to_canonical_object, verify_event},
    },
    models::{matrix_event, matrix_federation_outbox as outbox, matrix_room_state},
    state::AppState,
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::assert_errcode,
    matrix_federation::{FakeServer, FederatingApp, PduSpec, matrix_app_federating, store_room},
};

/// Joins of rooms another server created, vouched for by a local user.
mod resident;

/// The server the fake remote users belong to.
const REMOTE: &str = "remote.test";
/// A user of the fake server.
const BOB: &str = "@bob:remote.test";
/// A second user of the fake server.
const DAVE: &str = "@dave:remote.test";
/// The creator of every local room; the app's server name is `test.example`.
const ALICE: &str = "@alice:test.example";
/// A second local user.
const CAROL: &str = "@carol:test.example";
/// The app's server name.
const OURS: &str = "test.example";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The instant every local event is stamped with.
const CLOCK: FixedEventClock = FixedEventClock(1_700_000_100_000);

/// The app, the fake server that joins, and the database slot they use.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server whose users join.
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

/// The power levels a room of `version` starts with: Alice may do anything.
fn levels(version: SupportedRoomVersion) -> Value {
    if version.creates_room_id_from_hash() {
        json!({})
    } else {
        json!({"users": {ALICE: 100}})
    }
}

impl Local {
    /// A room Alice created, with the power levels and the join rules `rules`.
    async fn create(world: &World, version: SupportedRoomVersion, rules: &Value) -> Self {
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
        room.send(ALICE, "m.room.power_levels", Some(""), &levels(version))
            .await;
        room.send(ALICE, "m.room.join_rules", Some(""), rules).await;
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

    /// The IDs of every event of the room.
    fn all_ids(&self) -> BTreeSet<String> {
        self.events.iter().map(|pdu| pdu.event_id.clone()).collect()
    }

    /// The room's last event.
    fn last(&self) -> &Pdu {
        self.events.last().expect("the room has events")
    }
}

/// A public room of the default version.
async fn public_room(world: &World) -> Local {
    Local::create(
        world,
        SupportedRoomVersion::DEFAULT,
        &json!({"join_rule": "public"}),
    )
    .await
}

/// `GET /v1/make_join/{room}/{user}` offering `versions`, as `fake`.
async fn make_join(
    world: &World,
    fake: &FakeServer,
    room_id: &str,
    user: &str,
    versions: &[&str],
) -> (StatusCode, Value) {
    let query: Vec<String> = versions
        .iter()
        .map(|version| format!("ver={version}"))
        .collect();
    let mut path = format!("/_matrix/federation/v1/make_join/{room_id}/{user}");
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query.join("&"));
    }
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// The join `fake` signs from a `make_join` `template`.
fn signed_join(fake: &FakeServer, version: SupportedRoomVersion, template: &Value) -> Pdu {
    let list = |field: &str| -> Vec<String> {
        template[field]
            .as_array()
            .unwrap_or_else(|| panic!("{field} is a list"))
            .iter()
            .map(|id| id.as_str().expect("an event id").to_owned())
            .collect()
    };
    fake.pdu(
        version,
        &PduSpec {
            room_id: template["room_id"].as_str(),
            sender: template["sender"].as_str().expect("a sender"),
            event_type: MEMBER,
            state_key: template["state_key"].as_str(),
            content: template["content"].clone(),
            prev_events: list("prev_events"),
            auth_events: list("auth_events"),
            depth: template["depth"].as_i64().expect("a depth"),
        },
    )
}

/// `PUT /v2/send_join/{room}/{eventId}{query}` with `pdu`, as `fake`.
async fn send_join(
    world: &World,
    fake: &FakeServer,
    room_id: &str,
    pdu: &Pdu,
    query: &str,
) -> (StatusCode, Value) {
    // A v3 event ID may hold `/` and `+`: one percent-encoded path segment.
    let event_id = pdu.event_id.replace('/', "%2F").replace('+', "%2B");
    let path = format!("/_matrix/federation/v2/send_join/{room_id}/{event_id}{query}");
    fake.request(&world.fed.app, "PUT", &path, Some(&pdu_json(pdu)))
        .await
}

/// The `make_join` template of `user` for `room`, which must be given.
async fn template_for(world: &World, room: &Local, user: &str) -> Value {
    let versions = ["3", "4", "5", "6", "7", "8", "9", "10", "11", "12"];
    let (status, body) = make_join(world, &world.remote, &room.id, user, &versions).await;
    assert_eq!(status, StatusCode::OK, "make_join answered {body}");
    body["event"].clone()
}

/// The event IDs of the PDUs in `array`.
fn ids_in(array: &Value, version: SupportedRoomVersion) -> BTreeSet<String> {
    array
        .as_array()
        .expect("an array of PDUs")
        .iter()
        .map(|pdu| {
            let object = to_canonical_object(pdu).expect("canonical JSON");
            event_id_for(&object, version).expect("a reference hash")
        })
        .collect()
}

/// The event types of the PDUs in `array`.
fn types_in(array: &Value) -> Vec<String> {
    array
        .as_array()
        .expect("an array of PDUs")
        .iter()
        .map(|pdu| pdu["type"].as_str().expect("a type").to_owned())
        .collect()
}

/// The room's forward extremities.
async fn extremities(world: &World, room: &Local) -> Vec<String> {
    matrix_event::forward_extremities(&world.fed.app.pool, &room.id)
        .await
        .expect("the extremities read")
}

/// The template has the shape of a join the room would accept, and nothing is stored.
#[tokio::test]
async fn make_join_builds_an_unsigned_template() {
    let world = world().await;
    let room = public_room(&world).await;

    let (status, body) = make_join(&world, &world.remote, &room.id, BOB, &["10", "11"]).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body["room_version"], json!("11"), "the room's version");
    let event = &body["event"];
    assert_eq!(event["type"], json!(MEMBER), "a membership event");
    assert_eq!(event["sender"], json!(BOB), "sent by the joiner");
    assert_eq!(event["state_key"], json!(BOB), "about the joiner");
    assert_eq!(event["room_id"], json!(room.id), "in the room");
    assert_eq!(
        event["content"],
        json!({"membership": "join"}),
        "a plain join"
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
    let auth: BTreeSet<String> = event["auth_events"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|id| id.as_str().expect("an id").to_owned())
        .collect();
    let wanted: BTreeSet<String> = ["m.room.create", "m.room.power_levels", "m.room.join_rules"]
        .into_iter()
        .map(|kind| room.id_of(kind))
        .collect();
    assert_eq!(
        auth, wanted,
        "the create, power levels and join rules authorise it"
    );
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

/// A server that does not offer the room's version is told which it is.
#[tokio::test]
async fn make_join_refuses_an_incompatible_version() {
    let world = world().await;
    let room = public_room(&world).await;

    for versions in [&["1"][..], &["9", "10"][..], &[][..]] {
        let answer = make_join(&world, &world.remote, &room.id, BOB, versions).await;
        assert_errcode(
            &answer,
            StatusCode::BAD_REQUEST,
            "M_INCOMPATIBLE_ROOM_VERSION",
        );
        assert_eq!(
            answer.1["room_version"],
            json!("11"),
            "the version is named"
        );
    }
}

/// A banned user, a closed room, another server's user and an unknown room are refused.
#[tokio::test]
async fn make_join_refuses_users_who_may_not_join() {
    let world = world().await;
    let mut room = public_room(&world).await;
    room.send(ALICE, MEMBER, Some(BOB), &json!({"membership": "ban"}))
        .await;
    let banned = make_join(&world, &world.remote, &room.id, BOB, &["11"]).await;
    assert_errcode(&banned, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let closed = Local::create(
        &world,
        SupportedRoomVersion::DEFAULT,
        &json!({"join_rule": "invite"}),
    )
    .await;
    let uninvited = make_join(&world, &world.remote, &closed.id, DAVE, &["11"]).await;
    assert_errcode(&uninvited, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let open = public_room(&world).await;
    let not_theirs = make_join(
        &world,
        &world.remote,
        &open.id,
        "@mallory:other.test",
        &["11"],
    )
    .await;
    assert_errcode(&not_theirs, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let unknown = make_join(&world, &world.remote, "!nothing:test.example", BOB, &["11"]).await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// An invited user may join a closed room, and the invite authorises the join.
#[tokio::test]
async fn make_join_lets_an_invited_user_into_a_closed_room() {
    let world = world().await;
    let mut room = Local::create(
        &world,
        SupportedRoomVersion::DEFAULT,
        &json!({"join_rule": "invite"}),
    )
    .await;
    room.send(ALICE, MEMBER, Some(BOB), &json!({"membership": "invite"}))
        .await;
    let invite = room.last().event_id.clone();

    let template = template_for(&world, &room, BOB).await;

    let auth = template["auth_events"].as_array().expect("a list");
    assert!(
        auth.contains(&json!(invite)),
        "the invite authorises the join: {template}"
    );
}

/// A signed join is persisted, and the answer holds the state before it and the auth chain.
#[tokio::test]
async fn send_join_persists_the_join_and_returns_the_state() {
    let world = world().await;
    let room = public_room(&world).await;
    let template = template_for(&world, &room, BOB).await;
    let join = signed_join(&world.remote, room.version, &template);

    let (status, body) = send_join(&world, &world.remote, &room.id, &join, "").await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        ids_in(&body["state"], room.version),
        room.all_ids(),
        "the state before the join"
    );
    let chain = ids_in(&body["auth_chain"], room.version);
    assert!(
        chain.is_subset(&room.all_ids()),
        "the chain holds room events only"
    );
    for id in &join.auth_events {
        assert!(
            chain.contains(id),
            "the join's auth event {id} is in the chain"
        );
    }
    assert_eq!(
        body["event"],
        pdu_json(&join),
        "the stored event comes back"
    );
    assert_eq!(body["origin"], json!(OURS), "the resident server is named");
    assert_eq!(body["members_omitted"], json!(false), "nothing was omitted");
    assert_eq!(
        body["servers_in_room"],
        json!([OURS]),
        "the servers before the join"
    );
    let pool = &world.fed.app.pool;
    let stored = matrix_event::get(pool, &join.event_id)
        .await
        .expect("the event reads")
        .expect("the join is stored");
    assert!(
        stored.rejected_reason.is_none() && !stored.soft_failed,
        "it was accepted"
    );
    let member = matrix_room_state::membership_of(pool, &room.id, BOB)
        .await
        .expect("the membership reads")
        .expect("Bob has a membership");
    assert_eq!(member.membership, "join", "Bob is in the room");
    assert_eq!(
        extremities(&world, &room).await,
        [join.event_id],
        "the join is the extremity"
    );
}

/// Every supported room version can be joined.
#[tokio::test]
async fn every_room_version_can_be_joined() {
    let world = world().await;
    for version in SupportedRoomVersion::ALL {
        let room = Local::create(&world, version, &json!({"join_rule": "public"})).await;
        let template = template_for(&world, &room, BOB).await;
        let join = signed_join(&world.remote, version, &template);

        let (status, body) = send_join(&world, &world.remote, &room.id, &join, "").await;

        assert_eq!(status, StatusCode::OK, "{version:?} answered {body}");
        assert_eq!(
            ids_in(&body["state"], version),
            room.all_ids(),
            "{version:?} state"
        );
    }
}

/// `omit_members` leaves the member events out of the state, and the state out of the chain.
#[tokio::test]
async fn omit_members_leaves_members_out() {
    let world = world().await;
    let mut room = public_room(&world).await;
    room.send(ALICE, "m.room.name", Some(""), &json!({"name": "A room"}))
        .await;
    room.send(CAROL, MEMBER, Some(CAROL), &json!({"membership": "join"}))
        .await;
    let first = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );
    let (_, full) = send_join(
        &world,
        &world.remote,
        &room.id,
        &first,
        "?omit_members=false",
    )
    .await;
    let members = |body: &Value| {
        types_in(&body["state"])
            .iter()
            .filter(|kind| *kind == MEMBER)
            .count()
    };
    assert_eq!(
        members(&full),
        2,
        "Alice and Carol are in the full state: {full}"
    );
    assert_eq!(
        full["members_omitted"],
        json!(false),
        "the full answer says so"
    );

    let second = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, DAVE).await,
    );
    let (status, reduced) = send_join(
        &world,
        &world.remote,
        &room.id,
        &second,
        "?omit_members=true",
    )
    .await;

    assert_eq!(status, StatusCode::OK, "answered {reduced}");
    assert_eq!(members(&reduced), 0, "no member events: {reduced}");
    let state = ids_in(&reduced["state"], room.version);
    for kind in [
        "m.room.create",
        "m.room.power_levels",
        "m.room.join_rules",
        "m.room.name",
    ] {
        assert!(
            state.contains(&room.id_of(kind)),
            "the {kind} event is kept"
        );
    }
    assert_eq!(
        reduced["members_omitted"],
        json!(true),
        "the answer says so"
    );
    assert_eq!(
        reduced["servers_in_room"],
        json!([REMOTE, OURS]),
        "the servers before the join"
    );
    let chain = ids_in(&reduced["auth_chain"], room.version);
    assert!(
        chain.is_disjoint(&state),
        "the chain repeats nothing the state holds"
    );
}

/// A room with no name sends the first members along, so a client can title it.
#[tokio::test]
async fn omit_members_keeps_the_heroes_of_an_unnamed_room() {
    let world = world().await;
    let room = public_room(&world).await;
    let join = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );

    let (status, body) =
        send_join(&world, &world.remote, &room.id, &join, "?omit_members=true").await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let members = types_in(&body["state"])
        .iter()
        .filter(|kind| *kind == MEMBER)
        .count();
    assert_eq!(members, 1, "Alice is the hero: {body}");
}

/// The public keys of the fake server and of the app.
fn both_keys(world: &World) -> PublicKeyMap {
    let mut keys = world.remote.public_keys();
    let ours = world.fed.signing_key();
    let public = PublicKey::new(ours.keypair.public_key().to_vec());
    keys.extend([(
        ours.server_name.clone(),
        PublicKeySet::from([(ours.key_id.clone(), public)]),
    )]);
    keys
}

/// A restricted join is authorised by a local user, whose server adds its signature.
#[tokio::test]
async fn a_restricted_join_gets_our_signature() {
    let world = world().await;
    let mut space = world
        .remote
        .make_room(SupportedRoomVersion::V11, "@owner:remote.test");
    let _joined = space.join(BOB);
    // A local member: we are in the space, so our copy of it can be trusted.
    let _carol = space.join(CAROL);
    store_room(&world.fed.app.pool, &space).await;
    let rules = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space.room_id}],
    });
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, &rules).await;

    let template = template_for(&world, &room, BOB).await;
    assert_eq!(
        template["content"],
        json!({"membership": "join", "join_authorised_via_users_server": ALICE}),
        "Alice authorises the join"
    );
    let join = signed_join(&world.remote, room.version, &template);
    let (status, body) = send_join(&world, &world.remote, &room.id, &join, "").await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let event = &body["event"];
    assert!(
        event["signatures"][REMOTE].is_object(),
        "their signature stays: {event}"
    );
    assert!(
        event["signatures"][OURS].is_object(),
        "ours is added: {event}"
    );
    let object = to_canonical_object(event).expect("canonical JSON");
    let checked = verify_event(&object, &room.version.room_version_id(), &both_keys(&world));
    assert_eq!(checked, Outcome::Verified, "both signatures verify");
    let stored = matrix_event::get(&world.fed.app.pool, &join.event_id)
        .await
        .expect("the event reads")
        .expect("the join is stored");
    assert!(
        stored.json["signatures"][OURS].is_object(),
        "the stored join is countersigned"
    );
}

/// A user who belongs to none of the rooms a restricted room allows is refused.
#[tokio::test]
async fn a_restricted_join_needs_a_room_of_the_allow_list() {
    let world = world().await;
    let mut space = world
        .remote
        .make_room(SupportedRoomVersion::V11, "@owner:remote.test");
    let _carol = space.join(CAROL);
    store_room(&world.fed.app.pool, &space).await;
    let rules = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space.room_id}],
    });
    let room = Local::create(&world, SupportedRoomVersion::DEFAULT, &rules).await;

    let outsider = make_join(&world, &world.remote, &room.id, DAVE, &["11"]).await;

    assert_errcode(&outsider, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A join of another server's user, a wrong event ID or a bad signature is refused and not stored.
#[tokio::test]
async fn forged_joins_are_refused() {
    let world = world().await;
    let room = public_room(&world).await;
    let template = template_for(&world, &room, BOB).await;
    let other = FakeServer::new("other.test");
    other.trust(&world.fed.app).await;

    let mut forged_template = template.clone();
    forged_template["sender"] = json!("@mallory:other.test");
    forged_template["state_key"] = json!("@mallory:other.test");
    let forged = signed_join(&world.remote, room.version, &forged_template);
    let forged_answer = send_join(&world, &world.remote, &room.id, &forged, "").await;
    assert_errcode(&forged_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let wrong_signer = signed_join(&other, room.version, &template);
    let signer_answer = send_join(&world, &world.remote, &room.id, &wrong_signer, "").await;
    assert_errcode(&signer_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let genuine = signed_join(&world.remote, room.version, &template);
    let path = format!("/_matrix/federation/v2/send_join/{}/$wrong", room.id);
    let id_answer = world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(&pdu_json(&genuine)))
        .await;
    assert_errcode(&id_answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    for pdu in [&forged, &wrong_signer, &genuine] {
        let stored = matrix_event::get(&world.fed.app.pool, &pdu.event_id)
            .await
            .expect("the event reads");
        assert!(stored.is_none(), "{} was not stored", pdu.event_id);
    }
}

/// A join the room no longer allows is refused with 403 and not stored.
#[tokio::test]
async fn a_join_the_rules_refuse_is_forbidden() {
    let world = world().await;
    let mut room = public_room(&world).await;
    let join = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );
    room.send(ALICE, MEMBER, Some(BOB), &json!({"membership": "ban"}))
        .await;

    let answer = send_join(&world, &world.remote, &room.id, &join, "").await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let stored = matrix_event::get(&world.fed.app.pool, &join.event_id)
        .await
        .expect("the event reads");
    assert!(stored.is_none(), "the refused join was not stored");
}

/// A room this server is not in cannot be joined through it.
#[tokio::test]
async fn send_join_to_an_unknown_room_is_not_found() {
    let world = world().await;
    let room = public_room(&world).await;
    let join = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );

    let answer = send_join(&world, &world.remote, "!nothing:test.example", &join, "").await;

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

/// A join through `send_join` is queued for the room's other servers, not for its origin.
#[tokio::test]
async fn send_join_forwards_the_join_to_the_other_servers_but_not_the_origin() {
    let world = world().await;
    let mut room = public_room(&world).await;
    room.send(
        "@erin:third.test",
        MEMBER,
        Some("@erin:third.test"),
        &json!({"membership": "join"}),
    )
    .await;
    let template = template_for(&world, &room, BOB).await;
    let join = signed_join(&world.remote, room.version, &template);

    let (status, body) = send_join(&world, &world.remote, &room.id, &join, "").await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        queued_for(&world, "third.test").await,
        std::slice::from_ref(&join.event_id),
        "the other remote server is sent the join"
    );
    assert!(
        queued_for(&world, REMOTE).await.is_empty(),
        "the origin is not sent its own join"
    );
    assert!(
        queued_for(&world, OURS).await.is_empty(),
        "nor is our own server"
    );
}

/// `PUT /v1/send_join/{room}/{eventId}` with `pdu`, as `fake`.
async fn send_join_v1(
    world: &World,
    fake: &FakeServer,
    room_id: &str,
    pdu: &Pdu,
) -> (StatusCode, Value) {
    let path = format!(
        "/_matrix/federation/v1/send_join/{room_id}/{}",
        pdu.event_id
    );
    fake.request(&world.fed.app, "PUT", &path, Some(&pdu_json(pdu)))
        .await
}

/// `v1` answers the `v2` body wrapped as `[200, {...}]`, and persists the join.
#[tokio::test]
async fn send_join_v1_wraps_the_v2_answer() {
    let world = world().await;
    let room = public_room(&world).await;
    let template = template_for(&world, &room, BOB).await;
    let join = signed_join(&world.remote, room.version, &template);

    let (status, body) = send_join_v1(&world, &world.remote, &room.id, &join).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let pair = body.as_array().expect("a two-element array");
    assert_eq!(pair.len(), 2, "two elements: {body}");
    assert_eq!(pair[0], json!(200), "the status first");
    assert_eq!(
        ids_in(&pair[1]["state"], room.version),
        room.all_ids(),
        "the state before the join"
    );
    assert_eq!(pair[1]["event"], pdu_json(&join), "the stored event");
    assert_eq!(pair[1]["origin"], json!(OURS), "the resident server");
    let member = matrix_room_state::membership_of(&world.fed.app.pool, &room.id, BOB)
        .await
        .expect("the membership reads")
        .expect("Bob has a membership");
    assert_eq!(member.membership, "join", "Bob is in the room");
}

/// `v1` refuses an event that is not a join, and a room it is not in, as `v2` does.
#[tokio::test]
async fn send_join_v1_refuses_a_non_join() {
    let world = world().await;
    let room = public_room(&world).await;
    let mut template = template_for(&world, &room, BOB).await;
    template["content"] = json!({"membership": "leave"});
    let not_a_join = signed_join(&world.remote, room.version, &template);

    let refused = send_join_v1(&world, &world.remote, &room.id, &not_a_join).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    let stored = matrix_event::get(&world.fed.app.pool, &not_a_join.event_id)
        .await
        .expect("the event reads");
    assert!(stored.is_none(), "the refused event was not stored");
    let join = signed_join(
        &world.remote,
        room.version,
        &template_for(&world, &room, BOB).await,
    );
    let unknown = send_join_v1(&world, &world.remote, "!nothing:test.example", &join).await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}
