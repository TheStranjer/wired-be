//! Persisting the event of a client transaction so that a retry cannot send it twice.
//!
//! `/send`, `/redact` and server notices run a transaction the same way: they
//! hold it with [`lock_txn`](matrix_event_txn::lock_txn), answer the event
//! [`find_sent`](matrix_event_txn::find_sent) gives if there is one, and
//! otherwise build the event and hand it to [`persist_recorded`].

use chrono::Utc;
use tracing::warn;

use crate::{
    error::AppResult,
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
    },
    models::matrix_event_txn::{self, NewTxn, TxnKey},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// Records that `key` creates `event_id`; gives the event it was recorded with before, if any.
async fn reserve(state: &AppState, key: &TxnKey<'_>, event_id: &str) -> AppResult<Option<String>> {
    let txn = NewTxn {
        user_id: key.user_id,
        device_id: key.device_id,
        txn_id: key.txn_id,
        event_id,
        inserted_at: Utc::now(),
        scope: key.scope,
    };
    if matrix_event_txn::insert(&state.db, &txn).await? {
        return Ok(None);
    }
    matrix_event_txn::get(&state.db, key.user_id, key.device_id, key.scope, key.txn_id).await
}

/// Takes back the record of `key`, whose event was not sent.
///
/// A failure costs a log line, so the caller still answers why nothing was
/// sent; [`find_sent`](matrix_event_txn::find_sent) drops the leftover row.
async fn forget(state: &AppState, key: &TxnKey<'_>) {
    let deleted =
        matrix_event_txn::delete(&state.db, key.user_id, key.device_id, key.scope, key.txn_id)
            .await;
    if let Err(error) = deleted {
        warn!(%error, "could not forget the transaction of an unsent Matrix event");
    }
}

/// Persists `pdu`, recording its transaction `txn` before the event can be seen.
///
/// `/sync` is woken by the persist, so the record must be there by then.
/// `judge` says what the outcome means to the caller; when it, or the persist,
/// fails, the record is taken back. Without a `txn` nothing is recorded.
/// Returns the event ID to answer with.
///
/// # Errors
///
/// What [`persist_event`] or `judge` fails with.
pub(in crate::matrix) async fn persist_recorded<J>(
    state: &AppState,
    txn: Option<&TxnKey<'_>>,
    pdu: &Pdu,
    judge: J,
) -> Result<String, MatrixError>
where
    J: FnOnce(PersistOutcome) -> Result<String, MatrixError> + Send,
{
    if let Some(key) = txn
        && let Some(first) = reserve(state, key, &pdu.event_id).await?
    {
        return Ok(first);
    }
    let sent = persist_event(state, pdu.version, pdu, PersistOptions::default())
        .await
        .map_err(MatrixError::from)
        .and_then(judge);
    if sent.is_err()
        && let Some(key) = txn
    {
        forget(state, key).await;
    }
    sent
}
