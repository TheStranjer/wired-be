//! Tests of the `m.presence` EDU handler: what is stored, who is woken, what is ignored.

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::{
    config::{Config, Toggle},
    matrix::{ephemeral::presence::Presence, sync::notifier::WakeReason},
    test_db::{TestDb, test_db},
    test_support::lazy_state,
};

/// The server the EDUs come from.
const ORIGIN: &str = "remote.test";
/// The room a local and a remote user share.
const ROOM: &str = "!shared:example.test";

/// The instant `secs` seconds after a fixed start.
fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("a valid timestamp")
}

/// A database, a notifier, the settings and the handler over them.
struct Rig {
    /// The leased database slot.
    db: TestDb,
    /// The notifier the handler wakes users through.
    notifier: MatrixNotifier,
    /// The Matrix settings.
    config: MatrixConfig,
    /// The handler under test.
    handler: PresenceHandler,
}

impl Rig {
    /// A rig with presence on or off.
    async fn new(enabled: bool) -> Self {
        let db = test_db().await.expect("test database slot");
        let notifier = MatrixNotifier::new(db.pool());
        let mut config = Config::for_tests().matrix;
        config.presence = Toggle::new(enabled);
        let handler = PresenceHandler::new(db.pool().clone(), notifier.clone(), &config);
        Self {
            db,
            notifier,
            config,
            handler,
        }
    }

    /// The Matrix ID of the local user `name`.
    fn local(&self, name: &str) -> String {
        format!("@{name}:{}", self.config.server_name)
    }

    /// Joins `user` to `room`.
    async fn join(&self, room: &str, user: &str) {
        sqlx::query(
            "INSERT INTO matrix_memberships
               (room_id, user_id, membership, event_id, stream_ordering, sender)
             VALUES ($1, $2, 'join', $3, 1, $2)",
        )
        .bind(room)
        .bind(user)
        .bind(format!("$member-{room}-{user}"))
        .execute(self.db.pool())
        .await
        .map(drop)
        .expect("the membership is written");
    }

    /// Gives a local user and a remote user a joined room in common.
    async fn share_room(&self, local: &str, remote: &str) {
        self.join(ROOM, local).await;
        self.join(ROOM, remote).await;
    }

    /// The stored row of `user`.
    async fn row(&self, user: &str) -> Option<matrix_presence::MatrixPresence> {
        matrix_presence::get(self.db.pool(), user)
            .await
            .expect("the row reads")
    }

    /// Hands `content` from `origin` to the handler, at `now`.
    async fn receive(&self, origin: &str, content: &Value, now: DateTime<Utc>) {
        self.handler
            .receive(origin, content, now)
            .await
            .expect("the EDU is taken");
    }
}

/// The content of an EDU with one entry.
fn push(entry: &Value) -> Value {
    json!({ "push": [entry] })
}

/// A presence entry of `user`, online with a status.
fn online(user: &str) -> Value {
    json!({
        "user_id": user,
        "presence": "online",
        "status_msg": "hello",
        "last_active_ago": 5_000,
        "currently_active": true,
    })
}

#[tokio::test]
async fn an_entry_of_a_user_sharing_a_room_is_stored() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.share_room(&alice, "@bob:remote.test").await;

    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(100))
        .await;

    let row = rig.row("@bob:remote.test").await.expect("a stored row");
    assert_eq!(row.state, "online", "the state");
    assert_eq!(row.status_msg.as_deref(), Some("hello"), "the status");
    assert!(row.currently_active, "active now");
    assert_eq!(row.last_active_ts, at(95), "five seconds before the EDU");
}

#[tokio::test]
async fn a_stored_change_wakes_the_local_users_who_share_a_room() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.share_room(&alice, "@bob:remote.test").await;
    let failsafe = Duration::from_secs(10);
    let content = push(&online("@bob:remote.test"));

    let (alice_woken, received) = tokio::join!(
        rig.notifier.wait_for_change(&alice, &[], failsafe),
        rig.handler.receive(ORIGIN, &content, at(0)),
    );

    received.expect("the EDU is taken");
    assert_eq!(
        alice_woken,
        WakeReason::Woken,
        "alice shares a room with bob"
    );
}

#[tokio::test]
async fn a_stored_entry_reaches_the_sync_presence_events() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.share_room(&alice, "@bob:remote.test").await;
    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(0))
        .await;
    let presence = Presence::new(rig.db.pool(), &rig.notifier, &rig.config);

    let (events, position) = presence
        .presence_since(&alice, 0, at(10))
        .await
        .expect("the changes read");

    assert!(position > 0, "the stream moved");
    assert_eq!(events.len(), 1, "bob's presence");
    let event = events.first().expect("one event");
    assert_eq!(event["sender"], json!("@bob:remote.test"), "from bob");
    assert_eq!(event["content"]["presence"], json!("online"), "online");
}

