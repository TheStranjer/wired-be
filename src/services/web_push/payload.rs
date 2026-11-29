//! The delivered document: whether an alert wakes a subscription
//! ([`alert_enabled`]), the title [`title_for`] words in the recipient's
//! locale, and the Mastodon-shaped JSON [`payload_json`] stitches from a
//! [`PushPayload`].
//!
//! Titles are whole catalog sentences (`push.title.*` in `en.json`) with the
//! actor's display name as `{name}`, so languages that put the verb last read
//! naturally. The payload's `preferred_locale` is the code of the locale the
//! title is worded in.

use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    i18n::{self, Locale},
    models::notification,
};

/// The catalog key of the title for a notification type not in [`TITLE_KEYS`].
const DEFAULT_TITLE_KEY: &str = "push.title.default";

/// The catalog key of each notification type's title (Mastodon's push
/// wording; Pleroma's `format_body` clauses in spirit).
///
/// [`DEFAULT_TITLE_KEY`] covers a type not listed.
const TITLE_KEYS: &[(&str, &str)] = &[
    (notification::TYPE_FOLLOW, "push.title.follow"),
    (
        notification::TYPE_FOLLOW_REQUEST,
        "push.title.follow_request",
    ),
    (notification::TYPE_FAVOURITE, "push.title.favourite"),
    (notification::TYPE_REBLOG, "push.title.reblog"),
    (notification::TYPE_MENTION, "push.title.mention"),
    (
        notification::TYPE_EMOJI_REACTION,
        "push.title.emoji_reaction",
    ),
    ("status", "push.title.status"),
    ("update", "push.title.update"),
    (notification::TYPE_QUOTE, "push.title.quote"),
    (notification::TYPE_QUOTED_UPDATE, "push.title.quoted_update"),
    ("poll", "push.title.poll"),
    ("pleroma:chat_mention", "push.title.pleroma_chat_mention"),
    ("admin.sign_up", "push.title.admin_sign_up"),
    ("admin.report", "push.title.admin_report"),
];

/// Whether `notification_type` wakes this subscription.
///
/// The stored `alerts[type]` boolean decides, defaulting to on for a type
/// the object does not name (Pleroma's `Subscription.enabled?` treats an
/// absent flag as enabled, and the API's rows carry every known type
/// anyway).
#[must_use]
pub fn alert_enabled(alerts: &Value, notification_type: &str) -> bool {
    alerts
        .get(notification_type)
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// The title for `notification_type`, worded in `locale` around `actor_display_name`.
///
/// A type the title table does not name gets the `default` sentence.
#[must_use]
pub fn title_for(locale: Locale, notification_type: &str, actor_display_name: &str) -> String {
    let key = TITLE_KEYS
        .iter()
        .find(|(kind, _key)| *kind == notification_type)
        .map_or(DEFAULT_TITLE_KEY, |(_kind, key)| *key);
    i18n::t(locale, key, &[("name", actor_display_name)])
}

/// Everything [`payload_json`] stitches into the delivered document, read
/// from the database by the [`push.deliver` job](crate::jobs::web_push).
#[derive(Clone, Debug)]
pub struct PushPayload<'a> {
    /// The notification row's id.
    pub notification_id: Uuid,
    /// The notification's type, as stored.
    pub notification_type: &'a str,
    /// The actor's avatar URL.
    pub icon: &'a str,
    /// The actor's display name (its nickname when unnamed): the title's
    /// `{name}`.
    pub actor_display_name: &'a str,
    /// The status's plain text, or empty — hidden contents and status-less
    /// types both send `""`.
    pub body: &'a str,
    /// The recipient's interface locale: the title's language and the
    /// payload's `preferred_locale`.
    pub locale: Locale,
}

