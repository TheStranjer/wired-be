//! Tests of storing a join whose auth chain leaves out events the state holds.
//!
//! A resident server answering `omit_members=true` drops from `auth_chain`
//! whatever is in `state`, so the create event and others are only in the
//! state while chain events depend on them. Everything must still be stored
//! after the events it names in `auth_events`, and none of it rejected.

use serde_json::{Value, json};

use super::{
    PATIENT, RemoteJoin, count, current_state, join, join_remote_within, only_send_join, slot,
    support::{ALICE, FakeRoom, REMOTE, ROOM, Rig, Spec, key_of, rig, start_mock},
};
use crate::{
    matrix::{
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{self, to_canonical_object},
        signing_key::ServerSigningKey,
    },
    models::{matrix_event, matrix_room_state},
};

/// Checks that each of `events` is stored as an accepted outlier.
async fn assert_accepted_outliers(rig: &Rig, events: &[&Value], version: SupportedRoomVersion) {
    for event in events {
        let id = event_id_for(
            &to_canonical_object(event).expect("the event is an object"),
            version,
        )
        .expect("the event is named");
        let stored = matrix_event::get(rig.db.pool(), &id)
            .await
            .expect("reads")
            .expect("the room's event is stored");
        assert!(stored.outlier, "{} is an outlier", stored.kind);
        assert_eq!(stored.rejected_reason, None, "{} is accepted", stored.kind);
    }
}

#[tokio::test]
async fn a_chain_that_omits_the_create_event_of_the_state_is_stored_in_auth_order() {
    let rig = rig().await;
    let room = &rig.room;
    let mock = rig
        .serving(FakeRoom::answer(
            &room.state(),
            std::slice::from_ref(&room.founder),
        ))
        .await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    let sent = only_send_join(&mock).body.expect("the join is the body");
    assert_accepted_outliers(
        &rig,
        &[&room.create, &room.founder, &room.levels, &room.rules],
        SupportedRoomVersion::V11,
    )
    .await;
    assert_eq!(
        count(&rig, "matrix_events").await,
        5,
        "the four events and the join, none left out"
    );
    assert!(
        current_state(&rig)
            .await
            .contains(&slot("m.room.member", &rig.user(), &sent)),
        "the join is in the room's state"
    );
}

#[tokio::test]
async fn a_state_listed_against_auth_order_is_stored_in_auth_order() {
    let rig = rig().await;
    let room = &rig.room;
    let state = vec![
        room.rules.clone(),
        room.levels.clone(),
        room.founder.clone(),
        room.create.clone(),
    ];
    let mock = rig
        .serving(FakeRoom::answer(
            &state,
            &[room.levels.clone(), room.founder.clone()],
        ))
        .await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    assert_accepted_outliers(
        &rig,
        &[&room.create, &room.founder, &room.levels, &room.rules],
        SupportedRoomVersion::V11,
    )
    .await;
}

/// The room version of the second room.
const V12: SupportedRoomVersion = SupportedRoomVersion::V12;

/// `spec` hashed and signed by `key` as an event of a v12 room, whose ID is `room_id`.
///
/// The create event has no room ID: `None`.
fn signed_v12(room_id: Option<&str>, spec: &Spec<'_>, key: &ServerSigningKey) -> Value {
    let mut event = json!({
        "sender": spec.sender,
        "type": spec.kind,
        "state_key": spec.state_key,
        "content": spec.content,
        "origin_server_ts": 1_700_000_000_000_i64 + spec.depth,
        "depth": spec.depth,
        "prev_events": spec.prev,
        "auth_events": spec.auth,
    });
    if let (Some(room_id), Some(object)) = (room_id, event.as_object_mut()) {
        drop(object.insert("room_id".to_owned(), json!(room_id)));
    }
    let mut pdu = to_canonical_object(&event).expect("the event is an object");
    signing::hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut pdu,
        &V12.room_version_id(),
    )
    .expect("the event signs");
    serde_json::to_value(pdu).expect("the event is JSON")
}

/// The ID of `pdu` in a v12 room.
fn id_v12(pdu: &Value) -> String {
    event_id_for(
        &to_canonical_object(pdu).expect("the event is an object"),
        V12,
    )
    .expect("the event is named")
}

