//! Asking a server for the event nearest a timestamp.

use serde_json::Value;

use super::{AttemptError, FetchError, Fetcher, V1, encode};
use crate::models::matrix_event::Direction;

/// What `/timestamp_to_event` is asked for.
#[derive(Clone, Copy, Debug)]
pub struct TimestampRequest<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The timestamp to start from, in milliseconds; an event stamped exactly then counts.
    pub ts: i64,
    /// Whether to look for the nearest event after or before `ts`.
    pub direction: Direction,
}

/// The answer of `/timestamp_to_event`: who gave it, and the event it names.
///
/// The event is not fetched or checked: the server only says which one it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimestampHit {
    /// The destination that answered.
    pub server: String,
    /// The ID of the event the server names.
    pub event_id: String,
    /// The `origin_server_ts` the server gives for it.
    pub origin_server_ts: i64,
}

/// The letter the endpoint's `dir` parameter takes for `direction`.
const fn dir_letter(direction: Direction) -> &'static str {
    match direction {
        Direction::Forwards => "f",
        Direction::Backwards => "b",
    }
}

impl Fetcher<'_> {
    /// The event nearest `request.ts` in `request.direction`, from the first of `destinations` that names one.
    ///
    /// A destination that answers 404, or with something unusable, is skipped
    /// for the next one.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination named an event.
    pub async fn timestamp_to_event(
        &self,
        destinations: &[String],
        request: &TimestampRequest<'_>,
    ) -> Result<TimestampHit, FetchError> {
        let path = format!(
            "{V1}/timestamp_to_event/{}?ts={}&dir={}",
            encode(request.room_id),
            request.ts,
            dir_letter(request.direction)
        );
        let path = path.as_str();
        self.first_success(destinations, move |destination| async move {
            let body = self.client.get_json(&destination, path).await?;
            let event_id = body
                .get("event_id")
                .and_then(Value::as_str)
                .filter(|id| id.starts_with('$'))
                .ok_or_else(|| AttemptError::Response("the answer has no `event_id`".to_owned()))?;
            let origin_server_ts = body
                .get("origin_server_ts")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    AttemptError::Response("the answer has no `origin_server_ts`".to_owned())
                })?;
            Ok::<_, AttemptError>(TimestampHit {
                server: destination,
                event_id: event_id.to_owned(),
                origin_server_ts,
            })
        })
        .await
    }
}
