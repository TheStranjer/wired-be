//! Tests of the filter types: matching, limits, `event_fields` and `parse`.

use axum::http::StatusCode;
use serde_json::json;

use super::*;
use crate::test_fixtures::local_user;

/// An event of type `kind` sent by `sender` to `room`.
fn event(kind: &str, sender: &str, room: &str) -> Value {
    json!({
        "type": kind,
        "sender": sender,
        "room_id": room,
        "content": {"body": "hi"},
    })
}

/// The filter `value` spells, which must be valid.
fn event_filter(value: &Value) -> EventFilter {
    serde_json::from_value(value.clone()).expect("a valid event filter")
}

/// Asserts `result` is an error with `status` and `errcode`.
fn assert_error(result: &Result<Filter, MatrixError>, status: StatusCode, errcode: &str) {
    let err = result.as_ref().expect_err("the filter is refused");
    assert_eq!(err.status(), status, "status of {err}");
    assert_eq!(err.errcode(), errcode, "errcode of {err}");
}

/// A filter without rules lets every event through.
#[test]
fn an_empty_filter_matches_everything() {
    let filter = EventFilter::default();

    assert!(
        filter.matches(&event("m.room.message", "@a:x", "!r:x")),
        "event"
    );
    assert!(filter.matches(&json!({})), "an empty event");
}

/// `types` lists the allowed types and `not_types` the refused ones.
#[test]
fn types_and_not_types_select_by_type() {
    let filter = event_filter(&json!({
        "types": ["m.room.message", "m.room.member"],
        "not_types": ["m.room.member"],
    }));

    assert!(
        filter.matches(&event("m.room.message", "@a:x", "!r:x")),
        "listed"
    );
    assert!(
        !filter.matches(&event("m.room.member", "@a:x", "!r:x")),
        "not_types wins"
    );
    assert!(
        !filter.matches(&event("m.room.topic", "@a:x", "!r:x")),
        "unlisted"
    );
}

/// A `*` in a type matches any run of characters, at either end or inside.
#[test]
fn types_take_wildcards() {
    let filter = event_filter(&json!({"types": ["m.room.*", "*.reaction", "m.*.key.*"]}));

    assert!(
        filter.matches(&event("m.room.message", "@a:x", "!r:x")),
        "suffix wildcard"
    );
    assert!(
        filter.matches(&event("m.room.", "@a:x", "!r:x")),
        "an empty run"
    );
    assert!(
        filter.matches(&event("m.reaction", "@a:x", "!r:x")),
        "prefix wildcard"
    );
    assert!(
        filter.matches(&event("m.room.key.verification", "@a:x", "!r:x")),
        "inner wildcard"
    );
    assert!(
        !filter.matches(&event("m.call.invite", "@a:x", "!r:x")),
        "no pattern fits"
    );
    assert!(
        !filter.matches(&event("xm.room.message", "@a:x", "!r:x")),
        "anchored at the start"
    );
}

/// `not_types` takes wildcards too.
#[test]
fn not_types_take_wildcards() {
    let filter = event_filter(&json!({"not_types": ["m.room.*"]}));

    assert!(
        !filter.matches(&event("m.room.message", "@a:x", "!r:x")),
        "refused"
    );
    assert!(
        filter.matches(&event("m.call.invite", "@a:x", "!r:x")),
        "kept"
    );
}

/// The wildcard matcher over the corner cases.
#[test]
fn the_glob_matches_whole_strings() {
    assert!(glob::matches("abc", "abc"), "equal");
    assert!(!glob::matches("abc", "abcd"), "no star: exact");
    assert!(glob::matches("*", ""), "a lone star matches nothing");
    assert!(
        glob::matches("*", "anything"),
        "a lone star matches anything"
    );
    assert!(glob::matches("a*c", "ac"), "empty run");
    assert!(!glob::matches("a*a", "a"), "head and tail do not overlap");
    assert!(glob::matches("a*b*c", "axxbyyc"), "two stars");
    assert!(!glob::matches("a*b*c", "axxcyyb"), "in order");
    assert!(glob::matches("a**c", "abc"), "adjacent stars");
}

