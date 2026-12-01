//! What Matrix does when something happens to a `WiredBE` account.
//!
//! The Matrix adapter's `on_account_event` hands each
//! [`AccountEvent`](crate::protocols::events::AccountEvent) to this module.
//! The hook runs after the change committed, so a failure here is logged and
//! changes nothing; anything that touches the network or many rows is a job
//! on `matrix_background`.
//!
//! | Event | Matrix does |
//! |---|---|
//! | `Registered` | nothing: the identity was claimed at registration |
//! | `PasswordChanged` | nothing: the password endpoints already revoke what they must |
//! | `ProfileChanged` | queues [`KIND_PROFILE_FANOUT`], which sends a fresh join event to each joined room |
//! | `Suspended` / `Unsuspended` | sets / clears `matrix_accounts.suspended_at` |
//! | `Deactivated` | queues [`KIND_DEPART`] |
//! | `Reactivated` | clears `matrix_accounts.deactivated_at`; no room is rejoined |
//! | `Deleted` | queues [`KIND_DEPART`] with `erase` set |
//!
//! # Profile fan-out
//!
//! [`fanout`] re-sends the user's `m.room.member` join event, with the
//! current `displayname` and `avatar_url`, to every room they are joined to.
//! One run handles [`ROOMS_PER_RUN`] rooms in room-ID order and enqueues the
//! next run, carrying the last room it did, for the rest. A room whose member
//! event already carries the profile is skipped, so a repeat is harmless. An
//! avatar change reaches Matrix late (the avatar sync copies the file first),
//! so the avatar sync queues a fan-out of its own when it changes the `mxc://`.
//!
//! # Departure
//!
//! [`departure`] is the job behind deactivation and deletion. It sets
//! `deactivated_at` (and `erased` for a deletion), leaves every joined room,
//! rejects every invite, and deletes every device with its keys and token.
//! Each step can run again and finds its work done, which the `users.delete`
//! job needs: it retries the `Deleted` hook until every protocol succeeds.
//! The leave events carry no `displayname` or `avatar_url`, and an erased
//! account's `matrix_profiles` row is deleted, so the profile appears in no
//! later member event.

pub mod departure;
pub mod fanout;
#[cfg(test)]
mod tests;

use serde_json::Value;
use tracing::debug;

pub use self::{
    departure::{KIND_DEPART, handle_depart},
    fanout::{KIND_PROFILE_FANOUT, ROOMS_PER_RUN, handle_profile_fanout},
};
use crate::{
    error::{AppError, AppResult},
    jobs::QUEUE_MATRIX_BACKGROUND,
    models::{
        job::{NewJob, enqueue},
        matrix_account::{self, MatrixAccount},
        user::User,
    },
    protocols::matrix::matrix_user_id,
    state::AppState,
};

/// Puts a job of `kind` with `args` on `matrix_background`.
async fn queue(state: &AppState, kind: &str, args: Value) -> AppResult<()> {
    let job = NewJob {
        queue: QUEUE_MATRIX_BACKGROUND,
        kind,
        args,
        run_at: None,
        max_attempts: None,
        unique_key: None,
    };
    enqueue(&state.db, job).await.map(drop)
}

/// The Matrix full user ID of `account`.
fn full_id(state: &AppState, account: &MatrixAccount) -> AppResult<String> {
    matrix_user_id(&state.config.matrix, &account.localpart)
        .map(|id| id.to_string())
        .ok_or_else(|| AppError::Internal("a stored Matrix localpart is not valid".to_owned()))
}

/// Queues the profile fan-out of `user`, unless they have no live Matrix account.
///
/// # Errors
///
/// Any database failure while reading the account or writing the job.
pub async fn queue_profile_fanout(state: &AppState, user: &User) -> AppResult<()> {
    let account = matrix_account::get(&state.db, user.id).await?;
    if account.is_none_or(|found| found.deactivated_at.is_some()) {
        debug!(user_id = %user.id, "no live Matrix account, so no profile to send");
        return Ok(());
    }
    queue(state, KIND_PROFILE_FANOUT, fanout::first_args(user)).await
}

/// Queues the departure of `user` from Matrix: a deactivation, or a deletion when `erase` is set.
///
/// Does nothing for an account without a Matrix identity.
///
/// # Errors
///
/// Any database failure while reading the account or writing the job.
pub async fn queue_departure(state: &AppState, user: &User, erase: bool) -> AppResult<()> {
    let Some(account) = matrix_account::get(&state.db, user.id).await? else {
        debug!(user_id = %user.id, "no Matrix account, so nothing to leave");
        return Ok(());
    };
    let args = departure::args(user, &full_id(state, &account)?, erase);
    queue(state, KIND_DEPART, args).await
}
