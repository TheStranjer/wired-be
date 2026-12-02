//! Tests of the event builder: prevs, depth, auth events, ids and signatures.

use std::sync::Arc;

use futures::future::{BoxFuture, ready};
use ruma::{
    serde::Base64,
    signatures::{PublicKeyMap, PublicKeySet},
};
use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::*;
use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        events::clock::FixedEventClock,
        federation::{
            backfill::Backfills,
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            transactions::FederationHandlers,
        },
        signing::Outcome,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    models::{matrix_event::NewMatrixEvent, matrix_room_state::StateChange},
};

/// The server name the tests sign as.
const SERVER: &str = "example.test";
/// The room creator and first member.
const ALICE: &str = "@alice:example.test";
/// A second user.
const BOB: &str = "@bob:example.test";
/// The instant every built event is stamped with.
const NOW: i64 = 1_700_000_000_123;
/// The fixed clock the tests build with.
const CLOCK: FixedEventClock = FixedEventClock(NOW);

/// The server key every test signs with.
fn key() -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_Bld1".to_owned(),
        seed: [7_u8; 32],
    };
    ServerSigningKey::from_seed(SERVER, &seed).expect("the seed makes a key")
}

/// The public keys of this server, as a verifier has them.
fn public_keys() -> PublicKeyMap {
    PublicKeyMap::from([(
        SERVER.to_owned(),
        PublicKeySet::from([(
            "ed25519:a_Bld1".to_owned(),
            Base64::new(key().keypair.public_key().to_vec()),
        )]),
    )])
}

/// Whether `pdu` passes the hash and signature checks a receiving server runs.
fn verifies(pdu: &Pdu) -> bool {
    signing::verify_event(&pdu.json, &pdu.version.room_version_id(), &public_keys())
        == Outcome::Verified
}

/// A key transport that never reaches another server.
#[derive(Debug)]
struct NoTransport;

impl KeyTransport for NoTransport {
    fn fetch_server_keys<'a>(
        &'a self,
        _server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }

    fn query_notary<'a>(
        &'a self,
        _notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }
}

/// An app state over `pool` with Matrix enabled.
fn app(pool: &PgPool) -> AppState {
    let signing_key = Arc::new(key());
    let federation =
        FederationClient::for_tests(pool, Arc::clone(&signing_key), &Config::for_tests().matrix);
    AppState {
        matrix: Some(Arc::new(MatrixState {
            signing_key,
            federation,
            notifier: MatrixNotifier::new(pool),
            key_ring: KeyRing::new(pool.clone(), Arc::new(NoTransport), Vec::new()),
            state_res_permits: Semaphore::new(1),
            federation_permits: Semaphore::new(1),
            inbound: FederationHandlers::default(),
            acls: crate::matrix::federation::acl::ServerAcls::default(),
            backfills: Backfills::new(1),
            app_services: crate::matrix::appservice::AppServiceRegistry::default(),
        })),
        ..AppState::for_tests(pool.clone(), Config::for_tests())
    }
}

/// A request for an event.
const fn request<'a>(
    room_id: &'a str,
    sender: &'a str,
    event_type: &'a str,
    state_key: Option<&'a str>,
    content: &'a Value,
) -> BuildRequest<'a> {
    BuildRequest {
        room_id,
        sender,
        event_type,
        state_key,
        content,
        redacts: None,
    }
}

/// Builds the event `request` describes against `state`.
async fn send(state: &AppState, request: BuildRequest<'_>) -> Pdu {
    build_event(state, &CLOCK, &request)
        .await
        .expect("the event builds")
}

/// A string field of the PDU.
fn field<'p>(pdu: &'p Pdu, name: &str) -> Option<&'p str> {
    match pdu.json.get(name) {
        Some(CanonicalJsonValue::String(text)) => Some(text.as_str()),
        Some(_) | None => None,
    }
}

/// The `content` object of the PDU.
fn content_of(pdu: &Pdu) -> &CanonicalJsonObject {
    match pdu.json.get("content") {
        Some(CanonicalJsonValue::Object(content)) => content,
        Some(_) | None => panic!("the content is an object"),
    }
}

