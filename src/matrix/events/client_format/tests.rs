//! Tests of the client, sync and stripped-state event forms.

use super::*;

/// The injected clock.
const NOW: i64 = 1_000_500;
/// The room of every test event.
const ROOM: &str = "!room:example.org";

/// `value` as a canonical object.
fn object(value: &Value) -> CanonicalJsonObject {
    signing::to_canonical_object(value).expect("an object")
}

/// A signed message PDU with every federation-only field.
fn message() -> CanonicalJsonObject {
    object(&json!({
        "type": "m.room.message",
        "room_id": ROOM,
        "sender": "@alice:example.org",
        "origin": "example.org",
        "origin_server_ts": 1_000_000,
        "content": { "msgtype": "m.text", "body": "hello" },
        "prev_events": ["$prev"],
        "auth_events": ["$auth"],
        "depth": 4,
        "hashes": { "sha256": "abc" },
        "signatures": { "example.org": { "ed25519:1": "c2ln" } },
        "unsigned": { "age": 1, "stray": true },
    }))
}

/// A topic state event PDU.
fn topic(text: &str) -> CanonicalJsonObject {
    object(&json!({
        "type": "m.room.topic",
        "state_key": "",
        "room_id": ROOM,
        "sender": "@alice:example.org",
        "origin_server_ts": 1_000_100,
        "content": { "topic": text },
        "prev_events": ["$prev"],
        "auth_events": ["$auth"],
        "depth": 5,
    }))
}

/// A redaction PDU of `target`; the target sits in `redacts` and in the content.
fn redaction() -> CanonicalJsonObject {
    object(&json!({
        "type": "m.room.redaction",
        "room_id": ROOM,
        "sender": "@mod:example.org",
        "origin_server_ts": 1_000_400,
        "redacts": "$msg",
        "content": { "redacts": "$msg", "reason": "spam" },
        "prev_events": ["$prev"],
        "auth_events": ["$auth"],
        "depth": 6,
    }))
}

/// A plain context for `version`: no device, no transaction, no neighbours.
const fn ctx(event_id: &str, version: SupportedRoomVersion) -> SerializeContext<'_> {
    SerializeContext {
        event_id,
        room_id: ROOM,
        room_version: version,
        now_ms: NOW,
        requesting_device: None,
        transaction: None,
        previous_state: None,
        membership: None,
        redaction: None,
        bundled_aggregations: None,
    }
}

#[test]
fn message_has_the_client_fields_and_age() {
    let event = to_client_event(&message(), ctx("$msg", SupportedRoomVersion::V11));
    assert_eq!(
        event,
        json!({
            "event_id": "$msg",
            "type": "m.room.message",
            "room_id": ROOM,
            "sender": "@alice:example.org",
            "origin_server_ts": 1_000_000,
            "content": { "msgtype": "m.text", "body": "hello" },
            "unsigned": { "age": 500 },
        }),
        "a message is the client fields, with no state_key and a computed age"
    );
}

#[test]
fn federation_fields_are_dropped() {
    let event = to_client_event(&message(), ctx("$msg", SupportedRoomVersion::V11));
    for dropped in [
        "auth_events",
        "prev_events",
        "hashes",
        "signatures",
        "depth",
        "origin",
    ] {
        assert!(
            event.get(dropped).is_none(),
            "{dropped} must not reach clients"
        );
    }
}

#[test]
fn age_is_never_negative() {
    let mut early = ctx("$msg", SupportedRoomVersion::V11);
    early.now_ms = 10;
    let event = to_client_event(&message(), early);
    assert_eq!(
        event["unsigned"]["age"],
        json!(0),
        "a future event has age 0"
    );
}

#[test]
fn room_id_comes_from_the_context() {
    let mut pdu = message();
    let _removed = pdu.remove("room_id");
    let event = to_client_event(&pdu, ctx("$msg", SupportedRoomVersion::V12));
    assert_eq!(
        event["room_id"],
        json!(ROOM),
        "a PDU without room_id gets the room's"
    );
}

#[test]
fn state_event_carries_state_key_and_prev_content() {
    let old = topic("old");
    let mut with_previous = ctx("$new", SupportedRoomVersion::V11);
    with_previous.previous_state = Some(EventRef {
        event_id: "$old",
        pdu: &old,
    });
    let event = to_client_event(&topic("new"), with_previous);
    assert_eq!(event["state_key"], json!(""), "the empty state key is kept");
    assert_eq!(event["content"], json!({ "topic": "new" }), "new content");
    assert_eq!(
        event["unsigned"]["prev_content"],
        json!({ "topic": "old" }),
        "prev_content is the replaced event's content"
    );
    assert_eq!(
        event["unsigned"]["replaces_state"],
        json!("$old"),
        "replaces_state is the replaced event's id"
    );
}

