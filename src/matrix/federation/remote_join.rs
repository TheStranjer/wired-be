//! Joining a local user to a room on other servers: `make_join`, then `send_join`.
//!
//! [`join_remote`] is what the client join endpoint calls for a room this
//! server is not in, or cannot trust its own copy of (partial state, or an
//! invite that is still an outlier). It tries the candidate servers in order
//! until one gives the room (see [`RemoteJoin::candidate_servers`]):
//!
//! 1. `GET /v1/make_join/{room}/{user}?ver=3&ver=4&…&ver=12` (every version
//!    this server runs) gives a template of the join and the room's version
//!    (module `attempt`);
//! 2. the template is filled in (origin, timestamp, the user's display name
//!    and avatar), hashed, signed and named;
//! 3. `PUT /v2/send_join/{room}/{event}?omit_members=true` sends it. The
//!    answer holds the room's state and auth chain. When it says
//!    `members_omitted` the join is partial: the room is marked
//!    `partial_state` with the answer's `servers_in_room`, the join returns
//!    at once and a job on `matrix_background` completes the state (see
//!    [`partial_state`]). Otherwise the state is full;
//! 4. a state with more than `MATRIX_MAX_JOIN_MEMBERS` joined members is
//!    refused before anything is stored, with 403 `M_FORBIDDEN`;
//! 5. every event of the state and the auth chain is verified, and those that
//!    fail are dropped; the create event and the join itself must be there
//!    (module `verify`);
//! 6. the room is recorded with its version, the auth chain and then the state
//!    are persisted as outliers, each after its own auth events, and the join
//!    is persisted as an ordinary event whose state before it is the returned
//!    state (module `store`). A full state must also allow the join; a partial
//!    one may lack members the rules read, so the join is then authorised
//!    against its own `auth_events`. A retry checks again the events an earlier
//!    attempt stored as rejected, and a failed attempt leaves no room record.
//!
//! A server that is down, answers with an error or sends unusable data is
//! skipped. A refusal of the join (403) or a room version this server does not
//! run ends the attempt for all servers, since the others would say the same.
//! When no server gave the room the user is told 404 `M_NOT_FOUND`.
//!
//! The work runs as a job ([`join_remote_within`]): the request waits up to
//! [`JOIN_WAIT`] for it, and when it takes longer the job carries on and the
//! request answers 500 `M_UNKNOWN` "join still in progress, try again". A
//! retry of the same user and room joins the running job instead of starting
//! another.
//!
//! A restricted room's resident server may answer `make_join` or `send_join`
//! with 400 `M_UNABLE_TO_AUTHORISE_JOIN` or `M_UNABLE_TO_GRANT_JOIN`. That
//! is not a refusal: the next server is tried. When the client named servers,
//! only those it named are tried after that, as in Synapse (not the room ID's
//! server). When it named none, the servers that have a member in a room the
//! join rules allow, and the user is in, are added to the list (module
//! `restricted`), and a user who is in none of those rooms is told 403
//! `M_FORBIDDEN` at once.
//!
//! One `info` event (`room_id`, `servers_tried`, `state_events`,
//! `auth_chain_events` and `elapsed_ms`) ends a successful join.
//!
//! Spec: Server-Server API, "Joining Rooms". Reference: Synapse
//! `FederationHandler.do_invite_join` and `FederationClient.send_join`.

mod alias;
mod attempt;
pub(super) mod order;
mod restricted;
mod store;
mod verify;

#[cfg(test)]
pub(in crate::matrix) mod tests;

use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tracing::{info, warn};

use self::restricted::Servers;
use crate::{
    matrix::{
        error::MatrixError,
        federation::{client::FederationError, partial_state},
        state_handle::MatrixState,
        telemetry::elapsed_ms,
    },
    state::AppState,
};

pub use self::alias::{ResolvedAlias, resolve_alias};

/// How long a client request waits for the join before it is told to try again.
pub const JOIN_WAIT: Duration = Duration::from_secs(60);

/// What the client is told when the join takes longer than [`JOIN_WAIT`].
const IN_PROGRESS_MESSAGE: &str = "join still in progress, try again";
/// What the client is told when the member cap is exceeded.
const TOO_LARGE_MESSAGE: &str = "room too large to join";

/// A local user's wish to join a room this server is not in.
#[derive(Clone, Debug)]
pub struct RemoteJoin {
    /// The local user who joins.
    pub user_id: String,
    /// The room.
    pub room_id: String,
    /// The servers the client named (`via`, `server_name`), in order.
    pub via: Vec<String>,
    /// The server of the alias the client joined by, if it used one.
    pub alias_server: Option<String>,
    /// Whether the client's `via` or alias lookup named a server other than this one.
    ///
    /// Then a server that cannot authorise a restricted join is followed only
    /// by the servers of `via` and `alias_server`.
    pub named_by_client: bool,
    /// The content of the join event: membership, display name, avatar, reason.
    pub content: Map<String, Value>,
}

