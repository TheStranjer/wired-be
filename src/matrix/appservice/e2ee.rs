//! The end-to-end encryption extensions of transactions.
//!
//! A service that asks for ephemeral data is pushed the to-device messages of
//! the users it created in its namespaces, under `de.sorunome.msc2409.to_device`
//! with `to_user_id` and `to_device_id` (MSC2409, MSC4203). They leave the inbox
//! when the service accepts the transaction. Accounts the service did not
//! create keep their messages for `/sync`.
//!
//! A service with `org.matrix.msc3202` is also told what its devices have left
//! of their one-time and fallback keys, and whose device lists changed among
//! the users its own users share rooms with (`changed`), or who stopped sharing
//! any (`left`).
//!
//! Reference: Synapse `appservice/scheduler.py`, `appservice/api.py` and
//! `handlers/appservice.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tracing::warn;

use super::{AppService, AppServiceRegistry, ephemeral::listeners, send::schedule};
use crate::{
    error::AppResult,
    models::{matrix_appservice_e2ee as store, matrix_room_state},
    state::AppState,
};

/// The key of the to-device list.
pub(super) const TO_DEVICE_KEY: &str = "de.sorunome.msc2409.to_device";
/// The key of the one-time key counts.
const COUNTS_KEY: &str = "org.matrix.msc3202.device_one_time_keys_count";
/// The older spelling of [`COUNTS_KEY`], sent with the same value.
const OLD_COUNTS_KEY: &str = "org.matrix.msc3202.device_one_time_key_counts";
/// The key of the unused fallback key algorithms.
const FALLBACK_KEY: &str = "org.matrix.msc3202.device_unused_fallback_key_types";
/// The key of the device-list changes.
const DEVICE_LISTS_KEY: &str = "org.matrix.msc3202.device_lists";

/// The localpart of `user_id`, when it is a user of the server `server_name`.
fn local_part<'a>(user_id: &'a str, server_name: &str) -> Option<&'a str> {
    user_id
        .strip_prefix('@')?
        .split_once(':')
        .filter(|(_, server)| *server == server_name)
        .map(|(localpart, _)| localpart)
}

/// Whether `user_id` is a user of this server in `service`'s user namespaces.
fn is_own(service: &AppService, server_name: &str, user_id: &str) -> bool {
    local_part(user_id, server_name).is_some() && service.is_interested_in_user(user_id)
}

/// The services of `registry` that take the MSC3202 extensions.
fn msc3202_services(registry: &AppServiceRegistry) -> Vec<&AppService> {
    registry
        .services()
        .iter()
        .filter(|service| service.url.is_some() && service.msc3202.get())
        .collect()
}

/// Queues the waiting to-device messages of `users` for the services that own them.
///
/// Runs on the transaction that stored the messages; pass the IDs returned to
/// [`schedule_to_device`] after the commit.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn queue_to_device(
    conn: &mut PgConnection,
    state: &AppState,
    users: &[String],
) -> AppResult<Vec<String>> {
    let Some(matrix) = state.matrix.as_deref() else {
        return Ok(Vec::new());
    };
    let server_name = &state.config.matrix.server_name;
    let mut queued = Vec::new();
    for service in listeners(&matrix.app_services) {
        let localparts: Vec<String> = users
            .iter()
            .filter(|user| service.is_interested_in_user(user))
            .filter_map(|user| local_part(user, server_name).map(str::to_owned))
            .collect();
        if !localparts.is_empty()
            && store::queue_to_device(conn, &service.id, &localparts, server_name).await? > 0
        {
            queued.push(service.id.clone());
        }
    }
    Ok(queued)
}

/// Makes sure each service of `ids` has a send job.
///
/// A failure costs a log line: the sweep schedules the queue later.
pub async fn schedule_to_device(state: &AppState, ids: &[String]) {
    for id in ids {
        if let Err(error) = schedule(&state.db, id).await {
            warn!(%error, appservice = %id, "could not schedule a to-device push");
        }
    }
}

/// Queues the device-list changes, or departures, of `users` for the service `id`.
async fn queue_changes(state: &AppState, id: &str, users: &[String], left: bool) -> AppResult<()> {
    if users.is_empty() {
        return Ok(());
    }
    store::queue_device_lists(&state.db, id, users, left).await?;
    schedule(&state.db, id).await
}

