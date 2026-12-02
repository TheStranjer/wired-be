//! The `users` table: one table for local accounts and remote actors.
//!
//! Per `docs/ARCHITECTURE.md` decision 7 a local user (`alice`) and a
//! remote mirror (`alice@remote.example`) share the table, told apart by
//! the `local` flag. [`NewUser::default`] mirrors the column defaults, and
//! [`NewUser::local`] is the usual starting point for a local account. The
//! reference shape is Pleroma's `User` schema (`lib/pleroma/user.ex`); the
//! ticket columns are the authoritative subset.
//!
//! Denormalised counters move only through [`update_counts`], which is
//! atomic in SQL and clamps every count at zero. The URL of a local actor
//! and its endpoints come from [`local_ap_id`] and the helpers beside it,
//! so federation and the API build them the same way.
//!
//! `password_hash` and `mfa_settings` (which holds the TOTP secret) are
//! secrets: the manual `Debug` impls in this module redact them, so they can
//! never reach a log line. The `ActivityPub` plumbing (endpoints, keys) is not
//! on this table: it lives in [`crate::models::activitypub_actor`].
//!
//! Registration and password login live in [`register`]; the MFA column's
//! shape and updates live in [`mfa`]; the email-confirmation token, its
//! letter and its two writers live in [`confirmation`]; and the admin API's
//! filtered listing and nickname-or-id lookup live in [`admin`].
//!
//! The rest of the table's work is split by job behind this file: the
//! [`User`] record, the [`NewUser`] shape and its [`insert`], the single
//! reads and the MRF preload reads, the directory and birthday listings,
//! the whole-column setters, the credential and deletion writes, and the
//! profile write. Each lives in its own submodule and is re-exported
//! here, so every outside path stays `crate::models::user::…`.

mod birthdays;
mod credentials;
mod deletion;
mod directory;
mod inboxes;
mod insert;
mod lookup;
mod mrf_preload;
mod new_user;
mod profile;
mod record;
mod setters;

pub mod admin;
pub mod confirmation;
pub mod mfa;
pub mod notification_settings;
pub mod register;

#[cfg(test)]
mod test_support;

pub use birthdays::birthday_accounts;
pub use credentials::{set_activation, set_email, set_password, set_password_reset_pending};
pub use deletion::{mark_deleted, mark_deleted_by_domain, purge_personal_data};
pub use directory::{DirectoryOrder, directory_page};
pub use inboxes::all_remote_inboxes;
pub use insert::{CountDelta, insert, insert_row};
pub use lookup::{
    active_local_ids, find_password_reset_target, get_by_acct, get_by_ap_id, get_by_email,
    get_by_id, get_by_nickname, get_by_public_key_id, get_many, nickname_taken,
    require_local_active, require_local_resolvable,
};
pub use mrf_preload::{counts_by_ap_id, local_tags_by_ap_id, tags_by_ap_id};
pub use new_user::NewUser;
pub use profile::{
    PleromaPrefs, ProfileFields, update_avatar_url, update_display_name, update_profile,
};
pub use record::User;
pub use setters::{
    mark_moved, set_also_known_as, set_email_notifications, set_moved_to, set_nickname,
    set_settings_store, update_counts,
};

/// `actor_type` a [`NewUser`] starts with: the `ActivityPub` default actor
/// kind, matching the column default.
pub const DEFAULT_ACTOR_TYPE: &str = "Person";

/// `default_scope` a [`NewUser`] starts with: the visibility new statuses
/// get, matching the column default (Pleroma's `:defaults` `access`).
pub const DEFAULT_SCOPE: &str = "public";

/// The nickname of the instance actor: the local `Application` account
/// that signs this instance's fetches and owns server-level activities
/// (see [`crate::services::instance_actor`]).
///
/// It is deliberately not a registrable handle and never a listed account.
pub const INSTANCE_ACTOR_NICKNAME: &str = "internal.fetch";

/// The nickname of the server-notices account: the local `Application`
/// account Matrix server notices come from (see `matrix::server_notices`).
///
/// Like the instance actor's it is not a registrable handle and never a
/// listed account.
pub const SERVER_NOTICES_NICKNAME: &str = "internal.notices";