/// `senders` and `not_senders` select by sender, exactly.
#[test]
fn senders_and_not_senders_select_by_sender() {
    let allow = event_filter(&json!({"senders": ["@a:x"]}));
    let deny = event_filter(&json!({"not_senders": ["@b:x"]}));

    assert!(allow.matches(&event("t", "@a:x", "!r:x")), "listed sender");
    assert!(
        !allow.matches(&event("t", "@c:x", "!r:x")),
        "unlisted sender"
    );
    assert!(
        !allow.matches(&event("t", "@a:xy", "!r:x")),
        "no wildcards in senders"
    );
    assert!(!deny.matches(&event("t", "@b:x", "!r:x")), "refused sender");
    assert!(deny.matches(&event("t", "@a:x", "!r:x")), "other sender");
}

/// An event with no `sender` is judged by the `user_id` in its content.
#[test]
fn a_presence_event_is_judged_by_its_content_user() {
    let filter = event_filter(&json!({"senders": ["@a:x"]}));

    assert!(
        filter.matches(&json!({"type": "m.presence", "content": {"user_id": "@a:x"}})),
        "the content user"
    );
    assert!(
        !filter.matches(&json!({"type": "m.presence"})),
        "no sender at all"
    );
}

/// `rooms` and `not_rooms` select by room.
#[test]
fn rooms_and_not_rooms_select_by_room() {
    let filter = event_filter(&json!({"rooms": ["!a:x", "!b:x"], "not_rooms": ["!b:x"]}));

    assert!(filter.matches(&event("t", "@a:x", "!a:x")), "listed room");
    assert!(
        !filter.matches(&event("t", "@a:x", "!b:x")),
        "not_rooms wins"
    );
    assert!(
        !filter.matches(&event("t", "@a:x", "!c:x")),
        "unlisted room"
    );
    assert!(!filter.matches(&json!({"type": "t"})), "no room at all");
}

/// `contains_url` keeps the events with, or without, a string `url`.
#[test]
fn contains_url_selects_on_the_content_url() {
    let with = event_filter(&json!({"contains_url": true}));
    let without = event_filter(&json!({"contains_url": false}));
    let image = json!({"type": "m.room.message", "content": {"url": "mxc://x/y"}});
    let text = event("m.room.message", "@a:x", "!r:x");
    let odd = json!({"type": "m.room.message", "content": {"url": 5}});

    assert!(with.matches(&image), "true keeps a url");
    assert!(!with.matches(&text), "true refuses no url");
    assert!(!with.matches(&odd), "a non-string url is no url");
    assert!(!without.matches(&image), "false refuses a url");
    assert!(without.matches(&text), "false keeps no url");
    assert!(without.matches(&odd), "a non-string url is no url");
}

/// Every rule must pass for an event to match.
#[test]
fn every_rule_must_pass() {
    let filter = event_filter(&json!({
        "types": ["m.room.*"],
        "senders": ["@a:x"],
        "rooms": ["!r:x"],
    }));

    assert!(
        filter.matches(&event("m.room.message", "@a:x", "!r:x")),
        "all pass"
    );
    assert!(
        !filter.matches(&event("m.call.invite", "@a:x", "!r:x")),
        "type fails"
    );
    assert!(
        !filter.matches(&event("m.room.message", "@b:x", "!r:x")),
        "sender fails"
    );
    assert!(
        !filter.matches(&event("m.room.message", "@a:x", "!s:x")),
        "room fails"
    );
}

/// `filter_events` keeps the matching events in order.
#[test]
fn filter_events_keeps_the_matching_ones_in_order() {
    let filter = event_filter(&json!({"types": ["a", "c"]}));
    let events = vec![
        event("a", "@a:x", "!r:x"),
        event("b", "@a:x", "!r:x"),
        event("c", "@a:x", "!r:x"),
    ];

    let kept = filter.filter_events(events);

    let kinds: Vec<&str> = kept.iter().map(|e| str_field(e, "type")).collect();
    assert_eq!(kinds, ["a", "c"], "the matching types, in order");
}

/// The limit is 10 unless given, and is clamped to 100.
#[test]
fn the_limit_defaults_and_clamps() {
    let limit = |value: Value| event_filter(&value).limit();

    assert_eq!(limit(json!({})), 10, "default");
    assert_eq!(limit(json!({"limit": 25})), 25, "given");
    assert_eq!(limit(json!({"limit": 100})), 100, "at the cap");
    assert_eq!(limit(json!({"limit": 101})), 100, "over the cap");
    assert_eq!(limit(json!({"limit": 1_000_000})), 100, "far over the cap");
    assert_eq!(limit(json!({"limit": 0})), 0, "zero is allowed");
    assert_eq!(limit(json!({"limit": -3})), 0, "negative is zero");
}

