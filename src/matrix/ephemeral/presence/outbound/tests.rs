//! Tests of outbound presence: who is sent to, coalescing, and the off switches.

use std::sync::Arc;

use tokio::sync::Semaphore;

use super::*;
use crate::{
    config::{Config, MatrixConfig, MatrixSigningKey, Toggle},
    matrix::{
        ephemeral::presence::PresenceState, federation::client::FederationClient,
        signing_key::ServerSigningKey, sync::notifier::MatrixNotifier,
    },
    models::matrix_presence::PresenceWrite,
    test_db::{TestDb, test_db},
};

/// The room alice and bob share.
const SHARED_ROOM: &str = "!shared:example.test";
/// A room alice is not in.
const OTHER_ROOM: &str = "!other:example.test";

/// The instant `secs` seconds after a fixed start.
fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("a valid timestamp")
}

/// A world for presence to be sent from.
struct Rig {
    /// The leased database slot.
    db: TestDb,
    /// The notifier presence wakes.
    notifier: MatrixNotifier,
    /// The Matrix settings.
    config: MatrixConfig,
    /// The client the sender queues through.
    client: FederationClient,
    /// The sender's permits.
    permits: Semaphore,
}

impl Rig {
    /// A rig with federation on and presence on or off.
    async fn new(presence: bool) -> Self {
        Self::with(|config| config.presence = Toggle::new(presence)).await
    }

    /// A rig with presence on and federation off.
    async fn without_federation() -> Self {
        Self::with(|config| config.federation = false.into()).await
    }

    /// A rig whose settings, presence and federation on, `tweak` adjusts.
    async fn with<F: FnOnce(&mut MatrixConfig)>(tweak: F) -> Self {
        let db = test_db().await.expect("test database slot");
        let mut config = Config::for_tests().matrix;
        config.presence = Toggle::new(true);
        config.federation = true.into();
        tweak(&mut config);
        let seed = MatrixSigningKey {
            key_id: "a_out1".to_owned(),
            seed: [7_u8; 32],
        };
        let key = ServerSigningKey::from_seed(&config.server_name, &seed).expect("a key");
        let client = FederationClient::for_tests(db.pool(), Arc::new(key), &config);
        Self {
            notifier: MatrixNotifier::new(db.pool()),
            db,
            config,
            client,
            permits: Semaphore::new(10),
        }
    }

    /// The presence component, able to send.
    fn presence(&self) -> Presence<'_> {
        Presence::new(self.db.pool(), &self.notifier, &self.config).with_sender(Sender::new(
            self.db.pool(),
            &self.client,
            &self.permits,
        ))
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

    /// The EDUs waiting for `destination`, oldest first.
    async fn queued(&self, destination: &str) -> Vec<Value> {
        outbox::next_batch(self.db.pool(), destination, 10, 100)
            .await
            .expect("the outbox reads")
            .into_iter()
            .filter(|row| row.kind == outbox::KIND_EDU)
            .map(|row| row.payload)
            .collect()
    }

    /// Sets `user`'s state at `secs`, which announces it.
    async fn set(&self, user: &str, state: PresenceState, secs: i64) {
        self.presence()
            .set_state(user, state, Some("busy"), at(secs))
            .await
            .expect("the state is set");
    }
}

/// The `presence` of the one entry of the `m.presence` EDU `queued_edu`.
fn presence_of(queued_edu: &Value) -> &Value {
    &queued_edu["content"]["push"][0]["presence"]
}

#[tokio::test]
async fn presence_goes_to_the_servers_sharing_a_room_and_to_no_other() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;
    rig.join(SHARED_ROOM, "@carol:c.test").await;
    rig.join(SHARED_ROOM, &rig.local("dave")).await;
    rig.join(OTHER_ROOM, "@erin:e.test").await;

    rig.set(&alice, PresenceState::Online, 0).await;

    for server in ["b.test", "c.test"] {
        assert_eq!(rig.queued(server).await.len(), 1, "{server} shares a room");
    }
    assert!(rig.queued("e.test").await.is_empty(), "e.test shares none");
    assert!(
        rig.queued(&rig.config.server_name).await.is_empty(),
        "nothing to ourselves"
    );
}

#[tokio::test]
async fn the_edu_carries_the_user_and_their_state() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;

    rig.set(&alice, PresenceState::Online, 0).await;

    let queued = rig.queued("b.test").await;
    let queued_edu = queued.first().expect("one EDU");
    assert_eq!(queued_edu["edu_type"], json!("m.presence"), "the type");
    let entries = queued_edu["content"]["push"]
        .as_array()
        .expect("a push list");
    assert_eq!(entries.len(), 1, "one user");
    assert_eq!(
        entries.first().expect("an entry"),
        &json!({
            "user_id": alice,
            "presence": "online",
            "status_msg": "busy",
            "last_active_ago": 0,
            "currently_active": true,
        }),
        "the user's presence"
    );
}

