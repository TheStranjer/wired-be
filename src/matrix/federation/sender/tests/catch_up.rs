//! Tests of catch-up mode: the switch, the tracking and the catch-up transaction.

use std::{slice::from_ref, time::Duration};

use serde_json::json;
use sqlx::PgPool;

use super::{edu, event_id, rig, store_events};
use crate::{
    matrix::federation::sender::{CATCH_UP_QUEUE_LIMIT, Outcome},
    models::{
        matrix_destination, matrix_destination_room as rooms, matrix_federation_outbox as outbox,
    },
};

/// The event ID of the event [`store_event`] stores as number `n`.
pub(super) fn ev(n: i32) -> String {
    format!("$ev{n}:x.test")
}

/// Stores event number `n` in `room`, sent by `sender`, and returns its stream ordering.
pub(super) async fn store_event(pool: &PgPool, room: &str, n: i32, sender: &str) -> i64 {
    let id = ev(n);
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO matrix_events
             (event_id, room_id, \"type\", sender, origin_server_ts, depth,
              topological_ordering, json)
         VALUES ($1, $2, 'm.room.message', $3, $4, $4, $4, $5)
         RETURNING stream_ordering",
    )
    .bind(&id)
    .bind(room)
    .bind(sender)
    .bind(i64::from(n))
    .bind(json!({"event_id": id, "room_id": room, "sender": sender, "type": "m.room.message"}))
    .fetch_one(pool)
    .await
    .expect("the event is stored")
}

/// Makes `ids` the forward extremities of `room`.
pub(super) async fn set_extremities(pool: &PgPool, room: &str, ids: &[String]) {
    sqlx::query("DELETE FROM matrix_forward_extremities WHERE room_id = $1")
        .bind(room)
        .execute(pool)
        .await
        .map(drop)
        .expect("the old extremities are gone");
    sqlx::query(
        "INSERT INTO matrix_forward_extremities (room_id, event_id)
         SELECT $1::text, unnest($2::text[])",
    )
    .bind(room)
    .bind(ids)
    .execute(pool)
    .await
    .map(drop)
    .expect("the extremities are set");
}

/// Makes `user` a joined member of `room`.
pub(super) async fn join(pool: &PgPool, room: &str, user: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', '$member:x.test', 0, $2)",
    )
    .bind(room)
    .bind(user)
    .execute(pool)
    .await
    .map(drop)
    .expect("the member joined");
}

/// Whether `destination` is in catch-up mode.
async fn catching_up(pool: &PgPool, destination: &str) -> bool {
    matrix_destination::is_catching_up(pool, destination)
        .await
        .expect("the mode")
}

/// A destination that has been failing for under an hour stays in normal mode; past it, it switches.
#[tokio::test]
async fn a_destination_failing_for_an_hour_switches_to_catch_up() {
    let rig = rig().await;
    let sender = rig.sender();
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 3).await;
    for n in 1..=3 {
        sender
            .queue_pdu(from_ref(&destination), &event_id(n))
            .await
            .expect("queued");
    }
    sender
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    rig.mock.fail_with(500);
    let failed = sender.send_queued(&destination).await.expect("runs");
    assert!(matches!(failed, Outcome::Failed { .. }), "down: {failed:?}");
    assert_eq!(rig.queued(&destination).await, 4, "the rows are kept");

    assert!(
        !sender
            .catch_up_if_behind(&destination)
            .await
            .expect("checks"),
        "just failed"
    );
    rig.clock.advance(Duration::from_mins(30));
    assert!(
        !sender
            .catch_up_if_behind(&destination)
            .await
            .expect("checks"),
        "half an hour is not enough"
    );
    rig.clock.advance(Duration::from_mins(31));
    assert!(
        sender
            .catch_up_if_behind(&destination)
            .await
            .expect("checks"),
        "over an hour of failures"
    );

    assert!(
        catching_up(rig.pool(), &destination).await,
        "in catch-up mode"
    );
    assert_eq!(
        outbox::count_pdus(rig.pool(), &destination)
            .await
            .expect("count"),
        0,
        "the PDUs were dropped"
    );
    assert_eq!(
        rig.queued(&destination).await,
        1,
        "the EDU is left to expire"
    );
}

