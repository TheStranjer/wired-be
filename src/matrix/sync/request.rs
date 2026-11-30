//! The query string of `GET /sync`.
//!
//! `since` is a [`StreamToken`], `timeout` is in milliseconds and at most
//! [`MAX_TIMEOUT`], `filter` is an uploaded filter's id or inline JSON,
//! `full_state` is `true` or `false` and `set_presence` is one of the presence
//! states. A value that is none of these is `M_INVALID_PARAM`.

use std::{collections::BTreeMap, time::Duration};

use uuid::Uuid;

use super::token::StreamToken;
use crate::{
    matrix::{ephemeral::presence::PresenceState, error::MatrixError, filter::Filter},
    state::AppState,
};

/// The longest a request may wait for news, whatever `timeout` asks.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// What `GET /sync` asked for, read and validated.
#[derive(Clone, Debug)]
pub struct SyncParams {
    /// The position the client has seen; `None` for an initial sync.
    pub since: Option<StreamToken>,
    /// How long to wait for news when there is none, at most [`MAX_TIMEOUT`].
    pub timeout: Duration,
    /// The filter: the uploaded or inline one, else the default.
    pub filter: Filter,
    /// Whether to send the full state of every room.
    pub full_state: bool,
    /// The presence the client sets by syncing; `online` when it says nothing.
    pub set_presence: PresenceState,
}

impl SyncParams {
    /// Reads the query parameters `raw` of a request from the account `user`.
    ///
    /// # Errors
    ///
    /// `M_INVALID_PARAM` for an unreadable `since`, `timeout`, `full_state` or
    /// `set_presence`; the errors of [`Filter::parse`] for a `filter`.
    pub async fn parse(
        state: &AppState,
        user: Uuid,
        raw: &BTreeMap<String, String>,
    ) -> Result<Self, MatrixError> {
        let filter = match raw.get("filter") {
            Some(param) => Filter::parse(&state.db, user, param).await?,
            None => Filter::default(),
        };
        Ok(Self {
            since: raw
                .get("since")
                .filter(|text| !text.is_empty())
                .map(|text| text.parse::<StreamToken>())
                .transpose()?,
            timeout: timeout_of(raw.get("timeout").map(String::as_str))?,
            filter,
            full_state: flag_of(raw.get("full_state").map(String::as_str))?,
            set_presence: presence_of(raw.get("set_presence").map(String::as_str))?,
        })
    }
}

/// The wait `timeout` asks for, capped at [`MAX_TIMEOUT`]; none when absent.
fn timeout_of(raw: Option<&str>) -> Result<Duration, MatrixError> {
    let Some(text) = raw else {
        return Ok(Duration::ZERO);
    };
    let millis = text
        .parse::<u64>()
        .map_err(|_err| MatrixError::invalid_param("timeout must be a number of milliseconds"))?;
    Ok(Duration::from_millis(millis).min(MAX_TIMEOUT))
}

/// The boolean `full_state` spells; false when absent.
fn flag_of(raw: Option<&str>) -> Result<bool, MatrixError> {
    match raw {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "full_state must be true or false, not '{other}'"
        ))),
    }
}

/// The presence `set_presence` names; `online` when absent.
fn presence_of(raw: Option<&str>) -> Result<PresenceState, MatrixError> {
    raw.map_or(Ok(PresenceState::Online), |text| {
        PresenceState::from_name(text).ok_or_else(|| {
            MatrixError::invalid_param(&format!("Invalid set_presence value '{text}'"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A query from pairs.
    fn query(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn timeout_defaults_to_none_and_is_capped() {
        assert_eq!(timeout_of(None).unwrap(), Duration::ZERO, "absent");
        assert_eq!(
            timeout_of(Some("1500")).unwrap(),
            Duration::from_millis(1_500),
            "as given"
        );
        assert_eq!(timeout_of(Some("999999")).unwrap(), MAX_TIMEOUT, "capped");
        let bad = timeout_of(Some("soon")).unwrap_err();
        assert_eq!(bad.errcode(), "M_INVALID_PARAM", "not a number");
    }

    #[test]
    fn full_state_reads_a_boolean() {
        assert!(!flag_of(None).unwrap(), "absent is false");
        assert!(flag_of(Some("true")).unwrap(), "true");
        assert!(!flag_of(Some("false")).unwrap(), "false");
        let bad = flag_of(Some("yes")).unwrap_err();
        assert_eq!(bad.errcode(), "M_INVALID_PARAM", "anything else");
    }

    #[test]
    fn set_presence_reads_a_state() {
        assert_eq!(
            presence_of(None).unwrap(),
            PresenceState::Online,
            "absent means online"
        );
        assert_eq!(
            presence_of(Some("unavailable")).unwrap(),
            PresenceState::Unavailable,
            "named"
        );
        let bad = presence_of(Some("busy")).unwrap_err();
        assert_eq!(bad.errcode(), "M_INVALID_PARAM", "unknown state");
    }

    #[tokio::test]
    async fn parameters_are_read_together() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = crate::test_support::app_state(db.pool());
        let raw = query(&[
            ("since", "s5_0"),
            ("timeout", "250"),
            ("full_state", "true"),
            ("set_presence", "offline"),
            ("filter", r#"{"room":{"timeline":{"limit":3}}}"#),
        ]);
        let params = SyncParams::parse(&state, Uuid::nil(), &raw)
            .await
            .expect("valid parameters");
        assert_eq!(params.since.map(|token| token.rooms), Some(5), "since");
        assert_eq!(params.timeout, Duration::from_millis(250), "timeout");
        assert!(params.full_state, "full_state");
        assert_eq!(params.set_presence, PresenceState::Offline, "presence");
        assert_eq!(params.filter.room.timeline.limit(), 3, "inline filter");

        let none = SyncParams::parse(&state, Uuid::nil(), &BTreeMap::new())
            .await
            .expect("no parameters");
        assert!(none.since.is_none(), "an initial sync");
        assert_eq!(none.timeout, Duration::ZERO, "no wait");
        assert_eq!(none.filter, Filter::default(), "the default filter");

        let garbage = SyncParams::parse(&state, Uuid::nil(), &query(&[("since", "nonsense")]))
            .await
            .unwrap_err();
        assert_eq!(garbage.errcode(), "M_INVALID_PARAM", "a garbage token");
    }
}