#[tokio::test]
async fn a_user_with_no_room_with_remote_servers_sends_nothing() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &rig.local("dave")).await;

    rig.set(&alice, PresenceState::Online, 0).await;

    let waiting = outbox::count(rig.db.pool(), "b.test").await.expect("count");
    assert_eq!(waiting, 0, "nobody to tell");
}

/// Writes `user`'s row with `state` at `secs` without announcing it.
async fn store(rig: &Rig, user: &str, state: &str, secs: i64) {
    let write = PresenceWrite {
        user_id: user,
        state,
        status_msg: Some("busy"),
        last_active_ts: at(secs),
        last_user_sync_ts: Some(at(secs)),
        currently_active: state == "online",
        bump_stream: true,
    };
    matrix_presence::upsert(rig.db.pool(), &write)
        .await
        .expect("the row is written");
}

/// The one queued EDU for `b.test`'s `presence`, as text.
async fn queued_presence(rig: &Rig) -> Value {
    let queued = rig.queued("b.test").await;
    assert_eq!(
        queued.len(),
        1,
        "one EDU waits, the newest replacing the rest"
    );
    presence_of(queued.first().expect("an EDU")).clone()
}

/// A rig where alice (local) and bob (`b.test`) share a room.
async fn alice_and_bob() -> (Rig, String) {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;
    (rig, alice)
}

#[tokio::test]
async fn a_state_change_right_after_another_is_queued_at_once() {
    let (rig, alice) = alice_and_bob().await;

    rig.set(&alice, PresenceState::Online, 0).await;
    assert_eq!(queued_presence(&rig).await, json!("online"), "the first");
    rig.set(&alice, PresenceState::Unavailable, 1).await;

    assert_eq!(
        queued_presence(&rig).await,
        json!("unavailable"),
        "the change did not wait for the window"
    );
    rig.set(&alice, PresenceState::Online, 2).await;
    rig.set(&alice, PresenceState::Unavailable, 3).await;
    assert_eq!(
        queued_presence(&rig).await,
        json!("unavailable"),
        "the newest"
    );
    let flushed = rig.presence().flush_pending(at(100)).await.expect("flush");
    assert_eq!(flushed, 0, "nothing was left waiting");
}

#[tokio::test]
async fn a_status_message_change_is_queued_at_once() {
    let (rig, alice) = alice_and_bob().await;
    let presence = rig.presence();

    presence
        .set_state(&alice, PresenceState::Online, Some("one"), at(0))
        .await
        .expect("first");
    presence
        .set_state(&alice, PresenceState::Online, Some("two"), at(1))
        .await
        .expect("second");

    let queued = rig.queued("b.test").await;
    assert_eq!(queued.len(), 1, "the newest replaces the first");
    assert_eq!(
        queued
            .first()
            .map(|queued_edu| &queued_edu["content"]["push"][0]["status_msg"]),
        Some(&json!("two")),
        "the new message went out inside the window"
    );
}

#[tokio::test]
async fn keep_alives_inside_the_window_produce_one_edu() {
    let (rig, alice) = alice_and_bob().await;
    rig.set(&alice, PresenceState::Online, 0).await;
    assert_eq!(queued_presence(&rig).await, json!("online"), "the first");

    // The stored state moves on without a visible change being announced.
    store(&rig, &alice, "unavailable", 10).await;
    rig.presence()
        .on_presence_changed(&alice, at(10), Urgency::Coalesced)
        .await
        .expect("a keep-alive");
    assert_eq!(
        queued_presence(&rig).await,
        json!("online"),
        "the keep-alive inside the window queued nothing"
    );

    let early = rig.presence().flush_pending(at(29)).await.expect("flush");
    assert_eq!(early, 0, "the window is not over");
    let flushed = rig.presence().flush_pending(at(30)).await.expect("flush");
    assert_eq!(flushed, 1, "the sweep sends the one that waited");
    assert_eq!(
        queued_presence(&rig).await,
        json!("unavailable"),
        "the newest"
    );
    let again = rig.presence().flush_pending(at(90)).await.expect("flush");
    assert_eq!(again, 0, "nothing is sent twice");
}

