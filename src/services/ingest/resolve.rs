//! The references a received note points at, resolved against storage.
//!
//! `resolve_reply` finds the stored parent or, when the parent is unstored,
//! the conversation of a stored status sharing the object's `context`;
//! `resolve_quote` settles the quoted object locally; `resolve_mentions`
//! turns the mention `href`s into accounts — unknown actors fetched over
//! the network under caps, the same function the inbound edit handler
//! shares — and `upsert_emojis` lands the announced custom emojis under
//! the author's domain. These are steps 4 to 6 of the
//! [parent module](crate::services::ingest).

use std::{collections::HashSet, time::Duration};

use futures::future::join_all;
use tracing::debug;
use uuid::Uuid;

use crate::{
    federation::{
        dispatch::{FederationError, TransientExt as _},
        fetch_actor::get_or_fetch_by_ap_id,
        note_parser::{ParsedNote, RemoteEmoji},
    },
    models::{
        custom_emoji, status,
        user::{self, User},
    },
    state::AppState,
    util::budget::run_detached,
};

use self::throttle::mention_lookup_allowed;
use super::{MAX_MENTION_LOOKUPS, MENTION_LOOKUP_TIMEOUT, ReplyLink};

mod throttle;

/// Step 4, reply arm: resolve the object's `inReplyTo` against the stored
/// statuses, and only when that misses inherit the conversation of a
/// stored status sharing the object's `context` (`None` conversation makes
/// [`status::insert`] mint the new row as its own thread root).
pub(super) async fn resolve_reply(
    state: &AppState,
    parsed: &ParsedNote,
) -> Result<ReplyLink, FederationError> {
    let Some(parent_uri) = parsed.reply_to_uri.as_deref() else {
        return Ok(ReplyLink::default());
    };
    let parent = status::get_by_uri(&state.db, parent_uri)
        .await
        .transient("the reply parent read failed")?;
    if parent.is_some() {
        return Ok(ReplyLink {
            parent,
            ..ReplyLink::default()
        });
    }
    let context_conversation = match parsed.ap_context.as_deref() {
        Some(context) => status::conversation_id_for_context(&state.db, context)
            .await
            .map_err(|err| {
                FederationError::transient("the context conversation read failed", &err)
            })?,
        None => None,
    };
    Ok(ReplyLink {
        unresolved_ap_id: Some(parent_uri.to_owned()),
        context_conversation,
        ..ReplyLink::default()
    })
}

/// Step 4, quote arm: `quote_uri` resolves locally only — a stored, live
/// status with that `uri` becomes the quote, an unknown or tombstoned one
/// leaves it unfilled.
///
/// This arm never fetches: inbox handling stays fast, and the
/// `federator.quote_backfill` job queued after the write fetches an unknown
/// quoted object (step 12 of the [parent module](crate::services::ingest)).
pub(super) async fn resolve_quote(
    state: &AppState,
    quote_uri: Option<&str>,
) -> Result<Option<Uuid>, FederationError> {
    let Some(uri) = quote_uri else {
        return Ok(None);
    };
    let found = status::get_by_uri(&state.db, uri)
        .await
        .transient("the quote uri read failed")?;
    Ok(found
        .filter(|row| row.deleted_at.is_none())
        .map(|row| row.id))
}

/// Step 5: turn the object's mention `href`s into the accounts it really
/// mentions, in document order, each counted once.
///
/// A `href` naming a stored account (local or a remote mirror — decision 7
/// keeps both in `users`, keyed by `ap_id`) resolves straight from the
/// database. An unknown `href` is fetched through
/// [`get_or_fetch_by_ap_id`] — at most [`MAX_MENTION_LOOKUPS`] of them per
/// status, each under its own [`MENTION_LOOKUP_TIMEOUT`] — and whatever is
/// still unknown afterwards is dropped: the mention stays text, the post
/// stands. A `href` looked up within the last five minutes is not fetched
/// again (see `throttle`), so a dead actor costs one wait per window rather
/// than one per note.
///
/// The inbound edit handler resolves an edited post's mentions through this
/// same function ([`crate::federation::handlers::note`]), so a mention the
/// edit adds lands on exactly the account the create's path would find.
pub(crate) async fn resolve_mentions(
    state: &AppState,
    hrefs: &[String],
) -> Result<Vec<User>, FederationError> {
    resolve_mentions_within(state, hrefs, MENTION_LOOKUP_TIMEOUT).await
}

