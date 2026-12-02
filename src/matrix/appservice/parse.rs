//! Reads and checks the text of one registration file.
//!
//! The document is walked by hand rather than deserialized, so that no error
//! message ever quotes a value from the file: any of them may be a token.

use serde_yaml_ng::{Mapping, Value};
use url::Url;

use super::{AppService, Namespace, Namespaces};
use crate::config::Toggle;

/// The longest Matrix user ID, in bytes, sigil and server name included.
const USER_ID_MAX_BYTES: usize = 255;

/// The characters other than ASCII letters and digits a `sender_localpart` may hold.
const LOCALPART_SPECIALS: &str = "._=-/+~";

/// The service that the registration `text` describes on `server_name`.
///
/// Unknown keys are ignored, as Synapse ignores them.
///
/// # Errors
///
/// What is wrong with the registration, never quoting a token.
pub(super) fn parse(text: &str, server_name: &str) -> Result<AppService, String> {
    let document = document(text)?;
    let id = required_string(&document, "id")?;
    let as_token = required_string(&document, "as_token")?;
    let homeserver_token = required_string(&document, "hs_token")?;
    if as_token == homeserver_token {
        return Err("`as_token` and `hs_token` must differ".to_owned());
    }
    let sender_localpart = required_string(&document, "sender_localpart")?;
    Ok(AppService {
        sender: sender(&sender_localpart, server_name)?,
        id,
        url: url(&document)?,
        as_token,
        hs_token: homeserver_token,
        sender_localpart,
        namespaces: namespaces(&document)?,
        rate_limited: flag(&document, "rate_limited", true)?,
        protocols: protocols(&document)?,
        receive_ephemeral: flag(&document, "receive_ephemeral", false)?,
        push_ephemeral: flag(&document, "de.sorunome.msc2409.push_ephemeral", false)?,
        msc3202: flag(&document, "org.matrix.msc3202", false)?,
        msc4190: flag(&document, "io.element.msc4190", false)?,
    })
}

/// The top-level mapping of the YAML (or JSON) `text`.
fn document(text: &str) -> Result<Mapping, String> {
    let value: Value = serde_yaml_ng::from_str(text).map_err(|err| {
        // The parser's own message may quote the file, so only say where.
        err.location().map_or_else(
            || "not valid YAML".to_owned(),
            |at| {
                format!(
                    "not valid YAML at line {} column {}",
                    at.line(),
                    at.column()
                )
            },
        )
    })?;
    let Value::Mapping(mapping) = value else {
        return Err("expected a mapping of registration fields".to_owned());
    };
    Ok(mapping)
}

/// The value of `field`, `None` when it is absent or null.
fn optional<'a>(mapping: &'a Mapping, field: &str) -> Option<&'a Value> {
    mapping.get(field).filter(|value| !value.is_null())
}

/// The value of `field`, which must be there.
fn required<'a>(mapping: &'a Mapping, field: &str) -> Result<&'a Value, String> {
    optional(mapping, field).ok_or_else(|| format!("missing required field `{field}`"))
}

/// The non-empty string `field` holds.
fn required_string(mapping: &Mapping, field: &str) -> Result<String, String> {
    required(mapping, field)?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("`{field}` must be a non-empty string"))
}

/// The boolean `field` holds, `default` when it is absent or null.
fn flag(mapping: &Mapping, field: &str, default: bool) -> Result<Toggle, String> {
    optional(mapping, field).map_or_else(
        || Ok(Toggle::new(default)),
        |value| {
            value
                .as_bool()
                .map(Toggle::new)
                .ok_or_else(|| format!("`{field}` must be true or false"))
        },
    )
}

/// The user ID of `localpart` on `server_name`, if it can be one.
///
/// Uppercase letters are allowed: bridge generators put random mixed-case
/// strings here, and Synapse accepts them.
fn sender(localpart: &str, server_name: &str) -> Result<String, String> {
    let user_id = format!("@{localpart}:{server_name}");
    let allowed = |c: char| c.is_ascii_alphanumeric() || LOCALPART_SPECIALS.contains(c);
    if localpart.chars().all(allowed) && user_id.len() <= USER_ID_MAX_BYTES {
        Ok(user_id)
    } else {
        Err("`sender_localpart` is not a valid Matrix localpart".to_owned())
    }
}

