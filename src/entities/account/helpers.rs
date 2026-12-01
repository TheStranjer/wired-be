//! The helpers the renders share: the two viewer-privacy rules, the URL
//! and handle builders and the profile-metadata mapping.
//!
//! Nothing here builds an entity: each function answers one stored value,
//! one URL or one list of [`Field`]s, and the renders in `entity_render`
//! and `pleroma` reach into this module for them instead of duplicating a
//! rule.

use serde_json::Value;

#[cfg(doc)]
use super::AccountSource;

use super::{AccountViewer, Field};
use crate::{
    config::Config, default_assets, models::user::User, services::media_proxy,
    util::sanitize::sanitize_display_name,
};

/// Whether `viewer` is looking at their own account — Pleroma's
/// `self = opts[:for] == user`, compared by primary key.
pub(super) fn is_owner_of(viewer: AccountViewer<'_>, user: &User) -> bool {
    viewer.is_some_and(|account| account.id == user.id)
}

/// The count an account shows: for a remote account the count its own
/// server reported (`remote`) when it is known, else the `seen` counter
/// this instance keeps; a local account always shows `seen`.
const fn shown_count(user: &User, remote: Option<i32>, seen: i32) -> i32 {
    match remote {
        Some(reported) if !user.local.get() => reported,
        _ => seen,
    }
}

/// `followers_count` as a viewer may see it: the count the account's own
/// server reported when it is a remote account and that is known, else the
/// stored counter; `0` for anyone but the owner once the account hides the
/// count (the behaviour Pleroma's renderer gates on `hide_followers_count`).
pub(super) const fn visible_followers_count(user: &User, is_self: bool) -> i32 {
    if user.hide_followers_count.get() && !is_self {
        0
    } else {
        shown_count(user, user.remote_followers_count, user.followers_count)
    }
}

/// [`visible_followers_count`]'s counterpart for the follow count and
/// `hide_follows_count`.
pub(super) const fn visible_following_count(user: &User, is_self: bool) -> i32 {
    if user.hide_follows_count.get() && !is_self {
        0
    } else {
        shown_count(user, user.remote_following_count, user.following_count)
    }
}

/// `statuses_count` as the entity shows it: the count the account's own
/// server reported when it is a remote account and that is known, else the
/// stored counter. Nothing hides it.
pub(super) const fn visible_statuses_count(user: &User) -> i32 {
    shown_count(user, user.remote_statuses_count, user.statuses_count)
}

/// The avatar/banner URL a remote user's profile renders with: the stored
/// `stored_url`, or `{media_base_url}{default_path}` when unset, then
/// through the media proxy helper — remote users only (ticket), so a local
/// user's images pass through untouched. The default assets are served by
/// the backend under `/media/default` (see [`crate::default_assets`]), so
/// the fallback hangs off [`Config::media_base_url`].
///
/// Crate-visible because the admin API's account entity renders the same
/// `avatar` Pleroma's `AdminAPI.AccountView` puts through
/// `User.avatar_url/1 |> MediaProxy.url/1` (see
/// [`AdminAccount`](crate::entities::admin_account::AdminAccount)).
pub(crate) fn profile_image(
    user: &User,
    config: &Config,
    stored_url: Option<&str>,
    default_path: &str,
) -> String {
    let fallback = default_assets::url(config, default_path);
    let url = stored_url.unwrap_or(&fallback);
    if user.local.get() {
        url.to_owned()
    } else {
        media_proxy::proxy_url(config, url)
    }
}

/// Pleroma's `strip_tags(user.name || user.nickname)`: the display name
/// when the account has one, the handle when it does not, and either way
/// reduced to one line of plain text (the column holds sanitized markup, so
/// a name fetched from a remote actor can still carry tags). Crate-visible
/// because the admin API's account entity and the push job's notification
/// title both render this one rule.
pub(crate) fn plain_display_name(user: &User) -> String {
    let stored = if user.name.is_empty() {
        user.nickname.as_str()
    } else {
        user.name.as_str()
    };
    sanitize_display_name(stored)
}

