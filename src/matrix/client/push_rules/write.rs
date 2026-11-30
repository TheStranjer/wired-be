//! The endpoints that change push rules.
//!
//! `PUT` and `DELETE` of a user's rule, and `GET`/`PUT` of a rule's
//! `enabled` flag and `actions`. A default rule can be switched and re-acted
//! (stored as an override); only user rules can be created, replaced or
//! deleted. Every change takes a fresh push-rules stream position and wakes
//! the user's `/sync` requests.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        json::MatrixJson,
        push::{rules, validate::validate_actions},
        sync::account_data::notify_user,
    },
    models::matrix_push_rule::{
        Kind, StoredRule,
        change::{
            Position, delete_rule as delete_stored, place_rule, set_default_actions,
            set_default_enabled, set_rule_actions, set_rule_enabled,
        },
    },
    state::AppState,
};

/// The `before` and `after` query parameters of `PUT`.
#[derive(Debug, Deserialize)]
pub(super) struct PlaceQuery {
    /// Place the rule just ahead of this user rule.
    before: Option<String>,
    /// Place the rule just behind this user rule.
    after: Option<String>,
}

/// The body of `PUT /pushrules/global/{kind}/{ruleId}`.
#[derive(Debug, Deserialize)]
pub(super) struct RuleBody {
    /// What to do when the rule matches.
    actions: Vec<Value>,
    /// The conditions of an `override` or `underride` rule.
    conditions: Option<Vec<Value>>,
    /// The glob pattern of a `content` rule.
    pattern: Option<String>,
}

/// The body of `PUT .../enabled`.
#[derive(Debug, Deserialize)]
pub(super) struct EnabledBody {
    /// Whether the rule applies.
    enabled: bool,
}

/// The body of `PUT .../actions`.
#[derive(Debug, Deserialize)]
pub(super) struct ActionsBody {
    /// What to do when the rule matches.
    actions: Vec<Value>,
}

/// The kind named in a path, 404 `M_NOT_FOUND` if there is no such kind.
fn parse_kind(name: &str) -> Result<Kind, MatrixError> {
    Kind::parse(name).ok_or_else(|| MatrixError::not_found("Unknown rule kind"))
}

/// The 404 for a rule the caller does not have.
fn missing_rule() -> MatrixError {
    MatrixError::not_found("Push rule does not exist")
}

/// The rule `rule_id` of `kind` in the caller's ruleset, 404 if absent.
async fn existing_rule(
    state: &AppState,
    caller: &MatrixUser,
    kind: Kind,
    rule_id: &str,
) -> Result<Value, MatrixError> {
    let ruleset = rules::ruleset_for(&state.db, caller).await?;
    rules::find_rule(&ruleset, kind, rule_id)?.ok_or_else(missing_rule)
}

/// Whether `rule` is one of the server's default rules.
fn is_default(rule: &Value) -> bool {
    rule.get("default").and_then(Value::as_bool) == Some(true)
}

/// The stored form of the rule a `PUT` body describes.
fn stored_from(kind: Kind, rule_id: &str, body: RuleBody) -> Result<StoredRule, MatrixError> {
    validate_actions(&body.actions)?;
    let pattern = match kind {
        Kind::Content => Some(
            body.pattern
                .ok_or_else(|| MatrixError::missing_param("A content rule needs a `pattern`"))?,
        ),
        Kind::Override | Kind::Underride | Kind::Room | Kind::Sender => None,
    };
    let conditions = match kind {
        Kind::Override | Kind::Underride => body.conditions.unwrap_or_default(),
        Kind::Content | Kind::Room | Kind::Sender => Vec::new(),
    };
    let stored = StoredRule {
        kind: kind.as_str().to_owned(),
        rule_id: rule_id.to_owned(),
        ordering: 0,
        conditions: Value::Array(conditions),
        actions: Value::Array(body.actions),
        pattern,
        enabled: true,
    };
    if rules::user_rule(kind, &stored).is_none() {
        return Err(MatrixError::invalid_param("Invalid push rule"));
    }
    Ok(stored)
}