/// Queues `user_id`'s device-list change for each of `services` that follows it.
async fn queue_device_change(
    state: &AppState,
    services: &[&AppService],
    user_id: &str,
) -> AppResult<()> {
    let server_name = &state.config.matrix.server_name;
    let users = [user_id.to_owned()];
    let mates = store::local_room_mates(&state.db, &users, server_name).await?;
    for service in services {
        let follows = is_own(service, server_name, user_id)
            || mates
                .iter()
                .any(|(_, mate)| service.is_interested_in_user(mate));
        if follows {
            queue_changes(state, &service.id, &users, false).await?;
        }
    }
    Ok(())
}

/// Called when `user_id`'s device list, or one of its devices' keys, changed.
///
/// A failure costs a log line.
pub async fn device_list_changed(state: &AppState, user_id: &str) {
    let Some(matrix) = state.matrix.as_deref() else {
        return;
    };
    let services = msc3202_services(&matrix.app_services);
    if services.is_empty() {
        return;
    }
    if let Err(error) = queue_device_change(state, &services, user_id).await {
        warn!(%error, user_id, "could not queue a device list change for the application services");
    }
}

/// A committed `m.room.member` event.
#[derive(Clone, Copy, Debug)]
pub(super) struct Membership<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The event.
    pub event_id: &'a str,
    /// The user whose membership it is.
    pub target: &'a str,
    /// Whether the membership is now `join`.
    pub joined: bool,
}

/// Whom `service` starts or stops sharing a room with when `target` joins or leaves one.
///
/// `members` are the room's other joined members.
fn affected(
    service: &AppService,
    server_name: &str,
    members: &[String],
    target: &str,
) -> Vec<String> {
    if is_own(service, server_name, target) {
        members.to_vec()
    } else if members
        .iter()
        .any(|member| is_own(service, server_name, member))
    {
        vec![target.to_owned()]
    } else {
        Vec::new()
    }
}

/// Those of `affected` who share no room with `service`'s users any more.
async fn no_longer_shared(
    state: &AppState,
    service: &AppService,
    affected: Vec<String>,
) -> AppResult<Vec<String>> {
    let server_name = &state.config.matrix.server_name;
    let candidates: Vec<String> = affected
        .into_iter()
        .filter(|user| !is_own(service, server_name, user))
        .collect();
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let shared: BTreeSet<String> = store::local_room_mates(&state.db, &candidates, server_name)
        .await?
        .into_iter()
        .filter(|(_, mate)| service.is_interested_in_user(mate))
        .map(|(user, _)| user)
        .collect();
    Ok(candidates
        .into_iter()
        .filter(|user| !shared.contains(user))
        .collect())
}

/// Queues what `change` does to the device lists each of `services` tracks.
async fn queue_membership(
    state: &AppState,
    services: &[&AppService],
    change: Membership<'_>,
) -> AppResult<()> {
    let was_joined =
        store::joined_before(&state.db, change.room_id, change.target, change.event_id).await?;
    if was_joined == change.joined {
        return Ok(());
    }
    let members: Vec<String> = matrix_room_state::members(&state.db, change.room_id, "join")
        .await?
        .into_iter()
        .map(|member| member.user_id)
        .filter(|member| member != change.target)
        .collect();
    let server_name = &state.config.matrix.server_name;
    for service in services {
        let mut users = affected(service, server_name, &members, change.target);
        if !change.joined {
            users = no_longer_shared(state, service, users).await?;
        }
        queue_changes(state, &service.id, &users, !change.joined).await?;
    }
    Ok(())
}

/// Called for a committed membership event; a failure costs a log line.
pub(super) async fn membership_changed(
    state: &AppState,
    registry: &AppServiceRegistry,
    change: Membership<'_>,
) {
    let services = msc3202_services(registry);
    if services.is_empty() {
        return;
    }
    if let Err(error) = queue_membership(state, &services, change).await {
        warn!(
            %error,
            room_id = change.room_id,
            event_id = change.event_id,
            "could not queue device list changes for the application services"
        );
    }
}

/// The items of one transaction that the MSC3202 fields depend on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Contents<'a> {
    /// Its room events.
    pub events: &'a [Value],
    /// Its ephemeral items.
    pub ephemeral: &'a [Value],
    /// Its to-device messages.
    pub to_device: &'a [Value],
    /// Its queued `{user_id, left}` device-list changes, oldest first.
    pub device_lists: &'a [Value],
}

