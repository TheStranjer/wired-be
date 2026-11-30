//! Tests of Matrix presence: states, both timeouts, visibility and the stream.

use std::sync::Arc;

use super::*;
use crate::{
    config::{Config, Toggle},
    http_client::HttpClient,
    matrix::{
        state_handle::MatrixState,
        sync::{notifier::WakeReason, token::StreamPositions},
    },
    test_db::{TestDb, test_db},
};

/// The Unix time the test clock starts at.
const BASE: i64 = 1_700_000_000;
/// The room alice and bob share.
const SHARED_ROOM: &str = "!shared:example.test";
/// The room only carol is in.
const OTHER_ROOM: &str = "!other:example.test";

/// The instant `secs` seconds after the test clock's start.
fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(BASE + secs, 0).expect("a valid timestamp")
}

/// A test database, a notifier over it and the Matrix settings.
struct Rig {
    /// The leased database slot.
    db: TestDb,
    /// The notifier presence changes wake.
    notifier: MatrixNotifier,
    /// The Matrix settings, with presence on or off.
    config: MatrixConfig,
}

impl Rig {
    /// A rig with presence on or off.
    async fn new(enabled: bool) -> Self {
        let db = test_db().await.expect("test database slot");
        let notifier = MatrixNotifier::new(db.pool());
        let mut config = Config::for_tests().matrix;
        config.presence = Toggle::new(enabled);
        Self {
            db,
            notifier,
            config,
        }
    }

    /// The presence component over the rig.
    const fn presence(&self) -> Presence<'_> {
        Presence::new(self.db.pool(), &self.notifier, &self.config)
    }

    /// The Matrix ID of the local user `name`.
    fn user(&self, name: &str) -> String {
        format!("@{name}:{}", self.config.server_name)
    }

    /// Writes a membership row of `user` in `room`.
    async fn membership(&self, room: &str, user: &str, membership: &str) {
        sqlx::query(
            "INSERT INTO matrix_memberships
               (room_id, user_id, membership, event_id, stream_ordering, sender)
             VALUES ($1, $2, $3, $4, 1, $2)",
        )
        .bind(room)
        .bind(user)
        .bind(membership)
        .bind(format!("$member-{room}-{user}"))
        .execute(self.db.pool())
        .await
        .map(drop)
        .expect("the membership is written");
    }

    /// Joins `user` to `room`.
    async fn join(&self, room: &str, user: &str) {
        self.membership(room, user, "join").await;
    }

    /// Writes a presence row as it would stand with the given times (seconds on the test clock).
    async fn seed(&self, user: &str, state: &str, last_active: i64, last_sync: Option<i64>) {
        let write = PresenceWrite {
            user_id: user,
            state,
            status_msg: None,
            last_active_ts: at(last_active),
            last_user_sync_ts: last_sync.map(at),
            currently_active: state == "online",
            bump_stream: true,
        };
        matrix_presence::upsert(self.db.pool(), &write)
            .await
            .expect("the row is written");
    }

    /// The stored row of `user`.
    async fn row(&self, user: &str) -> Option<MatrixPresence> {
        matrix_presence::get(self.db.pool(), user)
            .await
            .expect("the row reads")
    }

    /// The stored state of `user`, `offline` when they have no row.
    async fn state_of(&self, user: &str) -> String {
        self.row(user)
            .await
            .map_or_else(|| "offline".to_owned(), |row| row.state)
    }
}

#[test]
fn state_names_round_trip() {
    for state in [
        PresenceState::Online,
        PresenceState::Unavailable,
        PresenceState::Offline,
    ] {
        assert_eq!(
            PresenceState::from_name(state.as_str()),
            Some(state),
            "the name of a state reads back as it"
        );
    }
    for name in ["", "ONLINE", "busy", "away"] {
        assert_eq!(
            PresenceState::from_name(name),
            None,
            "'{name}' is not a presence state"
        );
    }
}

#[test]
fn the_sweep_job_runs_every_thirty_seconds_on_matrix_background() {
    let job = periodic_job();
    assert_eq!(job.kind, KIND_SWEEP, "the sweep kind");
    assert_eq!(
        job.queue, "matrix_background",
        "the Matrix background queue"
    );
    assert_eq!(job.every, Duration::from_secs(30), "every thirty seconds");
    assert_eq!(IDLE_TIMEOUT, Duration::from_secs(300), "five minutes idle");
    assert_eq!(
        SYNC_TIMEOUT,
        Duration::from_secs(30),
        "thirty seconds silent"
    );
}