/// A room of version 12: its ID is its create event's hash, which no event lists as an auth event.
struct RoomV12 {
    /// The room's ID.
    room_id: String,
    /// The create event.
    create: Value,
    /// The founder's join.
    founder: Value,
    /// The power levels.
    levels: Value,
    /// The join rules (public).
    rules: Value,
}

impl RoomV12 {
    /// A public v12 room of the remote server.
    fn new() -> Self {
        let key = key_of(REMOTE, 7);
        let create = signed_v12(
            None,
            &Spec {
                kind: "m.room.create",
                state_key: "",
                sender: ALICE,
                content: json!({"room_version": "12"}),
                depth: 1,
                prev: &[],
                auth: &[],
            },
            &key,
        );
        let create_id = id_v12(&create);
        let room_id = format!("!{}", create_id.trim_start_matches('$'));
        let founder = signed_v12(
            Some(&room_id),
            &Spec {
                kind: "m.room.member",
                state_key: ALICE,
                sender: ALICE,
                content: json!({"membership": "join"}),
                depth: 2,
                prev: std::slice::from_ref(&create_id),
                auth: &[],
            },
            &key,
        );
        let founder_id = id_v12(&founder);
        let levels = signed_v12(
            Some(&room_id),
            &Spec {
                kind: "m.room.power_levels",
                state_key: "",
                sender: ALICE,
                content: json!({"users": {}, "users_default": 0, "events_default": 0,
                    "state_default": 50, "ban": 50, "kick": 50, "invite": 0, "redact": 50,
                    "events": {}}),
                depth: 3,
                prev: std::slice::from_ref(&founder_id),
                auth: std::slice::from_ref(&founder_id),
            },
            &key,
        );
        let levels_id = id_v12(&levels);
        let rules = signed_v12(
            Some(&room_id),
            &Spec {
                kind: "m.room.join_rules",
                state_key: "",
                sender: ALICE,
                content: json!({"join_rule": "public"}),
                depth: 4,
                prev: std::slice::from_ref(&levels_id),
                auth: &[levels_id.clone(), founder_id],
            },
            &key,
        );
        Self {
            room_id,
            create,
            founder,
            levels,
            rules,
        }
    }

    /// What `make_join` answers a join by `user` with.
    fn template(&self, user: &str) -> Value {
        json!({
            "room_version": "12",
            "event": {
                "room_id": self.room_id,
                "type": "m.room.member",
                "state_key": user,
                "sender": user,
                "origin": REMOTE,
                "origin_server_ts": 1_700_000_000_000_i64,
                "content": {"membership": "join"},
                "depth": 5,
                "prev_events": [id_v12(&self.rules)],
                "auth_events": [id_v12(&self.levels), id_v12(&self.rules)],
            },
        })
    }
}

#[tokio::test]
async fn a_v12_chain_that_omits_the_create_event_of_the_state_is_stored_in_auth_order() {
    let rig = rig().await;
    let room = RoomV12::new();
    let state = vec![
        room.create.clone(),
        room.founder.clone(),
        room.levels.clone(),
        room.rules.clone(),
    ];
    let mock = start_mock().await;
    mock.answer_make_join(200, room.template(&rig.user()));
    mock.answer_send_join(
        200,
        FakeRoom::answer(&state, std::slice::from_ref(&room.founder)),
    );
    let wish = RemoteJoin {
        user_id: rig.user(),
        room_id: room.room_id.clone(),
        via: vec![mock.destination.clone()],
        alias_server: None,
        named_by_client: false,
        content: serde_json::from_value(json!({"membership": "join", "displayname": "Bob"}))
            .expect("an object"),
    };

    let joined = join_remote_within(&rig.state, wish, PATIENT)
        .await
        .expect("the join");

    assert_eq!(joined, room.room_id, "joined");
    assert_accepted_outliers(
        &rig,
        &[&room.create, &room.founder, &room.levels, &room.rules],
        V12,
    )
    .await;
    assert_eq!(
        count(&rig, "matrix_events").await,
        5,
        "the four events and the join, none left out"
    );
    assert_eq!(
        matrix_room_state::room_version(rig.db.pool(), &room.room_id)
            .await
            .expect("reads"),
        Some("12".to_owned()),
        "the room is recorded as version 12"
    );
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), &room.room_id, &rig.user())
            .await
            .expect("reads"),
        "the user is joined"
    );
}