/// The `url` field: present, and either an http(s) URL or an explicit null.
fn url(mapping: &Mapping) -> Result<Option<Url>, String> {
    // Absent is refused so that pushes are not turned off by accident.
    let value = mapping
        .get("url")
        .ok_or_else(|| "missing required field `url` (null turns pushes off)".to_owned())?;
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .and_then(|text| Url::parse(text).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(Some)
        .ok_or_else(|| "`url` must be an http or https URL, or null".to_owned())
}

/// The `namespaces` mapping; each of its three lists is optional.
fn namespaces(mapping: &Mapping) -> Result<Namespaces, String> {
    let namespaces = required(mapping, "namespaces")?
        .as_mapping()
        .ok_or_else(|| "`namespaces` must be a mapping".to_owned())?;
    Ok(Namespaces {
        users: namespace_list(namespaces, "users")?,
        aliases: namespace_list(namespaces, "aliases")?,
        rooms: namespace_list(namespaces, "rooms")?,
    })
}

/// The entries of the `kind` list of `namespaces`.
fn namespace_list(namespaces: &Mapping, kind: &str) -> Result<Vec<Namespace>, String> {
    let Some(value) = optional(namespaces, kind) else {
        return Ok(Vec::new());
    };
    value
        .as_sequence()
        .ok_or_else(|| format!("`namespaces.{kind}` must be a list"))?
        .iter()
        .map(|entry| namespace(entry).map_err(|reason| format!("in `namespaces.{kind}`: {reason}")))
        .collect()
}

/// One `{exclusive, regex}` namespace entry.
fn namespace(entry: &Value) -> Result<Namespace, String> {
    let entry = entry
        .as_mapping()
        .ok_or_else(|| "each entry must be a mapping".to_owned())?;
    let pattern = required_string(entry, "regex")?;
    let exclusive = required(entry, "exclusive")?
        .as_bool()
        .ok_or_else(|| "`exclusive` must be true or false".to_owned())?;
    Namespace::new(&pattern, exclusive).map_err(|err| format!("invalid regex: {err}"))
}

/// The optional `protocols` list of strings.
fn protocols(mapping: &Mapping) -> Result<Vec<String>, String> {
    let Some(value) = optional(mapping, "protocols") else {
        return Ok(Vec::new());
    };
    value
        .as_sequence()
        .and_then(|entries| {
            entries
                .iter()
                .map(|entry| entry.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| "`protocols` must be a list of strings".to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A registration with only the required fields, as JSON (which is YAML).
    fn minimal() -> serde_json::Value {
        json!({
            "id": "bridge",
            "url": "http://127.0.0.1:9000",
            "as_token": "as-secret-token",
            "hs_token": "hs-secret-token",
            "sender_localpart": "bridgebot",
            "namespaces": {},
        })
    }

    /// Parses `registration` on `example.org`.
    fn parsed(registration: &serde_json::Value) -> Result<AppService, String> {
        parse(&registration.to_string(), "example.org")
    }

    /// The reason [`minimal`] is refused once `field` is set to `value`.
    fn refused_with(field: &str, value: serde_json::Value) -> String {
        let mut registration = minimal();
        registration[field] = value;
        let reason = parsed(&registration).expect_err(field);
        assert!(!reason.contains("secret-token"), "leaked: {reason}");
        reason
    }

    #[test]
    fn the_optional_fields_default() {
        let service = parsed(&minimal()).unwrap();
        assert_eq!(service.sender, "@bridgebot:example.org");
        assert!(service.rate_limited.get(), "rate limited by default");
        assert!(!service.receive_ephemeral.get());
        assert!(!service.push_ephemeral.get());
        assert!(!service.msc3202.get());
        assert!(!service.msc4190.get());
        assert_eq!(service.protocols, Vec::<String>::new());
        assert!(service.namespaces.users.is_empty());
        assert!(service.namespaces.aliases.is_empty());
        assert!(service.namespaces.rooms.is_empty());
    }

    #[test]
    fn every_field_of_a_bridge_registration_is_read() {
        let text = r"
id: telegram
url: https://bridge.example:29317
as_token: aaaa
hs_token: bbbb
sender_localpart: Xy7QpLmN0aBcDeFg
rate_limited: false
protocols: [telegram, irc]
receive_ephemeral: true
de.sorunome.msc2409.push_ephemeral: true
org.matrix.msc3202: true
io.element.msc4190: true
some.future.option: [1, 2]
namespaces:
  users:
    - regex: '@telegram_.*:example\.org'
      exclusive: true
  aliases: []
";
        let service = parse(text, "example.org").unwrap();
        assert_eq!(service.id, "telegram");
        assert_eq!(
            service.url.as_ref().and_then(Url::host_str),
            Some("bridge.example")
        );
        assert_eq!(service.as_token, "aaaa");
        assert_eq!(service.hs_token, "bbbb");
        assert_eq!(service.sender_localpart, "Xy7QpLmN0aBcDeFg");
        assert!(!service.rate_limited.get());
        assert_eq!(service.protocols, ["telegram", "irc"]);
        assert!(service.receive_ephemeral.get());
        assert!(service.push_ephemeral.get());
        assert!(service.msc3202.get());
        assert!(service.msc4190.get());
        assert_eq!(service.namespaces.users.len(), 1);
    }

    #[test]
    fn the_two_ephemeral_flags_are_separate() {
        let mut registration = minimal();
        registration["receive_ephemeral"] = json!(true);
        let service = parsed(&registration).unwrap();
        assert!(service.receive_ephemeral.get());
        assert!(!service.push_ephemeral.get());
    }

    #[test]
    fn a_null_url_is_allowed() {
        let mut registration = minimal();
        registration["url"] = json!(null);
        assert_eq!(parsed(&registration).unwrap().url, None);
    }

    #[test]
    fn each_required_field_must_be_present() {
        for field in [
            "id",
            "url",
            "as_token",
            "hs_token",
            "sender_localpart",
            "namespaces",
        ] {
            let mut registration = minimal();
            let removed = registration.as_object_mut().unwrap().remove(field);
            assert!(removed.is_some(), "{field} was there");
            let reason = parsed(&registration).expect_err(field);
            assert!(
                reason.contains(&format!("missing required field `{field}`")),
                "{field}: {reason}"
            );
        }
    }

    #[test]
    fn wrongly_typed_values_are_refused() {
        for (field, value) in [
            ("id", json!("")),
            ("as_token", json!(7)),
            ("hs_token", json!(["hs-secret-token"])),
            ("namespaces", json!([])),
            ("rate_limited", json!("hs-secret-token")),
            ("receive_ephemeral", json!(1)),
            ("de.sorunome.msc2409.push_ephemeral", json!("yes")),
            ("org.matrix.msc3202", json!("true")),
            ("io.element.msc4190", json!(0)),
            ("protocols", json!("irc")),
            ("protocols", json!([1])),
        ] {
            let reason = refused_with(field, value);
            assert!(reason.contains(field), "{field}: {reason}");
        }
    }

    #[test]
    fn equal_tokens_are_refused() {
        let reason = refused_with("hs_token", json!("as-secret-token"));
        assert!(reason.contains("must differ"), "{reason}");
    }

    #[test]
    fn a_url_that_is_not_http_is_refused() {
        for bad in ["ftp://bridge.example", "localhost:9000", "bridge", ""] {
            let reason = refused_with("url", json!(bad));
            assert!(reason.contains("`url`"), "{bad}: {reason}");
        }
    }

    #[test]
    fn an_invalid_sender_localpart_is_refused() {
        let long = "a".repeat(USER_ID_MAX_BYTES);
        for bad in ["a b", "@bot", "bot:example.org", "b\u{f6}t", long.as_str()] {
            let reason = refused_with("sender_localpart", json!(bad));
            assert!(reason.contains("localpart"), "{bad}: {reason}");
        }
    }

    #[test]
    fn bad_namespace_entries_are_refused() {
        for (entry, wanted) in [
            (json!("@.*"), "mapping"),
            (json!({"exclusive": true}), "regex"),
            (json!({"regex": "@.*"}), "exclusive"),
            (json!({"regex": "@.*", "exclusive": "yes"}), "exclusive"),
            (json!({"regex": "(", "exclusive": true}), "invalid regex"),
        ] {
            let reason = refused_with("namespaces", json!({ "aliases": [entry] }));
            assert!(reason.contains("namespaces.aliases"), "{reason}");
            assert!(reason.contains(wanted), "{wanted}: {reason}");
        }
        let reason = refused_with("namespaces", json!({"rooms": "!.*"}));
        assert!(reason.contains("must be a list"), "{reason}");
    }

    #[test]
    fn unparsable_text_is_refused_without_quoting_it() {
        let reason = parse("as_token: [secret-token", "example.org").unwrap_err();
        assert!(reason.starts_with("not valid YAML"), "{reason}");
        assert!(!reason.contains("secret-token"), "leaked: {reason}");
        for not_a_mapping in ["- a", "secret-token"] {
            let refusal = parse(not_a_mapping, "example.org").unwrap_err();
            assert!(refusal.contains("mapping"), "{not_a_mapping:?}: {refusal}");
        }
    }
}
