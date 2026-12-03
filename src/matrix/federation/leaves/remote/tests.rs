//! Tests of leaving through a resident server and of the local rejection.

use ruma::signatures::{PublicKeyMap, PublicKeySet};
use serde_json::{Value, json};

use super::*;
use crate::matrix::{
    federation::{
        keyring::PublicKey,
        leaves::mock::{ROOM, Rig, rig, template},
    },
    signing::{Outcome, verify_event},
};

/// The local user who leaves.
fn local_user(rig: &Rig) -> String {
    format!("@bob:{}", rig.server_name())
}

/// A stored invite of the local user, from a user of `sender_server`.
fn invite(rig: &Rig, state: Value) -> RemoteInvite {
    RemoteInvite {
        room_id: ROOM.to_owned(),
        user_id: local_user(rig),
        sender: "@alice:remote.example".to_owned(),
        event_id: "$invite".to_owned(),
        invite_room_state: state,
    }
}

/// `leave_through` the mock for the local user.
async fn leave(rig: &Rig) -> Result<Pdu, LeaveError> {
    let user_id = local_user(rig);
    leave_through(rig.matrix(), &rig.mock.destination, ROOM, &user_id, None).await
}

/// The template is checked, filled in, signed and sent back to the resident server.
#[tokio::test]
async fn the_template_is_signed_and_sent() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    rig.mock.answer_make_leave(200, template(ROOM, &user_id));
    let pdu = leave(&rig).await.expect("the leave goes through");

    let seen = rig.mock.seen();
    assert_eq!(seen.len(), 2, "one make_leave and one send_leave");
    let make = seen.first().expect("a first request");
    assert_eq!(make.method, "GET", "make_leave is a GET");
    assert!(
        make.uri.starts_with("/_matrix/federation/v1/make_leave/"),
        "make_leave path: {}",
        make.uri
    );
    let send = seen.get(1).expect("a second request");
    assert_eq!(send.method, "PUT", "send_leave is a PUT");
    assert!(
        send.uri.starts_with("/_matrix/federation/v2/send_leave/")
            && send.uri.ends_with(&encode(&pdu.event_id)),
        "send_leave path names the event: {}",
        send.uri
    );

    let body = rig.mock.sent_leave();
    assert_eq!(
        body,
        serde_json::to_value(&pdu.json).expect("the event is JSON"),
        "the body is the signed event"
    );
    assert_eq!(body["sender"], json!(user_id), "the user leaves");
    assert_eq!(body["state_key"], json!(user_id), "their own membership");
    assert_eq!(body["origin"], json!(rig.server_name()), "from our server");
    assert_eq!(body["content"]["membership"], json!("leave"), "a leave");
    assert_eq!(body["depth"], json!(5), "the template's depth");
    assert_eq!(
        body["prev_events"],
        json!(["$invite"]),
        "the template's prevs"
    );
    assert_eq!(
        body["origin_server_ts"],
        json!(1_700_000_000_000_i64),
        "the template's timestamp"
    );
    assert_eq!(pdu.room_id, ROOM, "the room");
    assert!(pdu.event_id.starts_with('$'), "named by its reference hash");

    let key = &rig.matrix().signing_key;
    let public = PublicKey::new(key.keypair.public_key().to_vec());
    let keys = PublicKeyMap::from([(
        key.server_name.clone(),
        PublicKeySet::from([(key.key_id.clone(), public)]),
    )]);
    assert_eq!(
        verify_event(
            &pdu.json,
            &SupportedRoomVersion::V11.room_version_id(),
            &keys
        ),
        Outcome::Verified,
        "the leave is hashed and signed by this server"
    );
}

/// A template that is not the user's leave from the room is discarded, and nothing is sent.
#[tokio::test]
async fn a_template_that_is_not_the_users_leave_is_discarded() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    let mutations = [
        ("type", json!("m.room.message")),
        ("sender", json!("@mallory:remote.example")),
        ("state_key", json!("@mallory:remote.example")),
        ("room_id", json!("!other:remote.example")),
    ];
    for (field, value) in mutations {
        let mut bad = template(ROOM, &user_id);
        bad["event"][field] = value;
        rig.mock.answer_make_leave(200, bad);
        let error = leave(&rig).await.expect_err("the template is refused");
        assert!(
            matches!(error, LeaveError::Malformed(_)),
            "a template with a wrong {field} is malformed, got {error}"
        );
    }
    let mut join = template(ROOM, &user_id);
    join["event"]["content"]["membership"] = json!("join");
    rig.mock.answer_make_leave(200, join);
    assert!(
        matches!(leave(&rig).await, Err(LeaveError::Malformed(_))),
        "a template that joins is malformed"
    );
    assert!(
        rig.mock
            .seen()
            .iter()
            .all(|request| request.method == "GET"),
        "nothing was sent back to the resident server"
    );
}

/// An unsupported room version, or an answer without an event, is malformed.
#[tokio::test]
async fn an_unusable_answer_is_malformed() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    let mut old = template(ROOM, &user_id);
    old["room_version"] = json!("1");
    rig.mock.answer_make_leave(200, old);
    assert!(
        matches!(leave(&rig).await, Err(LeaveError::Malformed(_))),
        "room version 1 is not supported"
    );
    rig.mock
        .answer_make_leave(200, json!({"room_version": "11"}));
    assert!(
        matches!(leave(&rig).await, Err(LeaveError::Malformed(_))),
        "an answer without an event is malformed"
    );
}

/// A refusal by the resident server, of either request, is a federation error.
#[tokio::test]
async fn a_refusal_is_a_federation_error() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    rig.mock.answer_make_leave(
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "User is not in the room."}),
    );
    assert!(
        matches!(
            leave(&rig).await,
            Err(LeaveError::Federation(FederationError::Remote {
                status: 403,
                ..
            }))
        ),
        "make_leave refused"
    );
    rig.mock.answer_make_leave(200, template(ROOM, &user_id));
    rig.mock.answer_send_leave(
        400,
        json!({"errcode": "M_INVALID_PARAM", "error": "Not a leave event."}),
    );
    assert!(
        matches!(
            leave(&rig).await,
            Err(LeaveError::Federation(FederationError::Remote {
                status: 400,
                ..
            }))
        ),
        "send_leave refused"
    );
}

/// The local rejection follows the invite and takes the version of its stripped create event.
#[tokio::test]
async fn the_local_rejection_follows_the_invite() {
    let rig = rig().await;
    let key = &rig.matrix().signing_key;
    let stub = json!([{
        "type": "m.room.create",
        "state_key": "",
        "sender": "@alice:remote.example",
        "content": {"room_version": "10"},
    }]);
    let pdu = local_rejection(key, &invite(&rig, stub), 1_700_000_000_123, None).expect("it signs");
    assert_eq!(pdu.version, SupportedRoomVersion::V10, "the stub's version");
    assert_eq!(pdu.prev_events, ["$invite"], "after the invite");
    assert_eq!(pdu.auth_events, ["$invite"], "authorised by the invite");
    assert_eq!(pdu.room_id, ROOM, "the room");
    let object = serde_json::to_value(&pdu.json).expect("JSON");
    assert_eq!(object["content"], json!({"membership": "leave"}), "a leave");
    assert_eq!(object["sender"], json!(local_user(&rig)), "by the user");
    assert!(
        object["signatures"][rig.server_name()].is_object(),
        "signed by this server"
    );

    let default = local_rejection(key, &invite(&rig, json!([])), 1_700_000_000_123, None)
        .expect("it signs without a stub");
    assert_eq!(
        default.version,
        SupportedRoomVersion::DEFAULT,
        "the default version without a create event"
    );
}