/// What the nickname of a Matrix application service's account starts with.
///
/// Such a nickname holds a `.`, so nobody can register it (see
/// [`User::is_appservice_user`]).
pub const APPSERVICE_NICKNAME_PREFIX: &str = "as.";

/// Shared SQL fragment appending the exclusion of the internal accounts to a `WHERE` clause.
///
/// The internal accounts are the instance actor, the server-notices account
/// and the accounts of Matrix application services (local nicknames starting
/// with [`APPSERVICE_NICKNAME_PREFIX`]). Every query that counts or lists users
/// for a public listing (instance stats, `NodeInfo` counters, and their
/// search/directory/suggestions counterparts when they arrive) ends its
/// predicate with this fragment, so the accounts never show up in them; lookups
/// that name an account directly ([`get_by_nickname`], [`get_by_acct`]) are
/// allowed to find it.
///
/// The literals are kept in step with [`INSTANCE_ACTOR_NICKNAME`],
/// [`SERVER_NOTICES_NICKNAME`] and [`APPSERVICE_NICKNAME_PREFIX`] by a test.
pub const NOT_INSTANCE_ACTOR: &str = " AND nickname NOT IN ('internal.fetch', 'internal.notices') \
     AND NOT (local AND nickname LIKE 'as.%')";

/// [`NOT_INSTANCE_ACTOR`] for a query that aliases `users` as `u`.
///
/// The literals are kept in step with [`INSTANCE_ACTOR_NICKNAME`],
/// [`SERVER_NOTICES_NICKNAME`] and [`APPSERVICE_NICKNAME_PREFIX`] by a test.
pub const NOT_INSTANCE_ACTOR_U: &str = " AND u.nickname NOT IN ('internal.fetch', 'internal.notices') \
     AND NOT (u.local AND u.nickname LIKE 'as.%')";

/// A Postgres `boolean` column as a named flag.
///
/// `User` and `NewUser` carry twenty booleans each; Clippy's
/// `struct_excessive_bools` (denied, threshold 2) wants them modelled, not
/// piled up, so every boolean column is a `Flag`. The `sqlx` transparent
/// derive makes it encode, decode and compare exactly like the inner
/// `bool`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, sqlx::Type)]
#[sqlx(transparent)]
pub struct Flag(bool);

impl Flag {
    /// Wraps a raw boolean as a flag.
    #[must_use]
    pub const fn new(value: bool) -> Self {
        Self(value)
    }

    /// The raw boolean behind the flag.
    #[must_use]
    pub const fn get(self) -> bool {
        self.0
    }
}

/// A `bool` is already a valid flag value; `true.into()` sets one.
impl From<bool> for Flag {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

/// Where an account stands between registration and use: Pleroma's
/// `User.account_status` (`lib/pleroma/user.ex`) over the states this
/// server tracks.
///
/// They are weighed in Pleroma's order — a deactivated account outranks an
/// unapproved one, which outranks an unconfirmed one. (Pleroma's
/// `:password_reset_pending` has no column here; the password-reset ticket
/// adds its arm.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountStatus {
    /// Nothing waits: the account logs in and uses its tokens.
    Active,
    /// [`is_active`](User::is_active) is false, or an admin disabled the
    /// account ([`disabled_at`](User::disabled_at)).
    Deactivated,
    /// Staff have not approved the registration
    /// ([`approval_pending`](User::approval_pending) is set).
    ApprovalPending,
    /// The email address is not confirmed
    /// ([`email_confirmed`](User::email_confirmed) is false).
    ConfirmationPending,
}

/// The `ActivityPub` actor id of the local account `nickname` on the
/// instance served at `base_url`: `{base_url}/users/{nickname}`.
#[must_use]
pub fn local_ap_id(base_url: &str, nickname: &str) -> String {
    format!("{base_url}/users/{nickname}")
}

/// The inbox endpoint of actor `ap_id`: `{ap_id}/inbox`.
#[must_use]
pub fn inbox(ap_id: &str) -> String {
    format!("{ap_id}/inbox")
}

