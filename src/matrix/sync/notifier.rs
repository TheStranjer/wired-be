//! The [`MatrixNotifier`]: wakes `/sync` requests that wait for news.
//!
//! `/sync` long-polls: a request with a `timeout` parks until something
//! changes for its user or one of its rooms, or until the timeout runs out.
//! `WiredBE` can run several app processes, so a change made in one must wake
//! the waiters of the others. This follows the streaming
//! [`Hub`](crate::streaming::hub::Hub) (`docs/ARCHITECTURE.md` decision 11):
//! a local [`tokio::sync::broadcast`] channel every waiter reads, plus the
//! `matrix_wakeups` Postgres `NOTIFY` channel that carries wakeups to and
//! from the other processes.
//!
//! [`MatrixNotifier::notify`] wakes the local waiters and bridges the wakeup
//! outward in one call; [`run_wakeup_listener`] is the receiving half,
//! started from [`crate::serve`] beside the streaming listener. Every
//! envelope carries the publishing process' random id, and a process' own
//! listener drops its own envelopes, because [`MatrixNotifier::notify`]
//! already woke the local waiters.
//!
//! Postgres caps a `NOTIFY` payload at 8 kB. A wakeup whose envelope is
//! larger than [`MAX_NOTIFY_BYTES`] is replaced by a "wake everyone" marker:
//! every waiter wakes, finds nothing new if the change was not for it, and
//! parks again, which costs a spurious pass and never a missed wakeup.
//!
//! Synapse's equivalent is `synapse/notifier.py` (`Notifier`), which keeps a
//! `user_to_user_stream` map and notifies other workers over replication.

mod listener;

use std::{collections::HashSet, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::{runtime::Handle, sync::broadcast};
use tracing::{debug, warn};
use uuid::Uuid;

pub use self::listener::run_wakeup_listener;

/// Capacity of a [`MatrixNotifier`]'s local broadcast channel.
///
/// A waiter that falls this far behind is treated as woken, never blocked.
pub const BROADCAST_CAPACITY: usize = 1_024;
/// The Postgres `NOTIFY` channel the notifiers bridge wakeups over.
pub const NOTIFY_CHANNEL: &str = "matrix_wakeups";
/// Largest serialized envelope [`MatrixNotifier::notify`] puts in a `NOTIFY`.
///
/// PostgreSQL's own cap is 8 kB; the margin below it keeps an envelope that
/// grew between measuring and sending inside it anyway.
pub const MAX_NOTIFY_BYTES: usize = 7_500;
/// Delay [`run_wakeup_listener`] waits before re-opening a failed or lost
/// `LISTEN` session.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// What changed: the users and rooms whose waiters should wake.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wakeup {
    /// User ids (`@alice:example.org`) with something new.
    pub users: Vec<String>,
    /// Room ids (`!room:example.org`) with something new.
    pub rooms: Vec<String>,
}

/// Why [`MatrixNotifier::wait_for_change`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// A wakeup named the user or one of the rooms (or everyone).
    Woken,
    /// The timeout ran out with nothing new.
    TimedOut,
}

/// A wakeup as it travels: the targets, or the wake-everyone marker.
#[derive(Debug, Clone, Default)]
struct Signal {
    /// Wake every waiter, whoever it is for.
    everyone: bool,
    /// The users and rooms to wake when `everyone` is not set.
    wakeup: Wakeup,
}

impl Signal {
    /// The marker that wakes every waiter.
    fn everyone() -> Self {
        Self {
            everyone: true,
            wakeup: Wakeup::default(),
        }
    }

    /// Whether a waiter for `user` and `rooms` should wake.
    fn wakes(&self, user: &str, rooms: &HashSet<&str>) -> bool {
        self.everyone
            || self.wakeup.users.iter().any(|named| named.as_str() == user)
            || self
                .wakeup
                .rooms
                .iter()
                .any(|named| rooms.contains(named.as_str()))
    }
}

/// The JSON envelope `NOTIFY` carries.
///
/// `users`, `rooms` and `everyone` default when absent, so a marker needs
/// only the process id.
#[derive(Debug, Deserialize, Serialize)]
struct Envelope {
    /// The id of the process that published this envelope.
    process: Uuid,
    /// [`Signal::everyone`].
    #[serde(default)]
    everyone: bool,
    /// [`Wakeup::users`].
    #[serde(default)]
    users: Vec<String>,
    /// [`Wakeup::rooms`].
    #[serde(default)]
    rooms: Vec<String>,
}

impl Envelope {
    /// The envelope of `signal`, published by `process`.
    fn new(process: Uuid, signal: &Signal) -> Self {
        Self {
            process,
            everyone: signal.everyone,
            users: signal.wakeup.users.clone(),
            rooms: signal.wakeup.rooms.clone(),
        }
    }

    /// The signal this envelope describes.
    fn into_signal(self) -> Signal {
        Signal {
            everyone: self.everyone,
            wakeup: Wakeup {
                users: self.users,
                rooms: self.rooms,
            },
        }
    }
}

/// The text to `NOTIFY` for `signal`: its envelope, or the wake-everyone
/// marker when the envelope is over [`MAX_NOTIFY_BYTES`].
fn notification_text(process: Uuid, signal: &Signal) -> Result<String, serde_json::Error> {
    let text = serde_json::to_string(&Envelope::new(process, signal))?;
    if text.len() <= MAX_NOTIFY_BYTES {
        return Ok(text);
    }
    serde_json::to_string(&Envelope::new(process, &Signal::everyone()))
}