/// The users of `service` whose keys a transaction of `contents` reports.
///
/// Its own user, its users in the rooms of the events and ephemeral items, and
/// the recipients of the to-device messages, as localparts.
async fn interesting(
    state: &AppState,
    service: &AppService,
    contents: Contents<'_>,
) -> AppResult<Vec<String>> {
    let server_name = &state.config.matrix.server_name;
    let rooms: BTreeSet<&str> = contents
        .events
        .iter()
        .chain(contents.ephemeral)
        .filter_map(|item| item.get("room_id").and_then(Value::as_str))
        .collect();
    let mut users: BTreeSet<String> = contents
        .to_device
        .iter()
        .filter_map(|message| message.get("to_user_id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let _sender = users.insert(service.sender.clone());
    for room in rooms {
        let members = matrix_room_state::members(&state.db, room, "join").await?;
        users.extend(members.into_iter().map(|member| member.user_id));
    }
    Ok(users
        .iter()
        .filter(|user| service.is_interested_in_user(user))
        .filter_map(|user| local_part(user, server_name).map(str::to_owned))
        .collect())
}

/// `{user_id: {device_id: value}}`, as MSC3202 keys its maps.
type ByDevice<T> = BTreeMap<String, BTreeMap<String, T>>;

/// The `{changed, left}` of the `queued` changes, `None` when there are none.
///
/// A later change of a user replaces an earlier one.
fn summary(queued: &[Value]) -> Option<Value> {
    let mut changed = BTreeSet::new();
    let mut left = BTreeSet::new();
    for row in queued {
        let Some(user) = row.get("user_id").and_then(Value::as_str) else {
            continue;
        };
        let (into, from) = if row.get("left").and_then(Value::as_bool) == Some(true) {
            (&mut left, &mut changed)
        } else {
            (&mut changed, &mut left)
        };
        let _moved = from.remove(user);
        let _new = into.insert(user);
    }
    (!changed.is_empty() || !left.is_empty()).then(|| json!({ "changed": changed, "left": left }))
}

/// Adds the MSC3202 fields of a transaction of `contents` to `body`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn add_extensions(
    state: &AppState,
    service: &AppService,
    contents: Contents<'_>,
    body: &mut Map<String, Value>,
) -> AppResult<()> {
    let users = interesting(state, service, contents).await?;
    let server_name = &state.config.matrix.server_name;
    let mut counts: ByDevice<Value> = BTreeMap::new();
    let mut fallback: ByDevice<Vec<String>> = BTreeMap::new();
    for device in store::key_states(&state.db, &service.id, &users).await? {
        let user_id = format!("@{}:{server_name}", device.localpart);
        let _previous = counts
            .entry(user_id.clone())
            .or_default()
            .insert(device.device_id.clone(), device.one_time);
        let _unused = fallback
            .entry(user_id)
            .or_default()
            .insert(device.device_id, device.unused_fallback);
    }
    if !counts.is_empty() {
        let counts = json!(counts);
        body.extend([
            (OLD_COUNTS_KEY.to_owned(), counts.clone()),
            (COUNTS_KEY.to_owned(), counts),
            (FALLBACK_KEY.to_owned(), json!(fallback)),
        ]);
    }
    if let Some(lists) = summary(contents.device_lists) {
        body.extend([(DEVICE_LISTS_KEY.to_owned(), lists)]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_device_list_change_replaces_an_earlier_one() {
        let change = |user: &str, left: bool| json!({ "user_id": user, "left": left });
        let queued = [
            change("@a:x", false),
            change("@b:x", true),
            change("@a:x", true),
            change("@b:x", false),
            change("@c:x", false),
            change("@c:x", false),
        ];
        assert_eq!(
            summary(&queued),
            Some(json!({ "changed": ["@b:x", "@c:x"], "left": ["@a:x"] }))
        );
        assert_eq!(summary(&[]), None);
    }

    #[test]
    fn only_users_of_this_server_have_a_local_part() {
        assert_eq!(local_part("@a:x.test", "x.test"), Some("a"));
        assert_eq!(local_part("@a:x.test:8448", "x.test"), None);
        assert_eq!(local_part("@a:other.test", "x.test"), None);
        assert_eq!(local_part("a:x.test", "x.test"), None);
    }
}