/// Persists `pdu` and, for a state event, makes it the room's current state.
async fn store(state: &AppState, pdu: &Pdu) {
    let json = serde_json::to_value(&pdu.json).expect("the PDU is JSON");
    let kind = field(pdu, "type").expect("a type").to_owned();
    let state_key = field(pdu, "state_key").map(str::to_owned);
    let new = NewMatrixEvent {
        event_id: &pdu.event_id,
        room_id: &pdu.room_id,
        kind: &kind,
        state_key: state_key.as_deref(),
        sender: field(pdu, "sender").expect("a sender"),
        origin_server_ts: NOW,
        depth: pdu.depth,
        topological_ordering: pdu.depth,
        json: &json,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &pdu.prev_events,
        auth_events: &pdu.auth_events,
    };
    let mut tx = state.db.begin().await.expect("a transaction begins");
    let stored = matrix_event::insert(&mut tx, &new)
        .await
        .expect("the event inserts");
    assert!(stored.is_some(), "the event was new");
    if let Some(key) = &state_key {
        let change = StateChange {
            kind: &kind,
            state_key: key,
            event_id: Some(&pdu.event_id),
        };
        matrix_room_state::apply_current_state_delta(&mut tx, &pdu.room_id, &[change])
            .await
            .expect("the state applies");
    }
    tx.commit().await.expect("the transaction commits");
}

/// Persists `pdu` and makes it the room's only forward extremity.
async fn advance(state: &AppState, pdu: &Pdu) {
    store(state, pdu).await;
    matrix_event::set_forward_extremities(
        &state.db,
        &pdu.room_id,
        std::slice::from_ref(&pdu.event_id),
    )
    .await
    .expect("the extremity is set");
}

/// A room with its first four events stored.
struct Seed {
    /// The room ID.
    room_id: String,
    /// The `m.room.create` event.
    create: Pdu,
    /// The creator's join.
    member: Pdu,
    /// The power levels.
    power: Pdu,
    /// The join rules, the last event: the room's one extremity.
    rules: Pdu,
}

/// Creates a room of `version` with a create, a join, power levels and join rules.
async fn seed(state: &AppState, version: SupportedRoomVersion) -> Seed {
    let create = build_create_event(&key(), &CLOCK, version, ALICE, &json!({}))
        .expect("the create event builds");
    advance(state, &create).await;
    let room = create.room_id.clone();
    let member = send(
        state,
        request(
            &room,
            ALICE,
            "m.room.member",
            Some(ALICE),
            &json!({"membership": "join"}),
        ),
    )
    .await;
    advance(state, &member).await;
    let power = send(
        state,
        request(
            &room,
            ALICE,
            "m.room.power_levels",
            Some(""),
            &json!({"users": {ALICE: 100}}),
        ),
    )
    .await;
    advance(state, &power).await;
    let rules = send(
        state,
        request(
            &room,
            ALICE,
            "m.room.join_rules",
            Some(""),
            &json!({"join_rule": "public"}),
        ),
    )
    .await;
    advance(state, &rules).await;
    Seed {
        room_id: room,
        create,
        member,
        power,
        rules,
    }
}

/// A message by `ALICE` with `body`.
async fn message(state: &AppState, room: &str, body: &str) -> Pdu {
    send(
        state,
        request(room, ALICE, "m.room.message", None, &json!({"body": body})),
    )
    .await
}

#[tokio::test]
async fn a_message_in_a_room_with_one_extremity() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V11).await;

    let pdu = message(&state, &seeded.room_id, "hello").await;

    assert_eq!(
        pdu.prev_events,
        std::slice::from_ref(&seeded.rules.event_id),
        "the one extremity"
    );
    assert_eq!(
        pdu.depth,
        seeded.rules.depth + 1,
        "one deeper than its prev"
    );
    assert_eq!(
        pdu.auth_events,
        [
            seeded.create.event_id.clone(),
            seeded.power.event_id.clone(),
            seeded.member.event_id.clone(),
        ],
        "the create, the power levels and the sender's join"
    );
    assert_eq!(pdu.room_id, seeded.room_id, "the room");
    assert_eq!(
        field(&pdu, "room_id"),
        Some(seeded.room_id.as_str()),
        "room_id field"
    );
    assert_eq!(field(&pdu, "sender"), Some(ALICE), "the sender");
    assert_eq!(field(&pdu, "type"), Some("m.room.message"), "the type");
    assert!(
        !pdu.json.contains_key("state_key"),
        "a message has no state key"
    );
    assert_eq!(
        pdu.json.get("origin_server_ts"),
        Some(&CanonicalJsonValue::Integer(NOW.try_into().expect("fits"))),
        "the injected clock stamps the event"
    );
    assert_eq!(
        event_id_for(&pdu.json, SupportedRoomVersion::V11).expect("the id computes"),
        pdu.event_id,
        "the id is the reference hash"
    );
    assert!(verifies(&pdu), "hashes and signature verify");
}