/// Over 500 queued PDUs switch a destination, whether it is failing or not.
#[tokio::test]
async fn a_destination_holding_over_500_pdus_switches_to_catch_up() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    sqlx::query(
        "INSERT INTO matrix_federation_outbox (destination, kind, payload)
         SELECT $1::text, 'pdu', to_jsonb('$e' || n::text || ':x.test')
           FROM generate_series(1, $2::int) AS n",
    )
    .bind(&destination)
    .bind(i32::try_from(CATCH_UP_QUEUE_LIMIT).expect("a small limit"))
    .execute(rig.pool())
    .await
    .map(drop)
    .expect("500 rows");
    assert!(
        !rig.sender()
            .catch_up_if_behind(&destination)
            .await
            .expect("checks"),
        "500 is still fine"
    );
    assert!(!catching_up(rig.pool(), &destination).await, "normal mode");

    rig.sender()
        .queue_pdu(from_ref(&destination), &event_id(501))
        .await
        .expect("the 501st");

    assert!(catching_up(rig.pool(), &destination).await, "catch-up mode");
    assert_eq!(rig.queued(&destination).await, 0, "the queue was dropped");
    let health = matrix_destination::get(rig.pool(), &destination)
        .await
        .expect("health");
    assert!(
        health.is_some_and(|row| !row.is_backing_off(rig.client.now_ms())),
        "a healthy destination is not backing off"
    );
}

/// Dropping PDUs counts them and lists their rooms; EDUs stay.
#[tokio::test]
async fn dropping_pdus_counts_them_and_lists_their_rooms() {
    let rig = rig().await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    for n in 1..=3 {
        let _ordering = store_event(pool, "!a:x.test", n, "@me:x.test").await;
        outbox::insert_pdu(pool, from_ref(&destination), &ev(n))
            .await
            .expect("queued");
    }
    outbox::insert_edu(pool, &destination, &edu(1))
        .await
        .expect("an EDU");

    let dropped = outbox::drop_pdus(pool, &destination).await.expect("drops");

    assert_eq!(dropped, 3, "three PDUs");
    assert_eq!(rig.queued(&destination).await, 1, "the EDU stays");
    assert_eq!(
        rooms::last_successful(pool, &destination, "!a:x.test")
            .await
            .expect("lookup"),
        Some(0),
        "the room is listed, with nothing received"
    );
}

/// Each successful send moves the room's position to its newest event, never back.
#[tokio::test]
async fn the_last_successful_event_of_each_room_is_tracked() {
    let rig = rig().await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    let first = store_event(pool, "!a:x.test", 1, "@me:x.test").await;
    let second = store_event(pool, "!a:x.test", 2, "@me:x.test").await;
    let other = store_event(pool, "!b:x.test", 3, "@me:x.test").await;
    assert_eq!(
        rooms::last_successful(pool, &destination, "!a:x.test")
            .await
            .expect("lookup"),
        None,
        "nothing sent yet"
    );
    for n in 1..=3 {
        rig.sender()
            .queue_pdu(from_ref(&destination), &ev(n))
            .await
            .expect("queued");
    }

    let outcome = rig.sender().send_queued(&destination).await.expect("sends");

    assert_eq!(outcome, Outcome::Drained, "sent");
    let last = |room: &'static str| rooms::last_successful(pool, &destination, room);
    assert_eq!(last("!a:x.test").await.expect("a"), Some(second), "a");
    assert_eq!(last("!b:x.test").await.expect("b"), Some(other), "b");

    rig.sender()
        .queue_pdu(from_ref(&destination), &ev(1))
        .await
        .expect("an old event again");
    let _again = rig.sender().send_queued(&destination).await.expect("sends");
    assert_eq!(
        last("!a:x.test").await.expect("a"),
        Some(second),
        "the position never moves back past {first}"
    );
}

/// A catching-up destination gets no rows, but its room is listed so it is caught up.
#[tokio::test]
async fn nothing_is_queued_for_a_catching_up_destination() {
    let rig = rig().await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    let _ordering = store_event(pool, "!a:x.test", 1, "@me:x.test").await;
    matrix_destination::enter_catch_up(pool, &destination, rig.client.now_ms())
        .await
        .expect("switched");

    rig.sender()
        .queue_pdu(from_ref(&destination), &ev(1))
        .await
        .expect("queued");

    assert_eq!(rig.queued(&destination).await, 0, "no row");
    assert_eq!(
        rooms::last_successful(pool, &destination, "!a:x.test")
            .await
            .expect("lookup"),
        Some(0),
        "the room is listed"
    );
}

