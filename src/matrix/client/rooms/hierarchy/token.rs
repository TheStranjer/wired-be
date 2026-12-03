//! The pagination token of the hierarchy endpoint.
//!
//! The walk's unfinished state travels in the `next_batch` token itself, so
//! the server stores nothing between pages. The token is opaque to clients:
//! URL-safe base64 of a JSON [`Session`]. A tampered token cannot show a
//! caller more than a fresh request could, because every room it names is
//! checked for visibility again when it is reached. A token of the earlier,
//! breadth-first walk holds a `queue` and no `stack`, so it is refused as
//! unknown rather than read in the wrong order.

use std::collections::BTreeSet;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::{error::AppError, matrix::error::MatrixError};

/// The message of the 400 for a token that is not one of ours.
const UNKNOWN_TOKEN: &str = "Unknown pagination token";
/// The message of the 400 for a token used with other parameters than it began with.
const PARAMS_CHANGED: &str = "suggested_only and max_depth cannot change on paginated requests";

/// What must be identical across the pages of one walk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    /// The user the walk is for.
    pub(super) user_id: String,
    /// The room the walk started at.
    pub(super) room_id: String,
    /// Whether only suggested children are followed.
    pub(super) suggested_only: bool,
    /// How many levels below the root the walk goes; `None` for no limit.
    pub(super) max_depth: Option<u32>,
}

/// A room waiting to be visited.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StackEntry {
    /// The room.
    pub(super) room_id: String,
    /// Its distance from the root; the root is 0.
    pub(super) depth: u32,
    /// The servers its parent's `m.space.child` event names.
    pub(super) via: Vec<String>,
}

/// The state of a walk: who and where, what is left, what is done.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Session {
    /// What the pages must agree on.
    pub(super) identity: Identity,
    /// The rooms still to visit, next last.
    pub(super) stack: Vec<StackEntry>,
    /// The rooms already visited, shown or not.
    pub(super) processed: BTreeSet<String>,
}

impl Session {
    /// A walk that has only the root to visit.
    pub(super) fn start(identity: Identity) -> Self {
        let root = StackEntry {
            room_id: identity.room_id.clone(),
            depth: 0,
            via: Vec::new(),
        };
        Self {
            identity,
            stack: vec![root],
            processed: BTreeSet::new(),
        }
    }

    /// The token that resumes this walk.
    pub(super) fn encode(&self) -> Result<String, MatrixError> {
        let json = serde_json::to_vec(self).map_err(|err| AppError::Internal(err.to_string()))?;
        Ok(URL_SAFE_NO_PAD.encode(json))
    }

    /// The walk `token` resumes, which must be for the request's `identity`.
    ///
    /// # Errors
    ///
    /// 400 `M_INVALID_PARAM` for a token that is not ours, or one begun with
    /// other parameters.
    pub(super) fn decode(token: &str, identity: &Identity) -> Result<Self, MatrixError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_err| MatrixError::invalid_param(UNKNOWN_TOKEN))?;
        let session: Self = serde_json::from_slice(&bytes)
            .map_err(|_err| MatrixError::invalid_param(UNKNOWN_TOKEN))?;
        if session.identity.user_id != identity.user_id
            || session.identity.room_id != identity.room_id
        {
            return Err(MatrixError::invalid_param(UNKNOWN_TOKEN));
        }
        if session.identity != *identity {
            return Err(MatrixError::invalid_param(PARAMS_CHANGED));
        }
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An identity for the tests.
    fn identity() -> Identity {
        Identity {
            user_id: "@a:x.test".to_owned(),
            room_id: "!r:x.test".to_owned(),
            suggested_only: false,
            max_depth: Some(2),
        }
    }

    #[test]
    fn a_token_round_trips() {
        let mut session = Session::start(identity());
        let _new = session.processed.insert("!done:x.test".to_owned());
        let token = session.encode().expect("encodes");
        let back = Session::decode(&token, &identity()).expect("decodes");
        assert_eq!(back, session);
        assert_eq!(back.stack.len(), 1, "the root is stacked");
    }

    #[test]
    fn a_token_of_the_breadth_first_walk_is_unknown() {
        let old = serde_json::json!({
            "identity": identity(),
            "queue": [{"room_id": "!r:x.test", "depth": 0, "via": []}],
            "processed": [],
        });
        let token = URL_SAFE_NO_PAD.encode(old.to_string());
        let err = Session::decode(&token, &identity()).expect_err("refused");
        assert_eq!(err.errcode(), "M_INVALID_PARAM");
        assert_eq!(err.error, UNKNOWN_TOKEN);
    }

    #[test]
    fn garbage_is_an_unknown_token() {
        for junk in ["***", "e30", ""] {
            let err = Session::decode(junk, &identity()).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{junk}");
            assert_eq!(err.error, UNKNOWN_TOKEN, "{junk}");
        }
    }

    #[test]
    fn other_parameters_are_refused() {
        let token = Session::start(identity()).encode().expect("encodes");
        let mut changed = identity();
        changed.suggested_only = true;
        let err = Session::decode(&token, &changed).expect_err("refused");
        assert_eq!(err.error, PARAMS_CHANGED);
        changed = identity();
        changed.max_depth = None;
        assert_eq!(
            Session::decode(&token, &changed)
                .expect_err("refused")
                .error,
            PARAMS_CHANGED
        );
    }

    #[test]
    fn another_user_or_room_is_an_unknown_token() {
        let token = Session::start(identity()).encode().expect("encodes");
        let mut other = identity();
        other.user_id = "@b:x.test".to_owned();
        assert_eq!(
            Session::decode(&token, &other).expect_err("refused").error,
            UNKNOWN_TOKEN
        );
        other = identity();
        other.room_id = "!other:x.test".to_owned();
        assert_eq!(
            Session::decode(&token, &other).expect_err("refused").error,
            UNKNOWN_TOKEN
        );
    }
}
