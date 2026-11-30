//! Ephemeral data units (EDUs) received in federation transactions.
//!
//! A transaction carries EDUs `{edu_type, content}`. The [`EduHandlers`]
//! registry maps each `edu_type` to the [`EduHandler`] that takes its
//! `content`; a type with no handler is ignored, as the spec asks. Every
//! type this server knows has its own file here, a no-op until the change
//! that implements it replaces the file's handler. Each handler is given the
//! [`AppState`] it works on, and `m.typing` and `m.receipt` also send: their
//! files hold the outbound EDUs of local typing and receipts.

pub mod device_list_update;
pub mod direct_to_device;
pub mod presence;
pub mod receipt;
pub mod signing_key_update;
pub mod typing;

#[cfg(test)]
mod test_rig;

use std::{collections::BTreeMap, fmt, sync::Arc};

use futures::future::BoxFuture;
use serde_json::Value;
use tracing::debug;

use super::{acl, sender::Sender};
use crate::{error::AppResult, models::matrix_room_state, state::AppState};

#[cfg(test)]
mod test_world;

/// Takes the `content` of the EDUs of one type.
pub trait EduHandler: fmt::Debug + Send + Sync {
    /// Handles one EDU of this handler's type that `origin` sent.
    ///
    /// `state` is the application state of the server receiving it: the
    /// database, the configuration and the Matrix components.
    ///
    /// # Errors
    ///
    /// A message for the log when the EDU cannot be handled; the transaction
    /// still succeeds, EDUs are best effort.
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// Whether `user_id` (`@local:server`) is on the server `server`.
#[must_use]
pub fn is_on_server(user_id: &str, server: &str) -> bool {
    user_id
        .split_once(':')
        .is_some_and(|(_, user_server)| user_server.eq_ignore_ascii_case(server))
}

/// The servers with a joined member of `room_id`, this one and the ones its ACL denies left out.
///
/// # Errors
///
/// Any database failure.
async fn other_servers(state: &AppState, room_id: &str) -> AppResult<Vec<String>> {
    let own = &state.config.matrix.server_name;
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    let others: Vec<String> = servers
        .into_iter()
        .filter(|server| !server.eq_ignore_ascii_case(own))
        .collect();
    let Some(matrix) = state.matrix.as_deref() else {
        return Ok(others);
    };
    Ok(matrix.acls.filter_allowed(&state.db, room_id, others).await)
}

/// Queues `edu` for every other server in `room_id`.
///
/// Does nothing when `user_id` is not a local user (an EDU is only ever sent
/// about our own users) or Matrix is not loaded.
///
/// # Errors
///
/// Any database failure.
pub(super) async fn queue_to_room(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    edu: &Value,
) -> AppResult<()> {
    if !is_on_server(user_id, &state.config.matrix.server_name) {
        debug!(room_id, user_id, "not sending an EDU about a remote user");
        return Ok(());
    }
    if state.matrix.is_none() {
        debug!(room_id, "not sending an EDU: Matrix is not loaded");
        return Ok(());
    }
    let sender = Sender::of(state)?;
    for destination in other_servers(state, room_id).await? {
        sender.queue_edu(&destination, edu).await?;
    }
    Ok(())
}

/// Whether an EDU of `origin` about `user_id` in `room_id` should be applied.
///
/// It should when this server is in the room (a local user is joined), the
/// user is on the origin and the user is joined. Otherwise the EDU is ignored
/// and the reason logged at debug.
///
/// # Errors
///
/// The database failure, as a message.
pub(super) async fn applies_to(
    state: &AppState,
    origin: &str,
    room_id: &str,
    user_id: &str,
) -> Result<bool, String> {
    if !is_on_server(user_id, origin) {
        debug!(
            origin,
            room_id, user_id, "ignoring an EDU about a user not on the origin"
        );
        return Ok(false);
    }
    if !is_in_room(state, room_id).await? {
        debug!(origin, room_id, "ignoring an EDU for a room we are not in");
        return Ok(false);
    }
    if !acl::allowed(state, room_id, origin).await {
        debug!(
            origin,
            room_id, "ignoring an EDU of a server the room's ACL denies"
        );
        return Ok(false);
    }
    let joined = matrix_room_state::is_joined(&state.db, room_id, user_id)
        .await
        .map_err(|error| error.to_string())?;
    if !joined {
        debug!(
            origin,
            room_id, user_id, "ignoring an EDU about a user not in the room"
        );
    }
    Ok(joined)
}

/// Whether a local user is joined to `room_id`.
///
/// # Errors
///
/// The database failure, as a message.
async fn is_in_room(state: &AppState, room_id: &str) -> Result<bool, String> {
    let own = &state.config.matrix.server_name;
    let servers = matrix_room_state::joined_servers(&state.db, room_id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(servers
        .iter()
        .any(|server| server.eq_ignore_ascii_case(own)))
}

/// The handler of every EDU type, by `edu_type`.
#[derive(Clone, Debug)]
pub struct EduHandlers {
    /// The registered handlers.
    handlers: BTreeMap<String, Arc<dyn EduHandler>>,
}

impl EduHandlers {
    /// A registry with no handler: every EDU is ignored.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            handlers: BTreeMap::new(),
        }
    }

