//! Tests of who sends a committed event on: [`Dispatch`].

use super::*;

/// A membership event of `user` in the room, with `membership`.
async fn member(room: &Room, user: &str, membership: &str) -> Pdu {
    room.send(
        user,
        "m.room.member",
        Some(user),
        &json!({"membership": membership}),
    )
    .await
}

/// Persists `pdu` with `dispatch` and checks it was accepted.
async fn accept_dispatched(room: &Room, pdu: &Pdu, dispatch: Dispatch) {
    let opts = PersistOptions {
        dispatch,
        ..PersistOptions::default()
    };
    let (_position, verdict) = stored(persist_with(&room.state, pdu, opts).await);
    assert_eq!(verdict, Verdict::Accepted, "{} is accepted", pdu.event_id);
}

#[tokio::test]
async fn a_remote_join_sent_on_behalf_of_its_origin_goes_to_the_other_servers_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_B).await;
    let join = member(&room, REMOTE_A, "join").await;
    accept_dispatched(&room, &join, Dispatch::OnBehalfOfSender).await;
    assert_eq!(
        room.queued("b.test").await,
        vec![join.event_id.clone()],
        "the other remote server is sent the join"
    );
    assert!(
        room.queued("a.test").await.is_empty(),
        "the origin is not sent its own join"
    );
    assert!(room.queued(SERVER).await.is_empty(), "not our own server");
}

#[tokio::test]
async fn a_remote_leave_sent_on_behalf_of_its_origin_goes_to_the_other_servers_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    room.remote_joins(REMOTE_B).await;
    let leave = member(&room, REMOTE_A, "leave").await;
    accept_dispatched(&room, &leave, Dispatch::OnBehalfOfSender).await;
    assert_eq!(
        room.queued("b.test").await,
        vec![leave.event_id.clone()],
        "the other remote server is sent the leave"
    );
    assert!(
        room.queued("a.test").await.is_empty(),
        "the origin, the target's server, is not sent its own leave"
    );
}

#[tokio::test]
async fn a_remote_join_without_a_dispatch_is_not_relayed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_B).await;
    let join = member(&room, REMOTE_A, "join").await;
    accept_dispatched(&room, &join, Dispatch::Local).await;
    assert!(room.queued("b.test").await.is_empty(), "not relayed");
    assert!(room.queued("a.test").await.is_empty(), "not echoed");
}

#[tokio::test]
async fn a_withheld_local_join_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let join = member(&room, BOB, "join").await;
    accept_dispatched(&room, &join, Dispatch::Withheld).await;
    assert!(
        room.queued("a.test").await.is_empty(),
        "the resident server sends it, not us"
    );
}

#[tokio::test]
async fn a_local_join_with_the_default_dispatch_is_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let join = member(&room, BOB, "join").await;
    accept_dispatched(&room, &join, Dispatch::Local).await;
    assert_eq!(room.queued("a.test").await, vec![join.event_id.clone()]);
}