/// Sends `text` on [`NOTIFY_CHANNEL`].
async fn notify_text(db: &PgPool, text: &str) -> Result<(), sqlx::Error> {
    let _result = sqlx::query("SELECT pg_notify($1, $2)")
        .bind(NOTIFY_CHANNEL)
        .bind(text)
        .execute(db)
        .await?;
    Ok(())
}

/// Bridges `signal` to the other processes over `NOTIFY`.
async fn bridge(db: &PgPool, process: Uuid, signal: &Signal) -> Result<(), String> {
    let text = notification_text(process, signal).map_err(|err| err.to_string())?;
    notify_text(db, &text).await.map_err(|err| err.to_string())
}

/// The in-process wakeup bus, shared through
/// [`MatrixState`](crate::matrix::state_handle::MatrixState).
///
/// A notifier is cheap to clone; every clone is the same bus.
#[derive(Clone, Debug)]
pub struct MatrixNotifier {
    /// The one local fan-out channel; waiters subscribe per wait.
    tx: broadcast::Sender<Arc<Signal>>,
    /// The pool the `NOTIFY` bridge writes to.
    db: PgPool,
    /// This process' identity, tagged into every envelope it publishes and
    /// dropped by the listener so the origin never wakes twice.
    process: Uuid,
    /// Test support: see [`MatrixNotifier::parked`].
    #[cfg(test)]
    parked: Arc<Notify>,
}

impl MatrixNotifier {
    /// An empty notifier bridged over `db`.
    #[must_use]
    pub fn new(db: &PgPool) -> Self {
        let (tx, _receiver) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            tx,
            db: db.clone(),
            process: Uuid::now_v7(),
            #[cfg(test)]
            parked: Arc::default(),
        }
    }

    /// Test support: signalled when a `/sync` on this bus starts waiting for news.
    ///
    /// A test with a paused clock awaits this before it advances time, so that
    /// the clock never moves under the queries that come before the wait.
    #[cfg(test)]
    pub(super) fn parked(&self) -> &Notify {
        &self.parked
    }

    /// Wakes the local waiters `wakeup` names, then bridges it to the other
    /// processes over `NOTIFY` [`NOTIFY_CHANNEL`].
    ///
    /// The bridge runs on a spawned task, so a failure costs a log line and
    /// never the local wakeup. Without a tokio runtime around there is
    /// nothing to spawn on, and the wakeup stays local.
    pub fn notify(&self, wakeup: Wakeup) {
        let signal = Arc::new(Signal {
            everyone: false,
            wakeup,
        });
        self.deliver_local(&signal);
        let Ok(handle) = Handle::try_current() else {
            warn!("matrix wakeup sent outside a tokio runtime; it was not bridged");
            return;
        };
        let db = self.db.clone();
        let process = self.process;
        let _task = handle.spawn(async move {
            if let Err(err) = bridge(&db, process, &signal).await {
                warn!(%err, "matrix wakeup bridge failed");
            }
        });
    }

    /// Hands `signal` to every local waiter.
    fn deliver_local(&self, signal: &Arc<Signal>) {
        if self.tx.send(Arc::clone(signal)).is_err() {
            debug!("matrix wakeup sent with no local waiters");
        }
    }

    /// Re-broadcasts one inbound `NOTIFY` payload to the local waiters,
    /// called by [`run_wakeup_listener`] for every notification it receives.
    ///
    /// An envelope tagged with this notifier's own process id is dropped,
    /// since [`notify`](Self::notify) already woke the local waiters; so is
    /// one that is not JSON or not in the envelope shape. Each costs a log
    /// line, nothing else.
    fn ingest(&self, raw: &str) {
        let envelope: Envelope = match serde_json::from_str(raw) {
            Ok(envelope) => envelope,
            Err(err) => {
                warn!(%err, "dropping unparseable matrix wakeup envelope");
                return;
            }
        };
        if envelope.process == self.process {
            debug!("dropping matrix wakeup envelope published by this process");
            return;
        }
        self.deliver_local(&Arc::new(envelope.into_signal()));
    }

    /// Waits until a wakeup names `user` or one of `rooms`, or until
    /// `timeout` passes.
    ///
    /// The wait subscribes when it is first polled, so a wakeup sent before
    /// that is not seen: a `/sync` handler checks the database after the
    /// wait returns (and may do so before it, too). A waiter that falls
    /// behind the channel is told it was woken, which only costs a spurious
    /// pass.
    pub async fn wait_for_change(
        &self,
        user: &str,
        rooms: &[String],
        timeout: Duration,
    ) -> WakeReason {
        let mut rx = self.tx.subscribe();
        let rooms: HashSet<&str> = rooms.iter().map(String::as_str).collect();
        tokio::time::timeout(timeout, wake_when_named(&mut rx, user, &rooms))
            .await
            .unwrap_or(WakeReason::TimedOut)
    }
}

/// Reads `rx` until a signal names `user` or one of `rooms`.
///
/// A lagged or closed channel also ends the wait: waking early rather than
/// risking sleeping through a change.
async fn wake_when_named(
    rx: &mut broadcast::Receiver<Arc<Signal>>,
    user: &str,
    rooms: &HashSet<&str>,
) -> WakeReason {
    while let Ok(signal) = rx.recv().await {
        if signal.wakes(user, rooms) {
            break;
        }
    }
    WakeReason::Woken
}

#[cfg(test)]
mod tests;
