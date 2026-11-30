//! Server ACLs: which servers may take part in a room, per `m.room.server_acl`.
//!
//! A room's current `m.room.server_acl` event has an `allow` and a `deny` list
//! of glob patterns (`*` matches any run of characters, `?` exactly one) and
//! `allow_ip_literals`. A server is judged by its name with the port removed,
//! without regard to case, in this order:
//!
//! 1. no ACL event in the room: allowed;
//! 2. an IP literal while `allow_ip_literals` is `false`: denied;
//! 3. matches a `deny` pattern: denied;
//! 4. matches an `allow` pattern: allowed;
//! 5. otherwise: denied.
//!
//! [`ServerAcls`] reads the ACL of a room from its current state and keeps it
//! parsed per room, until the room's ACL event is another one.
//! [`require`] is the check inbound endpoints make (403 `M_FORBIDDEN`), and
//! [`ServerAcls::filter_allowed`] is what fan-out uses to skip denied servers.
//!
//! Spec: Client-Server API, "Server Access Control Lists (ACLs) for rooms",
//! and Server-Server API, "Server Access Control Lists (ACLs)". Reference:
//! Synapse `ServerAclEvaluator`.

use std::{
    collections::HashMap,
    net::Ipv4Addr,
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::Value;
use sqlx::PgPool;
use tracing::warn;

use crate::{error::AppResult, matrix::error::MatrixError, models::matrix_event, state::AppState};

/// The event type of a server ACL.
pub const ACL_EVENT_TYPE: &str = "m.room.server_acl";

/// The most rooms whose ACL is kept parsed; the cache is emptied when it fills.
const MAX_CACHED_ROOMS: usize = 4096;

/// The message of the 403 answered to a server the room's ACL denies.
const DENIED_MESSAGE: &str = "Your server is denied access to this room by its server ACL";

/// [`ServerAcls`]: the ID of the room's current ACL event, if it has one.
const ACL_EVENT_ID_SQL: &str = "SELECT event_id FROM matrix_current_state
      WHERE room_id = $1 AND \"type\" = $2 AND state_key = ''";

/// A glob pattern or server name, folded to lower case.
type Folded = Vec<char>;

/// `text` lower-cased, one character at a time.
fn fold(text: &str) -> Folded {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Whether the glob `pattern` matches all of `text`; both are already folded.
///
/// `*` matches any run of characters (even none) and `?` exactly one. The
/// match is dynamic, so a pattern full of `*` cannot make it slow.
fn glob_matches(pattern: &[char], text: &[char]) -> bool {
    // `reach[i]`: the pattern so far matches the first `i` characters of the text.
    let mut reach: Vec<bool> = std::iter::once(true)
        .chain(text.iter().map(|_| false))
        .collect();
    for symbol in pattern {
        reach = if *symbol == '*' {
            reach
                .iter()
                .scan(false, |seen, &here| {
                    *seen |= here;
                    Some(*seen)
                })
                .collect()
        } else {
            std::iter::once(false)
                .chain(
                    reach
                        .iter()
                        .zip(text)
                        .map(|(&before, letter)| before && (*symbol == '?' || letter == symbol)),
                )
                .collect()
        };
    }
    reach.last().copied().unwrap_or(false)
}

/// The host of a server name: the name without its port, brackets kept on an IPv6 literal.
fn host_of(server: &str) -> &str {
    if server.starts_with('[') {
        return server
            .find(']')
            .and_then(|end| server.get(..=end))
            .unwrap_or(server);
    }
    server.split_once(':').map_or(server, |(host, _port)| host)
}

/// Whether `host` is an IPv4 address or a bracketed IPv6 one.
fn is_ip_literal(host: &str) -> bool {
    host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok()
}

/// The patterns in the list `key` of an ACL's content, folded; anything else is skipped.
fn patterns(content: Option<&Value>, key: &str) -> Vec<Folded> {
    content
        .and_then(|content| content.get(key))
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items.iter().filter_map(Value::as_str).map(fold).collect()
        })
}

/// The parsed content of an `m.room.server_acl` event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Acl {
    /// Patterns of the servers allowed; none means no server is.
    allow: Vec<Folded>,
    /// Patterns of the servers denied, which win over `allow`.
    deny: Vec<Folded>,
    /// Whether a server named by an IP literal may take part.
    allow_ip_literals: bool,
}

