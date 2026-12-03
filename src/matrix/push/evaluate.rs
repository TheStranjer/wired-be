//! Push rule evaluation: which local members an event notifies or highlights.
//!
//! [`evaluate_for_room`] evaluates the event against the ruleset of every
//! local member joined to its room, the sender excepted, and returns each
//! member's [`Actions`]. The room context (member count, the sender's power
//! to notify) is built once per event, and per member only their display name
//! is added; each member's ruleset ([`ruleset_for_account`]) is loaded once
//! per call. A room with more than [`MAX_LOCAL_MEMBERS`] local members is
//! skipped with a warning, so one huge room cannot stall event persistence.
//!
//! [`matcher`] holds the conditions of the spec's "Push Rules" module, read
//! over the ruleset's JSON form. An encrypted event has opaque content, so it
//! matches `.m.rule.encrypted` and `.m.rule.encrypted_room_one_to_one` and
//! none of the rules that read `content.body`. Reference:
//! `synapse/push/bulk_push_rule_evaluator.py`.

pub mod glob;
pub mod matcher;
pub mod power;
pub mod queries;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use ruma::{OwnedUserId, UserId};
use serde_json::Value;
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

use self::{
    matcher::{Matcher, RoomContext, UserContext},
    queries::LocalMember,
};
use crate::{
    matrix::{
        error::MatrixError,
        push::rules::{ruleset_for_account, ruleset_json},
    },
    models::matrix_event::MatrixEvent,
};

/// The most local members of a room an event is evaluated for.
pub const MAX_LOCAL_MEMBERS: i64 = 10_000;

/// What an event does for one user, from the actions of the rule that matched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Actions {
    /// Whether the event notifies the user.
    pub notify: bool,
    /// Whether the event is highlighted: a `highlight` tweak that is `true` or has no value.
    pub highlight: bool,
    /// The `sound` tweak, if the rule sets one.
    pub sound: Option<String>,
}

impl Actions {
    /// The actions listed in `rule`.
    ///
    /// The deprecated `coalesce` counts as `notify` and `dont_notify` as nothing.
    #[must_use]
    pub fn from_rule(rule: &Value) -> Self {
        let mut actions = Self::default();
        let listed = rule
            .get("actions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for action in listed {
            match action.as_str() {
                Some("notify" | "coalesce") => actions.notify = true,
                Some(_) => {}
                None => actions.apply_tweak(action),
            }
        }
        actions
    }

    /// Applies the `set_tweak` action `action`, if it is one this server reads.
    fn apply_tweak(&mut self, action: &Value) {
        let value = action.get("value");
        match action.get("set_tweak").and_then(Value::as_str) {
            Some("highlight") => {
                self.highlight = value.and_then(Value::as_bool).unwrap_or(true);
            }
            Some("sound") => {
                self.sound = value.and_then(Value::as_str).map(str::to_owned);
            }
            Some(_) | None => {}
        }
    }
}

/// What the evaluation reads of an event, which need not be stored yet.
#[derive(Clone, Copy, Debug)]
pub struct EventToEvaluate<'a> {
    /// The user ID that sent the event.
    pub sender: &'a str,
    /// The whole PDU.
    pub json: &'a Value,
}

impl<'a> From<&'a MatrixEvent> for EventToEvaluate<'a> {
    fn from(stored: &'a MatrixEvent) -> Self {
        Self {
            sender: &stored.sender,
            json: &stored.json,
        }
    }
}

/// Evaluates `event` in `room_id` for every local joined member except its sender.
///
/// `server_name` is this server's name, which decides which members are local.
/// Every such member appears in the result, with no `notify` and no
/// `highlight` when their rules do not notify. A member whose ID does not
/// parse is left out. A room above [`MAX_LOCAL_MEMBERS`] local members gives
/// an empty result.
///
/// # Errors
///
/// A database failure, or a ruleset ruma cannot read, is a 500 `M_UNKNOWN`.
pub async fn evaluate_for_room(
    db: &PgPool,
    server_name: &str,
    event: EventToEvaluate<'_>,
    room_id: &str,
) -> Result<Vec<(OwnedUserId, Actions)>, MatrixError> {
    let counts = queries::member_counts(db, room_id, server_name).await?;
    if counts.local > MAX_LOCAL_MEMBERS {
        warn!(
            room_id,
            local_members = counts.local,
            "skipping push evaluation: too many local members"
        );
        return Ok(Vec::new());
    }
    let members = queries::local_members(db, room_id, server_name, event.sender).await?;
    let power = power::load(db, room_id, event.sender).await?;
    let room = RoomContext {
        room_id: room_id.to_owned(),
        member_count: counts.joined,
        power,
    };
    let mut matcher = Matcher::new(event.json, event.sender, &room);
    evaluate_members(db, &mut matcher, &members).await
}

/// The actions of `matcher`'s event for each of `members`.
async fn evaluate_members(
    db: &PgPool,
    matcher: &mut Matcher<'_>,
    members: &[LocalMember],
) -> Result<Vec<(OwnedUserId, Actions)>, MatrixError> {
    let mut rulesets: HashMap<Uuid, Value> = HashMap::new();
    let mut evaluated = Vec::with_capacity(members.len());
    for member in members {
        let Ok(user_id) = UserId::parse(member.user_id.as_str()) else {
            warn!(
                user_id = member.user_id.as_str(),
                "skipping a malformed member ID"
            );
            continue;
        };
        if !rulesets.contains_key(&member.account_id) {
            let ruleset = ruleset_for_account(db, member.account_id, &user_id).await?;
            rulesets.extend([(member.account_id, ruleset_json(&ruleset)?)]);
        }
        let Some(ruleset) = rulesets.get(&member.account_id) else {
            continue;
        };
        let user = UserContext {
            user_id: &member.user_id,
            display_name: member.display_name.as_deref(),
        };
        evaluated.push((user_id, matcher.actions(ruleset, &user)));
    }
    Ok(evaluated)
}