#[tokio::test]
async fn prevs_of_three_extremities_are_newest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V11).await;
    let room = &seeded.room_id;

    let first = message(&state, room, "one").await;
    store(&state, &first).await;
    let second = message(&state, room, "two").await;
    store(&state, &second).await;
    matrix_event::set_forward_extremities(&state.db, room, std::slice::from_ref(&first.event_id))
        .await
        .expect("the extremity is set");
    let deepest = message(&state, room, "three").await;
    store(&state, &deepest).await;
    assert_eq!(deepest.depth, first.depth + 1, "built on the first message");

    let all = [
        first.event_id.clone(),
        second.event_id.clone(),
        deepest.event_id.clone(),
    ];
    matrix_event::set_forward_extremities(&state.db, room, &all)
        .await
        .expect("the extremities are set");
    let pdu = message(&state, room, "merge").await;

    assert_eq!(
        pdu.prev_events,
        [
            deepest.event_id.clone(),
            second.event_id.clone(),
            first.event_id.clone()
        ],
        "deepest first, then the later persisted of the equally deep"
    );
    assert_eq!(
        pdu.depth,
        deepest.depth + 1,
        "one deeper than the deepest prev"
    );
}

#[tokio::test]
async fn prevs_are_capped_at_ten() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V11).await;
    let room = &seeded.room_id;

    let mut leaves: Vec<Pdu> = Vec::new();
    for n in 0..12 {
        let leaf = message(&state, room, &format!("leaf {n}")).await;
        store(&state, &leaf).await;
        leaves.push(leaf);
    }
    let ids: Vec<String> = leaves.iter().map(|leaf| leaf.event_id.clone()).collect();
    matrix_event::set_forward_extremities(&state.db, room, &ids)
        .await
        .expect("the extremities are set");

    let pdu = message(&state, room, "merge").await;

    let newest_ten: Vec<String> = ids.iter().rev().take(MAX_PREV_EVENTS).cloned().collect();
    assert_eq!(pdu.prev_events, newest_ten, "the ten newest, newest first");
    assert_eq!(pdu.prev_events.len(), 10, "no more than ten");
}

#[tokio::test]
async fn auth_events_of_a_join_include_rules_and_the_target_membership() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V11).await;
    let room = &seeded.room_id;
    let invite = send(
        &state,
        request(
            room,
            ALICE,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "invite"}),
        ),
    )
    .await;
    advance(&state, &invite).await;

    let join = send(
        &state,
        request(
            room,
            BOB,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "join"}),
        ),
    )
    .await;

    assert_eq!(
        join.auth_events,
        [
            seeded.create.event_id.clone(),
            seeded.power.event_id.clone(),
            invite.event_id.clone(),
            seeded.rules.event_id.clone(),
        ],
        "create, power levels, Bob's invite (his membership) and the join rules"
    );
    assert_eq!(join.prev_events, [invite.event_id], "built on the invite");
    assert!(verifies(&join), "the join verifies");
}

#[tokio::test]
async fn a_user_with_no_membership_yet_has_only_the_other_auth_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V11).await;

    let join = send(
        &state,
        request(
            &seeded.room_id,
            BOB,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "join"}),
        ),
    )
    .await;

    assert_eq!(
        join.auth_events,
        [
            seeded.create.event_id.clone(),
            seeded.power.event_id.clone(),
            seeded.rules.event_id.clone(),
        ],
        "the empty membership slots are skipped"
    );
}

#[tokio::test]
async fn a_v12_message_has_no_create_in_its_auth_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let seeded = seed(&state, SupportedRoomVersion::V12).await;

    let pdu = message(&state, &seeded.room_id, "hi").await;

    assert_eq!(
        pdu.auth_events,
        [
            seeded.power.event_id.clone(),
            seeded.member.event_id.clone()
        ],
        "the create event is implied by the room ID"
    );
    assert_eq!(
        field(&pdu, "room_id"),
        Some(seeded.room_id.as_str()),
        "room_id field"
    );
    assert!(verifies(&pdu), "the v12 event verifies");
}

