//! Running one `/sync`: the computation and the wait for news.
//!
//! A request with a `since` and a `timeout` that finds nothing new parks on
//! the [`MatrixNotifier`] until a wakeup names the user or one of their rooms,
//! or the timeout ends, and then computes the answer once more. The [`Waiter`]
//! subscribes *before* the first computation, so a send that commits while
//! that computation runs wakes the wait instead of being lost between the
//! computation and the park. An initial sync, a `timeout` of 0 and a server
//! without a notifier never wait.

use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use chrono::Utc;
#[cfg(test)]
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    context::SyncContext,
    notifier::{MatrixNotifier, WakeReason},
    request::SyncParams,
    response::{SyncResponse, build_response},
    token::StreamPositions,
};
use crate::{
    error::AppError,
    matrix::{
        ephemeral::presence::Presence,
        error::MatrixError,
        events::render::Requester,
        ignored_users::{ignored_users, list_changed},
    },
    models::matrix_room_state,
    state::AppState,
};

/// A wait for news that is already subscribed.
pub struct Waiter<'a> {
    /// How the wait ended, when the first poll already ended it.
    early: Option<WakeReason>,
    /// The wait itself, polled once so that its subscription exists.
    wait: Pin<Box<dyn Future<Output = WakeReason> + Send + 'a>>,
    /// Test support: told when [`Waiter::wake`] starts waiting.
    #[cfg(test)]
    parked: &'a Notify,
}

impl fmt::Debug for Waiter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waiter")
            .field("early", &self.early)
            .finish_non_exhaustive()
    }
}

impl<'a> Waiter<'a> {
    /// Subscribes to wakeups for `user` and `rooms`, for at most `timeout`.
    ///
    /// Wakeups sent from now on are seen by [`Waiter::wake`].
    #[must_use]
    pub fn register(
        notifier: &'a MatrixNotifier,
        user: &'a str,
        rooms: &'a [String],
        timeout: Duration,
    ) -> Self {
        let mut wait = Box::pin(notifier.wait_for_change(user, rooms, timeout));
        let mut cx = Context::from_waker(Waker::noop());
        let early = match wait.as_mut().poll(&mut cx) {
            Poll::Ready(reason) => Some(reason),
            Poll::Pending => None,
        };
        Self {
            early,
            wait,
            #[cfg(test)]
            parked: notifier.parked(),
        }
    }

    /// Waits for the first wakeup that names the user or a room, or the timeout.
    pub async fn wake(self) -> WakeReason {
        #[cfg(test)]
        self.parked.notify_one();
        match self.early {
            Some(reason) => reason,
            None => self.wait.await,
        }
    }
}

/// One computation of the answer for `requester`, at the current positions.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) on a database failure; the errors of the
/// sections otherwise.
pub async fn compute(
    state: &AppState,
    user: Uuid,
    requester: Requester<'_>,
    params: &SyncParams,
) -> Result<SyncResponse, MatrixError> {
    let now = StreamPositions::current(&state.db)
        .await
        .map_err(AppError::from)?;
    let ignored = ignored_users(&state.db, requester.user_id).await?;
    let ignore_list_changed = match params.since {
        Some(since) => {
            list_changed(
                &state.db,
                requester.user_id,
                since.account_data,
                now.account_data,
            )
            .await?
        }
        None => false,
    };
    let ctx = SyncContext {
        state,
        user,
        user_id: requester.user_id,
        device_id: requester.device_id,
        since: params.since,
        now,
        filter: &params.filter,
        full_state: params.full_state,
        now_ms: Utc::now().timestamp_millis(),
        ignored: &ignored,
        ignore_list_changed,
    };
    build_response(&ctx).await
}

/// Tells the presence component that the user synced, with the presence they set.
async fn note_presence(
    state: &AppState,
    user_id: &str,
    params: &SyncParams,
) -> Result<(), MatrixError> {
    if let Some(presence) = Presence::from_state(state) {
        presence
            .record_sync_activity(user_id, params.set_presence, Utc::now())
            .await?;
    }
    Ok(())
}

/// Answers a sync request: the news since `params.since`, waiting for some if there is none.
///
/// # Errors
///
/// As [`compute`], and the database errors of the presence hook.
pub async fn run_sync(
    state: &AppState,
    user: Uuid,
    requester: Requester<'_>,
    params: &SyncParams,
) -> Result<SyncResponse, MatrixError> {
    note_presence(state, requester.user_id, params).await?;
    let waits = params.since.is_some() && !params.timeout.is_zero();
    let notifier = state
        .matrix
        .as_deref()
        .map(|matrix| &matrix.notifier)
        .filter(|_| waits);
    let rooms = if notifier.is_some() {
        matrix_room_state::rooms_for_user(&state.db, requester.user_id, "join").await?
    } else {
        Vec::new()
    };
    let waiter = notifier
        .map(|notifier| Waiter::register(notifier, requester.user_id, &rooms, params.timeout));
    let first = compute(state, user, requester, params).await?;
    let Some(waiter) = waiter else {
        return Ok(first);
    };
    if !first.is_empty() {
        return Ok(first);
    }
    let _reason = waiter.wake().await;
    compute(state, user, requester, params).await
}
