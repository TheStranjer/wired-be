//! Tests of history visibility filtering for users and servers.

use ruma::{EventId, OwnedEventId};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::models::{
    matrix_event::{self, NewMatrixEvent},
    matrix_room_state::{StateChange, apply_current_state_delta},
};

/// The room of the main timeline.
const ROOM: &str = "!room:home.test";
/// The room's creator, joined throughout.
const ALICE: &str = "@alice:home.test";
/// Invited, joins, leaves, is banned; never joined at the end.
const BOB: &str = "@bob:remote.test";
/// Joins late and stays.
const CAROL: &str = "@carol:other.test";
/// Never in the room.
const DAVE: &str = "@dave:third.test";

/// An event ID from a name.
fn event_id(name: &str) -> OwnedEventId {
    EventId::parse(format!("${name}")).expect("a valid event id")
}

/// A room timeline written the way the persist pipeline will: events, state
/// groups, the event-to-state links and the current-state tables.
struct Timeline {
    /// The test database pool.
    pool: PgPool,
    /// The room.
    room: String,
    /// The current state.
    state: StateMap,
    /// The state group after the last event.
    group: i64,
    /// The next event's timestamp.
    ts: i64,
}

impl Timeline {
    /// A new room of `version` with an empty state.
    async fn new(pool: &PgPool, room: &str, version: &str) -> Self {
        let _unused = sqlx::query(
            "INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)",
        )
        .bind(room)
        .bind(version)
        .bind(ALICE)
        .execute(pool)
        .await
        .expect("the room inserts");
        let mut conn = pool.acquire().await.expect("a connection");
        let group = matrix_state_group::store_delta(&mut conn, room, None, &StateMap::new())
            .await
            .expect("the empty group stores");
        Self {
            pool: pool.clone(),
            room: room.to_owned(),
            state: StateMap::new(),
            group,
            ts: 1_000,
        }
    }

    /// Stores an event named `name` and returns its row.
    async fn insert(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        let Spec {
            name,
            kind,
            state_key,
            sender,
            content,
        } = *spec;
        self.ts += 1;
        let mut pdu = json!({
            "type": kind,
            "room_id": self.room,
            "sender": sender,
            "origin_server_ts": self.ts,
            "content": content,
        });
        if let (Some(key), Some(object)) = (state_key, pdu.as_object_mut()) {
            object.extend([("state_key".to_owned(), Value::from(key))]);
        }
        let id = format!("${name}");
        let new = NewMatrixEvent {
            event_id: &id,
            room_id: &self.room,
            kind,
            state_key,
            sender,
            origin_server_ts: self.ts,
            depth: self.ts,
            topological_ordering: self.ts,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = self.pool.acquire().await.expect("a connection");
        matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts")
            .expect("the event is new")
    }

    /// Stores a state event: a new group after the current one.
    async fn state(&mut self, spec: &Spec<'_>) -> MatrixEvent {
        let event = self.insert(spec).await;
        let key = (
            StateEventType::from(spec.kind),
            spec.state_key.unwrap_or_default().to_owned(),
        );
        let changes = StateMap::from([(key, event_id(spec.name))]);
        let mut conn = self.pool.acquire().await.expect("a connection");
        let after =
            matrix_state_group::store_delta(&mut conn, &self.room, Some(self.group), &changes)
                .await
                .expect("the group stores");
        matrix_state_group::set_event_state(&mut *conn, &event.event_id, self.group, after)
            .await
            .expect("the state links");
        self.group = after;
        self.state.extend(changes);
        self.sync_current().await;
        event
    }

    /// Stores a message in the current state.
    async fn message(&mut self, name: &str, sender: &str) -> MatrixEvent {
        let event = self
            .insert(&Spec::plain(
                name,
                "m.room.message",
                sender,
                &json!({"body": name}),
            ))
            .await;
        matrix_state_group::set_event_state(&self.pool, &event.event_id, self.group, self.group)
            .await
            .expect("the state links");
        event
    }

    /// Writes the whole current state to the current-state tables.
    async fn sync_current(&self) {
        let slots: Vec<(String, String, String)> = self
            .state
            .iter()
            .map(|((kind, key), id)| (kind.to_string(), key.clone(), id.to_string()))
            .collect();
        let changes: Vec<StateChange<'_>> = slots
            .iter()
            .map(|(kind, key, id)| StateChange {
                kind,
                state_key: key,
                event_id: Some(id.as_str()),
            })
            .collect();
        let mut tx = self.pool.begin().await.expect("a transaction");
        apply_current_state_delta(&mut tx, &self.room, &changes)
            .await
            .expect("the delta applies");
        tx.commit().await.expect("the transaction commits");
    }

    /// A membership change of `user` made by `sender`.
    async fn member(
        &mut self,
        name: &str,
        user: &str,
        sender: &str,
        membership: &str,
    ) -> MatrixEvent {
        self.state(&Spec::state(
            name,
            "m.room.member",
            user,
            sender,
            &json!({"membership": membership}),
        ))
        .await
    }
}

/// The fields that make up one event of a [`Timeline`].
#[derive(Clone, Copy, Debug)]
struct Spec<'a> {
    /// The event's name, its ID without the `$`.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key; `None` for a non-state event.
    state_key: Option<&'a str>,
    /// The sender's user ID.
    sender: &'a str,
    /// The event content.
    content: &'a Value,
}

