//! Tests of event authorisation over small rooms built in memory.

use chrono::Utc;
use serde_json::json;

use super::*;
use crate::{error::AppError, models::matrix_event::NewMatrixEvent};

/// The room's founder.
const ALICE: &str = "@alice:example.test";
/// An ordinary user.
const BOB: &str = "@bob:example.test";
/// A second user, an additional creator in the v12 tests.
const CAROL: &str = "@carol:example.test";

impl<S: BuildHasher + Sync> EventLoader for HashMap<OwnedEventId, MatrixEvent, S> {
    fn load(
        &self,
        ids: &[OwnedEventId],
    ) -> impl Future<Output = AppResult<Vec<MatrixEvent>>> + Send {
        std::future::ready(Ok(ids
            .iter()
            .filter_map(|id| self.get(id).cloned())
            .collect()))
    }
}

/// A loader whose store is down.
struct Broken;

impl EventLoader for Broken {
    fn load(
        &self,
        _ids: &[OwnedEventId],
    ) -> impl Future<Output = AppResult<Vec<MatrixEvent>>> + Send {
        std::future::ready(Err(AppError::ServiceUnavailable(
            "store is down".to_owned(),
        )))
    }
}

/// The content of the room's `m.room.create` event.
fn create_content(version: SupportedRoomVersion) -> Value {
    if version.has_creator_field() {
        json!({ "room_version": version.as_str(), "creator": ALICE })
    } else {
        json!({ "room_version": version.as_str() })
    }
}

/// An `m.room.member` content with this membership.
fn member(membership: &str) -> Value {
    json!({ "membership": membership })
}

/// An `m.room.power_levels` content: the defaults, `users` and the `extra` keys on top.
///
/// Before v12 the founder is listed at 100; from v12 creators are not listed.
fn levels(version: SupportedRoomVersion, users: &[(&str, i64)], extra: &Value) -> Value {
    let mut listed = serde_json::Map::new();
    if !version.creates_room_id_from_hash() {
        let _old: Option<Value> = listed.insert(ALICE.to_owned(), json!(100));
    }
    for (user, level) in users {
        let _old: Option<Value> = listed.insert((*user).to_owned(), json!(level));
    }
    let mut content = json!({
        "users": listed,
        "users_default": 0,
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "invite": 0,
        "redact": 50,
        "events": {},
    });
    if let Some(overrides) = extra.as_object() {
        for (key, value) in overrides {
            content[key] = value.clone();
        }
    }
    content
}

/// A room in memory: its stored events and its current state.
struct Room {
    /// The room version.
    version: SupportedRoomVersion,
    /// The room ID the events carry.
    ident: String,
    /// Every committed event.
    events: HashMap<OwnedEventId, MatrixEvent>,
    /// The current state.
    state: StateMap,
    /// The last committed event, the `prev_events` of the next.
    last: Option<String>,
    /// How many events were built so far; the next ID is `$e<count>`.
    count: u32,
}

impl Room {
    /// An empty room. The v12 room ID is the first event's ID, the create event's.
    fn new(version: SupportedRoomVersion) -> Self {
        let room_id = if version.creates_room_id_from_hash() {
            "!e1".to_owned()
        } else {
            "!room:example.test".to_owned()
        };
        Self {
            version,
            ident: room_id,
            events: HashMap::new(),
            state: StateMap::new(),
            last: None,
            count: 0,
        }
    }

    /// A room with its creator joined, default power levels and public join rules.
    async fn standard(version: SupportedRoomVersion, create: &Value) -> Self {
        let mut room = Self::new(version);
        let _create = room.send("m.room.create", Some(""), ALICE, create).await;
        let _join = room
            .send("m.room.member", Some(ALICE), ALICE, &member("join"))
            .await;
        let _levels = room
            .send(
                "m.room.power_levels",
                Some(""),
                ALICE,
                &levels(version, &[], &json!({})),
            )
            .await;
        let _rules = room
            .send(
                "m.room.join_rules",
                Some(""),
                ALICE,
                &json!({ "join_rule": "public" }),
            )
            .await;
        room
    }

