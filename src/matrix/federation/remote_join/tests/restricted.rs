//! Tests of joining a restricted room: retrying other servers when one cannot authorise the join.

use serde_json::{Value, json};

use super::{
    PATIENT, RemoteJoin, join, join_remote_within,
    support::{ROOM, Rig, rig, start_mock},
};
use crate::matrix::error::MatrixError;

/// A room the join rules of [`ROOM`] allow.
const SPACE: &str = "!space:remote.example";

/// The answer of a server that cannot authorise the join, with `errcode`.
fn unable(errcode: &str) -> Value {
    json!({"errcode": errcode, "error": "no user here can authorise the join"})
}

/// The hierarchy answer of a server that says [`ROOM`] allows the members of `allowed`.
fn hierarchy_allowing(allowed: &[&str]) -> Value {
    json!({
        "room": {
            "room_id": ROOM,
            "join_rule": "restricted",
            "allowed_room_ids": allowed,
            "children_state": [],
        },
        "children": [],
        "inaccessible_children": [],
    })
}

/// Records that `user_id` is joined to [`SPACE`], as this server's copy of it holds.
async fn in_space(rig: &Rig, user_id: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(SPACE)
    .bind(user_id)
    .bind(format!("$join{user_id}"))
    .execute(rig.db.pool())
    .await
    .map(drop)
    .expect("the membership row inserts");
}

#[tokio::test]
async fn a_server_that_cannot_authorise_is_replaced_by_one_of_an_allowed_room() {
    for errcode in ["M_UNABLE_TO_GRANT_JOIN", "M_UNABLE_TO_AUTHORISE_JOIN"] {
        let rig = rig().await;
        let refusing = start_mock().await;
        refusing.answer_make_join(400, unable(errcode));
        refusing.answer_hierarchy(200, hierarchy_allowing(&[SPACE]));
        let resident = rig.serving(rig.room.good_answer()).await;
        in_space(&rig, &rig.user()).await;
        in_space(&rig, &format!("@carol:{}", resident.destination)).await;

        let joined = join(&rig, &[&refusing.destination]).await;

        assert_eq!(joined.as_deref().ok(), Some(ROOM), "{errcode}: the join");
        assert_eq!(
            refusing.seen_with("/make_join/").len(),
            1,
            "{errcode}: the first server was asked"
        );
        assert!(
            refusing.seen_with("/send_join/").is_empty(),
            "{errcode}: and sent nothing"
        );
        assert_eq!(
            refusing.seen_with("/hierarchy/").len(),
            1,
            "{errcode}: it was asked what the room allows"
        );
        assert_eq!(
            resident.seen_with("/send_join/").len(),
            1,
            "{errcode}: the server of the allowed room took the join"
        );
    }
}

#[tokio::test]
async fn a_user_in_none_of_the_allowed_rooms_is_refused_at_once() {
    let rig = rig().await;
    let refusing = start_mock().await;
    refusing.answer_make_join(400, unable("M_UNABLE_TO_AUTHORISE_JOIN"));
    refusing.answer_hierarchy(200, hierarchy_allowing(&[SPACE]));
    let resident = rig.serving(rig.room.good_answer()).await;
    in_space(&rig, &format!("@carol:{}", resident.destination)).await;

    let error = join(&rig, &[&refusing.destination, &resident.destination])
        .await
        .expect_err("the user is in no allowed room");

    assert_eq!(error.status.as_u16(), 403, "forbidden");
    assert_eq!(error.errcode, "M_FORBIDDEN", "the spec's error");
    assert!(
        resident.seen().is_empty(),
        "no other server was asked: {:?}",
        resident.seen()
    );
}

#[tokio::test]
async fn a_refusal_that_names_no_allowed_room_moves_on_to_the_next_server() {
    let rig = rig().await;
    let refusing = start_mock().await;
    refusing.answer_make_join(400, unable("M_UNABLE_TO_GRANT_JOIN"));
    let resident = rig.serving(rig.room.good_answer()).await;

    let joined = join(&rig, &[&refusing.destination, &resident.destination]).await;

    assert_eq!(
        joined.as_deref().ok(),
        Some(ROOM),
        "the second server's join"
    );
    assert_eq!(refusing.seen_with("/make_join/").len(), 1, "asked first");
    assert_eq!(resident.seen_with("/send_join/").len(), 1, "then joined");
}

/// Joins through `via` as a client that named those servers.
async fn join_named(rig: &Rig, via: &[&String]) -> Result<String, MatrixError> {
    let wish = RemoteJoin {
        named_by_client: true,
        ..rig.wish(via)
    };
    join_remote_within(&rig.state, wish, PATIENT).await
}

/// Complement `TestRestrictedRoomsRemoteJoinFailOver`: only the named servers are tried.
#[tokio::test]
async fn a_client_that_named_servers_is_not_sent_to_others() {
    let rig = rig().await;
    let refusing = start_mock().await;
    refusing.answer_make_join(400, unable("M_UNABLE_TO_AUTHORISE_JOIN"));
    refusing.answer_hierarchy(200, hierarchy_allowing(&[SPACE]));
    let resident = rig.serving(rig.room.good_answer()).await;
    in_space(&rig, &rig.user()).await;
    in_space(&rig, &format!("@carol:{}", resident.destination)).await;

    let alone = join_named(&rig, &[&refusing.destination]).await;

    assert!(alone.is_err(), "the named server cannot: {alone:?}");
    assert!(refusing.seen_with("/hierarchy/").is_empty(), "no widening");
    assert!(resident.seen().is_empty(), "no other server was asked");

    let both = join_named(&rig, &[&refusing.destination, &resident.destination]).await;

    assert_eq!(both.as_deref().ok(), Some(ROOM), "the second named server");
    assert_eq!(resident.seen_with("/send_join/").len(), 1, "joined there");
}

#[tokio::test]
async fn an_allowed_room_nobody_else_is_in_adds_no_server() {
    let rig = rig().await;
    let refusing = start_mock().await;
    refusing.answer_make_join(400, unable("M_UNABLE_TO_GRANT_JOIN"));
    refusing.answer_hierarchy(200, hierarchy_allowing(&[SPACE]));
    let resident = rig.serving(rig.room.good_answer()).await;
    in_space(&rig, &rig.user()).await;

    let joined = join(&rig, &[&refusing.destination, &resident.destination]).await;

    assert_eq!(
        joined.as_deref().ok(),
        Some(ROOM),
        "the user is in the space, and the via server still serves"
    );
    assert_eq!(resident.seen_with("/send_join/").len(), 1, "joined there");
}