impl Acl {
    /// The ACL the event `content` says.
    ///
    /// A list that is missing or not a list is empty, and `allow_ip_literals`
    /// is `true` unless it is the boolean `false`.
    #[must_use]
    pub fn from_content(content: Option<&Value>) -> Self {
        Self {
            allow: patterns(content, "allow"),
            deny: patterns(content, "deny"),
            allow_ip_literals: content
                .and_then(|content| content.get("allow_ip_literals"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }
    }

    /// Whether the ACL lets `server` (a server name, with or without a port) take part.
    #[must_use]
    pub fn allows(&self, server: &str) -> bool {
        let host = host_of(server);
        if !self.allow_ip_literals && is_ip_literal(host) {
            return false;
        }
        let name = fold(host);
        if self.deny.iter().any(|pattern| glob_matches(pattern, &name)) {
            return false;
        }
        self.allow
            .iter()
            .any(|pattern| glob_matches(pattern, &name))
    }
}

/// The parsed ACL of a room, and the event it came from.
#[derive(Debug)]
struct Cached {
    /// The ACL event the parse is of.
    event_id: String,
    /// The parse.
    acl: Arc<Acl>,
}

/// The ACLs of the rooms, read from their current state and kept until the ACL event changes.
#[derive(Debug, Default)]
pub struct ServerAcls {
    /// The parsed ACL of each room that has one.
    rooms: Mutex<HashMap<String, Cached>>,
}

impl ServerAcls {
    /// Whether the ACL of `room_id` lets `server` take part: `true` when it has none.
    ///
    /// A failure to read the room's state is logged and denies the server.
    pub async fn server_allowed(&self, db: &PgPool, room_id: &str, server: &str) -> bool {
        match self.acl_of(db, room_id).await {
            Ok(found) => found.is_none_or(|acl| acl.allows(server)),
            Err(error) => {
                warn!(%error, room_id, server, "could not read a room's server ACL");
                false
            }
        }
    }

    /// The servers of `servers` that the ACL of `room_id` lets take part, in their order.
    ///
    /// A failure to read the room's state is logged and leaves none.
    pub async fn filter_allowed(
        &self,
        db: &PgPool,
        room_id: &str,
        servers: Vec<String>,
    ) -> Vec<String> {
        match self.acl_of(db, room_id).await {
            Ok(None) => servers,
            Ok(Some(acl)) => servers
                .into_iter()
                .filter(|server| acl.allows(server))
                .collect(),
            Err(error) => {
                warn!(%error, room_id, "could not read a room's server ACL");
                Vec::new()
            }
        }
    }

    /// The ACL in the current state of `room_id`, or `None` when it has no ACL event.
    async fn acl_of(&self, db: &PgPool, room_id: &str) -> AppResult<Option<Arc<Acl>>> {
        let current: Option<String> = sqlx::query_scalar(ACL_EVENT_ID_SQL)
            .bind(room_id)
            .bind(ACL_EVENT_TYPE)
            .fetch_optional(db)
            .await?;
        let Some(event_id) = current else {
            return Ok(None);
        };
        if let Some(hit) = self.cached(room_id, &event_id) {
            return Ok(Some(hit));
        }
        let Some(event) = matrix_event::get(db, &event_id).await? else {
            return Ok(None);
        };
        let acl = Arc::new(Acl::from_content(event.json.get("content")));
        self.remember(room_id, &event_id, &acl);
        Ok(Some(acl))
    }

    /// The kept parse of the ACL event `event_id` of `room_id`, if that is the one kept.
    fn cached(&self, room_id: &str, event_id: &str) -> Option<Arc<Acl>> {
        self.rooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(room_id)
            .filter(|kept| kept.event_id == event_id)
            .map(|kept| Arc::clone(&kept.acl))
    }

    /// Keeps `acl`, the parse of the ACL event `event_id` of `room_id`.
    fn remember(&self, room_id: &str, event_id: &str, acl: &Arc<Acl>) {
        let mut rooms = self.rooms.lock().unwrap_or_else(PoisonError::into_inner);
        if rooms.len() >= MAX_CACHED_ROOMS {
            rooms.clear();
        }
        let _previous: Option<Cached> = rooms.insert(
            room_id.to_owned(),
            Cached {
                event_id: event_id.to_owned(),
                acl: Arc::clone(acl),
            },
        );
    }
}

/// Whether the ACL of `room_id` lets `server` take part; `true` when Matrix is not loaded.
pub async fn allowed(state: &AppState, room_id: &str, server: &str) -> bool {
    let Some(matrix) = state.matrix.as_deref() else {
        return true;
    };
    matrix.acls.server_allowed(&state.db, room_id, server).await
}

/// Lets `origin` through when the ACL of `room_id` allows it.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the ACL denies the server.
pub async fn require(state: &AppState, room_id: &str, origin: &str) -> Result<(), MatrixError> {
    if allowed(state, room_id, origin).await {
        Ok(())
    } else {
        Err(MatrixError::forbidden(DENIED_MESSAGE))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The ACL of an event with this `content`.
    fn parse(content: &Value) -> Acl {
        Acl::from_content(Some(content))
    }

    /// `*` matches any run of characters, including none.
    #[test]
    fn a_star_matches_any_run() {
        let subdomains = parse(&json!({"allow": ["*.example.test"]}));
        assert!(subdomains.allows("a.example.test"), "one label");
        assert!(subdomains.allows("a.b.example.test"), "two labels");
        assert!(subdomains.allows(".example.test"), "an empty run");
        assert!(
            !subdomains.allows("example.test"),
            "the dot is part of the pattern"
        );
        assert!(
            !subdomains.allows("a.example.test.evil"),
            "the whole name must match"
        );
        let middle = parse(&json!({"allow": ["a*c"]}));
        assert!(middle.allows("ac"), "a star in the middle matches nothing");
        assert!(middle.allows("abbbc"), "or a run");
        assert!(!middle.allows("abbbd"), "but the end must match");
    }

    /// `?` matches exactly one character.
    #[test]
    fn a_question_mark_matches_one_character() {
        let one = parse(&json!({"allow": ["matrix?.test"]}));
        assert!(one.allows("matrix1.test"), "one character");
        assert!(!one.allows("matrix.test"), "not none");
        assert!(!one.allows("matrix12.test"), "not two");
    }

    /// Patterns and names are compared without regard to case.
    #[test]
    fn matching_ignores_case() {
        let folded = parse(&json!({"allow": ["*"], "deny": ["Evil.Test"]}));
        assert!(!folded.allows("EVIL.test"), "a denied name in another case");
        assert!(folded.allows("good.test"), "another name");
    }

    /// The port is not part of the name matched.
    #[test]
    fn the_port_is_stripped() {
        let denying = parse(&json!({"allow": ["*"], "deny": ["evil.test"]}));
        assert!(!denying.allows("evil.test"), "no port");
        assert!(!denying.allows("evil.test:8448"), "the default port");
        assert!(!denying.allows("evil.test:1234"), "another port");
        assert!(
            denying.allows("good.test:8448"),
            "a port on an allowed name"
        );
        let exact = parse(&json!({"allow": ["good.test"]}));
        assert!(exact.allows("good.test:8448"), "allowed whatever the port");
        let literal = parse(&json!({"allow": ["[::1]"]}));
        assert!(
            literal.allows("[::1]:8448"),
            "an IPv6 literal loses its port"
        );
    }

    /// A name matching both lists is denied.
    #[test]
    fn deny_wins_over_allow() {
        let both = parse(&json!({"allow": ["*"], "deny": ["*.evil.test"]}));
        assert!(!both.allows("a.evil.test"), "denied though `*` allows it");
        assert!(both.allows("a.good.test"), "others are allowed");
    }

    /// A name matching neither list is denied, and a missing allow list denies everyone.
    #[test]
    fn a_name_in_no_list_is_denied() {
        let listed = parse(&json!({"allow": ["good.test"]}));
        assert!(listed.allows("good.test"), "on the allow list");
        assert!(!listed.allows("other.test"), "on no list");
        let no_allow = parse(&json!({"deny": ["evil.test"]}));
        assert!(!no_allow.allows("good.test"), "no allow list allows nobody");
        let empty = parse(&json!({}));
        assert!(!empty.allows("good.test"), "an empty ACL denies everyone");
    }

    /// IP literals are allowed unless `allow_ip_literals` is `false`.
    #[test]
    fn ip_literals_follow_allow_ip_literals() {
        let open = parse(&json!({"allow": ["*"]}));
        assert!(open.allows("1.2.3.4"), "an IPv4 literal by default");
        assert!(
            open.allows("[2001:db8::1]:8448"),
            "an IPv6 literal by default"
        );
        let kept = parse(&json!({"allow": ["*"], "allow_ip_literals": true}));
        assert!(kept.allows("1.2.3.4:8448"), "an IPv4 literal when allowed");
        let closed = parse(&json!({"allow": ["*"], "allow_ip_literals": false}));
        assert!(!closed.allows("1.2.3.4"), "IPv4 refused");
        assert!(!closed.allows("1.2.3.4:8448"), "IPv4 with a port refused");
        assert!(!closed.allows("[2001:db8::1]"), "IPv6 refused");
        assert!(
            !closed.allows("[2001:db8::1]:8448"),
            "IPv6 with a port refused"
        );
        assert!(
            closed.allows("1.2.3.4.example.test"),
            "a hostname that starts like an IP"
        );
        assert!(closed.allows("example.test"), "a hostname");
        let not_boolean = parse(&json!({"allow": ["*"], "allow_ip_literals": "no"}));
        assert!(
            not_boolean.allows("1.2.3.4"),
            "a value that is not a boolean means true"
        );
    }

    /// Entries that are not strings and lists that are not lists are skipped.
    #[test]
    fn malformed_content_is_skipped() {
        let odd = parse(&json!({"allow": ["good.test", 7, null], "deny": "evil.test"}));
        assert!(odd.allows("good.test"), "the string entry counts");
        assert!(!odd.allows("evil.test"), "evil.test is on no allow list");
        let none = Acl::from_content(None);
        assert!(!none.allows("good.test"), "no content is an empty ACL");
    }

    /// A pattern with many stars is matched without blowing up.
    #[test]
    fn many_stars_are_cheap() {
        let pattern = format!("{}*b", "*a".repeat(40));
        let starry = parse(&json!({ "allow": [pattern] }));
        assert!(!starry.allows(&"a".repeat(200)), "no `b` to end on");
        assert!(
            starry.allows(&format!("{}b", "a".repeat(200))),
            "ends on `b`"
        );
    }
}