#[tokio::test]
async fn build_errors() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let content = json!({"body": "x"});

    let no_room = build_event(
        &state,
        &CLOCK,
        &request(
            "!none:example.test",
            ALICE,
            "m.room.message",
            None,
            &content,
        ),
    )
    .await;
    assert!(
        matches!(no_room, Err(AppError::NotFoundMessage(_))),
        "a room with no create event"
    );

    let seeded = seed(&state, SupportedRoomVersion::V11).await;
    let not_object = json!("text");
    let bad = build_event(
        &state,
        &CLOCK,
        &request(&seeded.room_id, ALICE, "m.room.message", None, &not_object),
    )
    .await;
    assert!(
        matches!(bad, Err(AppError::BadRequest(_))),
        "content must be an object"
    );

    matrix_event::set_forward_extremities(&state.db, &seeded.room_id, &[])
        .await
        .expect("the extremities clear");
    let stuck = build_event(
        &state,
        &CLOCK,
        &request(&seeded.room_id, ALICE, "m.room.message", None, &content),
    )
    .await;
    assert!(
        matches!(stuck, Err(AppError::Internal(_))),
        "no extremities to build on"
    );

    let disabled = AppState::for_tests(db.pool().clone(), Config::for_tests());
    let off = build_event(
        &disabled,
        &CLOCK,
        &request(&seeded.room_id, ALICE, "m.room.message", None, &content),
    )
    .await;
    assert!(
        matches!(off, Err(AppError::Internal(_))),
        "Matrix is not enabled"
    );
}

#[tokio::test]
async fn redactions_carry_the_target_where_the_version_puts_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    for version in [
        SupportedRoomVersion::V3,
        SupportedRoomVersion::V8,
        SupportedRoomVersion::V10,
        SupportedRoomVersion::V11,
    ] {
        let seeded = seed(&state, version).await;
        let target = message(&state, &seeded.room_id, "oops").await;
        let empty = json!({});
        let redaction = BuildRequest {
            redacts: Some(&target.event_id),
            ..request(&seeded.room_id, ALICE, "m.room.redaction", None, &empty)
        };
        let pdu = send(&state, redaction).await;
        let in_content = content_of(&pdu).contains_key("redacts");
        assert_eq!(
            field(&pdu, "redacts").is_some(),
            version.redacts_at_top_level(),
            "a top-level redacts only up to v10"
        );
        assert_eq!(
            in_content,
            !version.redacts_at_top_level(),
            "content.redacts from v11"
        );
    }
}

#[test]
fn place_redacts_leaves_other_content_alone() {
    let (content, top) = place_redacts(
        SupportedRoomVersion::V11,
        &json!({"reason": "spam"}),
        Some("$e"),
    );
    assert_eq!(
        content,
        json!({"reason": "spam", "redacts": "$e"}),
        "redacts joins the content"
    );
    assert_eq!(top, None, "no top-level field in v11");
    let (v10_content, v10_top) = place_redacts(
        SupportedRoomVersion::V10,
        &json!({"reason": "spam"}),
        Some("$e"),
    );
    assert_eq!(
        v10_content,
        json!({"reason": "spam"}),
        "v10 content is untouched"
    );
    assert_eq!(v10_top, Some("$e"), "v10 keeps it top-level");
    let (v12_content, v12_top) = place_redacts(SupportedRoomVersion::V12, &json!({}), None);
    assert_eq!(
        (v12_content, v12_top),
        (json!({}), None),
        "nothing to place"
    );
}

#[test]
fn depth_is_one_more_than_the_deepest_prev_and_capped() {
    assert_eq!(next_depth(&[]), 1, "the first event has depth 1");
    assert_eq!(next_depth(&[3, 9, 4]), 10, "the deepest prev decides");
    assert_eq!(
        next_depth(&[MAX_DEPTH - 1]),
        MAX_DEPTH,
        "the last depth below the cap"
    );
    assert_eq!(next_depth(&[MAX_DEPTH]), MAX_DEPTH, "capped at 2^63 - 1");
}

