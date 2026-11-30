//! The `m.direct_to_device` EDU: to-device messages for local users.

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use super::EduHandler;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.direct_to_device";

/// Takes `m.direct_to_device` EDUs; does nothing until the change that implements them.
#[derive(Clone, Copy, Debug)]
pub struct DirectToDeviceHandler;

impl EduHandler for DirectToDeviceHandler {
    fn handle_edu<'a>(
        &'a self,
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

    /// The no-op handler accepts any content.
    #[tokio::test]
    async fn the_placeholder_accepts_an_edu() {
        assert_eq!(
            DirectToDeviceHandler.handle_edu("a.test", &json!({})).await,
            Ok(()),
            "nothing is done, nothing fails"
        );
    }
}