impl<'a> Spec<'a> {
    /// A non-state event.
    const fn plain(name: &'a str, kind: &'a str, sender: &'a str, content: &'a Value) -> Self {
        Self {
            name,
            kind,
            state_key: None,
            sender,
            content,
        }
    }

    /// A state event.
    const fn state(
        name: &'a str,
        kind: &'a str,
        state_key: &'a str,
        sender: &'a str,
        content: &'a Value,
    ) -> Self {
        Self {
            name,
            kind,
            state_key: Some(state_key),
            sender,
            content,
        }
    }
}

/// The timeline's events, by role.
struct Scenario {
    /// Messages `$m1` to `$m6`.
    messages: Vec<MatrixEvent>,
    /// Bob's four membership events, invite to ban.
    bob_events: Vec<MatrixEvent>,
}

/// Builds the timeline under `visibility`.
///
/// Alice creates the room and joins; `$m1` precedes everyone; Bob is invited
/// (`$m2`), joins (`$m3`), leaves (`$m4`) and is banned (`$m5`); Carol joins
/// (`$m6`).
async fn scenario(pool: &PgPool, visibility: &str) -> Scenario {
    let mut line = Timeline::new(pool, ROOM, "11").await;
    let _create = line
        .state(&Spec::state(
            "create",
            "m.room.create",
            "",
            ALICE,
            &json!({}),
        ))
        .await;
    let _alice = line.member("alice_join", ALICE, ALICE, "join").await;
    let _vis = line
        .state(&Spec::state(
            "vis",
            "m.room.history_visibility",
            "",
            ALICE,
            &json!({"history_visibility": visibility}),
        ))
        .await;
    let m1 = line.message("m1", ALICE).await;
    let invite = line.member("bob_invite", BOB, ALICE, "invite").await;
    let m2 = line.message("m2", ALICE).await;
    let join = line.member("bob_join", BOB, BOB, "join").await;
    let m3 = line.message("m3", ALICE).await;
    let leave = line.member("bob_leave", BOB, BOB, "leave").await;
    let m4 = line.message("m4", ALICE).await;
    let ban = line.member("bob_ban", BOB, ALICE, "ban").await;
    let m5 = line.message("m5", ALICE).await;
    let _carol = line.member("carol_join", CAROL, CAROL, "join").await;
    let m6 = line.message("m6", ALICE).await;
    Scenario {
        messages: vec![m1, m2, m3, m4, m5, m6],
        bob_events: vec![invite, join, leave, ban],
    }
}

/// The event IDs of `events`, in order, without the `$`.
fn names(events: &[MatrixEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.event_id.trim_start_matches('$'))
        .collect()
}

/// The names of the messages `user` sees.
async fn seen_by_user(pool: &PgPool, scenario: &Scenario, user: &str) -> Vec<String> {
    let mut conn = pool.acquire().await.expect("a connection");
    let kept = filter_for_user(&mut conn, user, scenario.messages.clone())
        .await
        .expect("the filter runs");
    names(&kept).into_iter().map(str::to_owned).collect()
}

/// The names of the messages that `server` gets intact; checks the rest are
/// returned redacted, in place.
async fn seen_by_server(pool: &PgPool, scenario: &Scenario, server: &str) -> Vec<String> {
    let mut conn = pool.acquire().await.expect("a connection");
    let kept = filter_for_server(&mut conn, server, scenario.messages.clone())
        .await
        .expect("the filter runs");
    assert_eq!(
        names(&kept),
        names(&scenario.messages),
        "no event is dropped or reordered"
    );
    let mut intact = Vec::new();
    for (original, event) in scenario.messages.iter().zip(&kept) {
        if event.json == original.json {
            intact.push(event.event_id.trim_start_matches('$').to_owned());
        } else {
            assert_eq!(
                event.json["content"],
                json!({}),
                "a message loses its content when redacted"
            );
            assert_eq!(
                event.json["sender"], original.json["sender"],
                "the redacted event keeps its sender"
            );
        }
    }
    intact
}

