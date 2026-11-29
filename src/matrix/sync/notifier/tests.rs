//! Tests of the wakeup notifier.

use sqlx::postgres::PgPoolOptions;
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};

use super::*;

/// The wait a test gives a waiter that should be woken: a failsafe only.
const LONG: Duration = Duration::from_secs(60);
/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(30);
/// The user the tests wait for.
const ALICE: &str = "@alice:test";
/// A room the tests wait for.
const ROOM: &str = "!room:test";

/// A notifier over a pool that never connects.
fn notifier() -> MatrixNotifier {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    MatrixNotifier::new(&pool)
}

/// A wakeup for one user and one room.
fn wakeup(user: &str, room: &str) -> Wakeup {
    Wakeup {
        users: vec![user.to_owned()],
        rooms: vec![room.to_owned()],
    }
}

/// Starts a wait for [`ALICE`] and [`ROOM`], returning once it is parked.
async fn parked(notifier: &MatrixNotifier, limit: Duration) -> JoinHandle<WakeReason> {
    let notifier = notifier.clone();
    let waiter = tokio::spawn(async move {
        notifier
            .wait_for_change(ALICE, &[ROOM.to_owned()], limit)
            .await
    });
    tokio::task::yield_now().await;
    waiter
}

/// An envelope as another process would publish it.
fn foreign(everyone: bool, users: &[&str]) -> String {
    let envelope = Envelope {
        process: Uuid::now_v7(),
        everyone,
        users: users.iter().map(|user| (*user).to_owned()).collect(),
        rooms: Vec::new(),
    };
    serde_json::to_string(&envelope).unwrap()
}

#[tokio::test]
async fn a_matching_user_wakes_the_waiter() {
    let notifier = notifier();
    let waiter = parked(&notifier, LONG).await;

    notifier.notify(wakeup(ALICE, "!other:test"));

    let reason = timeout(FAILSAFE, waiter).await.unwrap().unwrap();
    assert_eq!(reason, WakeReason::Woken, "the named user wakes");
}

#[tokio::test]
async fn a_matching_room_wakes_the_waiter() {
    let notifier = notifier();
    let waiter = parked(&notifier, LONG).await;

    notifier.notify(wakeup("@bob:test", ROOM));

    let reason = timeout(FAILSAFE, waiter).await.unwrap().unwrap();
    assert_eq!(reason, WakeReason::Woken, "a room the waiter watches wakes");
}

