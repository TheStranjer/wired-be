//! Matrix presence of local users.
//!
//! A user is `online`, `unavailable` or `offline`, with an optional status
//! message, the time since they were last active and whether they are active
//! now. They set it explicitly (`PUT /presence/{userId}/status`) or by
//! syncing (`/sync?set_presence=`, through [`Presence::record_sync_activity`]).
//! Other users see it in the top-level `presence` section of `/sync`, read by
//! [`Presence::presence_since`], when they share a room with the user.
//!
//! Two timeouts keep the state honest, both applied by [`Presence::sweep`],
//! which the periodic [`handle_sweep`] job runs every [`SWEEP_INTERVAL`]:
//!
//! - an `online` user who has been idle for [`IDLE_TIMEOUT`] becomes
//!   `unavailable`;
//! - a user whose last sync or set was [`SYNC_TIMEOUT`] ago becomes `offline`.
//!
//! Every method takes the time as a parameter, so tests drive the clock.
//! With `MATRIX_PRESENCE` off nothing is stored and no event is produced.
//!
//! Synapse's equivalent is `synapse/handlers/presence.py`; the timers here are
//! its `IDLE_TIMER` and `SYNC_ONLINE_TIMEOUT`, simplified: there is one
//! database row per user instead of an in-memory state with batched
//! persistence.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tracing::debug;

use self::outbound::Urgency;
use crate::{
    config::MatrixConfig,
    error::AppResult,
    jobs::{
        AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        scheduler::PeriodicJob,
    },
    matrix::{
        appservice::{
            AppServiceRegistry,
            ephemeral::{presence_changed, wanted},
        },
        federation::sender::Sender,
        sync::notifier::{MatrixNotifier, Wakeup},
    },
    models::matrix_presence::{self, MatrixPresence, PresenceWrite},
    state::AppState,
};

pub mod outbound;
#[cfg(test)]
mod tests;

/// How long an `online` user may be idle before they become `unavailable`.
pub const IDLE_TIMEOUT: Duration = Duration::from_mins(5);
/// How long after a user's last sync or set they become `offline`.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the sweep applies the two timeouts.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// The job kind of the presence sweep, run on `matrix_background`.
pub const KIND_SWEEP: &str = "matrix.presence_sweep";

/// A presence state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresenceState {
    /// The user is available.
    Online,
    /// The user is away or idle.
    Unavailable,
    /// The user is not connected.
    Offline,
}

impl PresenceState {
    /// The state called `name` on the wire, or `None` for any other text.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "online" => Some(Self::Online),
            "unavailable" => Some(Self::Unavailable),
            "offline" => Some(Self::Offline),
            _ => None,
        }
    }

    /// The state's name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Unavailable => "unavailable",
            Self::Offline => "offline",
        }
    }
}

/// The presence component: the database, the notifier and the settings it needs.
#[derive(Clone, Copy, Debug)]
pub struct Presence<'a> {
    /// The database holding `matrix_presence` and the memberships.
    pub db: &'a PgPool,
    /// Wakes the `/sync` requests of the users a change concerns.
    pub notifier: &'a MatrixNotifier,
    /// The Matrix settings: whether presence is on, and the server name.
    pub config: &'a MatrixConfig,
    /// Queues a change for the other servers; `None` sends nothing to them.
    pub sender: Option<Sender<'a>>,
    /// The application services pushed a change; `None` pushes nothing.
    pub app_services: Option<&'a AppServiceRegistry>,
}

impl<'a> Presence<'a> {
    /// The component over `db`, `notifier` and `config`, with no federation.
    #[must_use]
    pub const fn new(
        db: &'a PgPool,
        notifier: &'a MatrixNotifier,
        config: &'a MatrixConfig,
    ) -> Self {
        Self {
            db,
            notifier,
            config,
            sender: None,
            app_services: None,
        }
    }

    /// This component pushing its changes to the application services of `registry`.
    #[must_use]
    pub const fn with_app_services(mut self, registry: &'a AppServiceRegistry) -> Self {
        self.app_services = Some(registry);
        self
    }

    /// This component sending its changes to other servers through `sender`.
    #[must_use]
    pub const fn with_sender(mut self, sender: Sender<'a>) -> Self {
        self.sender = Some(sender);
        self
    }

    /// The component over `state`, or `None` when Matrix is not loaded.
    #[must_use]
    pub fn from_state(state: &'a AppState) -> Option<Self> {
        state.matrix.as_deref().map(|matrix| {
            Self::new(&state.db, &matrix.notifier, &state.config.matrix)
                .with_sender(Sender::new(
                    &state.db,
                    &matrix.federation,
                    &matrix.federation_permits,
                ))
                .with_app_services(&matrix.app_services)
        })
    }