/// `expected` as owned strings.
fn owned(expected: &[&str]) -> Vec<String> {
    expected.iter().map(|name| (*name).to_owned()).collect()
}

/// The names of all six messages.
const ALL: [&str; 6] = ["m1", "m2", "m3", "m4", "m5", "m6"];

#[test]
fn history_visibility_parses_every_level_and_defaults_to_shared() {
    assert_eq!(
        HistoryVisibility::parse(Some("world_readable")),
        HistoryVisibility::WorldReadable,
        "world_readable"
    );
    assert_eq!(
        HistoryVisibility::parse(Some("shared")),
        HistoryVisibility::Shared,
        "shared"
    );
    assert_eq!(
        HistoryVisibility::parse(Some("invited")),
        HistoryVisibility::Invited,
        "invited"
    );
    assert_eq!(
        HistoryVisibility::parse(Some("joined")),
        HistoryVisibility::Joined,
        "joined"
    );
    assert_eq!(
        HistoryVisibility::parse(Some("bogus")),
        HistoryVisibility::Shared,
        "an unknown value"
    );
    assert_eq!(
        HistoryVisibility::parse(None),
        HistoryVisibility::Shared,
        "no event"
    );
}

#[test]
fn user_rules_by_level_and_membership() {
    use HistoryVisibility::{Invited, Joined, Shared, WorldReadable};
    for membership in [
        None,
        Some("invite"),
        Some("join"),
        Some("leave"),
        Some("ban"),
    ] {
        assert!(
            user_may_see(WorldReadable, membership, false),
            "world_readable is always visible"
        );
    }
    assert!(user_may_see(Shared, Some("join"), false), "shared, joined");
    assert!(
        user_may_see(Shared, Some("leave"), true),
        "shared, joined now"
    );
    assert!(
        !user_may_see(Shared, Some("invite"), false),
        "shared, invited"
    );
    assert!(!user_may_see(Shared, Some("ban"), false), "shared, banned");
    assert!(
        user_may_see(Invited, Some("invite"), false),
        "invited, invited"
    );
    assert!(
        user_may_see(Invited, Some("join"), false),
        "invited, joined"
    );
    assert!(!user_may_see(Invited, Some("leave"), true), "invited, left");
    assert!(user_may_see(Joined, Some("join"), false), "joined, joined");
    assert!(
        !user_may_see(Joined, Some("invite"), true),
        "joined, invited"
    );
    assert!(!user_may_see(Joined, None, true), "joined, not a member");
}

#[test]
fn server_rules_by_level_and_memberships() {
    use HistoryVisibility::{Invited, Joined, Shared, WorldReadable};
    let invite = owned(&["leave", "invite"]);
    let join = owned(&["join"]);
    assert!(server_may_see(WorldReadable, &[], false), "world_readable");
    assert!(
        server_may_see(Shared, &join, false),
        "shared, a member joined"
    );
    assert!(server_may_see(Shared, &[], true), "shared, present now");
    assert!(
        !server_may_see(Shared, &invite, false),
        "shared, only invited"
    );
    assert!(
        server_may_see(Invited, &invite, false),
        "invited, an invite"
    );
    assert!(
        !server_may_see(Invited, &owned(&["leave"]), true),
        "invited, left"
    );
    assert!(
        server_may_see(Joined, &join, false),
        "joined, a member joined"
    );
    assert!(
        !server_may_see(Joined, &invite, true),
        "joined, only invited"
    );
}

#[test]
fn server_of_reads_the_part_after_the_first_colon() {
    assert_eq!(server_of("@a:example.org"), Some("example.org"), "plain");
    assert_eq!(
        server_of("@a:example.org:8448"),
        Some("example.org:8448"),
        "port"
    );
    assert_eq!(server_of("nonsense"), None, "no server");
}

#[tokio::test]
async fn world_readable_is_visible_to_everyone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "world_readable").await;
    for user in [ALICE, BOB, CAROL, DAVE] {
        assert_eq!(
            seen_by_user(db.pool(), &scenario, user).await,
            owned(&ALL),
            "{user} sees all"
        );
    }
}