#[test]
fn due_state_prefers_silence_over_idleness() {
    let row = |state: &str, active: i64, sync: Option<i64>| MatrixPresence {
        user_id: "@a:example.test".to_owned(),
        state: state.to_owned(),
        status_msg: None,
        last_active_ts: at(active),
        last_user_sync_ts: sync.map(at),
        currently_active: false,
        stream_id: 1,
    };
    assert_eq!(
        due_state(&row("online", 0, Some(0)), at(400)),
        Some(PresenceState::Offline),
        "silent and idle is offline"
    );
    assert_eq!(
        due_state(&row("online", 0, Some(299)), at(300)),
        Some(PresenceState::Unavailable),
        "idle but syncing is unavailable"
    );
    assert_eq!(
        due_state(&row("online", 0, Some(299)), at(299)),
        None,
        "just under the idle timeout"
    );
    assert_eq!(
        due_state(&row("unavailable", 0, Some(399)), at(400)),
        None,
        "an unavailable user who syncs stays so"
    );
    assert_eq!(
        due_state(&row("offline", 0, None), at(9_999)),
        None,
        "an offline user has nothing to time out"
    );
    assert_eq!(
        due_state(&row("online", 0, None), at(30)),
        Some(PresenceState::Offline),
        "without a sync the last activity counts"
    );
}

#[tokio::test]
async fn set_then_get_returns_the_state() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");

    rig.presence()
        .set_state(&alice, PresenceState::Online, Some("working"), at(0))
        .await
        .expect("the state is set");
    let content = rig
        .presence()
        .content_of(&alice, at(5))
        .await
        .expect("the content reads");

    assert_eq!(
        content,
        json!({
            "presence": "online",
            "last_active_ago": 5_000,
            "currently_active": true,
            "status_msg": "working",
        }),
        "the stored presence as the endpoint renders it"
    );
}

#[tokio::test]
async fn an_unknown_user_is_offline() {
    let rig = Rig::new(true).await;

    let content = rig
        .presence()
        .content_of(&rig.user("nobody"), at(0))
        .await
        .expect("the content reads");

    assert_eq!(
        content,
        json!({ "presence": "offline" }),
        "no row is offline with nothing else"
    );
}

#[tokio::test]
async fn a_status_message_is_kept_replaced_and_cleared() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    let presence = rig.presence();
    presence
        .set_state(&alice, PresenceState::Online, Some("lunch"), at(0))
        .await
        .expect("set");

    presence
        .set_state(&alice, PresenceState::Unavailable, None, at(1))
        .await
        .expect("set without a message");
    let kept = rig.row(&alice).await.expect("a row");
    assert_eq!(
        kept.status_msg.as_deref(),
        Some("lunch"),
        "the message stays"
    );
    assert_eq!(kept.state, "unavailable", "the state changed");

    presence
        .set_state(&alice, PresenceState::Unavailable, Some("busy"), at(2))
        .await
        .expect("set with a message");
    let replaced = rig.row(&alice).await.expect("a row");
    assert_eq!(replaced.status_msg.as_deref(), Some("busy"), "replaced");

    presence
        .set_state(&alice, PresenceState::Unavailable, Some(""), at(3))
        .await
        .expect("set with an empty message");
    let cleared = rig.row(&alice).await.expect("a row");
    assert_eq!(cleared.status_msg, None, "an empty message clears it");
    let content = presence.content_of(&alice, at(3)).await.expect("content");
    assert!(
        content.get("status_msg").is_none(),
        "no status_msg is rendered once cleared"
    );
}

#[tokio::test]
async fn going_offline_keeps_the_last_activity() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    let presence = rig.presence();
    presence
        .set_state(&alice, PresenceState::Online, None, at(0))
        .await
        .expect("online");

    presence
        .set_state(&alice, PresenceState::Offline, None, at(100))
        .await
        .expect("offline");
    let content = presence.content_of(&alice, at(200)).await.expect("content");

    assert_eq!(
        content,
        json!({
            "presence": "offline",
            "last_active_ago": 200_000,
            "currently_active": false,
        }),
        "offline counts from the last time they were online"
    );
}

