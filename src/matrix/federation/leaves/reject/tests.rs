//! Tests of rejecting an invite to a room this server is not in.

use serde_json::json;

use super::*;
use crate::{
    matrix::federation::leaves::mock::{ROOM, Rig, closed_destination, rig, template},
    models::{
        matrix_event::MatrixEvent,
        matrix_room_state::{MatrixMembership, membership_of},
    },
};

/// A local user's invite to [`ROOM`] from a user of `sender_server`, stored.
async fn stored_invite(rig: &Rig, sender_server: &str) -> RemoteInvite {
    let invite = RemoteInvite {
        room_id: ROOM.to_owned(),
        user_id: format!("@bob:{}", rig.server_name()),
        sender: format!("@alice:{sender_server}"),
        event_id: "$invite".to_owned(),
        invite_room_state: json!([]),
    };
    matrix_invite_room_state::upsert(rig.db.pool(), &invite)
        .await
        .expect("the invite stores");
    invite
}

/// What the rejection left behind: the membership row and the leave event it points at.
async fn left(rig: &Rig, invite: &RemoteInvite) -> (MatrixMembership, MatrixEvent) {
    let pool = rig.db.pool();
    let membership = membership_of(pool, &invite.room_id, &invite.user_id)
        .await
        .expect("the membership reads")
        .expect("the user has a membership");
    let event = matrix_event::get(pool, &membership.event_id)
        .await
        .expect("the event reads")
        .expect("the leave event is stored");
    let invite_left = matrix_invite_room_state::get(pool, &invite.room_id, &invite.user_id)
        .await
        .expect("the invite reads");
    assert_eq!(invite_left, None, "the stored invite is dropped");
    (membership, event)
}

/// The inviting server takes the leave: its template is signed and sent back, and the user has left.
#[tokio::test]
async fn an_invite_is_rejected_through_the_inviting_server() {
    let rig = rig().await;
    let invite = stored_invite(&rig, &rig.mock.destination).await;
    rig.mock
        .answer_make_leave(200, template(ROOM, &invite.user_id));
    reject_remote_invite(&rig.state, &invite, None)
        .await
        .expect("the invite is rejected");

    assert_eq!(
        rig.mock.sent_leave()["content"],
        json!({"membership": "leave"}),
        "without a reason the content is the template's"
    );
    let requests = rig.mock.seen();
    assert_eq!(requests.len(), 2, "make_leave, then send_leave");
    let (membership, event) = left(&rig, &invite).await;
    assert_eq!(membership.membership, "leave", "the user has left");
    assert_eq!(membership.sender, invite.user_id, "by their own hand");
    assert_eq!(
        event.json,
        rig.mock.sent_leave(),
        "the stored leave is the one the inviting server accepted"
    );
    assert!(event.outlier, "no state of the room to place it in");
    assert_eq!(event.state_key.as_deref(), Some(invite.user_id.as_str()));
}

/// With the inviting server unreachable the invite is still rejected here, signed by us.
#[tokio::test]
async fn an_unreachable_server_is_rejected_locally() {
    let rig = rig().await;
    let gone = closed_destination().await;
    let invite = stored_invite(&rig, &gone).await;
    reject_remote_invite(&rig.state, &invite, None)
        .await
        .expect("an unreachable server does not stop the rejection");

    assert!(rig.mock.seen().is_empty(), "the mock was never asked");
    let (membership, event) = left(&rig, &invite).await;
    assert_eq!(membership.membership, "leave", "the user has left");
    assert_eq!(
        event.json["prev_events"],
        json!(["$invite"]),
        "the local leave follows the invite"
    );
    assert!(
        event.json["signatures"][rig.server_name()].is_object(),
        "the local leave is signed by this server"
    );
}

/// A server that refuses either request does not keep the user in the invite.
#[tokio::test]
async fn a_refusing_server_is_rejected_locally() {
    let rig = rig().await;
    let invite = stored_invite(&rig, &rig.mock.destination).await;
    rig.mock.answer_make_leave(
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "User is not in the room."}),
    );
    reject_remote_invite(&rig.state, &invite, None)
        .await
        .expect("a refusal does not stop the rejection");

    assert_eq!(rig.mock.seen().len(), 1, "only make_leave was tried");
    let (membership, _event) = left(&rig, &invite).await;
    assert_eq!(membership.membership, "leave", "the user has left");

    let again = stored_invite(&rig, &rig.mock.destination).await;
    rig.mock
        .answer_make_leave(200, template(ROOM, &again.user_id));
    rig.mock.answer_send_leave(
        500,
        json!({"errcode": "M_UNKNOWN", "error": "the database is down"}),
    );
    reject_remote_invite(&rig.state, &again, None)
        .await
        .expect("a failed send_leave does not stop the rejection");
    let (second, event) = left(&rig, &again).await;
    assert_eq!(second.membership, "leave", "left after a failed send");
    assert!(
        event.json["signatures"][rig.server_name()].is_object(),
        "the local leave is signed by this server"
    );
}

/// A sender without a server name cannot be asked; the invite is rejected here.
#[tokio::test]
async fn a_sender_without_a_server_is_rejected_locally() {
    let rig = rig().await;
    let mut invite = stored_invite(&rig, "x").await;
    invite.sender = "alice".to_owned();
    matrix_invite_room_state::upsert(rig.db.pool(), &invite)
        .await
        .expect("the invite stores");
    reject_remote_invite(&rig.state, &invite, None)
        .await
        .expect("the invite is rejected");
    let (membership, _event) = left(&rig, &invite).await;
    assert_eq!(membership.membership, "leave", "the user has left");
    assert!(rig.mock.seen().is_empty(), "nobody was asked");
}

/// A reason is in the content of the leave sent to the inviting server, and of the stored one.
#[tokio::test]
async fn a_reason_is_sent_to_the_inviting_server() {
    let rig = rig().await;
    let invite = stored_invite(&rig, &rig.mock.destination).await;
    rig.mock
        .answer_make_leave(200, template(ROOM, &invite.user_id));
    reject_remote_invite(&rig.state, &invite, Some("no thanks"))
        .await
        .expect("the invite is rejected");

    let expected = json!({"membership": "leave", "reason": "no thanks"});
    assert_eq!(rig.mock.sent_leave()["content"], expected, "sent");
    let (_membership, event) = left(&rig, &invite).await;
    assert_eq!(event.json["content"], expected, "stored");
}

/// A leave made here alone has the reason too.
#[tokio::test]
async fn a_local_rejection_keeps_the_reason() {
    let rig = rig().await;
    let gone = closed_destination().await;
    let invite = stored_invite(&rig, &gone).await;
    reject_remote_invite(&rig.state, &invite, Some("no thanks"))
        .await
        .expect("the invite is rejected");

    let (_membership, event) = left(&rig, &invite).await;
    assert_eq!(
        event.json["content"],
        json!({"membership": "leave", "reason": "no thanks"}),
        "stored"
    );
}