#[tokio::test(start_paused = true)]
async fn other_users_and_rooms_do_not_wake_the_waiter() {
    let notifier = notifier();
    let waiter = parked(&notifier, Duration::from_secs(30)).await;

    notifier.deliver_local(&Arc::new(Signal {
        everyone: false,
        wakeup: wakeup("@bob:test", "!other:test"),
    }));
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(
        !waiter.is_finished(),
        "an unrelated wakeup leaves it parked"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    let reason = waiter.await.unwrap();
    assert_eq!(reason, WakeReason::TimedOut, "and it ends at its timeout");
}

#[tokio::test(start_paused = true)]
async fn the_wait_times_out_without_sleeping() {
    let notifier = notifier();
    let waiter = parked(&notifier, Duration::from_secs(30)).await;

    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(
        !waiter.is_finished(),
        "it is still parked before its timeout"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    let reason = waiter.await.unwrap();
    assert_eq!(reason, WakeReason::TimedOut, "the timeout is reported");
}

#[test]
fn a_small_wakeup_is_sent_whole() {
    let signal = Signal {
        everyone: false,
        wakeup: wakeup(ALICE, ROOM),
    };

    let text = notification_text(Uuid::now_v7(), &signal).unwrap();

    let envelope: Envelope = serde_json::from_str(&text).unwrap();
    assert!(
        !envelope.everyone,
        "no wake-everyone marker for a small wakeup"
    );
    assert_eq!(envelope.users, [ALICE], "the users ride along");
    assert_eq!(envelope.rooms, [ROOM], "and so do the rooms");
}

#[test]
fn a_wakeup_over_the_notify_cap_becomes_the_wake_everyone_marker() {
    let process = Uuid::now_v7();
    let signal = Signal {
        everyone: false,
        wakeup: Wakeup {
            users: (0..1_000).map(|n| format!("@user{n}:test")).collect(),
            rooms: Vec::new(),
        },
    };
    let whole = serde_json::to_string(&Envelope::new(process, &signal)).unwrap();
    assert!(whole.len() > MAX_NOTIFY_BYTES, "the fixture is oversized");

    let text = notification_text(process, &signal).unwrap();

    assert!(
        text.len() <= MAX_NOTIFY_BYTES,
        "the replacement fits a NOTIFY"
    );
    let envelope: Envelope = serde_json::from_str(&text).unwrap();
    assert!(envelope.everyone, "it is the wake-everyone marker");
    assert!(envelope.users.is_empty(), "with no targets");
    assert_eq!(envelope.process, process, "still tagged with the sender");
}

#[tokio::test(start_paused = true)]
async fn the_wake_everyone_marker_wakes_every_waiter() {
    let notifier = notifier();
    let waiter = parked(&notifier, LONG).await;

    notifier.ingest(&foreign(true, &[]));

    let reason = waiter.await.unwrap();
    assert_eq!(
        reason,
        WakeReason::Woken,
        "the marker names no one and wakes all"
    );
}

#[tokio::test(start_paused = true)]
async fn another_process_envelope_wakes_the_waiter() {
    let notifier = notifier();
    let waiter = parked(&notifier, LONG).await;

    notifier.ingest(&foreign(false, &[ALICE]));

    let reason = waiter.await.unwrap();
    assert_eq!(
        reason,
        WakeReason::Woken,
        "a foreign envelope is re-broadcast"
    );
}

#[tokio::test(start_paused = true)]
async fn the_process_own_envelope_is_dropped() {
    let notifier = notifier();
    let waiter = parked(&notifier, Duration::from_secs(30)).await;
    let own = serde_json::to_string(&Envelope::new(
        notifier.process,
        &Signal {
            everyone: false,
            wakeup: wakeup(ALICE, ROOM),
        },
    ))
    .unwrap();

    notifier.ingest(&own);
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(
        !waiter.is_finished(),
        "its own envelope does not wake it twice"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    let reason = waiter.await.unwrap();
    assert_eq!(reason, WakeReason::TimedOut, "it ends at its timeout");
}

#[tokio::test(start_paused = true)]
async fn a_junk_envelope_is_dropped() {
    let notifier = notifier();
    let waiter = parked(&notifier, Duration::from_secs(30)).await;

    notifier.ingest("not json at all");
    tokio::time::advance(Duration::from_secs(31)).await;

    let reason = waiter.await.unwrap();
    assert_eq!(reason, WakeReason::TimedOut, "junk wakes no one");
}

/// Sends a wakeup for [`ALICE`] from `sender` until `waiter` finishes.
async fn notify_until_woken(
    sender: &MatrixNotifier,
    waiter: &mut JoinHandle<WakeReason>,
) -> WakeReason {
    loop {
        sender.notify(wakeup(ALICE, "!other:test"));
        if let Ok(joined) = timeout(Duration::from_millis(200), &mut *waiter).await {
            return joined.unwrap();
        }
    }
}

#[tokio::test]
async fn a_wakeup_crosses_between_two_notifiers_over_postgres() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let sender = MatrixNotifier::new(&pool);
    let receiver = MatrixNotifier::new(&pool);
    let (stop, stopped) = oneshot::channel::<()>();
    let listener = tokio::spawn(run_wakeup_listener(
        pool.clone(),
        receiver.clone(),
        async move {
            let _signal = stopped.await.is_ok();
        },
    ));
    let mut waiter = parked(&receiver, LONG).await;

    // A `NOTIFY` that beats the listener's `LISTEN` is lost (the bridge is
    // at-most-once), so send until one copy crosses.
    let reason = timeout(FAILSAFE, notify_until_woken(&sender, &mut waiter))
        .await
        .expect("a wakeup crossed the bridge");

    assert_eq!(reason, WakeReason::Woken, "the far notifier's waiter woke");
    drop(stop);
    timeout(FAILSAFE, listener)
        .await
        .expect("the listener stopped")
        .expect("the listener did not panic");
}
