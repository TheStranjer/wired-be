//! Catch-up mode: a server that was down is sent the latest events, not the backlog.
//!
//! A destination that has been failing for more than
//! [`CATCH_UP_AFTER_MS`], or holds more than [`CATCH_UP_QUEUE_LIMIT`] queued
//! PDUs, is switched to catch-up mode by [`Sender::catch_up_if_behind`]: its
//! PDU rows are deleted and no more are queued for it. The stream ordering of
//! the last event of each room it accepted is kept in
//! `matrix_destination_rooms` (see
//! [`matrix_destination_room`]), so [`Sender::catch_up`] can send, once the
//! destination is reachable again, only the forward extremities of each
//! shared room that this server sent and the destination lacks, at most
//! [`MAX_PDUS`] per transaction. The destination fetches the gaps itself with
//! `get_missing_events`. The destination then returns to normal mode.
//!
//! Reference: Synapse `PerDestinationQueue._catch_up_transmission_loop`.

use tracing::info;

use super::{
    CATCH_UP_AFTER_MS, CATCH_UP_QUEUE_LIMIT, MAX_PDUS, Outcome, SEND_PATH, Sender, transaction,
    transaction_id,
};
use crate::{
    error::AppResult,
    matrix::federation::client::FederationError,
    models::{
        matrix_destination::{self, MODE_CATCH_UP, MODE_NORMAL},
        matrix_destination_room, matrix_federation_outbox as outbox,
    },
};

impl Sender<'_> {
    /// Switches `destination` to catch-up mode if it is behind, and says whether it is in it.
    ///
    /// It is behind when it has been failing for more than
    /// [`CATCH_UP_AFTER_MS`] or holds more than [`CATCH_UP_QUEUE_LIMIT`]
    /// queued PDUs. The switch deletes the queued PDUs (EDUs are left to go
    /// stale) and logs `destination`, `mode` and `queued_dropped`.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn catch_up_if_behind(&self, destination: &str) -> AppResult<bool> {
        if matrix_destination::is_catching_up(self.pool, destination).await? {
            return Ok(true);
        }
        let now_ms = self.client.now_ms();
        let down_too_long = matrix_destination::get(self.pool, destination)
            .await?
            .is_some_and(|health| now_ms.saturating_sub(health.failure_ts) > CATCH_UP_AFTER_MS);
        if !down_too_long
            && outbox::count_pdus(self.pool, destination).await? <= CATCH_UP_QUEUE_LIMIT
        {
            return Ok(false);
        }
        let queued_dropped = outbox::drop_pdus(self.pool, destination).await?;
        matrix_destination::enter_catch_up(self.pool, destination, now_ms).await?;
        info!(
            destination,
            mode = MODE_CATCH_UP,
            queued_dropped,
            "federation destination switched to catch-up mode"
        );
        Ok(true)
    }

    /// Sends a catching-up `destination` the events it lacks, then returns it to normal mode.
    ///
    /// `None` when it is back in normal mode and the queue may be sent; the
    /// [`Outcome`] when the destination is backing off, a transaction
    /// failed or shutdown interrupted its retries, which leaves it in
    /// catch-up mode.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn catch_up(&self, destination: &str) -> AppResult<Option<Outcome>> {
        if let Some(wait) = self.client.backoff_remaining(destination).await {
            return Ok(Some(Outcome::Backoff(wait)));
        }
        loop {
            let events = matrix_destination_room::catch_up_events(
                self.pool,
                destination,
                self.client.server_name(),
                MAX_PDUS,
            )
            .await?;
            if events.is_empty() {
                break;
            }
            let ids: Vec<String> = events.into_iter().map(|event| event.event_id).collect();
            let now_ms = self.client.now_ms();
            let rows = transaction::pdu_rows(&ids);
            let txn =
                transaction::build(self.pool, self.client.server_name(), &rows, now_ms).await?;
            if txn.is_empty() {
                break;
            }
            let path = format!("{SEND_PATH}{}", transaction_id(now_ms));
            match self
                .client
                .put_json_retrying(destination, &path, &txn.body)
                .await
            {
                Ok(answer) => {
                    transaction::log_pdu_errors(destination, &answer);
                    matrix_destination_room::record_sent(self.pool, destination, &txn.event_ids)
                        .await?;
                }
                Err(FederationError::Interrupted) => return Ok(Some(Outcome::Interrupted)),
                Err(error) => return self.failed(destination, error).await.map(Some),
            }
        }
        matrix_destination::finish_catch_up(self.pool, destination, self.client.now_ms()).await?;
        info!(
            destination,
            mode = MODE_NORMAL,
            queued_dropped = 0_i64,
            "federation destination caught up; back to normal mode"
        );
        Ok(None)
    }
}
