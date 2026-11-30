//! The `m.receipt` EDU: a remote user's read receipts.

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use super::EduHandler;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.receipt";

/// Takes `m.receipt` EDUs; does nothing until the change that implements them.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptHandler;

impl EduHandler for ReceiptHandler {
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
            ReceiptHandler.handle_edu("a.test", &json!({})).await,
            Ok(()),
            "nothing is done, nothing fails"
        );
    }
}
