//! A user's push rules: the spec's default rule set merged with their changes.
//!
//! [`ruleset_for`] starts from ruma's [`Ruleset::server_default`], which
//! already carries the user's localpart in `.m.rule.contains_user_name` (the
//! display name is a condition the evaluator reads, so it needs no
//! substitution here). The user's rows in `matrix_push_rule_overrides` then
//! enable, disable or re-act a default rule, and their rows in
//! `matrix_push_rules` are placed by kind and `ordering`: ahead of the
//! defaults of their kind, except that `.m.rule.master` stays first of the
//! override rules, as in Synapse (`synapse/push/baserules.py`).
//!
//! The assembly works on the spec's JSON form and reads the result back as a
//! [`Ruleset`]; a stored rule ruma cannot read is logged and left out, so one
//! bad row never hides the rest.
//!
//! [`push_rules_changed_since`] is the `/sync` side: it returns the whole
//! ruleset when any of the user's rows carries a newer stream position than
//! the client's, which the sync assembly sends as the `m.push_rules` account
//! data. An initial sync has no position to compare and calls [`ruleset_for`].

use ruma::{UserId, push::Ruleset};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError},
    models::matrix_push_rule::{self, Kind, RuleOverride, StoredRule},
};

/// The rule that stays first of the override rules, ahead of the user's own.
const MASTER_RULE_ID: &str = ".m.rule.master";
/// The legacy override rule that highlights the user's display name.
const DISPLAY_NAME_RULE_ID: &str = ".m.rule.contains_display_name";
/// The legacy content rule that highlights the user's localpart.
const USER_NAME_RULE_ID: &str = ".m.rule.contains_user_name";

/// The ruleset of `user`: the defaults, their overrides applied, their rules placed.
///
/// # Errors
///
/// A database failure, or a ruleset ruma cannot read, is a 500 `M_UNKNOWN`.
pub async fn ruleset_for(db: &PgPool, user: &MatrixUser) -> Result<Ruleset, MatrixError> {
    ruleset_for_account(db, user.user.id, &user.user_id).await
}

/// [`ruleset_for`] for the account `account_id` whose Matrix ID is `user_id`.
///
/// # Errors
///
/// As [`ruleset_for`].
pub async fn ruleset_for_account(
    db: &PgPool,
    account_id: Uuid,
    user_id: &UserId,
) -> Result<Ruleset, MatrixError> {
    let rules = matrix_push_rule::rules_for(db, account_id).await?;
    let overrides = matrix_push_rule::overrides_for(db, account_id).await?;
    assemble(user_id, &rules, &overrides)
}

/// The ruleset of `user` when it changed after the stream position `since`, else `None`.
///
/// # Errors
///
/// As [`ruleset_for`].
pub async fn push_rules_changed_since(
    db: &PgPool,
    user: &MatrixUser,
    since: u64,
) -> Result<Option<Ruleset>, MatrixError> {
    changed_since(db, user.user.id, &user.user_id, since).await
}

/// [`push_rules_changed_since`] for the account `account_id` whose Matrix ID is `user_id`.
///
/// # Errors
///
/// As [`ruleset_for`].
pub async fn changed_since(
    db: &PgPool,
    account_id: Uuid,
    user_id: &UserId,
    since: u64,
) -> Result<Option<Ruleset>, MatrixError> {
    let latest = matrix_push_rule::latest_stream_id(db, account_id).await?;
    if u64::try_from(latest).unwrap_or(0) <= since {
        return Ok(None);
    }
    ruleset_for_account(db, account_id, user_id).await.map(Some)
}

/// The defaults for `user_id` with `overrides` applied and `rules` placed.
///
/// # Errors
///
/// A ruleset ruma cannot read is a 500 `M_UNKNOWN`.
pub fn assemble(
    user_id: &UserId,
    rules: &[StoredRule],
    overrides: &[RuleOverride],
) -> Result<Ruleset, MatrixError> {
    let defaults =
        serde_json::to_value(Ruleset::server_default(user_id)).map_err(|cause| internal(&cause))?;
    let merged: Map<String, Value> = Kind::ALL
        .into_iter()
        .map(|kind| {
            let listed = defaults
                .get(kind.as_str())
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let default_rules = with_legacy_defaults(kind, listed, user_id)
                .into_iter()
                .map(|rule| with_override(rule, overrides));
            let (first, rest): (Vec<Value>, Vec<Value>) = default_rules.partition(|rule| {
                kind == Kind::Override && rule_id_of(rule) == Some(MASTER_RULE_ID)
            });
            let mut own: Vec<&StoredRule> = rules
                .iter()
                .filter(|stored| stored.kind == kind.as_str())
                .collect();
            own.sort_by(|left, right| {
                (left.ordering, &left.rule_id).cmp(&(right.ordering, &right.rule_id))
            });
            let mine = own.into_iter().filter_map(|stored| user_rule(kind, stored));
            let placed: Vec<Value> = first.into_iter().chain(mine).chain(rest).collect();
            (kind.as_str().to_owned(), Value::Array(placed))
        })
        .collect();
    serde_json::from_value(Value::Object(merged)).map_err(|cause| internal(&cause))
}

/// The actions of the legacy `contains_display_name` and `contains_user_name` rules.
fn highlight_actions() -> Value {
    json!([
        "notify",
        {"set_tweak": "sound", "value": "default"},
        {"set_tweak": "highlight"}
    ])
}