/// `PUT /v3/pushrules/global/{kind}/{ruleId}`: creates or replaces a user rule.
pub(super) async fn put_rule(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
    Query(place): Query<PlaceQuery>,
    MatrixJson(body): MatrixJson<RuleBody>,
) -> Result<Json<Value>, MatrixError> {
    let kind = parse_kind(&kind)?;
    if rule_id.starts_with('.') {
        return Err(MatrixError::invalid_param(
            "Rule IDs starting with a dot are reserved for server rules",
        ));
    }
    let stored = stored_from(kind, &rule_id, body)?;
    let position = match (place.before.as_deref(), place.after.as_deref()) {
        (Some(anchor), _) => Position::Before(anchor),
        (None, Some(anchor)) => Position::After(anchor),
        (None, None) => Position::Default,
    };
    let placed = place_rule(&state.db, caller.user.id, kind, &stored, position).await?;
    if !placed {
        return Err(MatrixError::not_found(
            "The `before` or `after` rule does not exist",
        ));
    }
    notify_user(&state, caller.user_id.as_str());
    Ok(Json(json!({})))
}

/// `DELETE /v3/pushrules/global/{kind}/{ruleId}`: deletes a user rule.
pub(super) async fn delete_rule(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    let kind = parse_kind(&kind)?;
    let rule = existing_rule(&state, &caller, kind, &rule_id).await?;
    if is_default(&rule) {
        return Err(MatrixError::invalid_param(
            "Cannot delete a server default rule",
        ));
    }
    if !delete_stored(&state.db, caller.user.id, kind, &rule_id).await? {
        return Err(missing_rule());
    }
    notify_user(&state, caller.user_id.as_str());
    Ok(Json(json!({})))
}

/// `GET .../enabled`: whether the rule applies.
pub(super) async fn get_enabled(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    let rule = existing_rule(&state, &caller, parse_kind(&kind)?, &rule_id).await?;
    let enabled = rule.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    Ok(Json(json!({ "enabled": enabled })))
}

/// `PUT .../enabled`: switches a default or user rule on or off.
pub(super) async fn put_enabled(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<EnabledBody>,
) -> Result<Json<Value>, MatrixError> {
    let kind = parse_kind(&kind)?;
    let rule = existing_rule(&state, &caller, kind, &rule_id).await?;
    let user = caller.user.id;
    if is_default(&rule) {
        set_default_enabled(&state.db, user, &rule_id, body.enabled).await?;
    } else if !set_rule_enabled(&state.db, user, kind, &rule_id, body.enabled).await? {
        return Err(missing_rule());
    }
    notify_user(&state, caller.user_id.as_str());
    Ok(Json(json!({})))
}

/// `GET .../actions`: what the rule does when it matches.
pub(super) async fn get_actions(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    let rule = existing_rule(&state, &caller, parse_kind(&kind)?, &rule_id).await?;
    let actions = rule.get("actions").cloned().unwrap_or_else(|| json!([]));
    Ok(Json(json!({ "actions": actions })))
}

/// `PUT .../actions`: replaces the actions of a default or user rule.
pub(super) async fn put_actions(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<ActionsBody>,
) -> Result<Json<Value>, MatrixError> {
    let kind = parse_kind(&kind)?;
    validate_actions(&body.actions)?;
    let rule = existing_rule(&state, &caller, kind, &rule_id).await?;
    let user = caller.user.id;
    let actions = Value::Array(body.actions);
    if is_default(&rule) {
        set_default_actions(&state.db, user, &rule_id, &actions).await?;
    } else if !set_rule_actions(&state.db, user, kind, &rule_id, &actions).await? {
        return Err(missing_rule());
    }
    notify_user(&state, caller.user_id.as_str());
    Ok(Json(json!({})))
}