    /// Whether presence is on (`MATRIX_PRESENCE`).
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.config.presence.get()
    }

    /// Sets `user`'s presence as they asked, at `now`.
    ///
    /// `status_msg` replaces the stored message; `None` keeps it and an empty
    /// text clears it. Going `online` counts as activity. Does nothing when
    /// presence is off.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn set_state(
        &self,
        user: &str,
        state: PresenceState,
        status_msg: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        if !self.enabled() {
            return Ok(());
        }
        self.write_activity(user, state, status_msg, now).await
    }

    /// Records that `user` synced with `set_presence`, at `now`.
    ///
    /// `online` and `unavailable` set that state and refresh the user's
    /// last sync; `offline` leaves the presence alone, so the user times out
    /// like one who stopped syncing. A client that omits the parameter means
    /// `online`. Does nothing when presence is off.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn record_sync_activity(
        &self,
        user: &str,
        set_presence: PresenceState,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        if !self.enabled() || set_presence == PresenceState::Offline {
            return Ok(());
        }
        self.write_activity(user, set_presence, None, now).await
    }

    /// Stores `user`'s new state and announces it when others can see a difference.
    async fn write_activity(
        &self,
        user: &str,
        state: PresenceState,
        status_msg: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<()> {
        let previous = matrix_presence::get(self.db, user).await?;
        let status = merged_status(previous.as_ref(), status_msg);
        let online = state == PresenceState::Online;
        let last_active = previous
            .as_ref()
            .filter(|_| !online)
            .map_or(now, |row| row.last_active_ts);
        let changed = previous.as_ref().is_none_or(|row| {
            row.state != state.as_str()
                || row.status_msg != status
                || row.currently_active != online
        });
        let visible = previous
            .as_ref()
            .is_none_or(|row| row.state != state.as_str() || row.status_msg != status);
        let write = PresenceWrite {
            user_id: user,
            state: state.as_str(),
            status_msg: status.as_deref(),
            last_active_ts: last_active,
            last_user_sync_ts: Some(now),
            currently_active: online,
            bump_stream: changed,
        };
        matrix_presence::upsert(self.db, &write).await?;
        if changed {
            self.announce(user, now, Urgency::of(visible)).await?;
        }
        Ok(())
    }

    /// Queues `user`'s presence, as of `now`, for the application services that want it.
    async fn push_to_app_services(&self, user: &str, now: DateTime<Utc>) -> AppResult<()> {
        if let Some(registry) = self.app_services
            && wanted(registry)
        {
            let content = self.content_of(user, now).await?;
            presence_changed(self.db, registry, user, &content).await;
        }
        Ok(())
    }

    /// Tells the users who can see `user`'s presence, and other servers, that it changed at `now`.
    async fn announce(&self, user: &str, now: DateTime<Utc>, urgency: Urgency) -> AppResult<()> {
        let mut users = matrix_presence::peers(self.db, user, &self.config.server_name).await?;
        users.push(user.to_owned());
        self.notifier.notify(Wakeup {
            users,
            rooms: Vec::new(),
        });
        self.push_to_app_services(user, now).await?;
        self.on_presence_changed(user, now, urgency).await
    }

    /// The `m.presence` content of `user` at `now`.
    ///
    /// A user with no stored presence is `offline`. With presence off,
    /// everyone is.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn content_of(&self, user: &str, now: DateTime<Utc>) -> AppResult<Value> {
        if !self.enabled() {
            return Ok(offline_content());
        }
        let row = matrix_presence::get(self.db, user).await?;
        Ok(row.map_or_else(offline_content, |stored| content(&stored, now)))
    }

    /// Whether `viewer` may read `target`'s presence: it is their own, or they share a room.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn can_see(&self, viewer: &str, target: &str) -> AppResult<bool> {
        if viewer == target {
            return Ok(true);
        }
        matrix_presence::shares_room(self.db, viewer, target).await
    }

    /// The `m.presence` events `user` has not seen past stream position `since`, at `now`.
    ///
    /// The events are those of `user` and the users who share a room with
    /// them, oldest first. The position is the one to pass next time:
    /// `since` when there is nothing new. With presence off there are no
    /// events and the position stays at `since`.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn presence_since(
        &self,
        user: &str,
        since: u64,
        now: DateTime<Utc>,
    ) -> AppResult<(Vec<Value>, u64)> {
        if !self.enabled() {
            return Ok((Vec::new(), since));
        }
        let after = i64::try_from(since).unwrap_or(i64::MAX);
        let rows = matrix_presence::changes_since(self.db, user, after).await?;
        let position = rows.last().map_or(since, |row| {
            u64::try_from(row.stream_id).unwrap_or(since).max(since)
        });
        let events = rows.iter().map(|row| event(row, now)).collect();
        Ok((events, position))
    }

    /// The `m.presence` events, at `now`, of the users who began to share a room with `user`.
    ///
    /// "Began" means a join in the room stream range `(after, up_to]`, by
    /// `user` or by the other user. It is a one-off report of their current
    /// presence, whether or not it changed in the range. With presence off
    /// there are none.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn newly_shared_since(
        &self,
        user: &str,
        range: (i64, i64),
        now: DateTime<Utc>,
    ) -> AppResult<Vec<Value>> {
        if !self.enabled() {
            return Ok(Vec::new());
        }
        let rows = matrix_presence::newly_shared(self.db, user, range.0, range.1).await?;
        Ok(rows.iter().map(|row| event(row, now)).collect())
    }

    /// Applies the idle and sync timeouts at `now`, returning how many users changed state.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn sweep(&self, now: DateTime<Utc>) -> AppResult<usize> {
        if !self.enabled() {
            return Ok(0);
        }
        let rows = matrix_presence::timed_out(
            self.db,
            now,
            IDLE_TIMEOUT.as_secs_f64(),
            SYNC_TIMEOUT.as_secs_f64(),
            &self.config.server_name,
        )
        .await?;
        let mut changed = 0_usize;
        for row in &rows {
            let Some(target) = due_state(row, now) else {
                continue;
            };
            if matrix_presence::demote(self.db, &row.user_id, &row.state, target.as_str()).await? {
                self.announce(&row.user_id, now, Urgency::Immediate).await?;
                changed = changed.saturating_add(1);
            }
        }
        Ok(changed)
    }
}