#[tokio::test]
async fn a_keep_alive_after_the_window_is_queued() {
    let (rig, alice) = alice_and_bob().await;
    rig.set(&alice, PresenceState::Online, 0).await;
    store(&rig, &alice, "unavailable", 31).await;

    rig.presence()
        .on_presence_changed(&alice, at(31), Urgency::Coalesced)
        .await
        .expect("a keep-alive");

    assert_eq!(queued_presence(&rig).await, json!("unavailable"), "sent");
}

#[tokio::test]
async fn a_state_change_supersedes_a_waiting_keep_alive() {
    let (rig, alice) = alice_and_bob().await;
    rig.set(&alice, PresenceState::Online, 0).await;
    store(&rig, &alice, "online", 10).await;
    rig.presence()
        .on_presence_changed(&alice, at(10), Urgency::Coalesced)
        .await
        .expect("a keep-alive waits");

    rig.set(&alice, PresenceState::Unavailable, 15).await;

    assert_eq!(queued_presence(&rig).await, json!("unavailable"), "at once");
    let flushed = rig.presence().flush_pending(at(100)).await.expect("flush");
    assert_eq!(flushed, 0, "the waiting keep-alive was superseded");
}

#[tokio::test]
async fn the_sweep_announces_a_timeout_at_once() {
    let (rig, alice) = alice_and_bob().await;
    rig.set(&alice, PresenceState::Online, 0).await;

    let changed = rig.presence().sweep(at(30)).await.expect("sweep");

    assert_eq!(changed, 1, "alice timed out");
    assert_eq!(queued_presence(&rig).await, json!("offline"), "at once");
}

#[tokio::test]
async fn a_change_after_the_window_replaces_the_queued_edu() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;

    rig.set(&alice, PresenceState::Online, 0).await;
    rig.set(&alice, PresenceState::Unavailable, 31).await;

    let queued = rig.queued("b.test").await;
    assert_eq!(queued.len(), 1, "the stale one is replaced, not added to");
    assert_eq!(
        presence_of(queued.first().expect("an EDU")),
        &json!("unavailable"),
        "the newest state"
    );
}

#[tokio::test]
async fn each_user_and_destination_has_its_own_window() {
    let rig = Rig::new(true).await;
    let (alice, dave) = (rig.local("alice"), rig.local("dave"));
    for user in [&alice, &dave] {
        rig.join(SHARED_ROOM, user).await;
    }
    rig.join(SHARED_ROOM, "@bob:b.test").await;
    rig.join(OTHER_ROOM, &alice).await;
    rig.join(OTHER_ROOM, "@carol:c.test").await;

    rig.set(&alice, PresenceState::Online, 0).await;
    rig.set(&dave, PresenceState::Online, 1).await;

    assert_eq!(rig.queued("b.test").await.len(), 2, "alice's and dave's");
    assert_eq!(rig.queued("c.test").await.len(), 1, "alice's only");
}

#[tokio::test]
async fn with_presence_off_nothing_is_sent() {
    let rig = Rig::new(false).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;
    rig.set(&alice, PresenceState::Online, 0).await;
    let write = PresenceWrite {
        user_id: &alice,
        state: "online",
        status_msg: None,
        last_active_ts: at(0),
        last_user_sync_ts: Some(at(0)),
        currently_active: true,
        bump_stream: true,
    };
    matrix_presence::upsert(rig.db.pool(), &write)
        .await
        .expect("a row to announce");

    rig.presence()
        .on_presence_changed(&alice, at(0), Urgency::Immediate)
        .await
        .expect("the hook runs");
    let flushed = rig.presence().flush_pending(at(100)).await.expect("flush");

    assert!(rig.queued("b.test").await.is_empty(), "no EDU");
    assert_eq!(flushed, 0, "nothing flushed");
}

#[tokio::test]
async fn without_federation_nothing_is_queued() {
    let rig = Rig::without_federation().await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;

    rig.set(&alice, PresenceState::Online, 0).await;

    let waiting = outbox::count(rig.db.pool(), "b.test").await.expect("count");
    assert_eq!(waiting, 0, "federation is off");
}

#[tokio::test]
async fn without_a_sender_nothing_is_queued() {
    let rig = Rig::new(true).await;
    let alice = rig.local("alice");
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, "@bob:b.test").await;
    let local_only = Presence::new(rig.db.pool(), &rig.notifier, &rig.config);

    local_only
        .set_state(&alice, PresenceState::Online, None, at(0))
        .await
        .expect("the state is set");

    let waiting = outbox::count(rig.db.pool(), "b.test").await.expect("count");
    assert_eq!(waiting, 0, "no sender, no EDU");
}