/// [`resolve_mentions`] with the per-lookup wait given as `timeout`.
///
/// The seam tests shrink, the way
/// [`crate::services::mentions::resolve_mentions_on_budget`] takes its budget.
pub(super) async fn resolve_mentions_within(
    state: &AppState,
    hrefs: &[String],
    timeout: Duration,
) -> Result<Vec<User>, FederationError> {
    let mut seen: HashSet<&str> = HashSet::new();
    let unique: Vec<&str> = hrefs
        .iter()
        .filter(|href| seen.insert(href.as_str()))
        .map(String::as_str)
        .collect();
    let mut found: Vec<User> = Vec::new();
    let mut unknown: Vec<&str> = Vec::new();
    for href in unique {
        let stored = user::get_by_ap_id(&state.db, href)
            .await
            .transient("the mention read failed")?;
        match stored {
            Some(account) => found.push(account),
            None if unknown.len() < MAX_MENTION_LOOKUPS => {
                if mention_lookup_allowed(href) {
                    unknown.push(href);
                } else {
                    debug!(mention = %href, "a mention actor was looked up recently; skipping the lookup");
                }
            }
            None => {}
        }
    }
    let fetched = join_all(
        unknown
            .iter()
            .map(|href| fetch_mention(state, (*href).to_owned(), timeout)),
    )
    .await;
    found.extend(fetched.into_iter().flatten());
    Ok(found)
}

/// The local accounts a note addresses in `to`/`cc` (its
/// [`ParsedNote::audience`]) without mentioning them, in document order,
/// each once.
///
/// A silent mention in Mastodon's sense: the accounts keep access to the
/// status (a direct post's thread, a private audience) but are not
/// mentioned — no notification, and no standing with the unsolicited-post
/// gate, because any remote actor can address any local account. Only
/// stored rows count, and only `local` ones — an unknown or remote id is
/// skipped and never fetched, as a remote recipient needs no access grant
/// here. An account already in `mentioned` is left out: its real mention
/// stands.
///
/// # Errors
///
/// [`FederationError::Transient`] when a lookup fails.
pub(crate) async fn resolve_local_audience(
    state: &AppState,
    audience: &[String],
    mentioned: &[User],
) -> Result<Vec<User>, FederationError> {
    let mut found: Vec<User> = Vec::new();
    for ap_id in audience {
        let stored = user::get_by_ap_id(&state.db, ap_id)
            .await
            .transient("the audience read failed")?;
        if let Some(account) = stored
            && account.local.get()
            && mentioned.iter().all(|seen| seen.id != account.id)
            && found.iter().all(|seen| seen.id != account.id)
        {
            found.push(account);
        }
    }
    Ok(found)
}

/// One unknown mention's capped fetch: the [`User`] when the actor answers
/// inside `timeout` and parses into a mirror, [`None`] when it fails,
/// refuses, or takes too long. A mention lookup's failure is never an
/// ingestion failure.
///
/// A fetch that outlives `timeout` is not cancelled: it runs on in the
/// background and stores the actor ([`run_detached`], which logs the elapse
/// at `INFO`). A failure is logged at debug.
async fn fetch_mention(state: &AppState, href: String, timeout: Duration) -> Option<User> {
    let owned_state = state.clone();
    let owned_href = href.clone();
    let lookup = Box::pin(async move { get_or_fetch_by_ap_id(&owned_state, &owned_href).await });
    match run_detached(&format!("mention lookup of {href}"), timeout, lookup).await {
        Some(Ok(account)) => Some(account),
        Some(Err(err)) => {
            debug!(%err, mention = %href, "a mention actor could not be resolved; dropping the mention");
            None
        }
        None => None,
    }
}

/// Step 6: upsert the `Emoji` tags the post announces, each under the
/// announcing author's domain — the same row shape the emoji endpoints
/// serve through `GET /api/v1/custom_emojis`, and idempotent, so a
/// redelivered Create rewrites the same images it wrote the first time. The
/// edit fold of an `Update` calls it too, so an emoji first used in an edit
/// is stored.
pub(crate) async fn upsert_emojis(
    state: &AppState,
    emojis: &[RemoteEmoji],
) -> Result<(), FederationError> {
    for emoji in emojis {
        custom_emoji::upsert_remote(
            &state.db,
            &emoji.shortcode,
            emoji.domain.as_deref(),
            &emoji.url,
        )
        .await
        .transient("the custom emoji upsert failed")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
