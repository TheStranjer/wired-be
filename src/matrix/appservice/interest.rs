//! Which application services care about a room or an event.
//!
//! The rules are the spec's "Interest" ones as Synapse's
//! `ApplicationService.is_interested_in_event` applies them: a service follows
//! a room whose ID is in its room namespaces, that has an alias (a local one
//! or one its `m.room.canonical_alias` names) in its alias namespaces, or that
//! has a joined member in its user namespaces. It also follows an event sent
//! by such a user, and a membership event about one.
//!
//! [`RoomFacts`] is what is read of a room;
//! [`AppService::follows_room`](super::AppService::follows_room) and
//! [`AppService::follows_event`](super::AppService::follows_event) judge it.

use serde_json::Value;
use sqlx::PgPool;

use crate::{
    error::AppResult,
    models::{matrix_room_alias, matrix_room_state},
};

/// The `m.room.canonical_alias` event type.
const CANONICAL_ALIAS: &str = "m.room.canonical_alias";

/// What a room offers an application service to be interested in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomFacts {
    /// The room ID.
    pub room_id: String,
    /// Its local aliases and the ones its canonical alias event names.
    pub aliases: Vec<String>,
    /// Its joined members.
    pub members: Vec<String>,
}

/// The aliases an `m.room.canonical_alias` content names: `alias` and `alt_aliases`.
#[must_use]
pub fn named_aliases(content: &Value) -> Vec<String> {
    let main = content.get("alias").and_then(Value::as_str);
    let alternatives = content
        .get("alt_aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    main.into_iter()
        .chain(alternatives)
        .map(str::to_owned)
        .collect()
}

impl RoomFacts {
    /// The facts of `room_id` as stored now.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn load(db: &PgPool, room_id: &str) -> AppResult<Self> {
        let mut aliases = matrix_room_alias::for_room(db, room_id).await?;
        let canonical =
            matrix_room_state::current_state_event(db, room_id, CANONICAL_ALIAS, "").await?;
        if let Some(content) = canonical
            .as_ref()
            .and_then(|event| event.json.get("content"))
        {
            aliases.extend(named_aliases(content));
        }
        let members = matrix_room_state::members(db, room_id, "join")
            .await?
            .into_iter()
            .map(|member| member.user_id)
            .collect();
        Ok(Self {
            room_id: room_id.to_owned(),
            aliases,
            members,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::matrix::appservice::{AppService, parse::parse};

    /// A service with one namespace of each kind.
    fn service() -> AppService {
        let registration = json!({
            "id": "irc",
            "url": null,
            "as_token": "a",
            "hs_token": "h",
            "sender_localpart": "ircbot",
            "namespaces": {
                "users": [{"exclusive": true, "regex": "@_irc_.*:x\\.test"}],
                "aliases": [{"exclusive": false, "regex": "#_irc_.*:x\\.test"}],
                "rooms": [{"exclusive": false, "regex": "!irc:x\\.test"}],
            },
        });
        parse(&registration.to_string(), "x.test").expect("valid")
    }

    /// A room nobody is interested in.
    fn plain() -> RoomFacts {
        RoomFacts {
            room_id: "!plain:x.test".to_owned(),
            aliases: vec!["#plain:x.test".to_owned()],
            members: vec!["@alice:x.test".to_owned()],
        }
    }

    #[test]
    fn an_unrelated_event_is_not_followed() {
        assert!(!service().follows_event(&plain(), &["@alice:x.test", "@bob:x.test"]));
    }

    #[test]
    fn a_namespaced_sender_or_target_is_followed() {
        let service = service();
        for users in [
            ["@_irc_a:x.test", "@bob:x.test"],
            ["@bob:x.test", "@_irc_a:x.test"],
            ["@bob:x.test", "@ircbot:x.test"],
        ] {
            assert!(service.follows_event(&plain(), &users), "{users:?}");
        }
    }

    #[test]
    fn the_room_namespace_alias_namespace_and_members_are_followed() {
        let service = service();
        let by_id = RoomFacts {
            room_id: "!irc:x.test".to_owned(),
            ..plain()
        };
        let by_alias = RoomFacts {
            aliases: vec!["#_irc_chan:x.test".to_owned()],
            ..plain()
        };
        let by_member = RoomFacts {
            members: vec!["@alice:x.test".to_owned(), "@_irc_b:x.test".to_owned()],
            ..plain()
        };
        for room in [by_id, by_alias, by_member] {
            assert!(service.follows_event(&room, &["@alice:x.test"]), "{room:?}");
        }
    }

    #[test]
    fn canonical_alias_content_names_both_fields() {
        let content = json!({"alias": "#a:x", "alt_aliases": ["#b:x", 3]});
        assert_eq!(named_aliases(&content), ["#a:x", "#b:x"]);
        assert_eq!(named_aliases(&json!({})), Vec::<String>::new());
    }
}
