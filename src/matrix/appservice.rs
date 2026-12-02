//! Matrix application services: bridges and bots registered by a file.
//!
//! The operator names the registration files in
//! `MATRIX_APP_SERVICE_CONFIG_FILES`; they are the ones Synapse loads through
//! `app_service_config_files`. [`AppServiceRegistry::load`] reads and checks
//! them at startup, and [`MatrixState`](crate::matrix::state_handle::MatrixState)
//! holds the result. Client authentication ([`crate::matrix::auth`]),
//! registration, login and the exclusivity checks read it, and [`account`]
//! creates the services' users. Events and ephemeral data are pushed to a
//! service with a `url`: [`push`] and [`ephemeral`] queue them for the services
//! [`interest`] picks, and [`send`] delivers the queue. A missing user or alias
//! of a service's namespace is asked of it ([`query`]), and a service can have
//! the connection checked ([`ping`]). What bridges need for end-to-end
//! encryption is added to the pushes by [`e2ee`].
//!
//! The format is the "Registration" section of
//! `../matrix-spec/content/application-service-api.md`.

pub mod account;
pub mod e2ee;
pub mod ephemeral;
pub mod interest;
mod namespace;
mod parse;
pub mod ping;
pub mod push;
pub mod query;
mod registry;
mod request;
pub mod send;

use std::fmt;

use url::Url;

use crate::config::Toggle;

use self::interest::RoomFacts;
pub use self::{
    namespace::{Namespace, Namespaces},
    registry::{AppServiceError, AppServiceRegistry},
};

/// The `type` of a registration or login made by an application service.
pub const LOGIN_TYPE: &str = "m.login.application_service";

/// The `errcode` refusing a service with `io.element.msc4190` a signed-in session.
pub const LOGIN_UNSUPPORTED: &str = "M_APPSERVICE_LOGIN_UNSUPPORTED";

/// One registered application service.
///
/// `Debug` hides both tokens.
#[derive(Clone)]
pub struct AppService {
    /// The unique ID the operator knows it by.
    pub id: String,
    /// Where events are pushed; `None` (`url: null`) means no pushes.
    pub url: Option<Url>,
    /// The token the application service authenticates to this server with.
    pub as_token: String,
    /// The token this server authenticates to the application service with.
    pub hs_token: String,
    /// The localpart of the service's own user.
    pub sender_localpart: String,
    /// The full user ID of the service's own user, on this server.
    pub sender: String,
    /// The users, aliases and rooms the service claims.
    pub namespaces: Namespaces,
    /// Whether the users it masquerades as are rate limited.
    pub rate_limited: Toggle,
    /// The third-party protocols it bridges.
    pub protocols: Vec<String>,
    /// Whether it asks for ephemeral data (`receive_ephemeral`).
    pub receive_ephemeral: Toggle,
    /// The unstable spelling, `de.sorunome.msc2409.push_ephemeral`.
    pub push_ephemeral: Toggle,
    /// Whether it asks for the `org.matrix.msc3202` transaction extensions.
    pub msc3202: Toggle,
    /// Whether it asks for the `io.element.msc4190` device management.
    pub msc4190: Toggle,
}

impl AppService {
    /// Whether `user_id` is the service's own `sender_localpart` user.
    #[must_use]
    pub fn is_sender(&self, user_id: &str) -> bool {
        self.sender == user_id
    }

    /// Whether `user_id` is the service's own user or in its user namespaces.
    #[must_use]
    pub fn is_interested_in_user(&self, user_id: &str) -> bool {
        self.is_sender(user_id) || namespace::first_match(&self.namespaces.users, user_id).is_some()
    }

    /// Whether the room alias `alias` is in the service's alias namespaces.
    #[must_use]
    pub fn is_interested_in_alias(&self, alias: &str) -> bool {
        namespace::first_match(&self.namespaces.aliases, alias).is_some()
    }

    /// Whether the room ID `room_id` is in the service's room namespaces.
    ///
    /// Only the ID is matched, not the room's aliases or members.
    #[must_use]
    pub fn is_interested_in_room(&self, room_id: &str) -> bool {
        namespace::first_match(&self.namespaces.rooms, room_id).is_some()
    }

    /// Whether only this service may have the user `user_id`.
    ///
    /// Its own user always is; otherwise the first matching namespace decides.
    #[must_use]
    pub fn is_exclusive_user(&self, user_id: &str) -> bool {
        self.is_sender(user_id) || namespace::is_exclusive(&self.namespaces.users, user_id)
    }

    /// Whether only this service may create the room alias `alias`.
    #[must_use]
    pub fn is_exclusive_alias(&self, alias: &str) -> bool {
        namespace::is_exclusive(&self.namespaces.aliases, alias)
    }