#[test]
fn state_event_without_previous_has_neither_field() {
    let event = to_client_event(&topic("new"), ctx("$new", SupportedRoomVersion::V11));
    assert!(
        event["unsigned"].get("prev_content").is_none(),
        "no prev_content"
    );
    assert!(
        event["unsigned"].get("replaces_state").is_none(),
        "no replaces_state"
    );
}

#[test]
fn non_state_event_ignores_previous_state() {
    let old = topic("old");
    let mut with_previous = ctx("$msg", SupportedRoomVersion::V11);
    with_previous.previous_state = Some(EventRef {
        event_id: "$old",
        pdu: &old,
    });
    let event = to_client_event(&message(), with_previous);
    assert!(
        event["unsigned"].get("prev_content").is_none(),
        "not a state event"
    );
    assert!(
        event.get("state_key").is_none(),
        "no state_key on a message"
    );
}

#[test]
fn redacted_message_loses_its_content_and_names_the_redaction() {
    let redacting = redaction();
    let mut redacted = ctx("$msg", SupportedRoomVersion::V11);
    redacted.redaction = Some(EventRef {
        event_id: "$redact",
        pdu: &redacting,
    });
    let event = to_client_event(&message(), redacted);
    assert_eq!(event["content"], json!({}), "a message keeps no content");
    let because = &event["unsigned"]["redacted_because"];
    assert_eq!(because["event_id"], json!("$redact"), "the redaction's id");
    assert_eq!(
        because["type"],
        json!("m.room.redaction"),
        "the redaction's type"
    );
    assert_eq!(because["room_id"], json!(ROOM), "the redaction's room");
    assert_eq!(
        because["content"]["reason"],
        json!("spam"),
        "the redaction is not redacted"
    );
    assert_eq!(
        because["unsigned"]["age"],
        json!(100),
        "the redaction has its own age"
    );
    assert!(
        because["unsigned"].get("redacted_because").is_none(),
        "the redaction carries no redaction"
    );
}

#[test]
fn redacted_state_event_has_redacted_prev_content_and_keeps_replaces_state() {
    let old = topic("old");
    let redacting = redaction();
    let mut redacted = ctx("$new", SupportedRoomVersion::V11);
    redacted.previous_state = Some(EventRef {
        event_id: "$old",
        pdu: &old,
    });
    redacted.redaction = Some(EventRef {
        event_id: "$redact",
        pdu: &redacting,
    });
    let event = to_client_event(&topic("new"), redacted);
    assert_eq!(
        event["unsigned"]["prev_content"],
        json!({}),
        "the replaced content is redacted too, so nothing leaks"
    );
    assert_eq!(
        event["unsigned"]["replaces_state"],
        json!("$old"),
        "replaces_state survives the redaction"
    );
    assert_eq!(
        event["state_key"],
        json!(""),
        "the state key survives redaction"
    );
}

#[test]
fn previous_sender_is_the_replaced_events_sender() {
    let old = object(&json!({
        "type": "m.room.topic",
        "state_key": "",
        "room_id": ROOM,
        "sender": "@bob:example.org",
        "origin_server_ts": 1_000_050,
        "content": { "topic": "old" },
    }));
    let mut with_previous = ctx("$new", SupportedRoomVersion::V11);
    with_previous.previous_state = Some(EventRef {
        event_id: "$old",
        pdu: &old,
    });
    let event = to_client_event(&topic("new"), with_previous);
    assert_eq!(
        event["unsigned"]["prev_sender"],
        json!("@bob:example.org"),
        "prev_sender is the replaced event's sender"
    );
}

#[test]
fn membership_is_shown_when_known_and_on_redacted_events_too() {
    let mut known = ctx("$msg", SupportedRoomVersion::V11);
    known.membership = Some("join");
    let shown = to_client_event(&message(), known);
    assert_eq!(shown["unsigned"]["membership"], json!("join"), "membership");

    let unknown = to_client_event(&message(), ctx("$msg", SupportedRoomVersion::V11));
    assert!(
        unknown["unsigned"].get("membership").is_none(),
        "no membership without one"
    );

    let redacting = redaction();
    let mut redacted = ctx("$msg", SupportedRoomVersion::V11);
    redacted.membership = Some("leave");
    redacted.redaction = Some(EventRef {
        event_id: "$redact",
        pdu: &redacting,
    });
    let hidden = to_client_event(&message(), redacted);
    assert_eq!(
        hidden["unsigned"]["membership"],
        json!("leave"),
        "a redacted event keeps its membership"
    );
    assert!(
        hidden["unsigned"]["redacted_because"]["unsigned"]
            .get("membership")
            .is_none(),
        "the nested redaction carries none"
    );
}

/// `pdu` serialized as redacted by `redaction()` in `version`.
fn redacted_in(pdu: &CanonicalJsonObject, version: SupportedRoomVersion) -> Value {
    let redacting = redaction();
    let mut redacted = ctx("$target", version);
    redacted.redaction = Some(EventRef {
        event_id: "$redact",
        pdu: &redacting,
    });
    to_client_event(pdu, redacted)
}

