//! The body of `POST /v3/search` and the checks that make it a plan.

use serde::Deserialize;

use super::terms::{self, Terms};
use crate::{
    matrix::{
        error::MatrixError,
        filter::{EventFilter, MAX_LIMIT},
    },
    models::matrix_event_search::Ranking,
};

/// The keys a search may name, which are also all of them.
pub(super) const KEYS: [&str; 3] = ["content.body", "content.name", "content.topic"];

/// The events before and after a result when the request names no limit.
const DEFAULT_CONTEXT: usize = 5;

/// The body of the request: the categories to search.
#[derive(Debug, Deserialize)]
pub(super) struct Body {
    /// The categories; any other than `room_events` is ignored.
    pub(super) search_categories: Categories,
}

/// The categories of a search.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Categories {
    /// The criteria of the search of room events.
    #[serde(default)]
    pub(super) room_events: Option<RoomEvents>,
}

/// How much of the neighbourhood of a result to return.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub(super) struct ContextRequest {
    /// The most events before the result.
    #[serde(default)]
    before_limit: Option<i64>,
    /// The most events after the result.
    #[serde(default)]
    after_limit: Option<i64>,
    /// Whether the senders' profiles are returned too.
    #[serde(default)]
    include_profile: bool,
}

/// A way to group the results.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct GroupBy {
    /// What to group by: `room_id` or `sender`.
    key: String,
}

/// The groupings asked for.
#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct Groupings {
    /// The ways to group by.
    #[serde(default)]
    group_by: Vec<GroupBy>,
}

/// The criteria of a search of room events, as sent.
#[derive(Debug, Deserialize)]
pub(super) struct RoomEvents {
    /// The words to look for.
    search_term: String,
    /// The keys to search; all of [`KEYS`] when absent.
    #[serde(default)]
    keys: Option<Vec<String>>,
    /// Which rooms, senders and types to keep.
    #[serde(default)]
    filter: Option<EventFilter>,
    /// `rank` (the default) or `recent`.
    #[serde(default)]
    order_by: Option<String>,
    /// Whether results come with their neighbours.
    #[serde(default)]
    event_context: Option<ContextRequest>,
    /// Whether the current state of the rooms of the results is returned.
    #[serde(default)]
    include_state: bool,
    /// How to group the results.
    #[serde(default)]
    groupings: Option<Groupings>,
}

/// A way the results are grouped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Group {
    /// By the room of the event.
    Room,
    /// By the sender of the event.
    Sender,
}

impl Group {
    /// The key the request and the response name it by.
    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Room => "room_id",
            Self::Sender => "sender",
        }
    }
}

/// The neighbourhood of each result to return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Neighbours {
    /// The most events before the result.
    pub(super) before: usize,
    /// The most events after the result.
    pub(super) after: usize,
    /// Whether the senders' profiles are returned too.
    pub(super) profile: bool,
}

/// A checked search of room events.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    /// The words, or `None` when the term has none and nothing can match.
    pub(super) terms: Option<Terms>,
    /// The keys to search.
    pub(super) keys: Vec<String>,
    /// Which rooms, senders and types to keep.
    pub(super) filter: EventFilter,
    /// The order of the results.
    pub(super) ranking: Ranking,
    /// The neighbours of each result; `None` for no context.
    pub(super) neighbours: Option<Neighbours>,
    /// Whether the current state of the result rooms is returned.
    pub(super) include_state: bool,
    /// The groupings of the results.
    pub(super) groups: Vec<Group>,
}

impl Plan {
    /// The most results to return.
    pub(super) fn limit(&self) -> usize {
        self.filter.limit()
    }
}

/// A limit as a count: absent is `default`, negative 0, and at most [`MAX_LIMIT`].
fn count_of(wanted: Option<i64>, default: usize) -> usize {
    wanted.map_or(default, |value| {
        usize::try_from(value).map_or(0, |count| count.min(MAX_LIMIT))
    })
}

/// The ranking `order_by` names.
fn ranking_of(order_by: Option<&str>) -> Result<Ranking, MatrixError> {
    match order_by {
        None | Some("rank") => Ok(Ranking::Rank),
        Some("recent") => Ok(Ranking::Recent),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Invalid order_by '{other}': use 'rank' or 'recent'"
        ))),
    }
}

/// The keys the request names, each checked.
fn keys_of(named: Option<Vec<String>>) -> Result<Vec<String>, MatrixError> {
    let Some(keys) = named else {
        return Ok(KEYS.map(str::to_owned).to_vec());
    };
    if let Some(unknown) = keys.iter().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(MatrixError::invalid_param(&format!(
            "Invalid key '{unknown}'"
        )));
    }
    Ok(keys)
}