#[tokio::test]
async fn shared_shows_a_member_what_it_was_there_for_or_all_once_joined() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "shared").await;
    let pool = db.pool();
    assert_eq!(
        seen_by_user(pool, &scenario, ALICE).await,
        owned(&ALL),
        "creator"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, CAROL).await,
        owned(&ALL),
        "a late joiner sees the history"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, BOB).await,
        owned(&["m3"]),
        "invited, then banned: only the stretch spent joined"
    );
    assert!(
        seen_by_user(pool, &scenario, DAVE).await.is_empty(),
        "a stranger sees nothing"
    );
}

#[tokio::test]
async fn invited_adds_what_was_sent_while_invited() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "invited").await;
    let pool = db.pool();
    assert_eq!(
        seen_by_user(pool, &scenario, ALICE).await,
        owned(&ALL),
        "creator"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, BOB).await,
        owned(&["m2", "m3"]),
        "from the invite to the leave"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, CAROL).await,
        owned(&["m6"]),
        "a late joiner sees only from joining"
    );
    assert!(
        seen_by_user(pool, &scenario, DAVE).await.is_empty(),
        "a stranger"
    );
}

#[tokio::test]
async fn joined_shows_only_what_was_sent_while_joined() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "joined").await;
    let pool = db.pool();
    assert_eq!(
        seen_by_user(pool, &scenario, ALICE).await,
        owned(&ALL),
        "creator"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, BOB).await,
        owned(&["m3"]),
        "not while invited, left or banned"
    );
    assert_eq!(
        seen_by_user(pool, &scenario, CAROL).await,
        owned(&["m6"]),
        "a late joiner"
    );
    assert!(
        seen_by_user(pool, &scenario, DAVE).await.is_empty(),
        "a stranger"
    );
}

#[tokio::test]
async fn a_user_always_sees_their_own_membership_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "joined").await;
    let mut conn = db.pool().acquire().await.expect("a connection");
    let own = filter_for_user(&mut conn, BOB, scenario.bob_events.clone())
        .await
        .expect("the filter runs");
    assert_eq!(
        names(&own),
        ["bob_invite", "bob_join", "bob_leave", "bob_ban"],
        "the invite, the join, the leave and the ban"
    );
    let other = filter_for_user(&mut conn, CAROL, scenario.bob_events.clone())
        .await
        .expect("the filter runs");
    assert!(
        other.is_empty(),
        "another user's membership events follow the room's rules"
    );
}

#[tokio::test]
async fn nothing_in_nothing_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut conn = db.pool().acquire().await.expect("a connection");
    assert!(
        filter_for_user(&mut conn, BOB, Vec::new())
            .await
            .expect("the filter runs")
            .is_empty(),
        "no events for a user"
    );
    assert!(
        filter_for_server(&mut conn, "remote.test", Vec::new())
            .await
            .expect("the filter runs")
            .is_empty(),
        "no events for a server"
    );
}

#[tokio::test]
async fn world_readable_shows_a_server_everything() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "world_readable").await;
    for server in ["home.test", "remote.test", "other.test", "third.test"] {
        assert_eq!(
            seen_by_server(db.pool(), &scenario, server).await,
            owned(&ALL),
            "{server} sees all"
        );
    }
}

#[tokio::test]
async fn shared_shows_a_server_what_its_members_were_joined_for_or_all_while_present() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scenario = scenario(db.pool(), "shared").await;
    let pool = db.pool();
    assert_eq!(
        seen_by_server(pool, &scenario, "home.test").await,
        owned(&ALL),
        "creator's"
    );
    assert_eq!(
        seen_by_server(pool, &scenario, "other.test").await,
        owned(&ALL),
        "present"
    );
    assert_eq!(
        seen_by_server(pool, &scenario, "remote.test").await,
        owned(&["m3"]),
        "left the room: only while its user was joined"
    );
    assert!(
        seen_by_server(pool, &scenario, "third.test")
            .await
            .is_empty(),
        "a stranger"
    );
}

#[tokio::test]
async fn invited_and_joined_need_a_member_in_that_membership() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let invited = scenario(pool, "invited").await;
    assert_eq!(
        seen_by_server(pool, &invited, "remote.test").await,
        owned(&["m2", "m3"]),
        "invited: from the invite to the leave"
    );
    assert_eq!(
        seen_by_server(pool, &invited, "other.test").await,
        owned(&["m6"]),
        "invited: from the join"
    );
    assert!(
        seen_by_server(pool, &invited, "third.test")
            .await
            .is_empty(),
        "invited: a stranger"
    );
}

