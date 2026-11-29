//! The receiving half of the Postgres bridge: the `LISTEN` session that
//! re-broadcasts other processes' wakeups to the local waiters.

use std::future::Future;

use sqlx::{PgPool, postgres::PgListener};
use tokio::time::sleep;
use tracing::{debug, warn};

use super::{MatrixNotifier, NOTIFY_CHANNEL, RECONNECT_DELAY};

/// How one [`listen_session`] ended.
#[derive(Debug)]
enum SessionOutcome {
    /// The shutdown future resolved: the process is stopping.
    Shutdown,
    /// Connecting, `LISTEN`ing or receiving failed, or the connection was
    /// lost; the string is why, and [`run_wakeup_listener`] retries after
    /// [`RECONNECT_DELAY`].
    Disconnected(String),
}

/// One `LISTEN matrix_wakeups` session over its own connection from `pool`.
///
/// Each notification goes to [`MatrixNotifier::ingest`] until the session
/// fails or `shutdown` resolves.
async fn listen_session<F>(
    pool: &PgPool,
    notifier: &MatrixNotifier,
    mut shutdown: F,
) -> SessionOutcome
where
    F: Future<Output = ()> + Unpin,
{
    let mut listener = match PgListener::connect_with(pool).await {
        Ok(listener) => listener,
        Err(err) => return SessionOutcome::Disconnected(err.to_string()),
    };
    if let Err(err) = listener.listen(NOTIFY_CHANNEL).await {
        return SessionOutcome::Disconnected(err.to_string());
    }
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => return SessionOutcome::Shutdown,
            notification = listener.try_recv() => match notification {
                Ok(Some(note)) => notifier.ingest(note.payload()),
                Ok(None) => {
                    return SessionOutcome::Disconnected(
                        "the listener connection was lost".to_owned(),
                    );
                }
                Err(err) => return SessionOutcome::Disconnected(err.to_string()),
            },
        }
    }
}

/// Mirrors every wakeup the other processes send onto `notifier`'s local
/// bus until `shutdown` resolves.
///
/// The loop is a `PgListener` session on [`NOTIFY_CHANNEL`] that reconnects
/// one second after any session fails; envelopes tagged with this process'
/// id are dropped. It is started from [`crate::serve`] beside the streaming
/// hub's listener.
///
/// Delivery is at-most-once: a wakeup missed while every connection was down
/// is gone, and the waiter it was for wakes at its timeout instead.
pub async fn run_wakeup_listener<F>(pool: PgPool, notifier: MatrixNotifier, shutdown: F)
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    loop {
        match listen_session(&pool, &notifier, &mut shutdown).await {
            SessionOutcome::Shutdown => break,
            SessionOutcome::Disconnected(reason) => {
                warn!(%reason, "matrix wakeup listener session ended; reconnecting");
                tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    () = sleep(RECONNECT_DELAY) => {}
                }
            }
        }
    }
    debug!("matrix wakeup pg listener stopped");
}