impl RemoteJoin {
    /// The servers to try, in order, without this server and without duplicates.
    ///
    /// The `via` servers come first, then the alias's server, then the server
    /// the room ID names. A v12 room ID has no server part.
    #[must_use]
    pub fn candidate_servers(&self, own: &str) -> Vec<String> {
        candidate_servers(&self.room_id, &self.via, self.alias_server.as_deref(), own)
    }

    /// Whether `server` is one of `via` or the alias's.
    fn names(&self, server: &str) -> bool {
        self.alias_server.as_deref() == Some(server) || self.via.iter().any(|via| via == server)
    }

    /// The key that makes two requests for the same join one job.
    fn key(&self) -> String {
        format!("{}|{}", self.user_id, self.room_id)
    }
}

/// The servers to try for `room_id`, in order, without `own` and without duplicates.
///
/// The `via` servers come first, then the alias's server, then the server
/// the room ID names. A v12 room ID has no server part.
#[must_use]
pub fn candidate_servers(
    room_id: &str,
    via: &[String],
    alias_server: Option<&str>,
    own: &str,
) -> Vec<String> {
    let from_room = room_id.split_once(':').map(|(_, server)| server.to_owned());
    let mut servers: Vec<String> = Vec::new();
    let named = via
        .iter()
        .cloned()
        .chain(alias_server.map(str::to_owned))
        .chain(from_room);
    for server in named {
        if !server.is_empty() && server != own && !servers.contains(&server) {
            servers.push(server);
        }
    }
    servers
}

/// Why one server did not give a join.
#[derive(Debug)]
enum Failure {
    /// This server gave nothing usable; the next one may. The reason.
    Next(String),
    /// This server cannot authorise the join of a restricted room; another
    /// one, in a room the join rules allow, may (module `restricted`). The reason.
    Restricted(String),
    /// The join cannot work through any server: what the client is told.
    Final(Box<MatrixError>),
}

/// The `errcode`s with which a resident server says it cannot authorise a restricted join.
const UNABLE_TO_AUTHORISE: [&str; 2] = ["M_UNABLE_TO_AUTHORISE_JOIN", "M_UNABLE_TO_GRANT_JOIN"];

impl From<MatrixError> for Failure {
    fn from(error: MatrixError) -> Self {
        Self::Final(Box::new(error))
    }
}

impl From<FederationError> for Failure {
    fn from(error: FederationError) -> Self {
        if let FederationError::Remote {
            status,
            errcode,
            error: message,
        } = &error
        {
            if *status == 403 {
                return MatrixError::forbidden(message).into();
            }
            if errcode == "M_INCOMPATIBLE_ROOM_VERSION" {
                return MatrixError::unsupported_room_version(
                    "The room's version is not supported by this server",
                )
                .into();
            }
            let reason = format!("answered {status} {errcode}");
            if UNABLE_TO_AUTHORISE.contains(&errcode.as_str()) {
                return Self::Restricted(reason);
            }
            return Self::Next(reason);
        }
        Self::Next(error.kind().to_owned())
    }
}

/// What a join that worked brought in.
#[derive(Clone, Copy, Debug)]
struct Counts {
    /// The state events that verified.
    state_events: usize,
    /// The auth chain events that verified.
    auth_chain_events: usize,
    /// Whether the members were left out, so a resync is queued.
    partial: bool,
}

/// Joins `join.user_id` to `join.room_id` through the servers that have the room.
///
/// Waits up to [`JOIN_WAIT`]; see [`join_remote_within`].
///
/// # Errors
///
/// See [`join_remote_within`].
pub async fn join_remote(state: &AppState, join: RemoteJoin) -> Result<String, MatrixError> {
    join_remote_within(state, join, JOIN_WAIT).await
}

/// Joins `join.user_id` to `join.room_id`, waiting up to `wait` for the answer.
///
/// The join runs as a job on its own task. When it does not end within
/// `wait` it carries on and this answers 500 `M_UNKNOWN`; asking again
/// waits for the same job. Returns the room ID once the user is in.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when no server could give the room (or federation is
/// off), 403 `M_FORBIDDEN` when a server refused the join or the room is too
/// large, 400 `M_UNSUPPORTED_ROOM_VERSION` for a room of a version this
/// server does not run, 500 `M_UNKNOWN` when the job is still running or
/// the join could not be stored.
pub async fn join_remote_within(
    state: &AppState,
    join: RemoteJoin,
    wait: Duration,
) -> Result<String, MatrixError> {
    if !state.config.matrix.federation.get() {
        return Err(not_found(&join.room_id));
    }
    let worker = state.clone();
    let job = tokio::spawn(async move { Box::pin(run_shared(&worker, &join)).await });
    match tokio::time::timeout(wait, job).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(failure)) => {
            warn!(error = %failure, "the remote join job did not finish");
            Err(MatrixError::unknown("The join failed unexpectedly"))
        }
        Err(_elapsed) => Err(MatrixError::unknown(IN_PROGRESS_MESSAGE)),
    }
}

