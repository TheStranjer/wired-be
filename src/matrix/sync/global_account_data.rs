//! The global `account_data` events of a sync response.
//!
//! They are the user's global account data entries written after the
//! client's `account_data` position, and `m.push_rules`: the user's whole
//! ruleset when it changed after the client's `push_rules` position, and
//! always on an initial sync. The filter's `account_data` applies to all.

use ruma::UserId;
use serde_json::{Value, json};

use super::{account_data::account_data_since, context::SyncContext};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        push::rules::{changed_since, ruleset_for_account, ruleset_json},
    },
};

/// The `m.push_rules` event, when the ruleset is to be sent in this sync.
async fn push_rules_event(ctx: &SyncContext<'_>) -> Result<Option<Value>, MatrixError> {
    let user_id = UserId::parse(ctx.user_id)
        .map_err(|_err| MatrixError::unknown("The user ID is not a valid Matrix user ID"))?;
    let ruleset = match ctx.since {
        None => Some(ruleset_for_account(&ctx.state.db, ctx.user, &user_id).await?),
        Some(since) => changed_since(&ctx.state.db, ctx.user, &user_id, since.push_rules).await?,
    };
    ruleset
        .as_ref()
        .map(|rules| {
            ruleset_json(rules)
                .map(|global| json!({"type": "m.push_rules", "content": {"global": global}}))
        })
        .transpose()
}

/// The global `account_data` events.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails or the push
/// rules cannot be read.
pub async fn build_global_account_data(ctx: &SyncContext<'_>) -> Result<Vec<Value>, MatrixError> {
    let since = ctx.since.map_or(0, |token| token.account_data);
    let mut events = account_data_since(&ctx.state.db, ctx.user_id, since)
        .await
        .map_err(AppError::from)?
        .global;
    events.extend(push_rules_event(ctx).await?);
    Ok(ctx.filter.account_data.filter_events(events))
}
