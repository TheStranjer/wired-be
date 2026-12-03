//! Tests of the content checks.

use serde_json::json;

use super::*;

/// The largest integer canonical JSON holds.
const MAX: i64 = 9_007_199_254_740_991;
/// A creator of the room.
const ALICE: &str = "@alice:example.test";
/// Another user.
const BOB: &str = "@bob:example.test";

/// `content` as an object.
fn object(content: &Value) -> &Map<String, Value> {
    content.as_object().expect("an object")
}

/// The errcode of checking `content` as power levels of a room of `version` made by [`ALICE`].
fn refusal(content: &Value, version: SupportedRoomVersion) -> Option<&'static str> {
    check_power_levels(object(content), version, &[ALICE.to_owned()])
        .err()
        .map(|error| {
            assert_eq!(error.status.as_u16(), 400, "{content}");
            error.errcode
        })
}

#[test]
fn numbers_within_canonical_json_pass() {
    let content = json!({"a": MAX, "b": [-MAX, 0, {"c": 1}], "d": "1e99", "e": null, "f": true});

    assert!(check_numbers(&content).is_ok(), "{content}");
}

#[test]
fn numbers_outside_canonical_json_are_bad_json() {
    for content in [
        json!({"a": MAX + 1}),
        json!({"a": -MAX - 1}),
        json!({"a": u64::MAX}),
        json!({"a": 1.5}),
        json!({"a": [{"b": MAX + 1}]}),
        json!([MAX + 1]),
    ] {
        let error = check_numbers(&content).expect_err("refused");
        assert_eq!(error.status.as_u16(), 400, "{content}");
        assert_eq!(error.errcode, "M_BAD_JSON", "{content}");
    }
}

#[test]
fn valid_power_levels_pass() {
    let content = json!({
        "ban": 50,
        "events": {"m.room.name": -1},
        "notifications": {"room": MAX},
        "users": {BOB: 100},
        "users_default": 0,
        "org.example.other": "anything",
    });

    for version in SupportedRoomVersion::ALL {
        assert_eq!(refusal(&content, version), None, "v{}", version.as_str());
    }
}

#[test]
fn string_levels_are_accepted_before_v10_only() {
    let content = json!({"ban": "50", "users": {BOB: " 100 "}});

    assert_eq!(refusal(&content, SupportedRoomVersion::V9), None, "v9");
    assert_eq!(
        refusal(&content, SupportedRoomVersion::V10),
        Some("M_BAD_JSON"),
        "v10"
    );
}

#[test]
fn malformed_power_levels_are_bad_json() {
    for content in [
        json!({"ban": "fifty"}),
        json!({"kick": null}),
        json!({"invite": MAX + 1}),
        json!({"redact": "9007199254740992"}),
        json!({"users": []}),
        json!({"events": 1}),
        json!({"notifications": {"room": true}}),
        json!({"users": {BOB: MAX + 1}}),
        json!({"users": {"bob": 1}}),
    ] {
        for version in [SupportedRoomVersion::V9, SupportedRoomVersion::V12] {
            assert_eq!(
                refusal(&content, version),
                Some("M_BAD_JSON"),
                "{content} in v{}",
                version.as_str()
            );
        }
    }
}

#[test]
fn only_v12_keeps_creators_out_of_users() {
    let content = json!({"users": {ALICE: 100}});

    assert_eq!(refusal(&content, SupportedRoomVersion::V11), None, "v11");
    assert_eq!(
        refusal(&content, SupportedRoomVersion::V12),
        Some("M_INVALID_PARAM"),
        "v12"
    );
}
