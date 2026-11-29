//! The protocol layer: the map of how `WiredBE` speaks more than one wire protocol.
//!
//! A *protocol* is one federation or messaging protocol this codebase
//! implements (`ActivityPub`, and Matrix behind its feature). Each protocol is named by [`ProtocolId`]
//! and compiled in by one Cargo feature.
//!
//! # Naming rule
//!
//! Each protocol has exactly one id string, used everywhere: the `PROTOCOLS`
//! env value, the Cargo feature, the module `src/protocols/<id>.rs`, and the
//! prefix of its tables (`<id>_...`). `ActivityPub`'s id is `activitypub`; the
//! test-only fixture protocol's id is `fixture`.
//!
//! # Adding a protocol
//!
//! The ordered playbook is `docs/ADDING_A_PROTOCOL.md`; the design behind it
//! is decision 18 of `docs/ARCHITECTURE.md`. Read both before adding or
//! changing a protocol. The first step is here: add a variant to
//! [`ProtocolId`] (the compiler then points at every `match` on it, none of
//! which has a wildcard arm, and at [`ProtocolId::ALL`]), a Cargo feature
//! named by the id, and that feature in the `any(...)` list of the
//! `compile_error!` below.
//!
//! # Where the pieces live
//!
//! Under `src/protocols/`:
//!
//! - [`adapter`] holds [`ProtocolAdapter`](adapter::ProtocolAdapter), the one
//!   trait every protocol implements; required methods are decisions every
//!   protocol makes, methods with a default are optional hooks.
//! - [`registry`] maps each [`ProtocolId`] to its adapter
//!   ([`registry::adapter`]) and lists the ones an instance runs
//!   ([`registry::enabled`]); [`crate::app`] mounts exactly those.
//! - [`activitypub`] is `ActivityPub`'s adapter, a thin façade over the code in
//!   `src/federation/` and `src/api/activitypub*`.
//! - [`matrix`] is Matrix's adapter, a façade with no routes yet (see
//!   `docs/MATRIX.md`).
//! - `fixture` (test builds only) is the minimal adapter, the template to copy
//!   for a new protocol.
//!
//! Discovery is [`crate::discovery`]: owned `/.well-known` paths come from
//! [`ProtocolAdapter::well_known_routes`](adapter::ProtocolAdapter::well_known_routes),
//! and the shared documents (`WebFinger`, host-meta, `NodeInfo`) are served by
//! core with each protocol's contribution.
//!
//! [`identity`] holds the identifier schemes and the claim rules: how an
//! account gets its ID on each protocol (see its docs). [`events`] holds the
//! account lifecycle events every enabled protocol reacts to. This file only
//! names the protocols and declares the submodules.

pub mod activitypub;
pub mod adapter;
pub mod events;
#[cfg(any(test, feature = "integration-tests"))]
pub mod fixture;
pub mod identity;
pub mod matrix;
pub mod registry;

#[cfg(not(any(feature = "activitypub", feature = "matrix")))]
compile_error!("WiredBE needs at least one protocol feature: activitypub, matrix");
// Whoever adds a protocol adds its feature to the `any(...)` list above and to
// the message. The fixture protocol never counts: it exists only in test
// builds, so it must not satisfy this check.

/// Names one protocol this codebase implements.
///
/// Every `match` on this enum must list each variant and have no wildcard arm,
/// so that adding a variant fails to compile until every site handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProtocolId {
    /// `ActivityPub`, the fediverse protocol; id `activitypub`.
    ActivityPub,
    /// Matrix, the homeserver protocol; id `matrix`. Compiled by the `matrix` feature.
    Matrix,
    /// The test-only fixture protocol; id `fixture`. Never in a release build.
    #[cfg(any(test, feature = "integration-tests"))]
    Fixture,
}

