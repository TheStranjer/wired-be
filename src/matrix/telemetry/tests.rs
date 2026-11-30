//! Tests of the pipeline's log helpers: levels, target and fixed field names.

use super::{
    capture::{Captured, capture},
    *,
};

/// The fields of an `event_persisted` line, sorted, plus the message.
const PERSISTED_FIELDS: [&str; 9] = [
    "elapsed_ms",
    "event_id",
    "event_type",
    "message",
    "origin",
    "outcome",
    "reason",
    "room_id",
    "sender",
];

/// Logs an `event_persisted` line with `outcome` and `reason`, and returns it.
fn persisted(outcome: EventOutcome, reason: Option<&str>) -> Captured {
    let lines = capture(|| {
        event_persisted(&PersistedEvent {
            room_id: "!room:example.test",
            event_id: "$event",
            event_type: "m.room.message",
            sender: "@alice:example.test",
            origin: "example.test",
            outcome,
            reason,
            elapsed_ms: 7,
        });
    });
    assert_eq!(lines.len(), 1, "one line per outcome");
    lines.into_iter().next().expect("one line")
}

#[test]
fn an_accepted_event_is_logged_at_info() {
    let line = persisted(EventOutcome::Accepted, None);
    assert_eq!(line.level, Level::INFO, "accepted is info");
    assert_eq!(line.target, TARGET, "the target");
    assert_eq!(
        line.target, "wired::matrix",
        "the target is the documented one"
    );
    assert_eq!(line.field("outcome"), Some("accepted"), "the outcome");
    assert_eq!(line.field("reason"), Some(""), "no reason, still present");
    assert_eq!(
        line.field("message"),
        Some("event_persisted"),
        "the message"
    );
}

#[test]
fn a_rejected_event_is_logged_at_warn_with_its_reason() {
    let line = persisted(EventOutcome::Rejected, Some("missing auth event $x"));
    assert_eq!(line.level, Level::WARN, "rejected is warn");
    assert_eq!(line.field("outcome"), Some("rejected"), "the outcome");
    assert_eq!(
        line.field("reason"),
        Some("missing auth event $x"),
        "the reason"
    );
}

#[test]
fn a_soft_failed_event_is_logged_at_warn_with_its_reason() {
    let line = persisted(EventOutcome::SoftFailed, Some("the sender is banned"));
    assert_eq!(line.level, Level::WARN, "soft-failed is warn");
    assert_eq!(line.field("outcome"), Some("soft_failed"), "the outcome");
    assert_eq!(
        line.field("reason"),
        Some("the sender is banned"),
        "the reason"
    );
}

#[test]
fn a_duplicate_is_logged_at_debug() {
    let line = persisted(EventOutcome::Duplicate, None);
    assert_eq!(line.level, Level::DEBUG, "a duplicate is debug");
    assert_eq!(line.field("outcome"), Some("duplicate"), "the outcome");
}

#[test]
fn every_outcome_carries_the_same_fields() {
    for outcome in [
        EventOutcome::Accepted,
        EventOutcome::Rejected,
        EventOutcome::SoftFailed,
        EventOutcome::Duplicate,
    ] {
        let line = persisted(outcome, Some("why"));
        assert_eq!(line.names(), PERSISTED_FIELDS, "fields of {outcome:?}");
        assert_eq!(line.field("room_id"), Some("!room:example.test"), "room_id");
        assert_eq!(line.field("event_id"), Some("$event"), "event_id");
        assert_eq!(
            line.field("event_type"),
            Some("m.room.message"),
            "event_type"
        );
        assert_eq!(line.field("sender"), Some("@alice:example.test"), "sender");
        assert_eq!(line.field("origin"), Some("example.test"), "origin");
        assert_eq!(line.field("elapsed_ms"), Some("7"), "elapsed_ms");
    }
}

#[test]
fn a_verdict_maps_to_its_outcome() {
    let rejected = Verdict::Rejected {
        reason: "no".to_owned(),
    };
    let soft = Verdict::SoftFailed {
        reason: "no".to_owned(),
    };
    for (verdict, outcome) in [
        (Verdict::Accepted, EventOutcome::Accepted),
        (rejected, EventOutcome::Rejected),
        (soft, EventOutcome::SoftFailed),
    ] {
        let mapped = EventOutcome::from(&verdict);
        assert_eq!(mapped, outcome, "the outcome of {verdict:?}");
        assert_eq!(mapped.as_str(), verdict.outcome(), "the logged name");
    }
}