/// The lazy-loading flags default to off and are read when given.
#[test]
fn lazy_loading_flags_are_read() {
    let off = EventFilter::default();
    let on = event_filter(&json!({"lazy_load_members": true, "include_redundant_members": true}));

    assert!(!off.lazy_load_members, "lazy loading off by default");
    assert!(
        !off.include_redundant_members,
        "redundant members off by default"
    );
    assert!(on.lazy_load_members, "lazy loading on");
    assert!(on.include_redundant_members, "redundant members on");
}

/// `unread_thread_notifications` defaults to off and is read when given.
#[test]
fn unread_thread_notifications_is_read() {
    let off = EventFilter::default();
    let on = event_filter(&json!({"unread_thread_notifications": true}));

    assert!(!off.unread_thread_notifications.is_on(), "off by default");
    assert!(on.unread_thread_notifications.is_on(), "on when asked");
}

/// A whole filter reads into its parts; absent parts are defaults.
#[test]
fn a_whole_filter_reads_into_its_parts() {
    let filter = Filter::from_value(&json!({
        "event_fields": ["type", "content.body"],
        "event_format": "federation",
        "presence": {"not_types": ["*"]},
        "account_data": {"types": ["m.push_rules"]},
        "room": {
            "rooms": ["!a:x"],
            "not_rooms": ["!b:x"],
            "include_leave": true,
            "timeline": {"limit": 30, "lazy_load_members": true},
            "state": {"types": ["m.room.member"]},
            "ephemeral": {"types": ["m.typing"]},
            "account_data": {"types": ["m.tag"]},
        },
        "an_unknown_field": 1,
    }))
    .expect("valid");

    assert_eq!(filter.event_format, EventFormat::Federation, "format");
    assert_eq!(
        filter.event_fields.as_deref().map(<[String]>::len),
        Some(2),
        "fields"
    );
    assert_eq!(filter.presence.not_types, ["*"], "presence");
    assert_eq!(
        filter.account_data.types,
        Some(vec!["m.push_rules".to_owned()]),
        "account data"
    );
    assert!(filter.room.include_leave, "include_leave");
    assert!(filter.room.matches_room("!a:x"), "listed room");
    assert!(!filter.room.matches_room("!b:x"), "excluded room");
    assert!(!filter.room.matches_room("!c:x"), "unlisted room");
    assert_eq!(filter.room.timeline.limit(), 30, "timeline limit");
    assert!(
        filter.room.timeline.lazy_load_members,
        "timeline lazy loading"
    );
    assert_eq!(
        filter.room.state.types,
        Some(vec!["m.room.member".to_owned()]),
        "state"
    );
    assert_eq!(
        filter.room.ephemeral.types,
        Some(vec!["m.typing".to_owned()]),
        "ephemeral"
    );
    assert_eq!(
        filter.room.account_data.types,
        Some(vec!["m.tag".to_owned()]),
        "room account data"
    );
    assert_eq!(
        Filter::from_value(&json!({})).expect("valid"),
        Filter::default(),
        "empty"
    );
    assert_eq!(
        EventFormat::default(),
        EventFormat::Client,
        "client format by default"
    );
    assert!(
        !Filter::default().room.include_leave,
        "leave excluded by default"
    );
    assert!(
        Filter::default().room.matches_room("!any:x"),
        "every room by default"
    );
}

/// A filter of the wrong shape is `M_BAD_JSON`.
#[test]
fn a_malformed_filter_is_m_bad_json() {
    for bad in [
        json!([]),
        json!("text"),
        json!({"room": {"timeline": {"limit": "ten"}}}),
        json!({"room": {"timeline": {"types": "m.room.message"}}}),
        json!({"event_format": "other"}),
        json!({"event_fields": "type"}),
        json!({"room": {"include_leave": "yes"}}),
    ] {
        assert_error(
            &Filter::from_value(&bad),
            StatusCode::BAD_REQUEST,
            "M_BAD_JSON",
        );
    }
}

/// `event_fields` keeps the listed paths.
#[test]
fn event_fields_project_the_listed_paths() {
    let filter = Filter {
        event_fields: Some(vec!["type".to_owned(), "content.body".to_owned()]),
        ..Filter::default()
    };
    let source = json!({
        "type": "m.room.message",
        "event_id": "$e",
        "content": {"body": "hi", "msgtype": "m.text"},
    });

    assert_eq!(
        filter.project_event(source),
        json!({"type": "m.room.message", "content": {"body": "hi"}}),
        "only the listed paths"
    );
}