impl ProtocolId {
    /// Every protocol in this build, in registry order, `ActivityPub` first.
    pub const ALL: &'static [Self] = &[
        Self::ActivityPub,
        Self::Matrix,
        #[cfg(any(test, feature = "integration-tests"))]
        Self::Fixture,
    ];

    /// The protocol's one id string.
    ///
    /// It is the `PROTOCOLS` value, the Cargo feature, the module name and the
    /// table prefix (see the module docs).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ActivityPub => "activitypub",
            Self::Matrix => "matrix",
            #[cfg(any(test, feature = "integration-tests"))]
            Self::Fixture => "fixture",
        }
    }

    /// Parses an id string, ignoring ASCII case and surrounding whitespace.
    ///
    /// Returns `None` for a name that is not a protocol of this build.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|id| id.as_str().eq_ignore_ascii_case(name))
    }

    /// Whether this build includes the protocol's code.
    ///
    /// `ActivityPub` and Matrix follow their Cargo features; the fixture is
    /// compiled wherever it exists.
    #[must_use]
    pub const fn is_compiled(self) -> bool {
        match self {
            Self::ActivityPub => cfg!(feature = "activitypub"),
            Self::Matrix => cfg!(feature = "matrix"),
            #[cfg(any(test, feature = "integration-tests"))]
            Self::Fixture => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// Every id in `ALL` parses back from its own string.
    #[test]
    fn parse_round_trips_every_id() {
        for id in ProtocolId::ALL {
            assert_eq!(ProtocolId::parse(id.as_str()), Some(*id));
        }
    }

    /// `parse` ignores ASCII case.
    #[test]
    fn parse_is_case_insensitive() {
        assert_eq!(
            ProtocolId::parse("ActivityPub"),
            Some(ProtocolId::ActivityPub)
        );
        assert_eq!(
            ProtocolId::parse("ACTIVITYPUB"),
            Some(ProtocolId::ActivityPub)
        );
        assert_eq!(ProtocolId::parse("FIXTURE"), Some(ProtocolId::Fixture));
        assert_eq!(ProtocolId::parse("Matrix"), Some(ProtocolId::Matrix));
    }

    /// `parse` finds `matrix`, trimmed.
    #[test]
    fn parse_finds_matrix() {
        assert_eq!(ProtocolId::parse(" matrix "), Some(ProtocolId::Matrix));
    }

    /// `parse` trims surrounding whitespace.
    #[test]
    fn parse_trims_whitespace() {
        assert_eq!(
            ProtocolId::parse("  activitypub\t\n"),
            Some(ProtocolId::ActivityPub)
        );
    }

    /// `parse` rejects unknown, empty and padded-inside names.
    #[test]
    fn parse_rejects_unknown_names() {
        assert_eq!(ProtocolId::parse("matrix2"), None);
        assert_eq!(ProtocolId::parse(""), None);
        assert_eq!(ProtocolId::parse("   "), None);
        assert_eq!(ProtocolId::parse("activity pub"), None);
        assert_eq!(ProtocolId::parse("activitypub,fixture"), None);
    }

    /// `ActivityPub` is first in registry order.
    #[test]
    fn activitypub_is_first() {
        assert_eq!(ProtocolId::ALL.first(), Some(&ProtocolId::ActivityPub));
    }

    /// Matrix follows `ActivityPub` and precedes the fixture.
    #[test]
    fn matrix_is_second() {
        assert_eq!(ProtocolId::ALL.get(1), Some(&ProtocolId::Matrix));
    }

    /// No two protocols share an id string, and no variant is listed twice.
    #[test]
    fn id_strings_are_unique() {
        let names: HashSet<&str> = ProtocolId::ALL
            .iter()
            .copied()
            .map(ProtocolId::as_str)
            .collect();
        let variants: HashSet<ProtocolId> = ProtocolId::ALL.iter().copied().collect();
        assert_eq!(names.len(), ProtocolId::ALL.len());
        assert_eq!(variants.len(), ProtocolId::ALL.len());
    }

    /// The id strings are the documented ones.
    #[test]
    fn as_str_gives_the_documented_ids() {
        assert_eq!(ProtocolId::ActivityPub.as_str(), "activitypub");
        assert_eq!(ProtocolId::Matrix.as_str(), "matrix");
        assert_eq!(ProtocolId::Fixture.as_str(), "fixture");
    }

    /// The fixture and `ActivityPub` are compiled in a default test build.
    #[test]
    fn default_protocols_are_compiled_in_default_builds() {
        assert!(ProtocolId::ActivityPub.is_compiled());
        assert!(ProtocolId::Fixture.is_compiled());
    }

    /// Matrix is compiled exactly when the `matrix` feature is on.
    #[test]
    fn matrix_follows_its_feature() {
        assert_eq!(ProtocolId::Matrix.is_compiled(), cfg!(feature = "matrix"));
    }

    /// The derived order follows `ALL`.
    #[test]
    fn ordering_follows_registry_order() {
        let mut sorted = ProtocolId::ALL.to_vec();
        sorted.sort();
        assert_eq!(sorted, ProtocolId::ALL);
    }
}