/// The part of `nickname` before the first `@` — Pleroma's
/// `username_from_nickname`.
pub(crate) fn nickname_part(nickname: &str) -> &str {
    nickname
        .split_once('@')
        .map_or(nickname, |(nick, _domain)| nick)
}

/// The fully-qualified `nick@domain` handle (Pleroma's
/// `User.full_nickname`): a remote nickname is stored with its host and
/// passes through; a local one gains [`Config::local_domain`], the handle
/// domain, not the web host. Crate-visible
/// because the alias endpoints render stored actor ids back as these
/// handles (see [`crate::api::pleroma_account_settings`]).
#[must_use]
pub(crate) fn full_nickname(user: &User, config: &Config) -> String {
    if user.nickname.contains('@') {
        user.nickname.clone()
    } else {
        format!("{}@{}", user.nickname, config.local_domain())
    }
}

/// Maps a stored profile-metadata jsonb — an array of `{name, value}`
/// objects — into entity [`Field`]s, used for both columns: the `fields`
/// jsonb whose values are sanitized HTML renders the top-level entity, and
/// the `raw_fields` jsonb whose values are the editing text renders
/// [`AccountSource::fields`]. Entries without a string `name` and `value`
/// are skipped, and stored jsonb of any other shape renders as the empty
/// list, so malformed storage never fails a response.
pub(super) fn fields_from_json(stored: &Value) -> Vec<Field> {
    stored.as_array().map_or_default(|entries| {
        entries
            .iter()
            .filter_map(|entry| {
                let name = entry.get("name").and_then(Value::as_str)?;
                let value = entry.get("value").and_then(Value::as_str)?;
                Some(Field {
                    name: name.to_owned(),
                    value: value.to_owned(),
                    verified_at: None,
                })
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entities::account::{DEFAULT_AVATAR_PATH, DEFAULT_BANNER_PATH, test_support::*},
        models::user::Flag,
    };

    #[test]
    fn null_images_and_urls_fall_back_to_the_instance() {
        let config = Config::for_tests();
        let mut alice = base_user("alice", &format!("{BASE}/users/alice"));
        alice.local = Flag::new(true);
        let value = render(&alice, &config);
        assert_eq!(
            value["avatar"],
            serde_json::json!(format!("{BASE}/media/default/avi.png")),
            "a missing avatar gets the instance default"
        );
        assert_eq!(
            value["header"],
            serde_json::json!(format!("{BASE}/media/default/banner.png")),
            "a missing banner gets the instance default"
        );
        assert_eq!(
            value["url"],
            serde_json::json!(format!("{BASE}/users/alice")),
            "a missing profile_url renders the actor id"
        );
        assert_eq!(
            value["fqn"],
            serde_json::json!("alice@test.example"),
            "a local nickname gains the config domain"
        );
    }

    /// The unset avatar/banner fall back to the paths under
    /// `MEDIA_BASE_URL`, wherever it points, and ignore `FRONTEND_BASE_URL`.
    #[test]
    fn default_images_follow_the_media_base_url() {
        let mut config = Config::for_tests();
        config.media_base_url = "https://cdn.example/files".to_owned();
        config.frontend_base_url = "https://fe.example".to_owned();
        let mut alice = base_user("alice", &format!("{BASE}/users/alice"));
        alice.local = Flag::new(true);
        let value = render(&alice, &config);
        for (key, path) in [
            ("avatar", DEFAULT_AVATAR_PATH),
            ("avatar_static", DEFAULT_AVATAR_PATH),
            ("header", DEFAULT_BANNER_PATH),
            ("header_static", DEFAULT_BANNER_PATH),
        ] {
            let url = value[key].as_str().unwrap();
            assert!(
                url == format!("https://cdn.example/files{path}"),
                "{key} falls back to {path} under the media base URL: {url}"
            );
        }

        let defaults = render(&alice, &Config::for_tests());
        assert_eq!(
            defaults["avatar"],
            serde_json::json!(format!("{BASE}/media{DEFAULT_AVATAR_PATH}")),
            "the default media base URL puts the avatar under /media"
        );
        assert_eq!(
            defaults["header"],
            serde_json::json!(format!("{BASE}/media{DEFAULT_BANNER_PATH}")),
            "and the banner"
        );
    }

    #[test]
    fn fields_map_to_name_value_and_null_verified_at() {
        let config = Config::for_tests();
        let mut alice = base_user("alice", &format!("{BASE}/users/alice"));
        alice.fields = serde_json::json!([
            {"name": "one", "value": "<b>1</b>"},
            {"name": "two", "value": "2", "verified_at": "2020-01-01"},
            {"name": "no value"},
            {"name": 3, "value": "4"},
            "not an object",
        ]);
        let value = render(&alice, &config);
        assert_eq!(
            value["fields"],
            serde_json::json!([
                {"name": "one", "value": "<b>1</b>", "verified_at": null},
                {"name": "two", "value": "2", "verified_at": null},
            ]),
            "entries map in order with verified_at null; malformed ones are skipped"
        );

        alice.fields = serde_json::json!({"not": "an array"});
        let malformed = render(&alice, &config);
        assert_eq!(
            malformed["fields"],
            serde_json::json!([]),
            "jsonb of another shape renders as the empty list"
        );
    }

    #[test]
    fn hidden_follow_counts_are_zero_for_everyone_but_the_owner() {
        let config = Config::for_tests();
        let mut alice = alice_with_pleroma_profile();
        alice.hide_followers_count = Flag::new(true);
        alice.hide_follows_count = Flag::new(true);
        alice.followers_count = 5;
        alice.following_count = 6;
        let stranger = mallory();

        for who in [None, Some(&stranger)] {
            let value = render_for(who, &alice, &config);
            assert_eq!(
                value["followers_count"], 0,
                "a hidden follower count renders as zero"
            );
            assert_eq!(
                value["following_count"], 0,
                "a hidden follow count renders as zero"
            );
            assert_eq!(
                pleroma_of(&value)["hide_followers_count"],
                true,
                "the flag itself is public: clients learn what is hidden"
            );
        }

        let own = render_for(Some(&alice), &alice, &config);
        assert_eq!(
            own["followers_count"], 5,
            "the owner always sees the stored counters"
        );
        assert_eq!(
            own["following_count"], 6,
            "the owner always sees the stored counters"
        );
    }

    #[test]
    fn remote_user_images_are_proxied_when_the_media_proxy_is_enabled() {
        let config = proxy_config();
        let value = render(&remote_user_with_images(), &config);
        for (key, suffix) in [
            ("avatar", "/avatar.png"),
            ("avatar_static", "/avatar.png"),
            ("header", "/banner.gif"),
            ("header_static", "/banner.gif"),
        ] {
            let url = value[key].as_str().unwrap();
            assert!(
                url.starts_with("https://test.example/proxy/") && url.ends_with(suffix),
                "{key} becomes a signed proxy link with its filename: {url}"
            );
        }
        let link = value["avatar"].as_str().unwrap();
        let (_, tail) = link.split_once("/proxy/").unwrap();
        let mut segments = tail.split('/');
        let (sig, encoded) = (segments.next().unwrap(), segments.next().unwrap());
        assert_eq!(
            media_proxy::decode(&config, sig, encoded).unwrap(),
            "https://remote.example/avatar.png",
            "the proxied avatar decodes back to the stored url"
        );
    }

    /// A remote mirror whose own server reported 357 / 329 / 30993 while
    /// this instance has seen 1 / 2 / 3.
    fn remote_with_reported_counts() -> User {
        let mut bob = base_user("bob@remote.example", "https://remote.example/users/bob");
        bob.followers_count = 1;
        bob.following_count = 2;
        bob.statuses_count = 3;
        bob.remote_followers_count = Some(357);
        bob.remote_following_count = Some(329);
        bob.remote_statuses_count = Some(30993);
        bob
    }

    #[test]
    fn a_remote_account_renders_the_counts_its_server_reported() {
        let config = Config::for_tests();
        let value = render(&remote_with_reported_counts(), &config);
        assert_eq!(value["followers_count"], 357, "reported followers");
        assert_eq!(value["following_count"], 329, "reported following");
        assert_eq!(value["statuses_count"], 30993, "reported statuses");
    }

    #[test]
    fn unknown_remote_counts_fall_back_to_the_local_counters_one_by_one() {
        let config = Config::for_tests();
        let mut bob = remote_with_reported_counts();
        bob.remote_followers_count = None;
        bob.remote_following_count = None;
        bob.remote_statuses_count = None;
        let value = render(&bob, &config);
        assert_eq!(value["followers_count"], 1, "local followers");
        assert_eq!(value["following_count"], 2, "local following");
        assert_eq!(value["statuses_count"], 3, "local statuses");

        bob.remote_followers_count = Some(0);
        let partial = render(&bob, &config);
        assert_eq!(
            partial["followers_count"], 0,
            "a reported zero is a count, not an unknown"
        );
        assert_eq!(partial["following_count"], 2, "the others still fall back");
    }

    #[test]
    fn a_hidden_remote_count_is_still_zero_for_others_and_shown_to_the_owner() {
        let config = Config::for_tests();
        let mut bob = remote_with_reported_counts();
        bob.hide_followers_count = Flag::new(true);
        bob.hide_follows_count = Flag::new(true);
        let stranger = mallory();

        let others = render_for(Some(&stranger), &bob, &config);
        assert_eq!(others["followers_count"], 0, "hidden followers stay zero");
        assert_eq!(others["following_count"], 0, "hidden following stays zero");
        assert_eq!(
            others["statuses_count"], 30993,
            "the post count has no hide rule"
        );

        let own = render_for(Some(&bob), &bob, &config);
        assert_eq!(
            own["followers_count"], 357,
            "the owner sees the reported count"
        );
        assert_eq!(own["following_count"], 329, "and the reported following");
    }

    #[test]
    fn a_local_account_ignores_remote_count_columns() {
        let config = Config::for_tests();
        let mut alice = alice_with_pleroma_profile();
        alice.followers_count = 5;
        alice.following_count = 6;
        alice.statuses_count = 7;
        alice.remote_followers_count = Some(100);
        alice.remote_following_count = Some(200);
        alice.remote_statuses_count = Some(300);
        let value = render(&alice, &config);
        assert_eq!(value["followers_count"], 5, "local followers");
        assert_eq!(value["following_count"], 6, "local following");
        assert_eq!(value["statuses_count"], 7, "local statuses");
    }

    #[test]
    fn hiding_a_collection_without_its_count_keeps_the_counter() {
        let config = Config::for_tests();
        let mut alice = alice_with_pleroma_profile();
        alice.hide_followers = Flag::new(true);
        alice.hide_follows = Flag::new(true);
        alice.followers_count = 5;
        alice.following_count = 6;
        let stranger = mallory();

        let value = render_for(Some(&stranger), &alice, &config);
        assert_eq!(
            value["followers_count"], 5,
            "hide_followers hides the collection, not the counter"
        );
        assert_eq!(
            value["following_count"], 6,
            "hide_follows hides the collection, not the counter"
        );
        assert_eq!(
            pleroma_of(&value)["hide_followers"],
            true,
            "both flags render as stored"
        );
    }

    #[test]
    fn local_images_and_instance_defaults_pass_through_when_enabled() {
        let config = proxy_config();
        let mut alice = base_user("alice", &format!("{BASE}/users/alice"));
        alice.local = Flag::new(true);
        alice.avatar_url = Some("https://remote.example/bought.png".to_owned());
        let local = render(&alice, &config);
        assert_eq!(
            local["avatar"], "https://remote.example/bought.png",
            "only remote users' images are proxied"
        );
        assert_eq!(
            local["header"],
            serde_json::json!(format!("{BASE}/media/default/banner.png")),
            "the unset banner is the instance default on the instance's own host"
        );

        let disabled = render(&remote_user_with_images(), &Config::for_tests());
        assert_eq!(
            disabled["avatar"], "https://remote.example/avatar.png",
            "a disabled proxy leaves a remote user's images as stored"
        );

        let mut carol = base_user("carol@remote.example", "https://remote.example/users/carol");
        carol.domain = Some("remote.example".to_owned());
        let defaults = render(&carol, &config);
        assert_eq!(
            defaults["avatar"],
            serde_json::json!(format!("{BASE}/media/default/avi.png")),
            "a remote user without a stored avatar keeps the instance default, proxied or not"
        );
    }
}
