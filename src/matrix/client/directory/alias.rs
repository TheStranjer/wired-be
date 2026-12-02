//! What the alias endpoints and `createRoom` share: reading, claiming and publishing aliases.
//!
//! An alias is `#localpart:server_name`. This server only stores its own, so a
//! name on another server is read by [`parse`] but never claimed. A room
//! publishes aliases in its `m.room.canonical_alias` event, which
//! [`remove_from_canonical`] edits when an alias goes away.

use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::{
    matrix::{
        client::rooms::{create::persist_accepted, members::room_version_of},
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event},
            clock::EventClock,
        },
        push::evaluate::power,
    },
    models::{matrix_room_alias, matrix_room_state},
    state::AppState,
};

/// The `m.room.canonical_alias` event type.
pub(in crate::matrix::client) const CANONICAL_ALIAS: &str = "m.room.canonical_alias";
/// The `m.room.power_levels` event type.
const POWER_LEVELS: &str = "m.room.power_levels";
/// The level a state event needs when the room names none.
const DEFAULT_STATE_LEVEL: i64 = 50;

/// An alias split at its first colon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::matrix::client) struct Parsed<'a> {
    /// The part between `#` and the first colon.
    pub localpart: &'a str,
    /// The server name after the colon.
    pub server: &'a str,
}

/// The most bytes a whole alias, `#` and server name included, may have.
const MAX_ALIAS_BYTES: usize = 255;

/// The 400 for a string that is not an alias.
fn malformed(raw: &str) -> MatrixError {
    MatrixError::invalid_param(&format!("Invalid room alias: {raw}"))
}

/// Splits `raw`, which must read `#localpart:server`.
///
/// The localpart may hold any character but `:` and NUL, and the whole alias
/// is at most 255 bytes.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when `raw` has no leading `#`, no colon, an empty
/// localpart or server, a NUL, or more than 255 bytes.
pub(in crate::matrix::client) fn parse(raw: &str) -> Result<Parsed<'_>, MatrixError> {
    let (localpart, server) = raw
        .strip_prefix('#')
        .and_then(|rest| rest.split_once(':'))
        .filter(|(local, server)| !local.is_empty() && !server.is_empty())
        .ok_or_else(|| malformed(raw))?;
    check_localpart(localpart, server)?;
    Ok(Parsed { localpart, server })
}

/// The alias of `localpart` on `server`.
pub(in crate::matrix::client) fn full(localpart: &str, server: &str) -> String {
    format!("#{localpart}:{server}")
}

/// Requires `localpart` on `server` to make a valid alias.
///
/// The spec lets a localpart hold any codepoint but `:` and NUL; the alias
/// `#localpart:server` is at most 255 bytes.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an empty localpart, a `:` or NUL in it, or an
/// alias over the byte limit.
pub(in crate::matrix::client) fn check_localpart(
    localpart: &str,
    server: &str,
) -> Result<(), MatrixError> {
    if localpart.is_empty() {
        return Err(MatrixError::invalid_param("A room alias needs a name"));
    }
    if localpart.contains([':', '\0']) {
        return Err(MatrixError::invalid_param(
            "A room alias name cannot contain a colon or a NUL",
        ));
    }
    if full(localpart, server).len() > MAX_ALIAS_BYTES {
        return Err(MatrixError::invalid_param(&format!(
            "A room alias is at most {MAX_ALIAS_BYTES} bytes"
        )));
    }
    Ok(())
}

/// The 400 `M_BAD_ALIAS` for an alias that does not name the room.
pub(in crate::matrix::client) fn bad_alias(alias: &str) -> MatrixError {
    MatrixError::new(
        StatusCode::BAD_REQUEST,
        "M_BAD_ALIAS",
        &format!("Room alias {alias} does not point to the room"),
    )
}

/// Requires `raw` to be an alias that may be published by room `room_id`.
///
/// An alias of this server must be held for that room; one of another server
/// is accepted without asking it.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a string that is not an alias; 400 `M_BAD_ALIAS`
/// for a local alias that does not exist or names another room.
pub(in crate::matrix::client) async fn require_names_room(
    state: &AppState,
    raw: &str,
    room_id: &str,
) -> Result<(), MatrixError> {
    let parsed = parse(raw)?;
    if parsed.server != state.config.matrix.server_name {
        return Ok(());
    }
    match matrix_room_alias::get(&state.db, raw).await? {
        Some(row) if row.room_id == room_id => Ok(()),
        _ => Err(bad_alias(raw)),
    }
}

/// The 409 for an alias that exists.
pub(in crate::matrix::client) fn already_exists() -> MatrixError {
    MatrixError::new(
        StatusCode::CONFLICT,
        "M_UNKNOWN",
        "Room alias already exists",
    )
}

/// Records `alias` for `room_id` on behalf of `creator`.
///
/// # Errors
///
/// 409 `M_UNKNOWN` when the alias exists.
pub(in crate::matrix::client) async fn claim(
    state: &AppState,
    alias: &str,
    room_id: &str,
    creator: &str,
) -> Result<(), MatrixError> {
    if matrix_room_alias::insert(&state.db, alias, room_id, creator).await? {
        Ok(())
    } else {
        Err(already_exists())
    }
}

