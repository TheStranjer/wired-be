//! The `m.presence` EDU: presence updates of remote users.
//!
//! An EDU is `{push: [{user_id, presence, status_msg, last_active_ago,
//! currently_active}]}`. Each entry is taken only when its user is on the
//! origin that sent it and shares a joined room with a local user; it is then
//! stored in `matrix_presence`, like a local user's, and the local users who
//! share a room with them are woken. Anything else is ignored. With presence
//! off (`MATRIX_PRESENCE`) the whole EDU is.
//!
//! Remote presence is never passed on to other servers, and the presence sweep
//! leaves it alone: its server applies its timeouts.
//!
//! Sending is in
//! [`Presence::on_presence_changed`](crate::matrix::ephemeral::presence::Presence::on_presence_changed).

#[cfg(test)]
mod tests;

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use serde_json::Value;
use sqlx::PgPool;
use tracing::debug;

use super::EduHandler;
use crate::{
    config::MatrixConfig,
    error::AppResult,
    matrix::{
        appservice::ephemeral::{presence_changed, wanted},
        ephemeral::presence::{Presence, PresenceState},
        sync::notifier::{MatrixNotifier, Wakeup},
    },
    models::matrix_presence::{self, PresenceWrite},
    state::AppState,
};

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.presence";

/// What the handler needs to store and announce presence.
#[derive(Clone, Debug)]
struct Inbound {
    /// The database holding `matrix_presence` and the memberships.
    db: PgPool,
    /// Wakes the `/sync` requests of the local users a change concerns.
    notifier: MatrixNotifier,
    /// This server's name, which tells the local users from the remote ones.
    server_name: String,
    /// Whether presence is on (`MATRIX_PRESENCE`).
    enabled: bool,
}

/// One entry of an EDU's `push`, once checked.
#[derive(Debug)]
struct Entry<'a> {
    /// The remote user.
    user_id: &'a str,
    /// Their presence state.
    state: PresenceState,
    /// Their status message, if they have one.
    status_msg: Option<&'a str>,
    /// When they were last active.
    last_active_ts: DateTime<Utc>,
    /// Whether they are active now.
    currently_active: bool,
}

/// Takes `m.presence` EDUs.
///
/// Built with [`PresenceHandler::new`] it stores and announces presence; the
/// [`Default`] one has nothing to store with and ignores every EDU.
#[derive(Clone, Debug, Default)]
pub struct PresenceHandler {
    /// What it works with; `None` for the inert default.
    inbound: Option<Inbound>,
}

impl PresenceHandler {
    /// A handler storing into `db` and waking users through `notifier`, as `config` says.
    #[must_use]
    pub fn new(db: PgPool, notifier: MatrixNotifier, config: &MatrixConfig) -> Self {
        Self {
            inbound: Some(Inbound {
                db,
                notifier,
                server_name: config.server_name.clone(),
                enabled: config.presence.get(),
            }),
        }
    }

    /// Takes the EDU `content` that `origin` sent, as of `now`.
    ///
    /// # Errors
    ///
    /// The message of a database failure.
    pub async fn receive(
        &self,
        origin: &str,
        content: &Value,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        self.apply(origin, content, now).await.map(drop)
    }

    /// [`Self::receive`], returning the users whose presence changed.
    async fn apply(
        &self,
        origin: &str,
        content: &Value,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, String> {
        let mut changed = Vec::new();
        let Some(inbound) = &self.inbound else {
            return Ok(changed);
        };
        if !inbound.enabled {
            return Ok(changed);
        }
        let pushes = content
            .get("push")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for push in pushes {
            let Some(entry) = parse_entry(push, origin, now) else {
                debug!(
                    origin,
                    "ignored a presence entry that is not the origin's own"
                );
                continue;
            };
            let stored = inbound
                .store(&entry, now)
                .await
                .map_err(|err| err.to_string())?;
            if stored {
                changed.push(entry.user_id.to_owned());
            }
        }
        Ok(changed)
    }
}

impl Inbound {
    /// Stores `entry` and wakes the local users who share a room with its user.
    ///
    /// An entry about a user no local user shares a room with is dropped.
    /// Returns whether the stored presence changed.
    async fn store(&self, entry: &Entry<'_>, now: DateTime<Utc>) -> AppResult<bool> {
        let watchers = matrix_presence::peers(&self.db, entry.user_id, &self.server_name).await?;
        if watchers.is_empty() {
            debug!(
                user = entry.user_id,
                "ignored presence nobody here shares a room with"
            );
            return Ok(false);
        }
        let previous = matrix_presence::get(&self.db, entry.user_id).await?;
        let state = entry.state.as_str();
        let changed = previous.as_ref().is_none_or(|row| {
            row.state != state
                || row.status_msg.as_deref() != entry.status_msg
                || row.currently_active != entry.currently_active
        });
        let write = PresenceWrite {
            user_id: entry.user_id,
            state,
            status_msg: entry.status_msg,
            last_active_ts: entry.last_active_ts,
            last_user_sync_ts: Some(now),
            currently_active: entry.currently_active,
            bump_stream: changed,
        };
        matrix_presence::upsert(&self.db, &write).await?;
        if changed {
            self.notifier.notify(Wakeup {
                users: watchers,
                rooms: Vec::new(),
            });
        }
        Ok(changed)
    }
}

impl EduHandler for PresenceHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let now = Utc::now();
            let changed = self.apply(origin, content, now).await?;
            push_to_app_services(state, &changed, now).await
        })
    }
}

/// Queues the presence of the remote `users` for the application services that want it.
async fn push_to_app_services(
    state: &AppState,
    users: &[String],
    now: DateTime<Utc>,
) -> Result<(), String> {
    let Some(presence) = Presence::from_state(state) else {
        return Ok(());
    };
    let Some(registry) = presence.app_services.filter(|registry| wanted(registry)) else {
        return Ok(());
    };
    for user in users {
        let content = presence
            .content_of(user, now)
            .await
            .map_err(|err| err.to_string())?;
        presence_changed(&state.db, registry, user, &content).await;
    }
    Ok(())
}

/// The server part of the Matrix user ID `user_id`, or `None` when it is not one.
fn user_server(user_id: &str) -> Option<&str> {
    let (_localpart, server) = user_id.strip_prefix('@')?.split_once(':')?;
    Some(server)
}

/// The entry `push` makes, when it is about a user of `origin` and well formed.
fn parse_entry<'a>(push: &'a Value, origin: &str, now: DateTime<Utc>) -> Option<Entry<'a>> {
    let user_id = push.get("user_id")?.as_str()?;
    if !user_server(user_id)?.eq_ignore_ascii_case(origin) {
        return None;
    }
    let state = PresenceState::from_name(push.get("presence")?.as_str()?)?;
    let ago = push
        .get("last_active_ago")
        .and_then(Value::as_i64)
        .and_then(TimeDelta::try_milliseconds)
        .map_or_else(TimeDelta::zero, |ago| ago.max(TimeDelta::zero()));
    Some(Entry {
        user_id,
        state,
        status_msg: push
            .get("status_msg")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty()),
        last_active_ts: now - ago,
        currently_active: push
            .get("currently_active")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}