#[tokio::test]
async fn syncing_sets_the_state_from_set_presence() {
    let rig = Rig::new(true).await;
    let (alice, bob) = (rig.user("alice"), rig.user("bob"));
    let presence = rig.presence();

    presence
        .record_sync_activity(&alice, PresenceState::Online, at(0))
        .await
        .expect("sync");
    assert_eq!(rig.state_of(&alice).await, "online", "an online sync");

    presence
        .record_sync_activity(&bob, PresenceState::Offline, at(0))
        .await
        .expect("sync");
    assert!(
        rig.row(&bob).await.is_none(),
        "set_presence=offline writes nothing"
    );

    presence
        .record_sync_activity(&alice, PresenceState::Unavailable, at(10))
        .await
        .expect("sync");
    let row = rig.row(&alice).await.expect("a row");
    assert_eq!(row.state, "unavailable", "an unavailable sync");
    assert_eq!(row.last_active_ts, at(0), "it is not activity");
    assert_eq!(row.last_user_sync_ts, Some(at(10)), "but it is a sync");
    assert!(!row.currently_active, "an unavailable user is not active");
}

#[tokio::test]
async fn a_sync_that_changes_nothing_keeps_the_stream_position() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    let presence = rig.presence();
    presence
        .record_sync_activity(&alice, PresenceState::Online, at(0))
        .await
        .expect("sync");
    let first = rig.row(&alice).await.expect("a row");

    presence
        .record_sync_activity(&alice, PresenceState::Online, at(10))
        .await
        .expect("sync");
    let second = rig.row(&alice).await.expect("a row");

    assert_eq!(second.stream_id, first.stream_id, "no new stream position");
    assert_eq!(second.last_user_sync_ts, Some(at(10)), "the sync is noted");
    assert_eq!(second.last_active_ts, at(10), "an online sync is activity");
}

#[tokio::test]
async fn a_user_with_no_sync_for_thirty_seconds_goes_offline() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    let presence = rig.presence();
    presence
        .record_sync_activity(&alice, PresenceState::Online, at(0))
        .await
        .expect("sync");

    let early = presence.sweep(at(29)).await.expect("sweep");
    assert_eq!(early, 0, "29 seconds is not enough");
    assert_eq!(rig.state_of(&alice).await, "online", "still online");

    let due = presence.sweep(at(30)).await.expect("sweep");
    assert_eq!(due, 1, "30 seconds is");
    let row = rig.row(&alice).await.expect("a row");
    assert_eq!(row.state, "offline", "offline after the silence");
    assert!(!row.currently_active, "no longer active");
    assert_eq!(row.last_active_ts, at(0), "the last activity is kept");

    let again = presence.sweep(at(31)).await.expect("sweep");
    assert_eq!(again, 0, "an offline user is left alone");
}

#[tokio::test]
async fn a_syncing_user_stays_online_and_an_unavailable_one_goes_offline() {
    let rig = Rig::new(true).await;
    let (alice, bob) = (rig.user("alice"), rig.user("bob"));
    let presence = rig.presence();
    presence
        .record_sync_activity(&alice, PresenceState::Online, at(0))
        .await
        .expect("sync");
    presence
        .record_sync_activity(&bob, PresenceState::Unavailable, at(0))
        .await
        .expect("sync");
    presence
        .record_sync_activity(&alice, PresenceState::Online, at(29))
        .await
        .expect("sync again");

    let changed = presence.sweep(at(58)).await.expect("sweep");

    assert_eq!(changed, 1, "only bob timed out");
    assert_eq!(rig.state_of(&alice).await, "online", "alice synced at 29");
    assert_eq!(rig.state_of(&bob).await, "offline", "bob did not");
}

#[tokio::test]
async fn an_online_user_idle_for_five_minutes_becomes_unavailable() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    let presence = rig.presence();
    rig.seed(&alice, "online", 0, Some(299)).await;
    let before = rig.row(&alice).await.expect("a row");

    let early = presence.sweep(at(299)).await.expect("sweep");
    assert_eq!(early, 0, "idle for 299 seconds is not idle enough");
    assert_eq!(rig.state_of(&alice).await, "online", "still online");

    let due = presence.sweep(at(300)).await.expect("sweep");
    assert_eq!(due, 1, "idle for 300 seconds is");
    let row = rig.row(&alice).await.expect("a row");
    assert_eq!(row.state, "unavailable", "unavailable after idling");
    assert!(!row.currently_active, "no longer active");
    assert!(row.stream_id > before.stream_id, "others are told");

    let again = presence.sweep(at(300)).await.expect("sweep");
    assert_eq!(again, 0, "the same sweep twice changes nothing more");
}

#[tokio::test]
async fn silence_wins_over_idleness() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    rig.seed(&alice, "online", 0, Some(0)).await;

    let changed = rig.presence().sweep(at(400)).await.expect("sweep");

    assert_eq!(changed, 1, "one change");
    assert_eq!(rig.state_of(&alice).await, "offline", "straight to offline");
}