    /// The PDU the next event would be, with the auth events the room's state selects.
    fn pdu(
        &mut self,
        kind: &str,
        state_key: Option<&str>,
        sender: &str,
        content: &Value,
    ) -> (String, Value) {
        self.count += 1;
        let id = format!("$e{}", self.count);
        let sender_id = UserId::parse(sender).expect("a valid user id");
        let target = AuthTarget {
            event_type: kind,
            sender: &sender_id,
            state_key,
            content,
        };
        let auth: Vec<String> = auth_events_for(self.version, &target, &self.state)
            .expect("auth events are selected")
            .iter()
            .map(|auth_id| auth_id.as_str().to_owned())
            .collect();
        let mut pdu = json!({
            "type": kind,
            "sender": sender,
            "content": content,
            "origin_server_ts": 1000 + self.count,
            "depth": self.count,
            "prev_events": self.last.iter().collect::<Vec<_>>(),
            "auth_events": auth,
        });
        if let Some(key) = state_key {
            pdu["state_key"] = json!(key);
        }
        if !(kind == "m.room.create" && self.version.creates_room_id_from_hash()) {
            pdu["room_id"] = json!(self.ident);
        }
        (id, pdu)
    }

    /// The ruma-facing event for `pdu`.
    fn event(id: &str, pdu: &Value) -> AuthEvent {
        AuthEvent::from_pdu(id, pdu, false).expect("a well-formed pdu")
    }

    /// Stores `pdu` and applies it to the current state.
    fn commit(&mut self, id: &str, pdu: &Value) {
        let kind = pdu["type"].as_str().expect("a type").to_owned();
        let state_key = pdu["state_key"].as_str().map(str::to_owned);
        let event_id = OwnedEventId::try_from(id).expect("a valid event id");
        if let Some(key) = &state_key {
            let _old: Option<OwnedEventId> = self.state.insert(
                (StateEventType::from(kind.as_str()), key.clone()),
                event_id.clone(),
            );
        }
        let stored = MatrixEvent {
            event_id: id.to_owned(),
            room_id: self.ident.clone(),
            kind,
            state_key,
            sender: pdu["sender"].as_str().expect("a sender").to_owned(),
            origin_server_ts: i64::from(self.count),
            depth: i64::from(self.count),
            stream_ordering: i64::from(self.count),
            topological_ordering: i64::from(self.count),
            json: pdu.clone(),
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            redacted_by: None,
            inserted_at: Utc::now(),
        };
        let _old: Option<MatrixEvent> = self.events.insert(event_id, stored);
        self.last = Some(id.to_owned());
    }

    /// Checks `event` against the room's state.
    async fn check(&self, event: &AuthEvent) -> Result<(), AuthFailure> {
        check_auth(self.version, event, &self.state, &self.events).await
    }

    /// Whether an event would be allowed, without adding it.
    async fn verdict(
        &mut self,
        kind: &str,
        state_key: Option<&str>,
        sender: &str,
        content: &Value,
    ) -> Result<(), AuthFailure> {
        let (id, pdu) = self.pdu(kind, state_key, sender, content);
        self.check(&Self::event(&id, &pdu)).await
    }

    /// Adds an event that must be allowed, returning its ID.
    async fn send(
        &mut self,
        kind: &str,
        state_key: Option<&str>,
        sender: &str,
        content: &Value,
    ) -> OwnedEventId {
        let (id, pdu) = self.pdu(kind, state_key, sender, content);
        let allowed = self.check(&Self::event(&id, &pdu)).await;
        assert_eq!(allowed, Ok(()), "{kind} by {sender} must be allowed");
        self.commit(&id, &pdu);
        OwnedEventId::try_from(id.as_str()).expect("a valid event id")
    }