    /// Registers `handler` for `edu_type`, replacing the one there was.
    pub fn register(&mut self, edu_type: &str, handler: Arc<dyn EduHandler>) {
        let _previous = self.handlers.insert(edu_type.to_owned(), handler);
    }

    /// The handler of `edu_type`, if there is one.
    #[must_use]
    pub fn get(&self, edu_type: &str) -> Option<&Arc<dyn EduHandler>> {
        self.handlers.get(edu_type)
    }

    /// Hands `content` to the handler of `edu_type`.
    ///
    /// Returns `false` when no handler is registered for the type, so the EDU
    /// was ignored.
    ///
    /// # Errors
    ///
    /// The handler's message when it fails.
    pub async fn dispatch(
        &self,
        state: &AppState,
        origin: &str,
        edu_type: &str,
        content: &Value,
    ) -> Result<bool, String> {
        let Some(handler) = self.get(edu_type) else {
            return Ok(false);
        };
        handler
            .handle_edu(state, origin, content)
            .await
            .map(|()| true)
    }
}

impl Default for EduHandlers {
    /// The six EDU types of the spec, each with its handler.
    ///
    /// Handlers that need the database or notifier (presence) are inert here;
    /// `MatrixState::load` registers the working ones.
    fn default() -> Self {
        let mut registry = Self::empty();
        registry.register(typing::EDU_TYPE, Arc::new(typing::TypingHandler));
        registry.register(receipt::EDU_TYPE, Arc::new(receipt::ReceiptHandler));
        registry.register(
            presence::EDU_TYPE,
            Arc::new(presence::PresenceHandler::default()),
        );
        registry.register(
            direct_to_device::EDU_TYPE,
            Arc::new(direct_to_device::DirectToDeviceHandler),
        );
        registry.register(
            device_list_update::EDU_TYPE,
            Arc::new(device_list_update::DeviceListUpdateHandler),
        );
        registry.register(
            signing_key_update::EDU_TYPE,
            Arc::new(signing_key_update::SigningKeyUpdateHandler),
        );
        registry
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::lazy_state;

    /// A user is on the server named after the first colon of their ID.
    #[test]
    fn a_user_is_on_the_server_after_the_first_colon() {
        assert!(is_on_server("@a:b.test", "b.test"), "same server");
        assert!(is_on_server("@a:B.test", "b.TEST"), "case is ignored");
        assert!(is_on_server("@a:b.test:8448", "b.test:8448"), "with a port");
        assert!(!is_on_server("@a:b.test", "c.test"), "another server");
        assert!(!is_on_server("@a:b.test:8448", "b.test"), "another port");
        assert!(!is_on_server("nocolon", "b.test"), "no server part");
    }

    /// The default registry knows exactly the six spec types.
    #[test]
    fn the_default_registry_has_the_six_types() {
        let registry = EduHandlers::default();
        for edu_type in [
            "m.typing",
            "m.receipt",
            "m.presence",
            "m.direct_to_device",
            "m.device_list_update",
            "m.signing_key_update",
        ] {
            assert!(registry.get(edu_type).is_some(), "{edu_type} is registered");
        }
        assert!(registry.get("m.unknown").is_none(), "nothing else is");
    }

    /// A known type is handled, an unknown one is reported as ignored.
    #[tokio::test]
    async fn dispatch_reports_whether_a_handler_took_the_edu() {
        let state = lazy_state();
        let registry = EduHandlers::default();
        let content = json!({});
        assert_eq!(
            registry
                .dispatch(&state, "a.test", "m.presence", &content)
                .await,
            Ok(true),
            "a known type"
        );
        assert_eq!(
            registry
                .dispatch(&state, "a.test", "m.unknown", &content)
                .await,
            Ok(false),
            "an unknown type"
        );
        assert_eq!(
            EduHandlers::empty()
                .dispatch(&state, "a.test", "m.presence", &content)
                .await,
            Ok(false),
            "an empty registry"
        );
    }
}
