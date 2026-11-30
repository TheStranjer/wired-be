//! The `m.device_list_update` EDU: a remote user's device list changes.

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use super::EduHandler;
use crate::state::AppState;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.device_list_update";

/// Takes `m.device_list_update` EDUs; does nothing until the change that implements them.
#[derive(Clone, Copy, Debug)]
pub struct DeviceListUpdateHandler;

impl EduHandler for DeviceListUpdateHandler {
    fn handle_edu<'a>(
        &'a self,
        _state: &'a AppState,
        _origin: &'a str,
        _content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(ready(Ok(())))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::lazy_state;

    /// The no-op handler accepts any content.
    #[tokio::test]
    async fn the_placeholder_accepts_an_edu() {
        let state = lazy_state();
        assert_eq!(
            DeviceListUpdateHandler
                .handle_edu(&state, "a.test", &json!({}))
                .await,
            Ok(()),
            "nothing is done, nothing fails"
        );
    }
}
