//! Ephemeral data units (EDUs) received in federation transactions.
//!
//! A transaction carries EDUs `{edu_type, content}`. The [`EduHandlers`]
//! registry maps each `edu_type` to the [`EduHandler`] that takes its
//! `content`; a type with no handler is ignored, as the spec asks. Every
//! type this server knows has its own file here, a no-op until the change
//! that implements it replaces the file's handler.

pub mod device_list_update;
pub mod direct_to_device;
pub mod presence;
pub mod receipt;
pub mod signing_key_update;
pub mod typing;

use std::{collections::BTreeMap, fmt, sync::Arc};

use futures::future::BoxFuture;
use serde_json::Value;

/// Takes the `content` of the EDUs of one type.
pub trait EduHandler: fmt::Debug + Send + Sync {
    /// Handles one EDU of this handler's type that `origin` sent.
    ///
    /// # Errors
    ///
    /// A message for the log when the EDU cannot be handled; the transaction
    /// still succeeds, EDUs are best effort.
    fn handle_edu<'a>(
        &'a self,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>>;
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
        origin: &str,
        edu_type: &str,
        content: &Value,
    ) -> Result<bool, String> {
        let Some(handler) = self.get(edu_type) else {
            return Ok(false);
        };
        handler.handle_edu(origin, content).await.map(|()| true)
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
        let registry = EduHandlers::default();
        let content = json!({});
        assert_eq!(
            registry.dispatch("a.test", "m.typing", &content).await,
            Ok(true),
            "a known type"
        );
        assert_eq!(
            registry.dispatch("a.test", "m.unknown", &content).await,
            Ok(false),
            "an unknown type"
        );
        assert_eq!(
            EduHandlers::empty()
                .dispatch("a.test", "m.typing", &content)
                .await,
            Ok(false),
            "an empty registry"
        );
    }
}