/// The Mastodon-shaped push payload as compact JSON.
///
/// The document: `notification_id` (hyphenated text,
/// decision 4), `notification_type`, `icon`, the recipient's locale code as
/// `preferred_locale`, the `title` from [`title_for`] and the plain-text
/// `body`.
#[must_use]
pub fn payload_json(parts: &PushPayload<'_>) -> String {
    json!({
        "notification_id": parts.notification_id.to_string(),
        "notification_type": parts.notification_type,
        "icon": parts.icon,
        "preferred_locale": parts.locale.code(),
        "title": title_for(parts.locale, parts.notification_type, parts.actor_display_name),
        "body": parts.body,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_shows_the_fields_and_no_token() {
        let id = Uuid::from_u128(0x1234);
        let payload = PushPayload {
            notification_id: id,
            notification_type: "follow",
            icon: "https://example.test/a.png",
            actor_display_name: "Alice",
            body: "hello",
            locale: Locale::En,
        };
        let shown = format!("{payload:?}");
        assert!(!shown.contains("access_token"), "no token field: {shown}");
        assert!(shown.contains(&id.to_string()), "keeps the id: {shown}");
        assert!(shown.contains("Alice"), "keeps the other fields: {shown}");
    }

    #[test]
    fn alert_flags_read_the_stored_object_with_a_default_on() {
        let alerts = json!({"follow": true, "favourite": false, "mention": "yes"});
        assert!(alert_enabled(&alerts, "follow"), "explicitly on");
        assert!(!alert_enabled(&alerts, "favourite"), "explicitly off");
        assert!(
            alert_enabled(&alerts, "reblog"),
            "a type the object does not name is on"
        );
        assert!(
            alert_enabled(&alerts, "mention"),
            "a non-boolean flag is not an off switch"
        );
        assert!(
            alert_enabled(&Value::Null, "follow"),
            "a null object alerts all"
        );
    }

    #[test]
    fn every_wakeable_type_gets_its_english_title_and_the_fallback_covers_the_rest() {
        let cases = [
            (notification::TYPE_FOLLOW, "Alice followed you"),
            (
                notification::TYPE_FOLLOW_REQUEST,
                "Alice requested to follow you",
            ),
            (notification::TYPE_FAVOURITE, "Alice favourited your post"),
            (notification::TYPE_REBLOG, "Alice boosted your post"),
            (notification::TYPE_MENTION, "Alice mentioned you"),
            (
                notification::TYPE_EMOJI_REACTION,
                "Alice reacted to your post",
            ),
            ("status", "Alice posted"),
            ("update", "Alice edited a post"),
            (notification::TYPE_QUOTE, "Alice quoted your post"),
            (
                notification::TYPE_QUOTED_UPDATE,
                "Alice edited a post that quotes yours",
            ),
            ("poll", "Alice ended a poll"),
            ("pleroma:chat_mention", "Alice sent you a chat message"),
            ("admin.sign_up", "Alice signed up"),
            ("admin.report", "Alice filed a report"),
            ("mystery.type", "Alice sent you a notification"),
        ];
        for (kind, expected) in cases {
            assert_eq!(title_for(Locale::En, kind, "Alice"), expected, "{kind}");
        }
        assert_eq!(TITLE_KEYS.len(), 14, "every table row is exercised above");
    }

    #[test]
    fn a_translated_title_keeps_the_name_in_place_and_the_payload_reports_the_locale() {
        let _guard = i18n::install_test_catalog(&[
            (
                Locale::En,
                r#"{"push":{"title":{"follow":"{name} followed you"}}}"#,
            ),
            (
                Locale::Ja,
                r#"{"push":{"title":{"follow":"{name}さんにフォローされました"}}}"#,
            ),
        ]);
        assert_eq!(
            title_for(Locale::Ja, notification::TYPE_FOLLOW, "Alice"),
            "Aliceさんにフォローされました"
        );
        let text = payload_json(&PushPayload {
            notification_id: Uuid::now_v7(),
            notification_type: notification::TYPE_FOLLOW,
            icon: "https://wired.example/avatar.png",
            actor_display_name: "Alice",
            body: "",
            locale: Locale::Ja,
        });
        let value: Value = serde_json::from_str(&text).expect("the payload is JSON");
        assert_eq!(value["preferred_locale"], "ja");
        assert_eq!(value["title"], "Aliceさんにフォローされました");
    }

    #[test]
    fn a_stale_translation_with_other_placeholders_falls_back_to_english() {
        let _guard = i18n::install_test_catalog(&[
            (
                Locale::En,
                r#"{"push":{"title":{"follow":"{name} followed you"}}}"#,
            ),
            (
                Locale::De,
                r#"{"push":{"title":{"follow":"{person} folgt dir"}}}"#,
            ),
        ]);
        assert_eq!(
            title_for(Locale::De, notification::TYPE_FOLLOW, "Alice"),
            "Alice followed you"
        );
    }

    #[test]
    fn a_display_name_containing_a_placeholder_is_kept_verbatim() {
        assert_eq!(
            title_for(Locale::En, notification::TYPE_FOLLOW, "{name}"),
            "{name} followed you"
        );
    }

    #[test]
    fn the_payload_document_carries_the_mastodon_fields() {
        let parts = PushPayload {
            notification_id: Uuid::now_v7(),
            notification_type: notification::TYPE_FAVOURITE,
            icon: "https://wired.example/avatar.png",
            actor_display_name: "Alice",
            body: "the liked post's plain text",
            locale: Locale::En,
        };
        let text = payload_json(&parts);
        let value: Value = serde_json::from_str(&text).expect("the payload is JSON");
        assert!(
            value.get("access_token").is_none(),
            "no credential rides in the payload: the table keeps digests only"
        );
        assert_eq!(
            value["notification_id"],
            parts.notification_id.to_string(),
            "the id round-trips as decision 4's hyphenated text"
        );
        assert_eq!(value["notification_type"], "favourite");
        assert_eq!(value["icon"], "https://wired.example/avatar.png");
        assert_eq!(value["preferred_locale"], "en");
        assert_eq!(value["title"], "Alice favourited your post", "name + verb");
        assert_eq!(value["body"], "the liked post's plain text");
        let hidden = payload_json(&PushPayload {
            body: "",
            ..parts.clone()
        });
        let hidden: Value = serde_json::from_str(&hidden).expect("the hidden payload is JSON");
        assert_eq!(hidden["body"], "", "a hidden-content wake carries no body");
    }
}
