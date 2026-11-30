//! Changing push rules: placing, deleting, enabling and re-acting.
//!
//! Every function here gives the rows it writes a fresh `stream_id`, which
//! is what makes `/sync` send the new `m.push_rules`. A delete marks the row
//! `deleted` instead of removing it, so the position of the user's rules
//! still moves forward (see the `matrix_push_rule_tombstones` migration).

use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres};
use uuid::Uuid;

use super::{Kind, StoredRule, upsert_rule};
use crate::error::AppResult;

/// [`place_rule`]: serialises a user's rule edits for the length of a transaction.
const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

/// [`place_rule`]: the live rules of one kind in evaluation order.
const KIND_RULES_SQL: &str = "SELECT kind, rule_id, ordering, conditions, actions, pattern, enabled
  FROM matrix_push_rules WHERE user_id = $1 AND kind = $2 AND NOT deleted
  ORDER BY ordering, rule_id";

/// [`place_rule`]: moves a rule to a new position within its kind.
const REORDER_SQL: &str = "UPDATE matrix_push_rules
  SET ordering = $4, stream_id = nextval('matrix_push_rules_stream_id_seq')
  WHERE user_id = $1 AND kind = $2 AND rule_id = $3 AND NOT deleted";

/// [`delete_rule`]: tombstones a rule.
const DELETE_SQL: &str = "UPDATE matrix_push_rules
  SET deleted = true, stream_id = nextval('matrix_push_rules_stream_id_seq')
  WHERE user_id = $1 AND kind = $2 AND rule_id = $3 AND NOT deleted";

/// [`set_rule_enabled`]: switches a user's rule on or off.
const SET_ENABLED_SQL: &str = "UPDATE matrix_push_rules
  SET enabled = $4, stream_id = nextval('matrix_push_rules_stream_id_seq')
  WHERE user_id = $1 AND kind = $2 AND rule_id = $3 AND NOT deleted";

/// [`set_rule_actions`]: replaces the actions of a user's rule.
const SET_ACTIONS_SQL: &str = "UPDATE matrix_push_rules
  SET actions = $4, stream_id = nextval('matrix_push_rules_stream_id_seq')
  WHERE user_id = $1 AND kind = $2 AND rule_id = $3 AND NOT deleted";

/// [`set_default_enabled`]: records whether a default rule is on, keeping its actions change.
const OVERRIDE_ENABLED_SQL: &str =
    "INSERT INTO matrix_push_rule_overrides (user_id, rule_id, enabled)
  VALUES ($1, $2, $3)
  ON CONFLICT (user_id, rule_id) DO UPDATE SET
    enabled = EXCLUDED.enabled,
    stream_id = nextval('matrix_push_rules_stream_id_seq')";

/// [`set_default_actions`]: records a default rule's actions, keeping its enabled change.
const OVERRIDE_ACTIONS_SQL: &str =
    "INSERT INTO matrix_push_rule_overrides (user_id, rule_id, actions)
  VALUES ($1, $2, $3)
  ON CONFLICT (user_id, rule_id) DO UPDATE SET
    actions = EXCLUDED.actions,
    stream_id = nextval('matrix_push_rules_stream_id_seq')";