/// `listed`, the defaults ruma lists for `kind`, plus the legacy rules it leaves out.
///
/// The spec deprecated `.m.rule.contains_display_name` and
/// `.m.rule.contains_user_name` in favour of the mention rules, but clients
/// and Synapse still serve them, so they are added when ruma omits them. The
/// display-name rule goes before the room-mention rules, as in Synapse.
fn with_legacy_defaults(kind: Kind, mut listed: Vec<Value>, user_id: &UserId) -> Vec<Value> {
    let (id, rule) = match kind {
        Kind::Override => (
            DISPLAY_NAME_RULE_ID,
            json!({
                "rule_id": DISPLAY_NAME_RULE_ID,
                "default": true,
                "enabled": true,
                "conditions": [{"kind": "contains_display_name"}],
                "actions": highlight_actions(),
            }),
        ),
        Kind::Content => (
            USER_NAME_RULE_ID,
            json!({
                "rule_id": USER_NAME_RULE_ID,
                "default": true,
                "enabled": true,
                "pattern": user_id.localpart(),
                "actions": highlight_actions(),
            }),
        ),
        Kind::Room | Kind::Sender | Kind::Underride => return listed,
    };
    if listed
        .iter()
        .any(|existing| rule_id_of(existing) == Some(id))
    {
        return listed;
    }
    let at = listed
        .iter()
        .position(|existing| {
            matches!(
                rule_id_of(existing),
                Some(".m.rule.is_room_mention" | ".m.rule.roomnotif")
            )
        })
        .unwrap_or(listed.len());
    listed.insert(at, rule);
    listed
}

/// `ruleset` in the spec's JSON form, with all five kinds present.
///
/// # Errors
///
/// A ruleset that cannot be written as JSON is a 500 `M_UNKNOWN`.
pub fn ruleset_json(ruleset: &Ruleset) -> Result<Value, MatrixError> {
    let mut value = serde_json::to_value(ruleset).map_err(|cause| internal(&cause))?;
    if let Some(object) = value.as_object_mut() {
        for kind in Kind::ALL {
            if !object.contains_key(kind.as_str()) {
                object.extend([(kind.as_str().to_owned(), Value::Array(Vec::new()))]);
            }
        }
    }
    Ok(value)
}

/// The rule `rule_id` of `kind` in `ruleset`, in the spec's JSON form.
///
/// # Errors
///
/// A ruleset that cannot be written as JSON is a 500 `M_UNKNOWN`.
pub fn find_rule(
    ruleset: &Ruleset,
    kind: Kind,
    rule_id: &str,
) -> Result<Option<Value>, MatrixError> {
    let rendered = ruleset_json(ruleset)?;
    Ok(rendered
        .get(kind.as_str())
        .and_then(Value::as_array)
        .and_then(|rules| rules.iter().find(|rule| rule_id_of(rule) == Some(rule_id)))
        .cloned())
}

/// A rule's `rule_id`.
fn rule_id_of(rule: &Value) -> Option<&str> {
    rule.get("rule_id").and_then(Value::as_str)
}

/// `rule` with the change `overrides` holds for its ID, if any.
fn with_override(mut rule: Value, overrides: &[RuleOverride]) -> Value {
    let Some(change) = rule_id_of(&rule)
        .and_then(|rule_id| overrides.iter().find(|change| change.rule_id == rule_id))
    else {
        return rule;
    };
    if let Some(object) = rule.as_object_mut() {
        if let Some(enabled) = change.enabled {
            object.extend([("enabled".to_owned(), Value::Bool(enabled))]);
        }
        if let Some(actions) = &change.actions {
            object.extend([("actions".to_owned(), actions.clone())]);
        }
    }
    rule
}

/// The stored `stored` rule of `kind` in the spec's JSON form, or `None` if ruma cannot read it.
pub fn user_rule(kind: Kind, stored: &StoredRule) -> Option<Value> {
    let mut rule = json!({
        "rule_id": stored.rule_id,
        "default": false,
        "enabled": stored.enabled,
        "actions": stored.actions,
    });
    let extra = match kind {
        Kind::Override | Kind::Underride => Some(("conditions", stored.conditions.clone())),
        Kind::Content => Some((
            "pattern",
            stored.pattern.clone().map_or(Value::Null, Value::String),
        )),
        Kind::Room | Kind::Sender => None,
    };
    if let (Some((key, value)), Some(object)) = (extra, rule.as_object_mut()) {
        object.extend([(key.to_owned(), value)]);
    }
    let alone: Map<String, Value> = Kind::ALL
        .into_iter()
        .map(|each| {
            let rules = if each == kind {
                vec![rule.clone()]
            } else {
                Vec::new()
            };
            (each.as_str().to_owned(), Value::Array(rules))
        })
        .collect();
    if serde_json::from_value::<Ruleset>(Value::Object(alone)).is_err() {
        warn!(
            kind = kind.as_str(),
            rule_id = stored.rule_id.as_str(),
            "skipping a stored push rule that is not a valid rule"
        );
        return None;
    }
    Some(rule)
}

/// The 500 `M_UNKNOWN` for a ruleset that cannot be built or written; the cause is logged.
fn internal(cause: &serde_json::Error) -> MatrixError {
    error!(%cause, "push ruleset (de)serialization failed");
    MatrixError::unknown("Internal server error")
}

#[cfg(test)]
mod tests;
