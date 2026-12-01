//! The children of a space: its `m.space.child` events, validated and ordered.
//!
//! An event is a child link only when its content has a non-empty `via` list
//! of strings; a redacted or removed link has none. Links are ordered as the
//! spec's "Ordering of children within a space" says: a valid `order` first
//! (compared as strings), then the event's `origin_server_ts`, then the child
//! room ID.

use serde_json::{Value, json};

use crate::{
    error::AppResult,
    models::{matrix_event, matrix_room_state},
    state::AppState,
};

/// The type of the events that link a space to a child.
const CHILD_TYPE: &str = "m.space.child";
/// The longest `order` the spec allows.
const MAX_ORDER_LEN: usize = 50;

/// One valid `m.space.child` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The child room: the event's state key.
    pub room_id: String,
    /// The servers the child can be reached through.
    pub via: Vec<String>,
    /// Whether the link is marked `suggested`.
    pub suggested: bool,
    /// The link's `order`, when valid.
    pub order: Option<String>,
    /// The link event's `origin_server_ts`.
    pub origin_server_ts: i64,
    /// The link as a stripped state event with `origin_server_ts`.
    pub stripped: Value,
}

impl Link {
    /// The link a state event makes, or `None` when it has no valid `via`.
    fn parse(
        state_key: &str,
        sender: &str,
        origin_server_ts: i64,
        content: &Value,
    ) -> Option<Self> {
        let via = content
            .get("via")?
            .as_array()?
            .iter()
            .map(|server| server.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()?;
        if via.is_empty() {
            return None;
        }
        let order = content
            .get("order")
            .and_then(Value::as_str)
            .filter(|order| valid_order(order))
            .map(str::to_owned);
        Some(Self {
            room_id: state_key.to_owned(),
            via,
            suggested: content.get("suggested").and_then(Value::as_bool) == Some(true),
            order,
            origin_server_ts,
            stripped: json!({
                "type": CHILD_TYPE,
                "state_key": state_key,
                "content": content,
                "sender": sender,
                "origin_server_ts": origin_server_ts,
            }),
        })
    }

    /// What the links sort by: no `order` last, then `order`, time and room ID.
    fn sort_key(&self) -> (bool, Option<String>, i64, String) {
        (
            self.order.is_none(),
            self.order.clone(),
            self.origin_server_ts,
            self.room_id.clone(),
        )
    }
}

/// The ordered links of a remote room, read from the stripped `children_state` events it sent.
///
/// Events that are not `m.space.child` events or have no valid `via` are
/// skipped; only the suggested links stay when `suggested_only`.
#[must_use]
pub fn from_stripped(events: &[Value], suggested_only: bool) -> Vec<Link> {
    let mut links: Vec<Link> = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some(CHILD_TYPE))
        .filter_map(|event| {
            Link::parse(
                event.get("state_key")?.as_str()?,
                event
                    .get("sender")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                event
                    .get("origin_server_ts")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
                event.get("content")?,
            )
        })
        .filter(|link| link.suggested || !suggested_only)
        .collect();
    links.sort_by_cached_key(Link::sort_key);
    links
}

/// Whether `order` is 50 characters or fewer, all from space to `~`.
fn valid_order(order: &str) -> bool {
    order.len() <= MAX_ORDER_LEN && order.bytes().all(|byte| (0x20..=0x7E).contains(&byte))
}

