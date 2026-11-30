//! The `matrix_push_rules` and `matrix_push_rule_overrides` tables.
//!
//! `matrix_push_rules` holds the rules a user defined; `matrix_push_rule_overrides`
//! holds a user's changes to the server-default rules. Every write takes a fresh
//! `stream_id` from one sequence, which is the push-rules position of a sync
//! token. Shape follows Synapse's `push_rules` and `push_rules_enable` tables
//! (`synapse/storage/databases/main/push_rule.py`).
//!
//! [`rules_for`] and [`overrides_for`] read an account's rows,
//! [`latest_stream_id`] its newest position, and [`upsert_rule`] and
//! [`upsert_override`] write. The edits behind the push-rule endpoints
//! (placing, deleting, enabling) are in [`change`].

use serde_json::Value;
use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

pub mod change;

/// [`rules_for`]: an account's rules in evaluation order within each kind.
const RULES_SQL: &str = "SELECT kind, rule_id, ordering, conditions, actions, pattern, enabled
  FROM matrix_push_rules WHERE user_id = $1 AND NOT deleted
  ORDER BY priority_class DESC, ordering, rule_id";

/// [`overrides_for`]: an account's changes to default rules.
const OVERRIDES_SQL: &str = "SELECT rule_id, enabled, actions
  FROM matrix_push_rule_overrides WHERE user_id = $1 ORDER BY rule_id";

/// [`latest_stream_id`]: the newest `stream_id` across both tables, 0 for none.
const LATEST_SQL: &str = "SELECT GREATEST(
    (SELECT COALESCE(MAX(stream_id), 0) FROM matrix_push_rules WHERE user_id = $1),
    (SELECT COALESCE(MAX(stream_id), 0) FROM matrix_push_rule_overrides WHERE user_id = $1)
  )::bigint";

/// [`upsert_rule`]: writes a rule and stamps it with a fresh `stream_id`.
const UPSERT_RULE_SQL: &str = "INSERT INTO matrix_push_rules
    (user_id, kind, rule_id, priority_class, ordering, conditions, actions, pattern, enabled)
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
  ON CONFLICT (user_id, kind, rule_id) DO UPDATE SET
    priority_class = EXCLUDED.priority_class,
    ordering = EXCLUDED.ordering,
    conditions = EXCLUDED.conditions,
    actions = EXCLUDED.actions,
    pattern = EXCLUDED.pattern,
    enabled = EXCLUDED.enabled,
    deleted = false,
    stream_id = nextval('matrix_push_rules_stream_id_seq')";

/// [`upsert_override`]: writes a change to a default rule with a fresh `stream_id`.
const UPSERT_OVERRIDE_SQL: &str = "INSERT INTO matrix_push_rule_overrides
    (user_id, rule_id, enabled, actions)
  VALUES ($1, $2, $3, $4)
  ON CONFLICT (user_id, rule_id) DO UPDATE SET
    enabled = EXCLUDED.enabled,
    actions = EXCLUDED.actions,
    stream_id = nextval('matrix_push_rules_stream_id_seq')";

/// The five kinds of push rule, from the lowest priority class to the highest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Rules evaluated last, for ordinary events.
    Underride,
    /// Rules keyed on the sender's user ID.
    Sender,
    /// Rules keyed on the room ID.
    Room,
    /// Rules matching a pattern in the event's body.
    Content,
    /// Rules evaluated first, able to override all others.
    Override,
}

impl Kind {
    /// The kinds in the order a ruleset lists them.
    pub const ALL: [Self; 5] = [
        Self::Override,
        Self::Content,
        Self::Room,
        Self::Sender,
        Self::Underride,
    ];

    /// The kind's name in paths, JSON and the `kind` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Underride => "underride",
            Self::Sender => "sender",
            Self::Room => "room",
            Self::Content => "content",
            Self::Override => "override",
        }
    }

    /// The kind named `name`, or `None` for an unknown name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// Synapse's priority class of the kind: underride 1 up to override 5.
    #[must_use]
    pub const fn priority_class(self) -> i16 {
        match self {
            Self::Underride => 1,
            Self::Sender => 2,
            Self::Room => 3,
            Self::Content => 4,
            Self::Override => 5,
        }
    }
}

/// One row of `matrix_push_rules`: a rule the user defined.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct StoredRule {
    /// The kind's name, see [`Kind::as_str`].
    pub kind: String,
    /// The rule's ID, unique within the account and kind.
    pub rule_id: String,
    /// Position within the kind; the lowest comes first.
    pub ordering: i32,
    /// The rule's conditions, a JSON array.
    pub conditions: Value,
    /// The rule's actions, a JSON array.
    pub actions: Value,
    /// The glob pattern of a `content` rule.
    pub pattern: Option<String>,
    /// Whether the rule applies.
    pub enabled: bool,
}