#[test]
fn state_resolved_is_logged_at_info() {
    let lines = capture(|| state_resolved("!room:example.test", 3, 2, 11));
    let [line] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(line.level, Level::INFO, "info");
    assert_eq!(line.target, TARGET, "the target");
    assert_eq!(
        line.names(),
        ["conflicted", "elapsed_ms", "inputs", "message", "room_id"],
        "the fields"
    );
    assert_eq!(line.field("room_id"), Some("!room:example.test"), "room_id");
    assert_eq!(line.field("inputs"), Some("3"), "inputs");
    assert_eq!(line.field("conflicted"), Some("2"), "conflicted");
    assert_eq!(line.field("elapsed_ms"), Some("11"), "elapsed_ms");
    assert_eq!(line.field("message"), Some("state_resolved"), "the message");
}

#[test]
fn a_failed_resolution_is_logged_at_warn() {
    let lines = capture(|| {
        state_resolution_failed("!room:example.test", 2, 1, 5, &ResolveError::Closed);
    });
    let [line] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(line.level, Level::WARN, "warn");
    assert_eq!(line.target, TARGET, "the target");
    assert_eq!(
        line.names(),
        [
            "conflicted",
            "elapsed_ms",
            "error",
            "inputs",
            "message",
            "room_id"
        ],
        "the fields"
    );
    assert_eq!(
        line.field("message"),
        Some("state_resolution_failed"),
        "the message"
    );
    assert_eq!(
        line.field("error"),
        Some(ResolveError::Closed.to_string().as_str()),
        "error"
    );
}

#[test]
fn missing_prev_state_is_logged_with_the_missing_ids() {
    let missing = vec!["$a".to_owned(), "$b".to_owned()];
    let lines = capture(|| missing_prev_state("!room:example.test", "$event", &missing));
    let [line] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(line.level, Level::INFO, "info");
    assert_eq!(line.target, TARGET, "the target");
    assert_eq!(
        line.names(),
        ["event_id", "message", "missing", "room_id"],
        "the fields"
    );
    assert_eq!(line.field("event_id"), Some("$event"), "event_id");
    assert_eq!(line.field("missing"), Some("$a,$b"), "the missing prevs");
    assert_eq!(
        line.field("message"),
        Some("missing_prev_state"),
        "the message"
    );
}

#[test]
fn a_failed_wakeup_is_logged_at_warn() {
    let error = AppError::Internal("the database is away".to_owned());
    let lines = capture(|| wakeup_failed("!room:example.test", "$event", &error));
    let [line] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(line.level, Level::WARN, "warn");
    assert_eq!(line.target, TARGET, "the target");
    assert_eq!(
        line.names(),
        ["error", "event_id", "message", "room_id"],
        "the fields"
    );
    assert_eq!(line.field("message"), Some("wakeup_failed"), "the message");
}

#[test]
fn no_helper_has_a_place_for_content_tokens_or_keys() {
    // The helpers take identifiers, counts and reasons; content has no
    // field to go in, so the set of names is the whole of what can be logged.
    let lines = capture(|| {
        event_persisted(&PersistedEvent {
            room_id: "!room:example.test",
            event_id: "$event",
            event_type: "m.room.message",
            sender: "@alice:example.test",
            origin: "example.test",
            outcome: EventOutcome::Accepted,
            reason: None,
            elapsed_ms: 1,
        });
        state_resolved("!room:example.test", 1, 0, 1);
        missing_prev_state("!room:example.test", "$event", &[]);
    });
    assert_eq!(lines.len(), 3, "three lines");
    for line in &lines {
        for name in line.names() {
            assert!(
                !matches!(name, "content" | "body" | "token" | "access_token" | "key"),
                "{name} is a field that could carry a secret"
            );
        }
    }
}

#[test]
fn only_the_target_filter_finds_the_lines() {
    let all = capture(|| {
        state_resolved("!room:example.test", 1, 0, 1);
        tracing::info!(target: "somewhere::else", "not ours");
    });
    assert_eq!(all.len(), 2, "both lines are recorded");
    let ours = all.iter().filter(|logged| logged.target == TARGET).count();
    assert_eq!(ours, 1, "one line has the pipeline's target");
}

#[test]
fn the_origin_is_the_server_of_the_sender() {
    assert_eq!(
        origin_of("@alice:example.test"),
        "example.test",
        "a user id"
    );
    assert_eq!(
        origin_of("@alice:example.test:8448"),
        "example.test:8448",
        "a port"
    );
    assert_eq!(origin_of("alice"), "", "not a user id");
}

#[test]
fn the_elapsed_time_counts_whole_milliseconds() {
    let started = Instant::now();
    let first = elapsed_ms(started);
    let second = elapsed_ms(started);
    assert!(second >= first, "time moves forward");
    assert!(second < 60_000, "a fresh instant is far from a minute");
}