/// The outbox collection of actor `ap_id`: `{ap_id}/outbox`.
#[must_use]
pub fn outbox(ap_id: &str) -> String {
    format!("{ap_id}/outbox")
}

/// The followers collection of actor `ap_id`: `{ap_id}/followers`.
#[must_use]
pub fn followers(ap_id: &str) -> String {
    format!("{ap_id}/followers")
}

/// The address naming the followers collection of actor `ap_id`, whose
/// stored collection id is `stored`.
///
/// `stored` is the id read from the account's `activitypub_actors` row (what
/// the publisher expands, and what a peer's own documents name): it wins when
/// the row carries one, and the [`followers`] construction answers when it
/// does not (or when the account has no row).
#[must_use]
pub fn followers_address_of(ap_id: &str, stored: Option<&str>) -> String {
    stored.map_or_else(|| followers(ap_id), str::to_owned)
}

/// The following collection of actor `ap_id`: `{ap_id}/following`.
#[must_use]
pub fn following(ap_id: &str) -> String {
    format!("{ap_id}/following")
}

/// The featured (pinned) collection of actor `ap_id`: `{ap_id}/collections/featured`.
///
/// The single source of truth: the actor document advertises it, the router
/// serves it and a pin's `Add`/`Remove` names it as the `target`.
#[must_use]
pub fn featured(ap_id: &str) -> String {
    format!("{ap_id}/collections/featured")
}

/// The featured-hashtags collection of actor `ap_id`: `{ap_id}/collections/tags`.
///
/// The single source of truth: the actor document advertises it as
/// `featuredTags` and the router serves it.
#[must_use]
pub fn featured_tags(ap_id: &str) -> String {
    format!("{ap_id}/collections/tags")
}

#[cfg(test)]
mod tests {
    use super::test_support::BASE;

    use super::*;

    /// The shared exclusion fragment must name exactly the instance actor
    /// nickname, or the listing queries and the service would drift apart.
    #[test]
    fn the_instance_actor_exclusion_names_the_instance_actor() {
        assert!(
            NOT_INSTANCE_ACTOR.contains(INSTANCE_ACTOR_NICKNAME),
            "the SQL fragment excludes the account the constant names"
        );
        assert!(
            NOT_INSTANCE_ACTOR_U.contains(INSTANCE_ACTOR_NICKNAME),
            "so does the `u`-aliased fragment"
        );
        assert!(
            NOT_INSTANCE_ACTOR.contains(SERVER_NOTICES_NICKNAME),
            "the fragment excludes the server-notices account too"
        );
        assert!(
            NOT_INSTANCE_ACTOR_U.contains(SERVER_NOTICES_NICKNAME),
            "so does the `u`-aliased fragment"
        );
        for fragment in [NOT_INSTANCE_ACTOR, NOT_INSTANCE_ACTOR_U] {
            assert!(
                fragment.contains(&format!("LIKE '{APPSERVICE_NICKNAME_PREFIX}%'")),
                "application service accounts are excluded: {fragment}"
            );
        }
    }

    #[test]
    fn the_featured_tags_collection_lives_under_collections_tags() {
        assert_eq!(
            featured_tags(&local_ap_id(BASE, "alice")),
            "https://test.example/users/alice/collections/tags"
        );
    }

    #[test]
    fn url_helpers_append_the_activitypub_paths() {
        let alice = local_ap_id(BASE, "alice");
        assert_eq!(
            alice, "https://test.example/users/alice",
            "local ap_id path"
        );
        assert_eq!(
            inbox(&alice),
            "https://test.example/users/alice/inbox",
            "inbox"
        );
        assert_eq!(
            outbox(&alice),
            "https://test.example/users/alice/outbox",
            "outbox"
        );
        assert_eq!(
            followers(&alice),
            "https://test.example/users/alice/followers",
            "followers"
        );
        assert_eq!(
            following(&alice),
            "https://test.example/users/alice/following",
            "following"
        );
        assert_eq!(
            featured(&alice),
            "https://test.example/users/alice/collections/featured",
            "featured"
        );
        assert_eq!(
            inbox("https://remote.example/users/bob"),
            "https://remote.example/users/bob/inbox",
            "works on remote ids too"
        );
    }
}
