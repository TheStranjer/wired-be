//! What every section of a sync response is built from.

use std::collections::HashSet;

use ruma::OwnedUserId;
use uuid::Uuid;

use super::token::StreamToken;
use crate::{matrix::filter::Filter, state::AppState};

/// One `/sync` computation: who asks, from where, up to where, and with which filter.
///
/// Every `build_*` function of a response section takes it, so a section reads
/// what it needs and adding a section changes no other one.
#[derive(Clone, Copy, Debug)]
pub struct SyncContext<'a> {
    /// The application state, for the database and the Matrix components.
    pub state: &'a AppState,
    /// The requesting user's account ID.
    pub user: Uuid,
    /// The requesting user's full Matrix user ID.
    pub user_id: &'a str,
    /// The requesting device.
    pub device_id: &'a str,
    /// The position the client has seen; `None` for an initial sync.
    pub since: Option<StreamToken>,
    /// The current position of every stream when the computation began.
    pub now: StreamToken,
    /// The client's filter, or the default one.
    pub filter: &'a Filter,
    /// Whether the client asked for the full state of every room.
    pub full_state: bool,
    /// The current time in milliseconds since the epoch, for `unsigned.age`.
    pub now_ms: i64,
    /// The users the requesting user ignores, read once for this computation.
    pub ignored: &'a HashSet<OwnedUserId>,
    /// Whether the ignore list changed since the client's position.
    ///
    /// Events of the users it names appear or vanish, so every joined room is
    /// sent afresh, as a `limited` timeline.
    pub ignore_list_changed: bool,
}