    /// Whether the room ID `room_id` is exclusively this service's.
    #[must_use]
    pub fn is_exclusive_room(&self, room_id: &str) -> bool {
        namespace::is_exclusive(&self.namespaces.rooms, room_id)
    }

    /// Whether the service follows the room, by its ID, aliases or members.
    #[must_use]
    pub fn follows_room(&self, room: &RoomFacts) -> bool {
        self.is_interested_in_room(&room.room_id)
            || room
                .aliases
                .iter()
                .any(|alias| self.is_interested_in_alias(alias))
            || room
                .members
                .iter()
                .any(|member| self.is_interested_in_user(member))
    }

    /// Whether the service is sent an event of `room`.
    ///
    /// `users` are the event's sender and, for a membership event, its target.
    #[must_use]
    pub fn follows_event(&self, room: &RoomFacts, users: &[&str]) -> bool {
        users.iter().any(|user| self.is_interested_in_user(user)) || self.follows_room(room)
    }
}

impl fmt::Debug for AppService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppService")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("as_token", &"<redacted>")
            .field("hs_token", &"<redacted>")
            .field("sender_localpart", &self.sender_localpart)
            .field("sender", &self.sender)
            .field("namespaces", &self.namespaces)
            .field("rate_limited", &self.rate_limited)
            .field("protocols", &self.protocols)
            .field("receive_ephemeral", &self.receive_ephemeral)
            .field("push_ephemeral", &self.push_ephemeral)
            .field("msc3202", &self.msc3202)
            .field("msc4190", &self.msc4190)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registration with one namespace of each kind.
    const REGISTRATION: &str = r"
id: irc
url: null
as_token: as-secret-token
hs_token: hs-secret-token
sender_localpart: ircbot
namespaces:
  users:
    - exclusive: true
      regex: '@_irc_.*:example\.org'
    - exclusive: false
      regex: '@.*_shared:example\.org'
  aliases:
    - exclusive: true
      regex: '#_irc_.*:example\.org'
  rooms:
    - exclusive: false
      regex: '!ircroom:example\.org'
";

    /// The service [`REGISTRATION`] describes, on `example.org`.
    fn service() -> AppService {
        parse::parse(REGISTRATION, "example.org").expect("the registration is valid")
    }

    #[test]
    fn user_namespaces_match_the_whole_id() {
        let service = service();
        assert!(service.is_interested_in_user("@_irc_bob:example.org"));
        for other in [
            "@x_irc_bob:example.org",
            "x@_irc_bob:example.org",
            "@_irc_bob:example.org.evil",
            "@_irc_bob:exampleXorg",
            "@bob:example.org",
        ] {
            assert!(!service.is_interested_in_user(other), "{other}");
            assert!(!service.is_exclusive_user(other), "{other}");
        }
    }

    #[test]
    fn exclusivity_follows_the_matching_namespace() {
        let service = service();
        assert!(service.is_exclusive_user("@_irc_bob:example.org"));
        assert!(service.is_interested_in_user("@a_shared:example.org"));
        assert!(!service.is_exclusive_user("@a_shared:example.org"));
        assert!(
            service.is_exclusive_user("@_irc_a_shared:example.org"),
            "the first matching namespace decides"
        );
    }

    #[test]
    fn the_sender_is_interesting_and_exclusive() {
        let service = service();
        assert!(service.is_sender("@ircbot:example.org"));
        assert!(service.is_interested_in_user("@ircbot:example.org"));
        assert!(service.is_exclusive_user("@ircbot:example.org"));
        assert!(!service.is_sender("@ircbot:elsewhere.org"));
        assert!(!service.is_sender("@_irc_bob:example.org"));
    }

    #[test]
    fn alias_namespaces_match_aliases() {
        let service = service();
        assert!(service.is_interested_in_alias("#_irc_chan:example.org"));
        assert!(service.is_exclusive_alias("#_irc_chan:example.org"));
        assert!(!service.is_interested_in_alias("#x_irc_chan:example.org"));
        assert!(!service.is_exclusive_alias("#chan:example.org"));
    }

    #[test]
    fn room_namespaces_match_room_ids() {
        let service = service();
        assert!(service.is_interested_in_room("!ircroom:example.org"));
        assert!(!service.is_exclusive_room("!ircroom:example.org"));
        assert!(!service.is_interested_in_room("!ircroom:example.org2"));
        assert!(!service.is_exclusive_room("!other:example.org"));
    }

    #[test]
    fn debug_hides_the_tokens() {
        let debug = format!("{:?}", service());
        assert!(!debug.contains("as-secret-token"), "as_token: {debug}");
        assert!(!debug.contains("hs-secret-token"), "hs_token: {debug}");
        assert!(debug.contains("<redacted>"), "redaction marker: {debug}");
        assert!(debug.contains("ircbot"), "the rest is shown: {debug}");
    }
}