/// The 404 for a room no server could give.
fn not_found(room_id: &str) -> MatrixError {
    MatrixError::not_found(&format!("Could not join {room_id} through any server"))
}

/// Runs the join, or waits for the same join if it is running already.
async fn run_shared(state: &AppState, join: &RemoteJoin) -> Result<String, MatrixError> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled"))?;
    let key = join.key();
    Box::pin(
        matrix
            .federation
            .join_flights()
            .share(&key, run(state, matrix, join)),
    )
    .await
}

/// Changes which `servers` are left after `asked` could not authorise the join.
///
/// A client that named servers gets only those; otherwise the list is widened,
/// once, by [`restricted::more_servers`].
///
/// # Errors
///
/// As [`restricted::more_servers`].
async fn after_restricted(
    state: &AppState,
    join: &RemoteJoin,
    servers: &mut Servers,
    asked: &str,
) -> Result<(), MatrixError> {
    if join.named_by_client {
        servers.keep_untried(|next| join.names(next));
    } else if servers.first_widening() {
        let more = restricted::more_servers(state, join, asked).await?;
        servers.insert_next(more);
    }
    Ok(())
}

/// Tries each candidate server in turn until one gives the room.
async fn run(
    state: &AppState,
    matrix: &MatrixState,
    join: &RemoteJoin,
) -> Result<String, MatrixError> {
    let started = Instant::now();
    let mut servers = Servers::new(join.candidate_servers(&matrix.signing_key.server_name));
    while let Some(server) = servers.next_server() {
        let servers_tried = servers.tried();
        match attempt_server(state, matrix, join, &server).await {
            Ok(counts) => {
                info!(
                    room_id = %join.room_id,
                    servers_tried,
                    state_events = counts.state_events,
                    auth_chain_events = counts.auth_chain_events,
                    partial_state = counts.partial,
                    elapsed_ms = elapsed_ms(started),
                    "joined a remote room"
                );
                return Ok(join.room_id.clone());
            }
            Err(Failure::Final(error)) => {
                warn!(
                    room_id = %join.room_id,
                    servers_tried,
                    elapsed_ms = elapsed_ms(started),
                    errcode = error.errcode,
                    "the remote join was refused"
                );
                return Err(*error);
            }
            Err(Failure::Restricted(reason)) => {
                skipped(join, &server, servers_tried, &reason);
                after_restricted(state, join, &mut servers, &server).await?;
            }
            Err(Failure::Next(reason)) => skipped(join, &server, servers_tried, &reason),
        }
    }
    warn!(
        room_id = %join.room_id,
        servers_tried = servers.tried(),
        elapsed_ms = elapsed_ms(started),
        "no server could give the room"
    );
    Err(not_found(&join.room_id))
}

/// Logs that `server`, the `servers_tried`th, could not give the room.
fn skipped(join: &RemoteJoin, server: &str, servers_tried: usize, reason: &str) {
    warn!(
        room_id = %join.room_id,
        server = %server,
        servers_tried,
        reason = %reason,
        "a server could not give the room"
    );
}

/// The join through `server`: ask, sign, send, verify and store.
async fn attempt_server(
    state: &AppState,
    matrix: &MatrixState,
    join: &RemoteJoin,
    server: &str,
) -> Result<Counts, Failure> {
    let made = attempt::make_join(matrix, server, join).await?;
    let answer = attempt::send_join(matrix, server, &made).await?;
    let cap = state.config.matrix.max_join_members;
    let mut accepted = verify::open(matrix, join, cap, &made, &answer).await?;
    if let Some(servers) = accepted.partial_servers.as_mut()
        && !servers.iter().any(|known| known == server)
    {
        servers.push(server.to_owned());
    }
    let held = store::held_members(state, &mut accepted).await?;
    let counts = Counts {
        state_events: accepted.state.len(),
        auth_chain_events: accepted.chain.len(),
        partial: accepted.partial_servers.is_some(),
    };
    store::store(state, &accepted, &held).await?;
    if counts.partial {
        partial_state::queue_resync(state, &accepted.room_id, &accepted.join.event_id)
            .await
            .map_err(|error| Failure::from(MatrixError::from(error)))?;
    }
    Ok(counts)
}

/// The refusal for a room with more joined members than the cap.
fn too_large() -> Failure {
    MatrixError::forbidden(TOO_LARGE_MESSAGE).into()
}
