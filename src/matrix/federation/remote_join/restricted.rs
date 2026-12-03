//! Joining a restricted room on another server: who else can authorise the join.
//!
//! A resident server that cannot vouch for the join answers `make_join` with
//! 400 `M_UNABLE_TO_AUTHORISE_JOIN` (it knows nothing of the rooms the join
//! rules allow) or `M_UNABLE_TO_GRANT_JOIN` (no user of its own can authorise
//! it). Another server may. The servers are [`Servers`], a list that can grow
//! while it is walked; [`more_servers`] adds, to be tried next, the servers
//! of the rooms the join rules allow that the user is in: they are the
//! likeliest to be in the restricted room too. That is only done for a join
//! whose client named no server; otherwise the list is cut to the named ones.
//!
//! The rules are learned from the server that refused, through the space
//! hierarchy (`allowed_room_ids` of the room's summary). A server gives them
//! only when it sees one of ours in the room or in an allowed room; otherwise
//! the next server is tried. A user who is in none of the allowed rooms is
//! told 403 `M_FORBIDDEN` at once: no server would let them in.

use crate::{
    matrix::{
        error::MatrixError,
        federation::{hierarchy::fetch_remote_hierarchy, remote_join::RemoteJoin},
    },
    models::matrix_room_state,
    state::AppState,
};

/// The message of the 403 for a user who is in none of the allowed rooms.
const NOT_IN_ALLOWED_ROOMS: &str =
    "You do not belong to any of the required rooms/spaces to join this room";
/// The most servers added to the list after a refusal: a client waits behind each.
const MAX_MORE_SERVERS: usize = 5;

/// The servers to try for a join, in order; the list may grow as it is walked.
#[derive(Debug)]
pub(super) struct Servers {
    /// The servers, tried and not yet tried.
    list: Vec<String>,
    /// How many have been taken.
    taken: usize,
    /// Whether the list was widened after a refusal already.
    widened: bool,
}

impl Servers {
    /// A list of `servers`, none taken yet.
    pub(super) const fn new(servers: Vec<String>) -> Self {
        Self {
            list: servers,
            taken: 0,
            widened: false,
        }
    }

    /// The next server to try, or `None` when every one was tried.
    pub(super) fn next_server(&mut self) -> Option<String> {
        let server = self.list.get(self.taken).cloned();
        if server.is_some() {
            self.taken = self.taken.saturating_add(1);
        }
        server
    }

    /// How many servers have been taken.
    pub(super) const fn tried(&self) -> usize {
        self.taken
    }

    /// Notes that the list is being widened, and says whether it was not already.
    pub(super) const fn first_widening(&mut self) -> bool {
        let first = !self.widened;
        self.widened = true;
        first
    }

    /// Drops the servers not tried yet that `keep` refuses.
    pub(super) fn keep_untried<F: Fn(&str) -> bool>(&mut self, keep: F) {
        let untried = self.list.split_off(self.taken.min(self.list.len()));
        self.list
            .extend(untried.into_iter().filter(|server| keep(server)));
    }

    /// Puts the `servers` that are not in the list yet next, before those not tried.
    pub(super) fn insert_next(&mut self, servers: Vec<String>) {
        let mut fresh: Vec<String> = Vec::new();
        for server in servers {
            if !self.list.contains(&server) && !fresh.contains(&server) {
                fresh.push(server);
            }
        }
        let at = self.taken;
        let _replaced: Vec<String> = self.list.splice(at..at, fresh).collect();
    }
}

/// The rooms whose members may join the room `room_id`, as `asked` says.
async fn allowed_rooms(state: &AppState, room_id: &str, asked: &str) -> Vec<String> {
    let via = [asked.to_owned()];
    let Some(summary) = fetch_remote_hierarchy(state, room_id, &via).await else {
        return Vec::new();
    };
    summary
        .get("allowed_room_ids")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|room| room.as_str().map(str::to_owned))
        .collect()
}

/// The servers, other than ours, that have a member in `room_id`.
async fn servers_in(state: &AppState, room_id: &str) -> Result<Vec<String>, MatrixError> {
    let own = &state.config.matrix.server_name;
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    Ok(servers.into_iter().filter(|server| server != own).collect())
}

/// The servers to try after `asked` could not authorise the join of `join.user_id`.
///
/// They are the servers with a member in a room the join rules allow and the
/// user is in, at most [`MAX_MORE_SERVERS`]. When `asked` names no allowed
/// rooms there are none.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the join rules allow rooms and the user is in none
/// of them.
pub(super) async fn more_servers(
    state: &AppState,
    join: &RemoteJoin,
    asked: &str,
) -> Result<Vec<String>, MatrixError> {
    let allowed = allowed_rooms(state, &join.room_id, asked).await;
    if allowed.is_empty() {
        return Ok(Vec::new());
    }
    let mut servers: Vec<String> = Vec::new();
    let mut belongs = false;
    for room in &allowed {
        if !matrix_room_state::is_joined(&state.db, room, &join.user_id).await? {
            continue;
        }
        belongs = true;
        for server in servers_in(state, room).await? {
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
    }
    if !belongs {
        return Err(MatrixError::forbidden(NOT_IN_ALLOWED_ROOMS));
    }
    servers.truncate(MAX_MORE_SERVERS);
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_servers_go_next_without_repeats() {
        let mut servers = Servers::new(vec!["a.test".to_owned(), "b.test".to_owned()]);
        assert_eq!(servers.next_server().as_deref(), Some("a.test"), "first");
        assert_eq!(servers.tried(), 1, "one taken");
        servers.insert_next(vec![
            "b.test".to_owned(),
            "c.test".to_owned(),
            "c.test".to_owned(),
        ]);
        assert_eq!(servers.next_server().as_deref(), Some("c.test"), "added");
        assert_eq!(servers.next_server().as_deref(), Some("b.test"), "the rest");
        assert_eq!(servers.next_server(), None, "none left");
        assert_eq!(servers.tried(), 3, "three taken, and the end takes no more");
    }

    #[test]
    fn only_untried_servers_are_dropped() {
        let mut servers = Servers::new(vec![
            "a.test".to_owned(),
            "b.test".to_owned(),
            "c.test".to_owned(),
        ]);
        assert_eq!(servers.next_server().as_deref(), Some("a.test"), "first");
        servers.keep_untried(|server| server == "c.test");
        assert_eq!(servers.tried(), 1, "the tried one stays counted");
        assert_eq!(servers.next_server().as_deref(), Some("c.test"), "kept");
        assert_eq!(servers.next_server(), None, "b was dropped");
    }

    #[test]
    fn the_list_is_widened_once() {
        let mut servers = Servers::new(Vec::new());
        assert!(servers.first_widening(), "the first time");
        assert!(!servers.first_widening(), "not again");
    }
}