/// One row of `matrix_push_rule_overrides`: a change to a default rule.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct RuleOverride {
    /// The default rule's ID.
    pub rule_id: String,
    /// The new `enabled`, or `None` to keep the default's.
    pub enabled: Option<bool>,
    /// The new actions, or `None` to keep the default's.
    pub actions: Option<Value>,
}

/// The account's user-defined rules, highest priority first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn rules_for<'e, E>(executor: E, user_id: Uuid) -> AppResult<Vec<StoredRule>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows = sqlx::query_as::<_, StoredRule>(RULES_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The account's changes to the default rules.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn overrides_for<'e, E>(executor: E, user_id: Uuid) -> AppResult<Vec<RuleOverride>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows = sqlx::query_as::<_, RuleOverride>(OVERRIDES_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The newest `stream_id` of the account's rows, 0 when it has none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn latest_stream_id<'e, E>(executor: E, user_id: Uuid) -> AppResult<i64>
where
    E: Executor<'e, Database = Postgres>,
{
    let latest = sqlx::query_scalar::<_, i64>(LATEST_SQL)
        .bind(user_id)
        .fetch_one(executor)
        .await?;
    Ok(latest)
}

/// Writes `rule` of `kind` for the account, replacing a rule with the same ID.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert_rule<'e, E>(
    executor: E,
    user_id: Uuid,
    kind: Kind,
    rule: &StoredRule,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(UPSERT_RULE_SQL)
        .bind(user_id)
        .bind(kind.as_str())
        .bind(&rule.rule_id)
        .bind(kind.priority_class())
        .bind(rule.ordering)
        .bind(&rule.conditions)
        .bind(&rule.actions)
        .bind(rule.pattern.as_deref())
        .bind(rule.enabled)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Writes the account's change to the default rule `rule_id`.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert_override<'e, E>(
    executor: E,
    user_id: Uuid,
    change: &RuleOverride,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(UPSERT_OVERRIDE_SQL)
        .bind(user_id)
        .bind(&change.rule_id)
        .bind(change.enabled)
        .bind(change.actions.as_ref())
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

    /// A `content` rule of `rule_id` at `ordering`.
    fn rule(rule_id: &str, ordering: i32) -> StoredRule {
        StoredRule {
            kind: Kind::Content.as_str().to_owned(),
            rule_id: rule_id.to_owned(),
            ordering,
            conditions: serde_json::json!([]),
            actions: serde_json::json!(["notify"]),
            pattern: Some("hello".to_owned()),
            enabled: true,
        }
    }

    /// Kinds round-trip through their names and rank by priority class.
    #[test]
    fn kinds_parse_and_rank() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.as_str()), Some(kind), "{kind:?}");
        }
        assert_eq!(Kind::parse("global"), None, "not a kind");
        assert!(
            Kind::Override.priority_class() > Kind::Underride.priority_class(),
            "override outranks underride"
        );
    }

    /// Writes are read back in order, and each write advances the stream position.
    #[tokio::test]
    async fn rules_and_overrides_round_trip_with_stream_ids() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "push_model").await;
        assert_eq!(
            latest_stream_id(db.pool(), user.id).await.unwrap(),
            0,
            "no rows, no position"
        );

        upsert_rule(db.pool(), user.id, Kind::Content, &rule("second", 2))
            .await
            .unwrap();
        upsert_rule(db.pool(), user.id, Kind::Content, &rule("first", 1))
            .await
            .unwrap();
        let after_rules = latest_stream_id(db.pool(), user.id).await.unwrap();
        let ids: Vec<String> = rules_for(db.pool(), user.id)
            .await
            .unwrap()
            .into_iter()
            .map(|stored| stored.rule_id)
            .collect();
        assert_eq!(ids, ["first", "second"], "lowest ordering first");

        let change = RuleOverride {
            rule_id: ".m.rule.master".to_owned(),
            enabled: Some(true),
            actions: None,
        };
        upsert_override(db.pool(), user.id, &change).await.unwrap();
        let after_override = latest_stream_id(db.pool(), user.id).await.unwrap();
        assert!(
            after_override > after_rules,
            "an override advances the position"
        );
        assert_eq!(
            overrides_for(db.pool(), user.id).await.unwrap(),
            [change],
            "the override reads back"
        );

        upsert_rule(db.pool(), user.id, Kind::Content, &rule("first", 1))
            .await
            .unwrap();
        assert!(
            latest_stream_id(db.pool(), user.id).await.unwrap() > after_override,
            "rewriting a rule advances the position"
        );
    }
}