/// After downtime, only the latest local extremities of rooms with newer events are sent.
#[tokio::test]
async fn catch_up_sends_only_the_latest_local_extremities() {
    let rig = rig().await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    let me = format!("@me:{}", rig.client.server_name());
    let bob = format!("@bob:{destination}");
    for room in ["!a:x.test", "!b:x.test", "!c:x.test"] {
        join(pool, room, &bob).await;
    }
    let first = store_event(pool, "!a:x.test", 1, &me).await;
    rig.sender()
        .queue_pdu(from_ref(&destination), &ev(1))
        .await
        .expect("queued");
    let sent = rig.sender().send_queued(&destination).await.expect("sends");
    assert_eq!(sent, Outcome::Drained, "the first event arrives");

    rig.mock.fail_with(500);
    let _second = store_event(pool, "!a:x.test", 2, &me).await;
    let third = store_event(pool, "!a:x.test", 3, &me).await;
    let fourth = store_event(pool, "!a:x.test", 4, &me).await;
    let fifth = store_event(pool, "!b:x.test", 5, &me).await;
    let _remote = store_event(pool, "!c:x.test", 6, "@them:other.test").await;
    set_extremities(pool, "!a:x.test", &[ev(3), ev(4)]).await;
    set_extremities(pool, "!b:x.test", &[ev(5)]).await;
    set_extremities(pool, "!c:x.test", &[ev(6)]).await;
    for n in 2..=6 {
        rig.sender()
            .queue_pdu(from_ref(&destination), &ev(n))
            .await
            .expect("queued");
    }
    let failed = rig.sender().send_queued(&destination).await.expect("runs");
    assert!(matches!(failed, Outcome::Failed { .. }), "down: {failed:?}");
    assert_eq!(rig.queued(&destination).await, 5, "the rows wait");

    rig.clock.advance(Duration::from_mins(61));
    rig.mock.succeed_with(json!({"pdus": {}}));
    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "caught up");
    let seen = rig.mock.received();
    assert_eq!(seen.len(), 3, "the first, the failed one and the catch-up");
    let catch_up = seen.last().expect("a catch-up transaction");
    assert_eq!(
        catch_up.event_ids(),
        [ev(3), ev(4), ev(5)],
        "the extremities of a and b, not e2 nor the remote one"
    );
    assert_eq!(rig.queued(&destination).await, 0, "no rows are left");
    let last = |room: &'static str| rooms::last_successful(pool, &destination, room);
    assert_eq!(last("!a:x.test").await.expect("a"), Some(fourth), "a");
    assert_eq!(last("!b:x.test").await.expect("b"), Some(fifth), "b");
    assert!(first < third, "the extremities are newer than what arrived");
}

/// The destination leaves catch-up mode once it has been sent the extremities, and not before.
#[tokio::test]
async fn the_destination_returns_to_normal_mode_after_catching_up() {
    let rig = rig().await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    let me = format!("@me:{}", rig.client.server_name());
    join(pool, "!a:x.test", &format!("@bob:{destination}")).await;
    let _ordering = store_event(pool, "!a:x.test", 1, &me).await;
    set_extremities(pool, "!a:x.test", &[ev(1)]).await;
    rooms::track_event_room(pool, from_ref(&destination), &ev(1))
        .await
        .expect("listed");
    matrix_destination::enter_catch_up(pool, &destination, rig.client.now_ms())
        .await
        .expect("switched");
    rig.mock.fail_with(500);

    let failed = rig.sender().send_queued(&destination).await.expect("runs");

    assert!(matches!(failed, Outcome::Failed { .. }), "down: {failed:?}");
    assert!(catching_up(pool, &destination).await, "still catching up");

    rig.clock.advance(Duration::from_mins(20));
    rig.mock.succeed_with(json!({"pdus": {}}));
    let done = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(done, Outcome::Drained, "caught up");
    assert!(!catching_up(pool, &destination).await, "normal mode again");
    assert_eq!(
        matrix_destination::get(pool, &destination)
            .await
            .expect("health"),
        None,
        "nothing of the failures is left"
    );
    let seen = rig.mock.received();
    assert_eq!(seen.len(), 2, "the failed try and the catch-up");
    assert_eq!(
        seen.last().map(super::Received::event_ids),
        Some(vec![ev(1)]),
        "the extremity"
    );
}

/// A catching-up destination with nothing newer to receive returns to normal without a request.
#[tokio::test]
async fn catching_up_with_nothing_to_send_sends_nothing() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    matrix_destination::enter_catch_up(rig.pool(), &destination, rig.client.now_ms())
        .await
        .expect("switched");

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "done");
    assert!(rig.mock.received().is_empty(), "no request");
    assert!(
        !catching_up(rig.pool(), &destination).await,
        "back to normal"
    );
}