/// Refuses an alias an application service claims exclusively, unless it is the one asking.
///
/// `requester` is the ID of the application service making the request.
///
/// # Errors
///
/// 400 `M_EXCLUSIVE` for such an alias.
pub(in crate::matrix::client) fn check_exclusive(
    state: &AppState,
    alias: &str,
    requester: Option<&str>,
) -> Result<(), MatrixError> {
    if state
        .matrix
        .as_deref()
        .is_some_and(|matrix| matrix.app_services.reserves_alias(alias, requester))
    {
        return Err(MatrixError::exclusive(
            "This room alias is reserved by an application service",
        ));
    }
    Ok(())
}

/// A level written as a number or a numeric string.
fn level_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// Whether `user_id` may send a state event of type `kind` into the room now.
///
/// `false` for a user who is not joined.
///
/// # Errors
///
/// A database failure arrives as [`MatrixError`] 500.
pub(in crate::matrix::client) async fn can_send_state(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    kind: &str,
) -> Result<bool, MatrixError> {
    if !matrix_room_state::is_joined(&state.db, room_id, user_id).await? {
        return Ok(false);
    }
    let power = power::load(&state.db, room_id, user_id).await?;
    let levels =
        matrix_room_state::current_state_event(&state.db, room_id, POWER_LEVELS, "").await?;
    let content = levels.as_ref().and_then(|event| event.json.get("content"));
    let needed = content
        .and_then(|found| found.get("events"))
        .and_then(|events| events.get(kind))
        .and_then(level_of)
        .or_else(|| {
            content
                .and_then(|found| found.get("state_default"))
                .and_then(level_of)
        })
        .unwrap_or(DEFAULT_STATE_LEVEL);
    Ok(power.sender_level >= needed)
}

/// `content` of a canonical alias event without `alias`, or `None` when it did not name it.
fn without_alias(content: &Value, alias: &str) -> Option<Value> {
    let mut updated: Map<String, Value> = content.as_object().cloned().unwrap_or_default();
    let names_main = updated.get("alias").and_then(Value::as_str) == Some(alias);
    if names_main {
        let _removed = updated.remove("alias");
    }
    let dropped_alt = drop_alt_alias(&mut updated, alias);
    (names_main || dropped_alt).then_some(Value::Object(updated))
}

/// Removes `alias` from the `alt_aliases` of `content`; whether it was there.
///
/// The key goes too when no alternative is left.
fn drop_alt_alias(content: &mut Map<String, Value>, alias: &str) -> bool {
    let Some(Value::Array(alts)) = content.get("alt_aliases") else {
        return false;
    };
    let kept: Vec<Value> = alts
        .iter()
        .filter(|each| each.as_str() != Some(alias))
        .cloned()
        .collect();
    if kept.len() == alts.len() {
        return false;
    }
    let _previous = if kept.is_empty() {
        content.remove("alt_aliases")
    } else {
        content.insert("alt_aliases".to_owned(), json!(kept))
    };
    true
}

/// A user who may send `m.room.canonical_alias`: `preferred` if they can, else a local member.
async fn sender_with_power(
    state: &AppState,
    room_id: &str,
    preferred: &str,
) -> Result<Option<String>, MatrixError> {
    if can_send_state(state, room_id, preferred, CANONICAL_ALIAS).await? {
        return Ok(Some(preferred.to_owned()));
    }
    let suffix = format!(":{}", state.config.matrix.server_name);
    for member in matrix_room_state::members(&state.db, room_id, "join").await? {
        if member.user_id.ends_with(&suffix)
            && can_send_state(state, room_id, &member.user_id, CANONICAL_ALIAS).await?
        {
            return Ok(Some(member.user_id));
        }
    }
    Ok(None)
}

/// `content` of a canonical alias event without any of `aliases`, or `None` when it named none.
fn without_aliases(content: &Value, aliases: &[String]) -> Option<Value> {
    let mut current = content.clone();
    let mut changed = false;
    for alias in aliases {
        if let Some(next) = without_alias(&current, alias) {
            current = next;
            changed = true;
        }
    }
    changed.then_some(current)
}

/// Sends an updated canonical alias event that no longer names `alias`.
///
/// Does nothing when the room's event does not name it. `preferred` sends the
/// event if their power allows, otherwise a local member who has the power;
/// a room with nobody who can send it keeps the stale event.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room rejects the event; 500 for a failure.
pub(in crate::matrix::client) async fn remove_from_canonical(
    state: &AppState,
    clock: &dyn EventClock,
    room_id: &str,
    alias: &str,
    preferred: &str,
) -> Result<(), MatrixError> {
    let Some(sender) = sender_with_power(state, room_id, preferred).await? else {
        return Ok(());
    };
    send_without(state, clock, room_id, &[alias.to_owned()], &sender).await
}

