//! The `wired` block of a status and the reasons it carries.

use serde::{Deserialize, Serialize};

/// Why a post is in the viewer's Connected feed; serialized `{"kind": ...}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// The viewer follows the author.
    Followed,
    /// The viewer often engages with the author.
    Affinity,
    /// Accounts the viewer follows engaged with it.
    SocialProof {
        /// How many of them.
        count: i32,
    },
    /// It carries a hashtag the viewer engages with or follows.
    Tag {
        /// The tag name, without `#`.
        tag: String,
    },
    /// It is trending; `domain` is the peer it trends on, `None` for this server.
    Trending {
        /// The peer's host, or `None`.
        domain: Option<String>,
    },
    /// An exploration slot: an account outside the viewer's network.
    Exploration,
    /// The author is new or small.
    NewAuthor,
    /// Its text or image is close to what the viewer engages with.
    Similar,
}

/// The `wired` block a status carries on Wired-only surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusWired {
    /// The Connected feed's metadata.
    pub connected: ConnectedMeta,
}

/// Connected feed metadata of one post.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedMeta {
    /// At most three reasons, strongest first.
    pub reasons: Vec<Reason>,
}