#[tokio::test]
async fn joined_hides_from_a_server_what_its_members_were_not_joined_for() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let joined = scenario(pool, "joined").await;
    assert_eq!(
        seen_by_server(pool, &joined, "remote.test").await,
        owned(&["m3"]),
        "only while joined"
    );
    assert_eq!(
        seen_by_server(pool, &joined, "other.test").await,
        owned(&["m6"]),
        "from the join"
    );
    assert_eq!(
        seen_by_server(pool, &joined, "home.test").await,
        owned(&ALL),
        "creator's"
    );
}

#[tokio::test]
async fn redaction_follows_the_room_version() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let mut line = Timeline::new(pool, "!ten:home.test", "10").await;
    let _vis = line
        .state(&Spec::state(
            "ten_vis",
            "m.room.history_visibility",
            "",
            ALICE,
            &json!({"history_visibility": "joined"}),
        ))
        .await;
    let message = line.message("ten_m", ALICE).await;
    let mut conn = pool.acquire().await.expect("a connection");
    let kept = filter_for_server(&mut conn, "third.test", vec![message.clone()])
        .await
        .expect("the filter runs");
    let event = kept.first().expect("the event is returned");
    assert_eq!(event.json["content"], json!({}), "the body is gone");
    assert_eq!(event.json["type"], message.json["type"], "the type stays");
    assert_eq!(
        event.event_id, message.event_id,
        "the row is the same event"
    );
}

#[tokio::test]
async fn events_without_recorded_state_are_shared_for_present_viewers_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let mut line = Timeline::new(pool, ROOM, "11").await;
    let _alice = line.member("alice_join", ALICE, ALICE, "join").await;
    let orphan = line
        .insert(&Spec::plain(
            "orphan",
            "m.room.message",
            ALICE,
            &json!({"body": "x"}),
        ))
        .await;
    let mut conn = pool.acquire().await.expect("a connection");
    let for_alice = filter_for_user(&mut conn, ALICE, vec![orphan.clone()])
        .await
        .expect("the filter runs");
    assert_eq!(for_alice.len(), 1, "a joined user sees it");
    let for_dave = filter_for_user(&mut conn, DAVE, vec![orphan.clone()])
        .await
        .expect("the filter runs");
    assert!(for_dave.is_empty(), "a stranger does not");
    let for_home = filter_for_server(&mut conn, "home.test", vec![orphan.clone()])
        .await
        .expect("the filter runs");
    assert_eq!(
        for_home.first().map(|event| &event.json),
        Some(&orphan.json),
        "a present server sees it intact"
    );
    let for_third = filter_for_server(&mut conn, "third.test", vec![orphan.clone()])
        .await
        .expect("the filter runs");
    assert_eq!(
        for_third.first().map(|event| &event.json["content"]),
        Some(&json!({})),
        "another server gets it redacted"
    );
}

#[tokio::test]
async fn redacting_an_event_of_an_unknown_room_is_an_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let mut line = Timeline::new(pool, ROOM, "11").await;
    let mut ghost = line
        .insert(&Spec::plain(
            "ghost",
            "m.room.message",
            ALICE,
            &json!({"body": "x"}),
        ))
        .await;
    ghost.room_id = "!ghost:home.test".to_owned();
    let mut conn = pool.acquire().await.expect("a connection");
    let result = filter_for_server(&mut conn, "third.test", vec![ghost]).await;
    assert!(
        matches!(result, Err(AppError::Internal(_))),
        "no room row, no version to redact by"
    );
}

#[tokio::test]
async fn visible_ids_name_only_what_a_server_sees_intact() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let mut line = Timeline::new(pool, ROOM, "11").await;
    let _alice = line.member("alice_join", ALICE, ALICE, "join").await;
    let orphan = line
        .insert(&Spec::plain(
            "orphan",
            "m.room.message",
            ALICE,
            &json!({"body": "x"}),
        ))
        .await;
    let mut conn = pool.acquire().await.expect("a connection");

    let home = server_visible_ids(&mut conn, "home.test", std::slice::from_ref(&orphan))
        .await
        .expect("the ids read");
    let third = server_visible_ids(&mut conn, "third.test", std::slice::from_ref(&orphan))
        .await
        .expect("the ids read");
    let none = server_visible_ids(&mut conn, "home.test", &[])
        .await
        .expect("the ids read");

    assert!(home.contains(&orphan.event_id), "a present server sees it");
    assert!(third.is_empty(), "another server does not");
    assert!(none.is_empty(), "no events, no ids");
}
