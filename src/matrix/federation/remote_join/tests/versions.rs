//! Joining a room of an older version (9) through the mock resident server.
//!
//! Version 9 rooms carry `creator` in the create event, may write power levels
//! as strings, and are offered in `make_join`'s `ver` parameters.

use serde_json::{Value, json};

use super::{
    count, current_state, join, only_send_join,
    support::{ALICE, REMOTE, ROOM, Rig, Spec, id_in, rig, signed_in, start_mock},
};
use crate::{
    matrix::{federation::fetch::encode, room_version::SupportedRoomVersion},
    models::{matrix_event, matrix_room_state},
};

/// The version of the room under test.
const V9: SupportedRoomVersion = SupportedRoomVersion::V9;

/// A v9 room of the remote server: its events, signed by the key of `rig.room`.
struct RoomV9 {
    /// The create event.
    create: Value,
    /// The founder's join.
    founder: Value,
    /// The power levels, written with string integers.
    levels: Value,
    /// The join rules (public).
    rules: Value,
}

impl RoomV9 {
    /// The four events a room starts with, signed by the remote server.
    fn new(rig: &Rig) -> Self {
        let key = &rig.room.key;
        let create = signed_in(
            V9,
            &Spec {
                kind: "m.room.create",
                state_key: "",
                sender: ALICE,
                content: json!({"room_version": "9", "creator": ALICE}),
                depth: 1,
                prev: &[],
                auth: &[],
            },
            key,
        );
        let create_id = id_in(V9, &create);
        let founder = signed_in(
            V9,
            &Spec {
                kind: "m.room.member",
                state_key: ALICE,
                sender: ALICE,
                content: json!({"membership": "join"}),
                depth: 2,
                prev: std::slice::from_ref(&create_id),
                auth: std::slice::from_ref(&create_id),
            },
            key,
        );
        let founder_id = id_in(V9, &founder);
        let levels = signed_in(
            V9,
            &Spec {
                kind: "m.room.power_levels",
                state_key: "",
                sender: ALICE,
                content: json!({
                    "users": {ALICE: "100"},
                    "users_default": "0",
                    "events_default": "0",
                    "state_default": "50",
                    "ban": "50",
                    "kick": "50",
                    "invite": "0",
                    "redact": "50",
                    "events": {},
                }),
                depth: 3,
                prev: std::slice::from_ref(&founder_id),
                auth: &[create_id.clone(), founder_id.clone()],
            },
            key,
        );
        let levels_id = id_in(V9, &levels);
        let rules = signed_in(
            V9,
            &Spec {
                kind: "m.room.join_rules",
                state_key: "",
                sender: ALICE,
                content: json!({"join_rule": "public"}),
                depth: 4,
                prev: std::slice::from_ref(&levels_id),
                auth: &[create_id, levels_id.clone(), founder_id],
            },
            key,
        );
        Self {
            create,
            founder,
            levels,
            rules,
        }
    }

    /// The IDs a join by a new member names as its `auth_events`.
    fn join_auth(&self) -> Vec<String> {
        vec![
            id_in(V9, &self.create),
            id_in(V9, &self.levels),
            id_in(V9, &self.rules),
        ]
    }

    /// The events of the room's state before the join.
    fn state(&self) -> Vec<Value> {
        vec![
            self.create.clone(),
            self.founder.clone(),
            self.levels.clone(),
            self.rules.clone(),
        ]
    }

    /// What `make_join` answers a join by `user` with.
    fn template(&self, user: &str) -> Value {
        json!({
            "room_version": "9",
            "event": {
                "room_id": ROOM,
                "type": "m.room.member",
                "state_key": user,
                "sender": user,
                "origin": REMOTE,
                "origin_server_ts": 1_700_000_000_000_i64,
                "content": {"membership": "join"},
                "depth": 5,
                "prev_events": [id_in(V9, &self.rules)],
                "auth_events": self.join_auth(),
            },
        })
    }

    /// What `send_join` answers with.
    fn answer(&self) -> Value {
        json!({
            "origin": REMOTE,
            "state": self.state(),
            "auth_chain": [self.create.clone(), self.founder.clone(), self.levels.clone()],
            "members_omitted": false,
        })
    }
}

/// A user joins a remote v9 room: the version is offered, the room is stored as v9, the user is in.
#[tokio::test]
async fn a_remote_v9_room_can_be_joined() {
    let rig = rig().await;
    let room = RoomV9::new(&rig);
    let mock = start_mock().await;
    mock.answer_make_join(200, room.template(&rig.user()));
    mock.answer_send_join(200, room.answer());

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "the room ID comes back");
    let makes = mock.seen_with("/make_join/");
    assert_eq!(makes.len(), 1, "one make_join");
    assert!(
        makes.iter().all(|seen| seen.uri.contains("ver=9")),
        "version 9 is offered: {makes:?}"
    );
    let request = only_send_join(&mock);
    let sent = request.body.clone().expect("the join is the body");
    let join_id = id_in(V9, &sent);
    assert!(
        request.uri.contains(&format!(
            "/send_join/{}/{}?",
            encode(ROOM),
            encode(&join_id)
        )),
        "the path names the room and the v9 event: {}",
        request.uri
    );
    assert_eq!(
        matrix_room_state::room_version(rig.db.pool(), ROOM)
            .await
            .expect("reads"),
        Some("9".to_owned()),
        "the room is recorded as version 9"
    );
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is joined"
    );
    let state = current_state(&rig).await;
    assert!(
        state.contains(&(
            "m.room.create".to_owned(),
            String::new(),
            id_in(V9, &room.create)
        )),
        "the create event is the room's"
    );
    assert!(
        state.contains(&("m.room.member".to_owned(), rig.user(), join_id.clone())),
        "the join is the user's membership"
    );
    let stored = matrix_event::get(rig.db.pool(), &join_id)
        .await
        .expect("reads")
        .expect("the join is stored");
    assert_eq!(stored.rejected_reason, None, "the join is accepted");
}

/// A v9 room whose create event says another version is refused, and nothing is stored.
#[tokio::test]
async fn a_create_event_of_another_version_is_refused() {
    let rig = rig().await;
    let room = RoomV9::new(&rig);
    let mock = start_mock().await;
    let mut template = room.template(&rig.user());
    template["room_version"] = json!("8");
    mock.answer_make_join(200, template);
    mock.answer_send_join(200, room.answer());

    let refused = join(&rig, &[&mock.destination]).await;

    assert!(refused.is_err(), "the create event says 9, not 8");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "no room is kept");
}