    /// The ID of the state event `(kind, key)`.
    fn id(&self, kind: &str, key: &str) -> OwnedEventId {
        self.state
            .get(&(StateEventType::from(kind), key.to_owned()))
            .cloned()
            .expect("the state event exists")
    }

    /// The auth events selected for an event about to be built.
    fn selected(
        &self,
        kind: &str,
        state_key: Option<&str>,
        sender: &str,
        content: &Value,
    ) -> Vec<OwnedEventId> {
        let sender_id = UserId::parse(sender).expect("a valid user id");
        let target = AuthTarget {
            event_type: kind,
            sender: &sender_id,
            state_key,
            content,
        };
        auth_events_for(self.version, &target, &self.state).expect("auth events are selected")
    }
}

/// `ids`, sorted, the order `auth_events_for` answers in.
fn sorted(mut ids: Vec<OwnedEventId>) -> Vec<OwnedEventId> {
    ids.sort();
    ids
}

/// The versions with a create event in `auth_events` and restricted joins (8 to 11).
const WITH_CREATE: [SupportedRoomVersion; 4] = [
    SupportedRoomVersion::V8,
    SupportedRoomVersion::V9,
    SupportedRoomVersion::V10,
    SupportedRoomVersion::V11,
];

/// A create event with no parents passes in every version.
#[tokio::test]
async fn a_create_event_is_allowed_in_every_version() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::new(version);
        let verdict = room
            .verdict("m.room.create", Some(""), ALICE, &create_content(version))
            .await;
        assert_eq!(verdict, Ok(()), "create in v{}", version.as_str());
    }
}

/// A create event naming a parent breaks the state-independent rules.
#[tokio::test]
async fn a_create_event_with_prev_events_is_denied() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::new(version);
        let (id, mut pdu) = room.pdu("m.room.create", Some(""), ALICE, &create_content(version));
        pdu["prev_events"] = json!(["$elsewhere"]);
        let verdict = room.check(&Room::event(&id, &pdu)).await;
        let failure = verdict.expect_err("a create event has no parents");
        assert!(
            !failure.is_internal() && !failure.reason().is_empty(),
            "v{}: a rejection with a reason",
            version.as_str()
        );
    }
}

/// Anyone may join a public room.
#[tokio::test]
async fn joining_a_public_room_is_allowed() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let verdict = room
            .verdict("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        assert_eq!(verdict, Ok(()), "public join in v{}", version.as_str());
    }
}

/// An invite-only room refuses a join until the user is invited.
#[tokio::test]
async fn joining_an_invite_only_room_needs_an_invite() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _rules = room
            .send(
                "m.room.join_rules",
                Some(""),
                ALICE,
                &json!({ "join_rule": "invite" }),
            )
            .await;
        let uninvited = room
            .verdict("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        assert!(
            uninvited.is_err(),
            "v{}: no invite, no join",
            version.as_str()
        );

        let _invite = room
            .send("m.room.member", Some(BOB), ALICE, &member("invite"))
            .await;
        let invited = room
            .verdict("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        assert_eq!(invited, Ok(()), "v{}: invited, so joined", version.as_str());
    }
}

/// A ban beats a public join rule.
#[tokio::test]
async fn a_banned_user_cannot_join_a_public_room() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _ban = room
            .send("m.room.member", Some(BOB), ALICE, &member("ban"))
            .await;
        let verdict = room
            .verdict("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        assert!(verdict.is_err(), "v{}: banned", version.as_str());
    }
}

/// A user without the power cannot rewrite the power levels; an admin can.
#[tokio::test]
async fn a_non_admin_cannot_change_power_levels() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let grab = levels(version, &[(BOB, 100)], &json!({}));
        let by_bob = room
            .verdict("m.room.power_levels", Some(""), BOB, &grab)
            .await;
        assert!(by_bob.is_err(), "v{}: bob is no admin", version.as_str());
        let by_alice = room
            .verdict("m.room.power_levels", Some(""), ALICE, &grab)
            .await;
        assert_eq!(by_alice, Ok(()), "v{}: alice is", version.as_str());
    }
}