/// The status message to store after a change that may give a new one.
///
/// A given message replaces the old one, an empty one clears it, and no
/// message keeps the old one.
fn merged_status(previous: Option<&MatrixPresence>, given: Option<&str>) -> Option<String> {
    match given {
        Some("") => None,
        Some(message) => Some(message.to_owned()),
        None => previous.and_then(|row| row.status_msg.clone()),
    }
}

/// `duration` as a chrono delta; a duration too long for one is zero.
fn delta(duration: Duration) -> TimeDelta {
    TimeDelta::from_std(duration).unwrap_or_default()
}

/// The state a timeout moves `row` to at `now`, or `None` when none is due.
///
/// Silence comes first: a user not heard from for [`SYNC_TIMEOUT`] is `offline`
/// whatever their state. Otherwise an `online` user idle for [`IDLE_TIMEOUT`]
/// is `unavailable`.
fn due_state(row: &MatrixPresence, now: DateTime<Utc>) -> Option<PresenceState> {
    if row.state == PresenceState::Offline.as_str() {
        return None;
    }
    let last_heard = row.last_user_sync_ts.unwrap_or(row.last_active_ts);
    if now - last_heard >= delta(SYNC_TIMEOUT) {
        return Some(PresenceState::Offline);
    }
    let idle = now - row.last_active_ts >= delta(IDLE_TIMEOUT);
    (row.state == PresenceState::Online.as_str() && idle).then_some(PresenceState::Unavailable)
}

/// The content of a user who is offline and has nothing else to say.
fn offline_content() -> Value {
    json!({ "presence": PresenceState::Offline.as_str() })
}

/// The `m.presence` content of `row` at `now`.
fn content(row: &MatrixPresence, now: DateTime<Utc>) -> Value {
    let ago = (now - row.last_active_ts).num_milliseconds().max(0);
    let mut fields = Map::from_iter([
        ("presence".to_owned(), json!(row.state)),
        (
            "last_active_ago".to_owned(),
            json!(u64::try_from(ago).unwrap_or(0)),
        ),
        ("currently_active".to_owned(), json!(row.currently_active)),
    ]);
    fields.extend(
        row.status_msg
            .iter()
            .map(|message| ("status_msg".to_owned(), json!(message))),
    );
    Value::Object(fields)
}

/// The `m.presence` event of `row` at `now`, as it goes in a sync response.
fn event(row: &MatrixPresence, now: DateTime<Utc>) -> Value {
    json!({
        "type": "m.presence",
        "sender": row.user_id,
        "content": content(row, now),
    })
}

/// The periodic job that runs the presence sweep.
#[must_use]
pub const fn periodic_job() -> PeriodicJob {
    PeriodicJob {
        kind: KIND_SWEEP,
        queue: QUEUE_MATRIX_BACKGROUND,
        every: SWEEP_INTERVAL,
    }
}

/// The handler of [`KIND_SWEEP`]: one pass of both timeouts at the current time.
///
/// Without a loaded Matrix state there is nothing to sweep, and it succeeds.
/// A database failure is retried, and the next period sweeps again anyway.
pub fn handle_sweep(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        let Some(presence) = Presence::from_state(&state) else {
            return Ok(());
        };
        let now = Utc::now();
        let changed = presence
            .sweep(now)
            .await
            .job_retry("matrix presence sweep")?;
        let flushed = presence
            .flush_pending(now)
            .await
            .job_retry("matrix presence flush")?;
        debug!(changed, flushed, "matrix presence sweep done");
        Ok(())
    })
}