#[test]
fn create_event_redaction_differs_between_v10_and_v11() {
    let create = object(&json!({
        "type": "m.room.create",
        "state_key": "",
        "room_id": ROOM,
        "sender": "@alice:example.org",
        "origin_server_ts": 1_000_000,
        "content": { "creator": "@alice:example.org", "room_version": "10", "extra": 1 },
    }));
    assert_eq!(
        redacted_in(&create, SupportedRoomVersion::V10)["content"],
        json!({ "creator": "@alice:example.org" }),
        "v10 keeps only creator"
    );
    assert_eq!(
        redacted_in(&create, SupportedRoomVersion::V11)["content"],
        json!({ "creator": "@alice:example.org", "room_version": "10", "extra": 1 }),
        "v11 keeps every key of the create content"
    );
}

/// The `transaction_id` of `message()` for a request by `device`.
fn transaction_for(device: Option<&str>) -> Option<Value> {
    let mut sent = ctx("$msg", SupportedRoomVersion::V11);
    sent.requesting_device = device;
    sent.transaction = Some(StoredTransaction {
        device_id: "DEVICE",
        txn_id: "txn1",
    });
    to_client_event(&message(), sent)["unsigned"]
        .get("transaction_id")
        .cloned()
}

#[test]
fn transaction_id_is_shown_to_the_sending_device_only() {
    assert_eq!(
        transaction_for(Some("DEVICE")),
        Some(json!("txn1")),
        "the sending device sees it"
    );
    assert_eq!(
        transaction_for(Some("OTHER")),
        None,
        "another device does not"
    );
    assert_eq!(transaction_for(None), None, "an unnamed requester does not");
}

#[test]
fn no_stored_transaction_means_no_transaction_id() {
    let mut named = ctx("$msg", SupportedRoomVersion::V11);
    named.requesting_device = Some("DEVICE");
    let event = to_client_event(&message(), named);
    assert!(
        event["unsigned"].get("transaction_id").is_none(),
        "nothing stored"
    );
}

#[test]
fn sync_event_is_the_client_event_without_room_id() {
    let mut sent = ctx("$msg", SupportedRoomVersion::V11);
    sent.requesting_device = Some("DEVICE");
    sent.transaction = Some(StoredTransaction {
        device_id: "DEVICE",
        txn_id: "txn1",
    });
    let mut expected = to_client_event(&message(), sent);
    let removed = expected
        .as_object_mut()
        .and_then(|map| map.remove("room_id"));
    assert_eq!(removed, Some(json!(ROOM)), "the client form has a room_id");
    assert_eq!(
        to_sync_event(&message(), sent),
        expected,
        "the sync form is the same minus room_id"
    );
}

#[test]
fn stripped_state_has_four_fields() {
    let stripped = to_stripped_state(&topic("hi"));
    assert_eq!(
        stripped,
        json!({
            "type": "m.room.topic",
            "state_key": "",
            "sender": "@alice:example.org",
            "content": { "topic": "hi" },
        }),
        "type, state_key, sender and content only"
    );
}

#[test]
fn stripped_state_keeps_a_member_state_key() {
    let member = object(&json!({
        "type": "m.room.member",
        "state_key": "@bob:example.org",
        "sender": "@alice:example.org",
        "content": { "membership": "invite" },
        "depth": 9,
    }));
    let stripped = to_stripped_state(&member);
    assert_eq!(
        stripped["state_key"],
        json!("@bob:example.org"),
        "the target user"
    );
    assert!(stripped.get("depth").is_none(), "no federation fields");
}

#[test]
fn bundled_aggregations_land_in_unsigned() {
    let bundle = json!({"m.reference": {"chunk": [{"event_id": "$ref"}]}});
    let mut bundled = ctx("$msg", SupportedRoomVersion::V11);
    bundled.bundled_aggregations = Some(&bundle);

    let client = to_client_event(&message(), bundled);
    let sync = to_sync_event(&message(), bundled);

    assert_eq!(client["unsigned"]["m.relations"], bundle, "client form");
    assert_eq!(sync["unsigned"]["m.relations"], bundle, "sync form");
}

#[test]
fn no_bundle_means_no_m_relations() {
    let event = to_client_event(&message(), ctx("$msg", SupportedRoomVersion::V11));
    assert!(
        event["unsigned"].get("m.relations").is_none(),
        "nothing to bundle"
    );
}

#[test]
fn a_redacted_event_shows_no_bundle() {
    let bundle = json!({"m.reference": {"chunk": [{"event_id": "$ref"}]}});
    let redacting = redaction();
    let mut redacted = ctx("$msg", SupportedRoomVersion::V11);
    redacted.bundled_aggregations = Some(&bundle);
    redacted.redaction = Some(EventRef {
        event_id: "$redact",
        pdu: &redacting,
    });

    let event = to_client_event(&message(), redacted);

    assert!(
        event["unsigned"].get("m.relations").is_none(),
        "a redacted event bundles nothing"
    );
}