/// A state event needs `state_default`, and a promotion grants it.
#[tokio::test]
async fn a_state_event_needs_the_required_power_level() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let name = json!({ "name": "A room" });
        let low = room.verdict("m.room.name", Some(""), BOB, &name).await;
        assert!(low.is_err(), "v{}: 0 is below 50", version.as_str());

        let moderator = levels(version, &[(BOB, 50)], &json!({}));
        let _promote = room
            .send("m.room.power_levels", Some(""), ALICE, &moderator)
            .await;
        let enough = room.verdict("m.room.name", Some(""), BOB, &name).await;
        assert_eq!(enough, Ok(()), "v{}: 50 is enough", version.as_str());
    }
}

/// Versions 3 to 9 read power levels written as strings; version 10 refuses them.
#[tokio::test]
async fn string_power_levels_are_accepted_before_v10() {
    let strings = json!({
        "users": { ALICE: "100", BOB: "50" },
        "state_default": "50",
    });
    for version in [SupportedRoomVersion::V3, SupportedRoomVersion::V8] {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let content = levels(version, &[], &strings);
        let _promote = room
            .send("m.room.power_levels", Some(""), ALICE, &content)
            .await;
        let name = json!({ "name": "A room" });
        let verdict = room.verdict("m.room.name", Some(""), BOB, &name).await;
        assert_eq!(verdict, Ok(()), "v{}: \"50\" is 50", version.as_str());
    }
    let version = SupportedRoomVersion::V10;
    let mut room = Room::standard(version, &create_content(version)).await;
    let content = levels(version, &[], &strings);
    let verdict = room
        .verdict("m.room.power_levels", Some(""), ALICE, &content)
        .await;
    assert!(verdict.is_err(), "v10 wants integers");
}

/// Only a joined user may send a message.
#[tokio::test]
async fn only_members_can_send_messages() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let body = json!({ "msgtype": "m.text", "body": "hi" });
        let outsider = room.verdict("m.room.message", None, BOB, &body).await;
        assert!(outsider.is_err(), "v{}: not joined", version.as_str());
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let member_verdict = room.verdict("m.room.message", None, BOB, &body).await;
        assert_eq!(member_verdict, Ok(()), "v{}: joined", version.as_str());
    }
}

/// Before v12 the founder is bound by the power levels like anyone else.
#[tokio::test]
async fn before_v12_the_founder_is_bound_by_power_levels() {
    for version in WITH_CREATE {
        let mut room = Room::standard(version, &create_content(version)).await;
        let demoted = levels(
            version,
            &[(ALICE, 50)],
            &json!({ "events": { "m.room.name": 100 } }),
        );
        let _demoted = room
            .send("m.room.power_levels", Some(""), ALICE, &demoted)
            .await;
        let name = json!({ "name": "A room" });
        let verdict = room.verdict("m.room.name", Some(""), ALICE, &name).await;
        assert!(verdict.is_err(), "v{}: 50 < 100", version.as_str());
    }
}

/// A v12 creator passes any requirement; an admin at 100 does not.
#[tokio::test]
async fn a_v12_creator_outranks_every_power_level() {
    let version = SupportedRoomVersion::V12;
    let mut room = Room::standard(version, &create_content(version)).await;
    let _join = room
        .send("m.room.member", Some(BOB), BOB, &member("join"))
        .await;
    let strict = levels(
        version,
        &[(BOB, 100)],
        &json!({ "events": { "m.room.name": 1000 } }),
    );
    let _strict = room
        .send("m.room.power_levels", Some(""), ALICE, &strict)
        .await;
    let name = json!({ "name": "A room" });
    let creator = room.verdict("m.room.name", Some(""), ALICE, &name).await;
    assert_eq!(creator, Ok(()), "the creator is not bound by the 1000");
    let admin = room.verdict("m.room.name", Some(""), BOB, &name).await;
    assert!(admin.is_err(), "an admin at 100 is");
}