/// Sends one canonical alias event, from `sender`, that names none of `aliases`.
///
/// Does nothing when the room's event names none of them. The caller has
/// checked that `sender` may send it.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room rejects the event; 500 for a failure.
pub(in crate::matrix::client) async fn send_without(
    state: &AppState,
    clock: &dyn EventClock,
    room_id: &str,
    aliases: &[String],
    sender: &str,
) -> Result<(), MatrixError> {
    let Some(event) =
        matrix_room_state::current_state_event(&state.db, room_id, CANONICAL_ALIAS, "").await?
    else {
        return Ok(());
    };
    let Some(content) = event
        .json
        .get("content")
        .and_then(|current| without_aliases(current, aliases))
    else {
        return Ok(());
    };
    let version = room_version_of(state, room_id).await?;
    let pdu = build_event(
        state,
        clock,
        &BuildRequest {
            room_id,
            sender,
            event_type: CANONICAL_ALIAS,
            state_key: Some(""),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    persist_accepted(state, version, &pdu).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_splits_at_the_first_colon() {
        let parsed = parse("#room:example.test:8448").expect("parses");
        assert_eq!(parsed.localpart, "room", "localpart");
        assert_eq!(parsed.server, "example.test:8448", "server keeps its port");
        assert_eq!(full("room", "x.test"), "#room:x.test", "joined back");
    }

    #[test]
    fn a_malformed_alias_is_refused() {
        for raw in [
            "room:x.test",
            "#room",
            "#:x.test",
            "#room:",
            "!room:x.test",
            "",
        ] {
            let err = parse(raw).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{raw:?}");
        }
    }

    #[test]
    fn any_codepoint_but_colon_and_nul_is_fine_in_a_localpart() {
        for raw in [
            "#老虎Â£я🤨👉ඞ:hs1",
            "#Upper Case:hs1",
            "##hash:hs1",
            "#a/b?c:hs1",
        ] {
            let parsed = parse(raw).expect(raw);
            assert_eq!(full(parsed.localpart, parsed.server), raw, "{raw:?}");
        }
        assert_eq!(
            check_localpart("a:b", "hs1")
                .expect_err("a colon")
                .errcode(),
            "M_INVALID_PARAM",
            "colon"
        );
        assert_eq!(
            parse("#nu\0ll:hs1").expect_err("a NUL").errcode(),
            "M_INVALID_PARAM",
            "NUL"
        );
    }

    #[test]
    fn the_whole_alias_is_at_most_255_bytes() {
        let room = "x".repeat(255 - "#:hs1".len());
        assert!(parse(&format!("#{room}:hs1")).is_ok(), "255 bytes");
        assert_eq!(
            parse(&format!("#{room}x:hs1")).expect_err("256").errcode(),
            "M_INVALID_PARAM",
            "256 bytes"
        );
        let wide = "ඞ".repeat(85);
        assert!(check_localpart(&wide, "hs1").is_err(), "bytes, not chars");
    }

    #[test]
    fn removing_the_main_alias_drops_the_key() {
        let content = json!({"alias": "#a:x", "alt_aliases": ["#b:x"]});
        assert_eq!(
            without_alias(&content, "#a:x"),
            Some(json!({"alt_aliases": ["#b:x"]})),
            "alias dropped, alts kept"
        );
    }

    #[test]
    fn removing_the_last_alt_alias_drops_the_list() {
        let content = json!({"alias": "#a:x", "alt_aliases": ["#b:x"]});
        assert_eq!(
            without_alias(&content, "#b:x"),
            Some(json!({"alias": "#a:x"})),
            "alt dropped, list gone"
        );
        assert_eq!(
            without_alias(&json!({"alias": "#a:x"}), "#a:x"),
            Some(json!({})),
            "nothing left"
        );
    }

    #[test]
    fn an_event_that_does_not_name_the_alias_is_left_alone() {
        let content = json!({"alias": "#a:x", "alt_aliases": ["#b:x"]});
        assert_eq!(without_alias(&content, "#c:x"), None, "unchanged");
        assert_eq!(without_alias(&json!({}), "#c:x"), None, "empty");
    }

    #[test]
    fn several_aliases_leave_one_event_at_once() {
        let content = json!({"alias": "#a:x", "alt_aliases": ["#b:x", "#c:y"]});
        let both = ["#a:x".to_owned(), "#b:x".to_owned()];
        assert_eq!(
            without_aliases(&content, &both),
            Some(json!({"alt_aliases": ["#c:y"]})),
            "both dropped, the rest kept"
        );
        assert_eq!(
            without_aliases(&content, &["#z:x".to_owned()]),
            None,
            "none named, so no change"
        );
        assert_eq!(without_aliases(&content, &[]), None, "nothing to drop");
    }

    #[test]
    fn levels_read_as_numbers_or_strings() {
        assert_eq!(level_of(&json!(50)), Some(50), "number");
        assert_eq!(level_of(&json!(" 25 ")), Some(25), "string");
        assert_eq!(level_of(&json!("high")), None, "junk");
    }
}