/// Where [`place_rule`] puts a rule among the user's rules of its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position<'a> {
    /// A new rule goes first; an existing rule keeps its place.
    Default,
    /// Just ahead of (higher priority than) the named rule.
    Before(&'a str),
    /// Just behind (lower priority than) the named rule.
    After(&'a str),
}

/// The index in `others` that `position` names, or `None` when its anchor is absent.
fn insertion_index(
    others: &[StoredRule],
    position: Position<'_>,
    kept: Option<usize>,
) -> Option<usize> {
    let anchor_index = |anchor: &str| others.iter().position(|each| each.rule_id == anchor);
    match position {
        Position::Default => Some(kept.unwrap_or(0).min(others.len())),
        Position::Before(anchor) => anchor_index(anchor),
        Position::After(anchor) => anchor_index(anchor).map(|at| at.saturating_add(1)),
    }
}

/// Writes `rule` of `kind` at `position`, replacing a rule with the same ID.
///
/// The user's rules of the kind are renumbered `0..n`; only rows whose place
/// changed are rewritten. A replaced rule keeps its `enabled` flag. Returns
/// `false`, having written nothing, when `position` names a rule the user
/// does not have in this kind.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn place_rule(
    db: &PgPool,
    user_id: Uuid,
    kind: Kind,
    rule: &StoredRule,
    position: Position<'_>,
) -> AppResult<bool> {
    let mut tx = db.begin().await?;
    sqlx::query(LOCK_SQL)
        .bind(format!("matrix_push_rules\n{user_id}"))
        .execute(&mut *tx)
        .await
        .map(drop)?;
    let mut others = sqlx::query_as::<_, StoredRule>(KIND_RULES_SQL)
        .bind(user_id)
        .bind(kind.as_str())
        .fetch_all(&mut *tx)
        .await?;
    let kept = others.iter().position(|each| each.rule_id == rule.rule_id);
    let previous = kept.map(|at| others.remove(at));
    let Some(index) = insertion_index(&others, position, kept) else {
        return Ok(false);
    };
    let mut placed = rule.clone();
    placed.enabled = previous.as_ref().map_or(rule.enabled, |old| old.enabled);
    others.insert(index.min(others.len()), placed);
    for (number, each) in others.iter_mut().enumerate() {
        let ordering = i32::try_from(number).unwrap_or(i32::MAX);
        let moved = each.ordering != ordering;
        each.ordering = ordering;
        if each.rule_id == rule.rule_id {
            upsert_rule(&mut *tx, user_id, kind, each).await?;
        } else if moved {
            sqlx::query(REORDER_SQL)
                .bind(user_id)
                .bind(kind.as_str())
                .bind(&each.rule_id)
                .bind(ordering)
                .execute(&mut *tx)
                .await
                .map(drop)?;
        }
    }
    tx.commit().await?;
    Ok(true)
}

/// Deletes the user's rule `rule_id` of `kind`; `false` when they have no such rule.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_rule<'e, E>(
    executor: E,
    user_id: Uuid,
    kind: Kind,
    rule_id: &str,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let touched = sqlx::query(DELETE_SQL)
        .bind(user_id)
        .bind(kind.as_str())
        .bind(rule_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(touched > 0)
}

/// Switches the user's rule `rule_id` of `kind` on or off; `false` when they have no such rule.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_rule_enabled<'e, E>(
    executor: E,
    user_id: Uuid,
    kind: Kind,
    rule_id: &str,
    enabled: bool,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let touched = sqlx::query(SET_ENABLED_SQL)
        .bind(user_id)
        .bind(kind.as_str())
        .bind(rule_id)
        .bind(enabled)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(touched > 0)
}

/// Replaces the actions of the user's rule `rule_id` of `kind`; `false` when they have no such rule.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_rule_actions<'e, E>(
    executor: E,
    user_id: Uuid,
    kind: Kind,
    rule_id: &str,
    actions: &Value,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let touched = sqlx::query(SET_ACTIONS_SQL)
        .bind(user_id)
        .bind(kind.as_str())
        .bind(rule_id)
        .bind(actions)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(touched > 0)
}

/// Records that the user turned the default rule `rule_id` on or off.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_default_enabled<'e, E>(
    executor: E,
    user_id: Uuid,
    rule_id: &str,
    enabled: bool,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(OVERRIDE_ENABLED_SQL)
        .bind(user_id)
        .bind(rule_id)
        .bind(enabled)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Records the user's new actions for the default rule `rule_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_default_actions<'e, E>(
    executor: E,
    user_id: Uuid,
    rule_id: &str,
    actions: &Value,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(OVERRIDE_ACTIONS_SQL)
        .bind(user_id)
        .bind(rule_id)
        .bind(actions)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests;