/// A user named in `additional_creators` is a creator too.
#[tokio::test]
async fn a_v12_additional_creator_is_a_creator() {
    let version = SupportedRoomVersion::V12;
    let create = json!({ "room_version": "12", "additional_creators": [CAROL] });
    let mut room = Room::standard(version, &create).await;
    let _carol = room
        .send("m.room.member", Some(CAROL), CAROL, &member("join"))
        .await;
    let _bob = room
        .send("m.room.member", Some(BOB), BOB, &member("join"))
        .await;
    let strict = levels(version, &[], &json!({ "events": { "m.room.name": 1000 } }));
    let _strict = room
        .send("m.room.power_levels", Some(""), ALICE, &strict)
        .await;
    let name = json!({ "name": "A room" });
    let carol = room.verdict("m.room.name", Some(""), CAROL, &name).await;
    assert_eq!(carol, Ok(()), "carol is named in additional_creators");
    let bob = room.verdict("m.room.name", Some(""), BOB, &name).await;
    assert!(bob.is_err(), "bob is no creator");
}

/// An event naming an auth event that does not exist is denied.
#[tokio::test]
async fn an_unknown_auth_event_is_denied() {
    for version in SupportedRoomVersion::ALL {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let body = json!({ "msgtype": "m.text", "body": "hi" });
        let (id, mut pdu) = room.pdu("m.room.message", None, BOB, &body);
        pdu["auth_events"] = json!(["$ghost"]);
        let verdict = room.check(&Room::event(&id, &pdu)).await;
        assert!(verdict.is_err(), "v{}: $ghost is unknown", version.as_str());
    }
}

/// An event authorised by a rejected event is denied.
#[tokio::test]
async fn a_rejected_auth_event_is_denied() {
    let version = SupportedRoomVersion::V11;
    let mut room = Room::standard(version, &create_content(version)).await;
    let levels_id = room.id("m.room.power_levels", "");
    if let Some(stored) = room.events.get_mut(&levels_id) {
        stored.rejected_reason = Some("was rejected".to_owned());
    }
    let body = json!({ "msgtype": "m.text", "body": "hi" });
    let verdict = room.verdict("m.room.message", None, ALICE, &body).await;
    assert!(verdict.is_err(), "the power levels event was rejected");
}

/// A loader error is reported as internal, so the event is not rejected for it.
#[tokio::test]
async fn a_failing_loader_is_an_internal_failure() {
    let version = SupportedRoomVersion::V11;
    let mut room = Room::standard(version, &create_content(version)).await;
    let (id, pdu) = room.pdu("m.room.member", Some(BOB), BOB, &member("join"));
    let verdict = check_auth(version, &Room::event(&id, &pdu), &room.state, &Broken).await;
    let failure = verdict.expect_err("the store is down");
    assert!(failure.is_internal(), "an outage is not the event's fault");
    assert!(
        failure.to_string().contains("store is down"),
        "the reason names the cause: {failure}"
    );
}

/// The `PgPool` loader reads the events from `matrix_events`.
#[tokio::test]
async fn the_pool_loader_reads_stored_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let version = SupportedRoomVersion::V11;
    let mut room = Room::standard(version, &create_content(version)).await;
    let mut conn = db.pool().acquire().await.expect("a connection");
    for stored in room.events.values() {
        let new = NewMatrixEvent {
            event_id: &stored.event_id,
            room_id: &stored.room_id,
            kind: &stored.kind,
            state_key: stored.state_key.as_deref(),
            sender: &stored.sender,
            origin_server_ts: stored.origin_server_ts,
            depth: stored.depth,
            topological_ordering: stored.topological_ordering,
            json: &stored.json,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let inserted = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event is stored");
        assert!(inserted.is_some(), "{} is new", stored.event_id);
    }
    drop(conn);
    let (id, pdu) = room.pdu("m.room.member", Some(BOB), BOB, &member("join"));
    let join = Room::event(&id, &pdu);
    assert_eq!(
        check_auth(version, &join, &room.state, db.pool()).await,
        Ok(()),
        "a public join passes against stored events"
    );
    let (name_id, name_pdu) = room.pdu("m.room.name", Some(""), BOB, &json!({ "name": "x" }));
    let outsider = Room::event(&name_id, &name_pdu);
    assert!(
        check_auth(version, &outsider, &room.state, db.pool())
            .await
            .is_err(),
        "bob is not in the room"
    );
}