#[tokio::test]
async fn a_repeat_of_the_same_state_does_not_move_the_stream() {
    let rig = Rig::new(true).await;
    rig.share_room(&rig.local("alice"), "@bob:remote.test")
        .await;
    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(0))
        .await;
    let first = rig.row("@bob:remote.test").await.expect("a row");

    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(60))
        .await;

    let second = rig.row("@bob:remote.test").await.expect("a row");
    assert_eq!(second.stream_id, first.stream_id, "nothing new to tell");
    assert_eq!(second.last_active_ts, at(55), "but the time is current");

    let mut offline = online("@bob:remote.test");
    offline["presence"] = json!("offline");
    rig.receive(ORIGIN, &push(&offline), at(90)).await;
    let third = rig.row("@bob:remote.test").await.expect("a row");
    assert_eq!(third.state, "offline", "the new state");
    assert!(
        third.stream_id > first.stream_id,
        "a change is a new position"
    );
}

#[tokio::test]
async fn a_user_who_is_not_on_the_origin_is_ignored() {
    let rig = Rig::new(true).await;
    rig.share_room(&rig.local("alice"), "@bob:other.test").await;

    rig.receive(ORIGIN, &push(&online("@bob:other.test")), at(0))
        .await;

    assert!(
        rig.row("@bob:other.test").await.is_none(),
        "remote.test may not speak for other.test"
    );
}

#[tokio::test]
async fn a_local_user_cannot_be_set_by_a_remote_server() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.share_room(&alice, "@bob:remote.test").await;

    rig.receive(ORIGIN, &push(&online(&alice)), at(0)).await;

    assert!(
        rig.row(&alice).await.is_none(),
        "alice is not remote.test's"
    );
}

#[tokio::test]
async fn a_user_who_shares_no_room_with_a_local_user_is_ignored() {
    let rig = Rig::new(true).await;
    rig.join(ROOM, "@bob:remote.test").await;
    rig.join("!other:example.test", &rig.local("alice")).await;

    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(0))
        .await;

    assert!(
        rig.row("@bob:remote.test").await.is_none(),
        "no shared room"
    );
}

#[tokio::test]
async fn entries_that_are_not_well_formed_are_skipped() {
    let rig = Rig::new(true).await;
    rig.share_room(&rig.local("alice"), "@bob:remote.test")
        .await;
    let content = json!({ "push": [
        { "presence": "online" },
        { "user_id": "@bob:remote.test", "presence": "busy" },
        { "user_id": "not-a-user-id", "presence": "online" },
        { "user_id": "@bob:remote.test" },
        online("@bob:remote.test"),
    ]});

    rig.receive(ORIGIN, &content, at(0)).await;
    rig.receive(ORIGIN, &json!({}), at(0)).await;
    rig.receive(ORIGIN, &json!({ "push": "nope" }), at(0)).await;

    let row = rig.row("@bob:remote.test").await.expect("the good entry");
    assert_eq!(row.state, "online", "the good entry was stored");
}

#[tokio::test]
async fn with_presence_off_the_edu_is_ignored() {
    let rig = Rig::new(false).await;
    rig.share_room(&rig.local("alice"), "@bob:remote.test")
        .await;

    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(0))
        .await;

    assert!(
        rig.row("@bob:remote.test").await.is_none(),
        "nothing stored"
    );
}

#[tokio::test]
async fn the_trait_entry_point_stores_at_the_current_time() {
    let rig = Rig::new(true).await;
    rig.share_room(&rig.local("alice"), "@bob:remote.test")
        .await;
    let content = push(&online("@bob:remote.test"));

    rig.handler
        .handle_edu(&lazy_state(), ORIGIN, &content)
        .await
        .expect("the EDU is taken");

    assert!(rig.row("@bob:remote.test").await.is_some(), "stored");
}

#[tokio::test]
async fn the_default_handler_ignores_every_edu() {
    let rig = Rig::new(true).await;
    rig.share_room(&rig.local("alice"), "@bob:remote.test")
        .await;

    let outcome = PresenceHandler::default()
        .handle_edu(&lazy_state(), ORIGIN, &push(&online("@bob:remote.test")))
        .await;

    assert_eq!(outcome, Ok(()), "nothing fails");
    assert!(
        rig.row("@bob:remote.test").await.is_none(),
        "nothing stored"
    );
}

#[tokio::test]
async fn the_sweep_leaves_remote_users_to_their_own_server() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.share_room(&alice, "@bob:remote.test").await;
    rig.receive(ORIGIN, &push(&online("@bob:remote.test")), at(0))
        .await;
    let presence = Presence::new(rig.db.pool(), &rig.notifier, &rig.config);

    let changed = presence.sweep(at(3_600)).await.expect("the sweep runs");

    assert_eq!(changed, 0, "bob is not ours to time out");
    let row = rig.row("@bob:remote.test").await.expect("a row");
    assert_eq!(row.state, "online", "still as his server said");
}