#[tokio::test]
async fn a_user_who_only_set_their_state_times_out_from_it() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    rig.seed(&alice, "online", 0, None).await;

    let changed = rig.presence().sweep(at(30)).await.expect("sweep");

    assert_eq!(changed, 1, "the last activity stands in for a sync");
    assert_eq!(rig.state_of(&alice).await, "offline", "offline");
}

#[tokio::test]
async fn presence_since_returns_what_changed_for_users_sharing_a_room() {
    let rig = Rig::new(true).await;
    let (alice, bob, carol) = (rig.user("alice"), rig.user("bob"), rig.user("carol"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &bob).await;
    rig.join(OTHER_ROOM, &carol).await;
    let presence = rig.presence();
    for user in [&alice, &bob, &carol] {
        presence
            .set_state(user, PresenceState::Online, None, at(0))
            .await
            .expect("set");
    }

    let (events, position) = presence
        .presence_since(&alice, 0, at(10))
        .await
        .expect("changes");

    let senders: Vec<&str> = events
        .iter()
        .filter_map(|event| event["sender"].as_str())
        .collect();
    assert_eq!(senders, [alice.as_str(), bob.as_str()], "not carol");
    assert_eq!(events[0]["type"], "m.presence", "the event type");
    assert_eq!(events[1]["content"]["presence"], "online", "the content");
    assert_eq!(events[1]["content"]["last_active_ago"], 10_000, "the age");
    let bobs = rig.row(&bob).await.expect("a row").stream_id;
    assert_eq!(
        i64::try_from(position).ok(),
        Some(bobs),
        "the position is that of the newest event"
    );

    let (nothing, same) = presence
        .presence_since(&alice, position, at(11))
        .await
        .expect("changes");
    assert!(nothing.is_empty(), "nothing is new");
    assert_eq!(same, position, "the position stays");

    presence
        .set_state(&bob, PresenceState::Unavailable, None, at(12))
        .await
        .expect("set");
    let (next, later) = presence
        .presence_since(&alice, position, at(13))
        .await
        .expect("changes");
    assert_eq!(next.len(), 1, "only bob changed");
    assert_eq!(
        next[0]["content"]["presence"], "unavailable",
        "his new state"
    );
    assert!(later > position, "the position moved on");

    let (carols, _position) = presence
        .presence_since(&carol, 0, at(14))
        .await
        .expect("changes");
    assert_eq!(carols.len(), 1, "carol sees only herself");
}

#[tokio::test]
async fn presence_since_ignores_users_who_have_left_or_only_been_invited() {
    let rig = Rig::new(true).await;
    let (alice, bob, carol) = (rig.user("alice"), rig.user("bob"), rig.user("carol"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.membership(SHARED_ROOM, &bob, "leave").await;
    rig.membership(SHARED_ROOM, &carol, "invite").await;
    for user in [&bob, &carol] {
        rig.presence()
            .set_state(user, PresenceState::Online, None, at(0))
            .await
            .expect("set");
    }

    let (events, position) = rig
        .presence()
        .presence_since(&alice, 0, at(1))
        .await
        .expect("changes");

    assert!(events.is_empty(), "neither shares a joined room with alice");
    assert_eq!(position, 0, "and the position stays");
}

#[tokio::test]
async fn can_see_is_for_oneself_and_for_users_sharing_a_room() {
    let rig = Rig::new(true).await;
    let (alice, bob, carol) = (rig.user("alice"), rig.user("bob"), rig.user("carol"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &bob).await;
    rig.join(OTHER_ROOM, &carol).await;
    let presence = rig.presence();

    assert!(
        presence.can_see(&alice, &alice).await.expect("query"),
        "one's own"
    );
    assert!(
        presence.can_see(&alice, &bob).await.expect("query"),
        "a user in a shared room"
    );
    assert!(
        !presence.can_see(&alice, &carol).await.expect("query"),
        "a user in no shared room"
    );
}

#[tokio::test]
async fn peers_are_the_local_users_sharing_a_joined_room() {
    let rig = Rig::new(true).await;
    let (alice, bob, carol) = (rig.user("alice"), rig.user("bob"), rig.user("carol"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &bob).await;
    rig.join(SHARED_ROOM, "@far:remote.test").await;
    rig.membership(SHARED_ROOM, &carol, "invite").await;

    let peers = matrix_presence::peers(rig.db.pool(), &alice, &rig.config.server_name)
        .await
        .expect("peers");

    assert_eq!(
        peers,
        [bob],
        "no remote users, no invited ones, not herself"
    );
}

#[tokio::test]
async fn a_change_wakes_the_user_and_the_users_sharing_a_room() {
    let rig = Rig::new(true).await;
    let (alice, bob) = (rig.user("alice"), rig.user("bob"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &bob).await;
    let failsafe = Duration::from_secs(10);

    let presence = rig.presence();

    let (bob_woken, alice_woken, set) = tokio::join!(
        rig.notifier.wait_for_change(&bob, &[], failsafe),
        rig.notifier.wait_for_change(&alice, &[], failsafe),
        presence.set_state(&alice, PresenceState::Online, None, at(0)),
    );

    set.expect("the state is set");
    assert_eq!(bob_woken, WakeReason::Woken, "a user in a shared room");
    assert_eq!(alice_woken, WakeReason::Woken, "the user themselves");
}

#[tokio::test]
async fn the_presence_stream_position_follows_the_stored_rows() {
    let rig = Rig::new(true).await;
    let (alice, bob) = (rig.user("alice"), rig.user("bob"));
    let empty = StreamPositions::current(rig.db.pool())
        .await
        .expect("positions");
    assert_eq!(empty.presence, 0, "no rows, position 0");

    for user in [&alice, &bob] {
        rig.presence()
            .set_state(user, PresenceState::Online, None, at(0))
            .await
            .expect("set");
    }

    let token = StreamPositions::current(rig.db.pool())
        .await
        .expect("positions");
    let newest = rig.row(&bob).await.expect("a row").stream_id;
    assert_eq!(
        i64::try_from(token.presence).ok(),
        Some(newest),
        "the highest stream id"
    );
}

#[tokio::test]
async fn nothing_is_stored_or_produced_with_presence_off() {
    let rig = Rig::new(false).await;
    let (alice, bob) = (rig.user("alice"), rig.user("bob"));
    rig.join(SHARED_ROOM, &alice).await;
    rig.join(SHARED_ROOM, &bob).await;
    let presence = rig.presence();
    assert!(!presence.enabled(), "presence is off");

    presence
        .set_state(&alice, PresenceState::Online, Some("hi"), at(0))
        .await
        .expect("accepted");
    presence
        .record_sync_activity(&alice, PresenceState::Online, at(0))
        .await
        .expect("accepted");
    assert!(rig.row(&alice).await.is_none(), "nothing is stored");

    rig.seed(&bob, "online", 0, Some(0)).await;
    let content = presence.content_of(&bob, at(1)).await.expect("content");
    assert_eq!(
        content,
        json!({ "presence": "offline" }),
        "everyone reads as offline"
    );
    let (events, position) = presence
        .presence_since(&alice, 7, at(1))
        .await
        .expect("changes");
    assert!(events.is_empty(), "no events are produced");
    assert_eq!(position, 7, "the position stays where it was");
    let changed = presence.sweep(at(1_000)).await.expect("sweep");
    assert_eq!(changed, 0, "no timeout is applied");
    assert_eq!(rig.state_of(&bob).await, "online", "the stored row is left");
}

/// An app state with the Matrix state loaded over `pool`.
async fn matrix_app_state(pool: &PgPool) -> AppState {
    let config = Config::for_tests();
    let matrix = MatrixState::load(pool, &config.matrix, &HttpClient::from(&config))
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..AppState::for_tests(pool.clone(), config)
    }
}

/// The claim a handler is run with in these tests.
const ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

#[tokio::test]
async fn the_sweep_job_applies_the_timeouts() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    rig.seed(&alice, "online", 0, Some(0)).await;
    let state = matrix_app_state(rig.db.pool()).await;

    let outcome = handle_sweep(state, ATTEMPT, Value::Null).await;

    assert_eq!(outcome, Ok(()), "the job succeeds");
    assert_eq!(
        rig.state_of(&alice).await,
        "offline",
        "the long-silent user went offline"
    );
}

#[tokio::test]
async fn the_sweep_job_without_matrix_state_does_nothing() {
    let rig = Rig::new(true).await;
    let alice = rig.user("alice");
    rig.seed(&alice, "online", 0, Some(0)).await;
    let state = crate::test_support::app_state(rig.db.pool());

    let outcome = handle_sweep(state, ATTEMPT, Value::Null).await;

    assert_eq!(outcome, Ok(()), "the job succeeds");
    assert_eq!(rig.state_of(&alice).await, "online", "nothing was swept");
}