#[test]
fn failures_carry_their_reason_and_kind() {
    let rejected = AuthFailure::rejected("not allowed".to_owned());
    assert_eq!(rejected.reason(), "not allowed", "the reason");
    assert_eq!(
        rejected.to_string(),
        "not allowed",
        "displays as the reason"
    );
    assert!(!rejected.is_internal(), "a rejection");
    let internal = AuthFailure::internal("db".to_owned());
    assert!(internal.is_internal(), "an outage");
}

#[test]
fn malformed_pdus_are_rejections() {
    let no_sender = AuthEvent::from_pdu("$e1", &json!({ "type": "m.room.message" }), false);
    assert!(no_sender.is_err(), "a pdu without a sender");
    let bad_id = AuthEvent::from_pdu("not an id", &json!({}), false);
    assert!(bad_id.is_err(), "an id that is not an event id");
}

#[test]
fn a_stored_event_with_a_rejected_reason_counts_as_rejected() {
    let mut room = Room::new(SupportedRoomVersion::V11);
    let (id, pdu) = room.pdu(
        "m.room.create",
        Some(""),
        ALICE,
        &create_content(SupportedRoomVersion::V11),
    );
    room.commit(&id, &pdu);
    let mut stored = room.events.values().next().cloned().expect("one event");
    let clean = AuthEvent::from_stored(&stored).expect("readable");
    assert!(!clean.rejected(), "no reason, not rejected");
    stored.rejected_reason = Some("bad".to_owned());
    let rejected = AuthEvent::from_stored(&stored).expect("readable");
    assert!(rejected.rejected(), "a reason, rejected");
    assert!(
        rejected.auth_event_ids().is_empty(),
        "a create has no auth events"
    );
}

/// A create event selects no auth events.
#[test]
fn create_has_no_auth_events() {
    for version in SupportedRoomVersion::ALL {
        let room = Room::new(version);
        let selected = room.selected("m.room.create", Some(""), ALICE, &create_content(version));
        assert!(selected.is_empty(), "v{}", version.as_str());
    }
}

/// A join selects the invite, when there is one, and the authorising user.
#[tokio::test]
async fn auth_events_for_a_join() {
    for version in WITH_CREATE {
        let mut room = Room::standard(version, &create_content(version)).await;
        let base = vec![
            room.id("m.room.create", ""),
            room.id("m.room.power_levels", ""),
            room.id("m.room.join_rules", ""),
        ];
        let join = room.selected("m.room.member", Some(BOB), BOB, &member("join"));
        assert_eq!(
            join,
            sorted(base.clone()),
            "v{}: a first join",
            version.as_str()
        );

        let invite = room
            .send("m.room.member", Some(BOB), ALICE, &member("invite"))
            .await;
        let joined = room.selected("m.room.member", Some(BOB), BOB, &member("join"));
        let mut with_invite = base.clone();
        with_invite.push(invite);
        assert_eq!(
            joined,
            sorted(with_invite),
            "v{}: a join of an invitee names the invite",
            version.as_str()
        );

        let restricted = json!({
            "membership": "join",
            "join_authorised_via_users_server": ALICE,
        });
        let via = room.selected("m.room.member", Some(CAROL), CAROL, &restricted);
        let mut with_authoriser = base;
        with_authoriser.push(room.id("m.room.member", ALICE));
        assert_eq!(
            via,
            sorted(with_authoriser),
            "v{}: a restricted join names the authorising user",
            version.as_str()
        );
    }
}