/// Naming an object keeps all of it; missing and blocked paths add nothing.
#[test]
fn event_fields_keep_parents_whole_and_skip_missing_paths() {
    let source = json!({"type": "t", "content": {"body": "hi", "n": {"a": 1}}, "state_key": "k"});
    let project = |paths: &[&str]| {
        let filter = Filter {
            event_fields: Some(paths.iter().map(|path| (*path).to_owned()).collect()),
            ..Filter::default()
        };
        filter.project_event(source.clone())
    };

    assert_eq!(
        project(&["content"]),
        json!({"content": source["content"]}),
        "a parent"
    );
    assert_eq!(
        project(&["content.n.a"]),
        json!({"content": {"n": {"a": 1}}}),
        "a deep path"
    );
    assert_eq!(
        project(&["nope", "content.nope"]),
        json!({}),
        "missing paths"
    );
    assert_eq!(project(&["type.deeper"]), json!({}), "through a non-object");
    assert_eq!(
        project(&["", ".type", "type."]),
        json!({}),
        "empty keys are skipped"
    );
    assert_eq!(
        project(&["content.n", "content.body"]),
        json!({"content": {"n": {"a": 1}, "body": "hi"}}),
        "paths merge"
    );
}

/// Without fields, or with an empty list, the event is untouched.
#[test]
fn no_event_fields_leave_the_event_alone() {
    let source = json!({"type": "t", "content": {}});
    let empty = Filter {
        event_fields: Some(Vec::new()),
        ..Filter::default()
    };

    assert_eq!(
        Filter::default().project_event(source.clone()),
        source,
        "absent"
    );
    assert_eq!(empty.project_event(source.clone()), source, "empty list");
}

/// A dot or a backslash in a key is escaped with a backslash.
#[test]
fn event_field_paths_unescape_dots_and_backslashes() {
    assert_eq!(fields::split_path("a.b"), ["a", "b"], "plain");
    assert_eq!(fields::split_path(r"a\.b"), ["a.b"], "escaped dot");
    assert_eq!(
        fields::split_path(r"a\\.b"),
        [r"a\", "b"],
        "escaped backslash, then a dot"
    );
    assert_eq!(
        fields::split_path(r"a\x.b"),
        [r"a\x", "b"],
        "other escapes stay"
    );
    assert_eq!(fields::split_path(r"a\"), [r"a\"], "a trailing backslash");

    let filter = Filter {
        event_fields: Some(vec![r"content.m\.relates_to".to_owned()]),
        ..Filter::default()
    };
    let source = json!({"content": {"m.relates_to": {"rel_type": "m.thread"}, "body": "x"}});
    assert_eq!(
        filter.project_event(source),
        json!({"content": {"m.relates_to": {"rel_type": "m.thread"}}}),
        "a key holding a dot"
    );
}

/// Inline JSON is read without the database.
#[tokio::test]
async fn parse_reads_inline_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "matrix_filter_inline").await;

    let filter = Filter::parse(
        db.pool(),
        user.id,
        r#"{"room": {"timeline": {"limit": 3}}}"#,
    )
    .await
    .expect("inline filter");
    let broken = Filter::parse(db.pool(), user.id, "{not json").await;
    let wrong = Filter::parse(
        db.pool(),
        user.id,
        r#"{"room": {"timeline": {"limit": "x"}}}"#,
    )
    .await;

    assert_eq!(filter.room.timeline.limit(), 3, "the inline limit");
    assert_error(&broken, StatusCode::BAD_REQUEST, "M_NOT_JSON");
    assert_error(&wrong, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// An id names one of the caller's own uploads, and nothing else.
#[tokio::test]
async fn parse_reads_a_stored_filter_by_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let owner = local_user(db.pool(), "matrix_filter_stored").await;
    let other = local_user(db.pool(), "matrix_filter_stranger").await;
    let id = matrix_filter::insert(
        db.pool(),
        owner.id,
        &json!({"room": {"timeline": {"limit": 7}}}),
    )
    .await
    .expect("insert");

    let found = Filter::parse(db.pool(), owner.id, &id.to_string())
        .await
        .expect("the stored filter");
    let foreign = Filter::parse(db.pool(), other.id, &id.to_string()).await;
    let unknown = Filter::parse(db.pool(), owner.id, &id.saturating_add(1000).to_string()).await;
    let garbled = Filter::parse(db.pool(), owner.id, "abc").await;

    assert_eq!(found.room.timeline.limit(), 7, "the stored limit");
    assert_error(&foreign, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&garbled, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}