/// The ordered links of the room, only the suggested ones when `suggested_only`.
///
/// # Errors
///
/// Any database failure arrives as an [`AppError`](crate::error::AppError).
pub async fn of_room(
    state: &AppState,
    room_id: &str,
    suggested_only: bool,
) -> AppResult<Vec<Link>> {
    let ids: Vec<String> = matrix_room_state::current_state_entries(&state.db, room_id)
        .await?
        .into_iter()
        .filter(|(kind, _, _)| kind == CHILD_TYPE)
        .map(|(_, _, event_id)| event_id)
        .collect();
    let events = matrix_event::get_many(&state.db, &ids).await?;
    let mut links: Vec<Link> = events
        .iter()
        .filter_map(|event| {
            let content = event.json.get("content")?;
            Link::parse(
                event.state_key.as_deref()?,
                &event.sender,
                event.origin_server_ts,
                content,
            )
        })
        .filter(|link| link.suggested || !suggested_only)
        .collect();
    links.sort_by_cached_key(Link::sort_key);
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The link `key` made at `ts` with `content`.
    fn link(key: &str, ts: i64, content: &Value) -> Link {
        Link::parse(key, "@a:x.test", ts, content).expect("a valid link")
    }

    /// The room IDs of `links` once sorted.
    fn sorted(mut links: Vec<Link>) -> Vec<String> {
        links.sort_by_cached_key(Link::sort_key);
        links.into_iter().map(|found| found.room_id).collect()
    }

    #[test]
    fn via_must_be_a_non_empty_list_of_strings() {
        for content in [
            json!({}),
            json!({"via": []}),
            json!({"via": "x.test"}),
            json!({"via": ["x.test", 1]}),
        ] {
            assert!(
                Link::parse("!c:x.test", "@a:x.test", 1, &content).is_none(),
                "{content}"
            );
        }
        let ok = link("!c:x.test", 1, &json!({"via": ["x.test", "y.test"]}));
        assert_eq!(ok.via, ["x.test", "y.test"]);
    }

    #[test]
    fn the_stripped_event_carries_the_link() {
        let content = json!({"via": ["x.test"], "suggested": true});
        let found = link("!c:x.test", 7, &content);
        assert!(found.suggested);
        assert_eq!(
            found.stripped,
            json!({
                "type": "m.space.child",
                "state_key": "!c:x.test",
                "content": content,
                "sender": "@a:x.test",
                "origin_server_ts": 7,
            })
        );
        assert!(!link("!d:x.test", 7, &json!({"via": ["x"], "suggested": "yes"})).suggested);
    }

    #[test]
    fn order_comes_first_then_time_then_room_id() {
        let via = json!(["x.test"]);
        let links = vec![
            link("!none-late:x", 30, &json!({"via": via})),
            link("!b:x", 20, &json!({"via": via, "order": "bbb"})),
            link("!none-early:x", 10, &json!({"via": via})),
            link("!a2:x", 99, &json!({"via": via, "order": "aaa"})),
            link("!a1:x", 99, &json!({"via": via, "order": "aaa"})),
            link("!a0:x", 100, &json!({"via": via, "order": "aaa"})),
            link("!tie-z:x", 5, &json!({"via": via})),
            link("!tie-y:x", 5, &json!({"via": via})),
        ];
        assert_eq!(
            sorted(links),
            [
                "!a1:x",
                "!a2:x",
                "!a0:x",
                "!b:x",
                "!tie-y:x",
                "!tie-z:x",
                "!none-early:x",
                "!none-late:x"
            ]
        );
    }

    #[test]
    fn a_remote_rooms_links_are_read_from_its_stripped_events() {
        let linked = |key: &str, suggested: bool, ts: i64| {
            json!({
                "type": "m.space.child",
                "state_key": key,
                "content": {"via": ["x.test"], "suggested": suggested},
                "sender": "@a:x.test",
                "origin_server_ts": ts,
            })
        };
        let events = vec![
            linked("!late:x.test", true, 9),
            linked("!early:x.test", false, 1),
            json!({"type": "m.space.child", "state_key": "!gone:x.test", "content": {}}),
            json!({"type": "m.room.name", "state_key": "", "content": {"name": "n"}}),
            json!("junk"),
        ];

        assert_eq!(
            sorted(from_stripped(&events, false)),
            ["!early:x.test", "!late:x.test"],
            "valid links, in order, nothing else"
        );
        assert_eq!(
            sorted(from_stripped(&events, true)),
            ["!late:x.test"],
            "only the suggested one"
        );
    }

    #[test]
    fn an_invalid_order_counts_as_none() {
        let via = json!(["x.test"]);
        let too_long = "a".repeat(51);
        let links = vec![
            link("!a:x", 1, &json!({"via": via, "order": "zzz"})),
            link("!b:x", 2, &json!({"via": via, "order": "\u{7f}"})),
            link("!c:x", 3, &json!({"via": via, "order": too_long})),
            link("!d:x", 4, &json!({"via": via, "order": 5})),
            link("!e:x", 0, &json!({"via": via, "order": "\u{e9}"})),
        ];
        assert_eq!(sorted(links), ["!a:x", "!e:x", "!b:x", "!c:x", "!d:x"]);
        assert!(valid_order(&"a".repeat(50)), "50 characters are fine");
        assert!(valid_order(" ~"), "the range's ends are fine");
    }
}
