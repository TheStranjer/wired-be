//! The `m.typing` EDU: a remote user starts or stops typing.

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use super::EduHandler;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.typing";

/// Takes `m.typing` EDUs; does nothing until the change that implements them.
#[derive(Clone, Copy, Debug)]
pub struct TypingHandler;

impl EduHandler for TypingHandler {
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
            TypingHandler.handle_edu("a.test", &json!({})).await,
            Ok(()),
            "nothing is done, nothing fails"
        );
    }
}
