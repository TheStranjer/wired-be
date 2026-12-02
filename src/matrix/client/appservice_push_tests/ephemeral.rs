//! Typing, receipts and presence pushed to an application service.

use serde_json::{Value, json};

use super::{Rig, rig};
use crate::{
    jobs::AttemptInfo,
    matrix::{
        appservice::send::Outcome,
        ephemeral::typing,
        federation::edu::{
            EduHandler as _, presence::PresenceHandler, receipt::ReceiptHandler,
            typing::TypingHandler,
        },
    },
};

/// The unstable ephemeral key.
const UNSTABLE: &str = "de.sorunome.msc2409.ephemeral";

/// A room alice and bob are both joined to, with nothing left to push.
async fn shared_room(rig: &Rig) -> String {
    let room = rig.invite_bob().await;
    rig.join_bob(&room).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    room
}

/// Alice starts typing in `room`.
async fn start_typing(rig: &Rig, room: &str) {
    let path = format!("/v3/rooms/{room}/typing/{}", rig.alice.user_id);
    let body = json!({"typing": true, "timeout": 30000});
    let _typing = rig.ok("PUT", &path, &rig.alice.bearer, &body).await;
}

/// The item of type `kind` in the list `items`.
fn item(items: &Value, kind: &str) -> Value {
    items
        .as_array()
        .and_then(|list| list.iter().find(|entry| entry["type"] == kind))
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} in {items}"))
}

/// Alice types, reads `event_id` and sets her presence.
async fn act(rig: &Rig, room: &str, event_id: &str) {
    start_typing(rig, room).await;
    let receipt = format!("/v3/rooms/{room}/receipt/m.read/{event_id}");
    let _read = rig
        .ok("POST", &receipt, &rig.alice.bearer, &json!({}))
        .await;
    let presence = format!("/v3/presence/{}/status", rig.alice.user_id);
    let online = json!({"presence": "online"});
    let _set = rig.ok("PUT", &presence, &rig.alice.bearer, &online).await;
}

#[tokio::test]
async fn each_flag_selects_its_key() {
    for flags in [(true, false), (false, true), (true, true)] {
        let rig = rig(flags).await;
        let room = shared_room(&rig).await;
        let event_id = rig.message(&room, "t1", "hi").await;
        act(&rig, &room, &event_id).await;
        assert_eq!(rig.deliver().await, Outcome::Drained);

        let body = rig.last().body;
        assert_eq!(body.get("ephemeral").is_some(), flags.0, "{flags:?}");
        assert_eq!(body.get(UNSTABLE).is_some(), flags.1, "{flags:?}");
        if flags.0 && flags.1 {
            assert_eq!(body["ephemeral"], body[UNSTABLE], "the same list");
        }
        let items = &body[if flags.0 { "ephemeral" } else { UNSTABLE }];
        let typing = item(items, "m.typing");
        assert_eq!(typing["room_id"], room);
        assert_eq!(typing["content"]["user_ids"], json!([rig.alice.user_id]));
        let receipt = item(items, "m.receipt");
        assert_eq!(receipt["room_id"], room);
        assert!(
            receipt["content"][&event_id]["m.read"][&rig.alice.user_id]["ts"].is_i64(),
            "{receipt}"
        );
        let presence = item(items, "m.presence");
        assert_eq!(presence["sender"], rig.alice.user_id);
        assert_eq!(presence["content"]["presence"], "online");
    }
}

#[tokio::test]
async fn without_a_flag_no_ephemeral_data_is_pushed() {
    let rig = rig((false, false)).await;
    let room = shared_room(&rig).await;
    let event_id = rig.message(&room, "t1", "hi").await;
    act(&rig, &room, &event_id).await;
    assert_eq!(rig.waiting().await, 1, "the message alone");
    assert_eq!(rig.deliver().await, Outcome::Drained);
    let body = rig.last().body;
    assert!(body.get("ephemeral").is_none(), "{body}");
    assert!(body.get(UNSTABLE).is_none(), "{body}");
}

/// Joins the remote user `user_id` to `room`.
async fn join_remote(rig: &Rig, room: &str, user_id: &str) {
    let joined = sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', '$carol', 1, $2)",
    )
    .bind(room)
    .bind(user_id)
    .execute(rig.db.pool())
    .await
    .expect("joined")
    .rows_affected();
    assert_eq!(joined, 1);
}

#[tokio::test]
async fn a_timed_out_typist_is_pushed() {
    let rig = rig((true, false)).await;
    let room = shared_room(&rig).await;
    start_typing(&rig, &room).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let expired = sqlx::query("UPDATE matrix_typing SET expires_at = now() - interval '1 minute'")
        .execute(rig.db.pool())
        .await
        .expect("back-dated")
        .rows_affected();
    assert_eq!(expired, 1);
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 1,
    };
    let swept = typing::handle_sweep(rig.state.clone(), attempt, json!({})).await;
    assert_eq!(swept, Ok(()));
    assert_eq!(rig.deliver().await, Outcome::Drained);
    let stopped = item(&rig.last().body["ephemeral"], "m.typing");
    assert_eq!(stopped["content"]["user_ids"], json!([]), "timed out");
}

#[tokio::test]
async fn remote_ephemeral_data_is_pushed() {
    let rig = rig((true, false)).await;
    let room = shared_room(&rig).await;
    let event_id = rig.message(&room, "t1", "hi").await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let carol = "@carol:remote.test";
    join_remote(&rig, &room, carol).await;
    let typing = json!({"room_id": room, "user_id": carol, "typing": true});
    TypingHandler
        .handle_edu(&rig.state, "remote.test", &typing)
        .await
        .expect("typing");
    let read = json!({"event_ids": [event_id], "data": {"ts": 7}});
    let receipt = json!({ room.as_str(): {"m.read": {carol: read}} });
    ReceiptHandler
        .handle_edu(&rig.state, "remote.test", &receipt)
        .await
        .expect("receipt");
    let matrix = rig.state.matrix.as_deref().expect("matrix");
    let handler = PresenceHandler::new(
        rig.db.pool().clone(),
        matrix.notifier.clone(),
        &rig.state.config.matrix,
    );
    let presence = json!({"push": [{"user_id": carol, "presence": "online"}]});
    handler
        .handle_edu(&rig.state, "remote.test", &presence)
        .await
        .expect("presence");
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let items = &rig.last().body["ephemeral"];
    assert_eq!(
        item(items, "m.typing")["content"]["user_ids"],
        json!([carol])
    );
    assert_eq!(
        item(items, "m.receipt")["content"][&event_id]["m.read"][carol],
        json!({"ts": 7})
    );
    assert_eq!(item(items, "m.presence")["sender"], carol);
}