/// The groupings the request names, each checked.
fn groups_of(groupings: Option<Groupings>) -> Result<Vec<Group>, MatrixError> {
    let mut groups = Vec::new();
    for by in groupings.unwrap_or_default().group_by {
        let group = match by.key.as_str() {
            "room_id" => Group::Room,
            "sender" => Group::Sender,
            other => {
                return Err(MatrixError::invalid_param(&format!(
                    "Invalid group_by key '{other}'"
                )));
            }
        };
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    Ok(groups)
}

impl RoomEvents {
    /// Checks the criteria and turns them into a [`Plan`].
    ///
    /// # Errors
    ///
    /// 400 `M_INVALID_PARAM` for an unknown key, `order_by` or group.
    pub(super) fn plan(self) -> Result<Plan, MatrixError> {
        let neighbours = self.event_context.map(|context| Neighbours {
            before: count_of(context.before_limit, DEFAULT_CONTEXT),
            after: count_of(context.after_limit, DEFAULT_CONTEXT),
            profile: context.include_profile,
        });
        Ok(Plan {
            terms: terms::parse(&self.search_term),
            keys: keys_of(self.keys)?,
            filter: self.filter.unwrap_or_default(),
            ranking: ranking_of(self.order_by.as_deref())?,
            neighbours,
            include_state: self.include_state,
            groups: groups_of(self.groupings)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::matrix::filter::DEFAULT_LIMIT;

    /// The plan of the criteria `value`.
    fn plan_of(value: Value) -> Result<Plan, MatrixError> {
        serde_json::from_value::<RoomEvents>(value)
            .map_err(|err| MatrixError::bad_json(&err.to_string()))?
            .plan()
    }

    #[test]
    fn defaults_search_every_key_by_rank_without_context() {
        let plan = plan_of(json!({"search_term": "hello"})).expect("a plan");

        assert_eq!(plan.keys, KEYS, "every key");
        assert_eq!(plan.ranking, Ranking::Rank, "by rank");
        assert_eq!(plan.neighbours, None, "no context");
        assert_eq!(plan.limit(), DEFAULT_LIMIT, "the default page size");
        assert!(!plan.include_state, "no state");
        assert!(plan.groups.is_empty(), "no groups");
    }

    #[test]
    fn every_option_is_read() {
        let plan = plan_of(json!({
            "search_term": "hello",
            "keys": ["content.topic"],
            "order_by": "recent",
            "filter": {"limit": 3, "rooms": ["!a:x"]},
            "event_context": {"before_limit": 2, "include_profile": true},
            "include_state": true,
            "groupings": {"group_by": [{"key": "sender"}, {"key": "room_id"}, {"key": "sender"}]},
        }))
        .expect("a plan");

        assert_eq!(plan.keys, ["content.topic"]);
        assert_eq!(plan.ranking, Ranking::Recent);
        assert_eq!(plan.limit(), 3);
        assert_eq!(plan.filter.rooms, Some(vec!["!a:x".to_owned()]));
        assert_eq!(
            plan.neighbours,
            Some(Neighbours {
                before: 2,
                after: DEFAULT_CONTEXT,
                profile: true,
            })
        );
        assert!(plan.include_state, "state");
        assert_eq!(plan.groups, [Group::Sender, Group::Room], "no duplicates");
    }

    #[test]
    fn context_limits_are_clamped() {
        let plan = plan_of(json!({
            "search_term": "x",
            "event_context": {"before_limit": -4, "after_limit": 100_000},
        }))
        .expect("a plan");

        let neighbours = plan.neighbours.expect("context");
        assert_eq!(neighbours.before, 0, "negative is none");
        assert_eq!(neighbours.after, MAX_LIMIT, "capped");
    }

    #[test]
    fn unknown_keys_orders_and_groups_are_refused() {
        for bad in [
            json!({"search_term": "x", "keys": ["content.nope"]}),
            json!({"search_term": "x", "order_by": "oldest"}),
            json!({"search_term": "x", "groupings": {"group_by": [{"key": "type"}]}}),
        ] {
            let error = plan_of(bad.clone()).expect_err("refused");
            assert_eq!(error.errcode, "M_INVALID_PARAM", "{bad}");
        }
    }

    #[test]
    fn a_term_without_words_is_a_plan_that_finds_nothing() {
        let plan = plan_of(json!({"search_term": " ,. "})).expect("a plan");

        assert_eq!(plan.terms, None, "no words");
    }
}