/// The other membership kinds select what the spec lists for them.
#[tokio::test]
async fn auth_events_for_an_invite_a_knock_a_leave_and_a_ban() {
    for version in WITH_CREATE {
        let mut room = Room::standard(version, &create_content(version)).await;
        let create = room.id("m.room.create", "");
        let levels_id = room.id("m.room.power_levels", "");
        let rules = room.id("m.room.join_rules", "");
        let alice = room.id("m.room.member", ALICE);
        let name = version.as_str();

        let invite = room.selected("m.room.member", Some(BOB), ALICE, &member("invite"));
        assert_eq!(
            invite,
            sorted(vec![
                create.clone(),
                levels_id.clone(),
                rules.clone(),
                alice.clone()
            ]),
            "v{name}: an invite reads the join rules and the inviter"
        );

        let knock = room.selected("m.room.member", Some(BOB), BOB, &member("knock"));
        assert_eq!(
            knock,
            sorted(vec![create.clone(), levels_id.clone(), rules.clone()]),
            "v{name}: a knock reads the join rules"
        );

        let leave = room.selected("m.room.member", Some(ALICE), ALICE, &member("leave"));
        assert_eq!(
            leave,
            sorted(vec![create.clone(), levels_id.clone(), alice.clone()]),
            "v{name}: a leave reads no join rules"
        );

        let bob = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let ban = room.selected("m.room.member", Some(BOB), ALICE, &member("ban"));
        assert_eq!(
            ban,
            sorted(vec![create, levels_id, alice, bob]),
            "v{name}: a ban reads the target's membership"
        );
    }
}

/// An invite carrying a third-party token selects the third-party invite event.
#[tokio::test]
async fn auth_events_for_a_third_party_invite() {
    for version in WITH_CREATE {
        let mut room = Room::standard(version, &create_content(version)).await;
        let token = StateEventType::from("m.room.third_party_invite");
        let (id, pdu) = room.pdu(
            "m.room.third_party_invite",
            Some("tok"),
            ALICE,
            &json!({ "display_name": "Bob" }),
        );
        room.commit(&id, &pdu);
        assert!(
            room.state.contains_key(&(token, "tok".to_owned())),
            "stored"
        );
        let content = json!({
            "membership": "invite",
            "third_party_invite": { "signed": { "token": "tok", "mxid": BOB, "signatures": {} } },
        });
        let selected = room.selected("m.room.member", Some(BOB), ALICE, &content);
        assert!(
            selected.contains(&room.id("m.room.third_party_invite", "tok")),
            "v{}: the third-party invite is an auth event",
            version.as_str()
        );
    }
}

/// A message selects the create event, the power levels and the sender's membership.
#[tokio::test]
async fn auth_events_for_an_ordinary_event() {
    for version in WITH_CREATE {
        let mut room = Room::standard(version, &create_content(version)).await;
        let _join = room
            .send("m.room.member", Some(BOB), BOB, &member("join"))
            .await;
        let expected = sorted(vec![
            room.id("m.room.create", ""),
            room.id("m.room.power_levels", ""),
            room.id("m.room.member", BOB),
        ]);
        let body = json!({ "msgtype": "m.text", "body": "hi" });
        assert_eq!(
            room.selected("m.room.message", None, BOB, &body),
            expected,
            "v{}",
            version.as_str()
        );
    }
}

/// From v12 the create event is implied by the room ID, not listed.
#[tokio::test]
async fn v12_auth_events_leave_out_the_create_event() {
    let version = SupportedRoomVersion::V12;
    let mut room = Room::standard(version, &create_content(version)).await;
    let _join = room
        .send("m.room.member", Some(BOB), BOB, &member("join"))
        .await;
    let expected = sorted(vec![
        room.id("m.room.power_levels", ""),
        room.id("m.room.member", BOB),
    ]);
    let body = json!({ "msgtype": "m.text", "body": "hi" });
    assert_eq!(
        room.selected("m.room.message", None, BOB, &body),
        expected,
        "the create event is implied by the room ID"
    );
}