#[test]
fn a_v11_create_event_has_a_random_room_id() {
    let pdu = build_create_event(
        &key(),
        &CLOCK,
        SupportedRoomVersion::V11,
        ALICE,
        &json!({"name": "x"}),
    )
    .expect("the create event builds");

    let localpart = pdu
        .room_id
        .strip_prefix('!')
        .and_then(|id| id.strip_suffix(":example.test"));
    assert_eq!(
        localpart.map(str::len),
        Some(18),
        "!<18 chars>:server: {}",
        pdu.room_id
    );
    assert_eq!(
        field(&pdu, "room_id"),
        Some(pdu.room_id.as_str()),
        "v11 carries room_id"
    );
    assert_eq!(field(&pdu, "type"), Some("m.room.create"), "the type");
    assert_eq!(field(&pdu, "state_key"), Some(""), "the state key is empty");
    assert_eq!(field(&pdu, "sender"), Some(ALICE), "the creator sends it");
    assert_eq!(pdu.depth, 1, "depth 1");
    assert!(
        pdu.prev_events.is_empty() && pdu.auth_events.is_empty(),
        "no prevs, no auth"
    );
    assert_eq!(
        pdu.json.get("prev_events"),
        Some(&CanonicalJsonValue::Array(Vec::new())),
        "empty prev_events field"
    );
    assert_eq!(
        pdu.json.get("auth_events"),
        Some(&CanonicalJsonValue::Array(Vec::new())),
        "empty auth_events field"
    );
    let content = content_of(&pdu);
    assert_eq!(
        content.get("room_version"),
        Some(&CanonicalJsonValue::String("11".to_owned())),
        "the version"
    );
    assert!(content.contains_key("name"), "the given content is kept");
    assert!(!content.contains_key("creator"), "v11 has no creator field");
    assert!(pdu.event_id.starts_with('$'), "an event id");
    assert!(verifies(&pdu), "the create event verifies");
}

#[test]
fn a_v3_to_v10_create_event_names_its_creator() {
    for version in SupportedRoomVersion::ALL
        .into_iter()
        .filter(|version| version.has_creator_field())
    {
        let pdu = build_create_event(&key(), &CLOCK, version, ALICE, &json!({}))
            .expect("the create event builds");
        let content = content_of(&pdu);
        assert_eq!(
            content.get("creator"),
            Some(&CanonicalJsonValue::String(ALICE.to_owned())),
            "v{} needs creator",
            version.as_str()
        );
        assert!(verifies(&pdu), "the create event verifies");
    }
}

#[test]
fn a_v12_create_event_has_no_room_id_and_gives_the_room_id() {
    let pdu = build_create_event(
        &key(),
        &CLOCK,
        SupportedRoomVersion::V12,
        ALICE,
        &json!({"additional_creators": [BOB]}),
    )
    .expect("the create event builds");

    assert!(!pdu.json.contains_key("room_id"), "no room_id field in v12");
    let hash = pdu.event_id.strip_prefix('$').expect("an event id");
    assert_eq!(
        pdu.room_id,
        format!("!{hash}"),
        "the room id is the create event's hash"
    );
    assert!(!pdu.room_id.contains(':'), "no server part");
    assert!(verifies(&pdu), "the create event verifies");
}

#[test]
fn a_create_event_can_use_a_chosen_room_id() {
    let request = CreateRequest {
        version: SupportedRoomVersion::V11,
        creator: ALICE,
        content: &json!({}),
        room_id: Some("!chosen:example.test"),
    };
    let pdu = build_create_event_in(&key(), &CLOCK, &request).expect("the create event builds");

    assert_eq!(pdu.room_id, "!chosen:example.test", "the chosen room ID");
    assert_eq!(
        field(&pdu, "room_id"),
        Some("!chosen:example.test"),
        "the event carries it"
    );
    assert!(verifies(&pdu), "the create event verifies");
}

#[test]
fn a_v12_create_event_ignores_a_chosen_room_id() {
    let request = CreateRequest {
        version: SupportedRoomVersion::V12,
        creator: ALICE,
        content: &json!({}),
        room_id: Some("!chosen:example.test"),
    };
    let pdu = build_create_event_in(&key(), &CLOCK, &request).expect("the create event builds");

    assert_ne!(
        pdu.room_id, "!chosen:example.test",
        "the hash names the room"
    );
    assert!(pdu.room_id.starts_with('!'), "a room ID: {}", pdu.room_id);
    assert_eq!(field(&pdu, "room_id"), None, "no room_id field");
}

#[test]
fn a_create_event_needs_object_content() {
    let result = build_create_event(&key(), &CLOCK, SupportedRoomVersion::V11, ALICE, &json!([]));
    assert!(
        matches!(result, Err(AppError::BadRequest(_))),
        "an array is not content"
    );
}

#[test]
fn a_tampered_event_does_not_verify() {
    let mut pdu = build_create_event(&key(), &CLOCK, SupportedRoomVersion::V11, ALICE, &json!({}))
        .expect("the create event builds");
    let _previous = pdu.json.insert(
        "origin_server_ts".to_owned(),
        CanonicalJsonValue::Integer(1_i32.into()),
    );
    assert!(!verifies(&pdu), "a changed field breaks the signature");
}
