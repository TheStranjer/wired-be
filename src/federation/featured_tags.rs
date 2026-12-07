//! Featured hashtags on the wire: the `featuredTags` collection a local
//! actor serves and the one a remote actor's refresh reads back.
//!
//! The reference is Mastodon's `ActivityPub::CollectionsController` (the
//! `tags` collection of an actor, a `Collection` whose `items` are
//! `Hashtag` objects with an `href` and a `#name`) and its
//! `ActivityPub::FetchFeaturedTagsCollectionService`.
//!
//! [`featured_tags_document`] is the outbound half: the collection of a
//! local account, its `href`s the instance's own tag pages. `sync_remote`
//! is the inbound half: it reads the actor's `featuredTags` — a collection
//! URL on the actor's own origin, or an inline collection — and replaces the
//! account's stored set with it. A collection that cannot be fetched or read
//! leaves the stored set as it was; an actor that advertises no
//! `featuredTags` has none.
//!
//! An actor fetch never reads a collection by URL on the request path: it
//! queues the `federator.featured_tags` job ([`KIND_SYNC`], handled by
//! [`handle`]) instead, as it does for the pins. Only an absent or inline
//! `featuredTags`, which touches no network, is applied right away. The
//! actor `Update` handler runs `sync_remote` inline, inside its own job.
//!
//! A suspended account is skipped everywhere, as Mastodon does: its
//! collections are not read and its stored tags are left as they were. The
//! origin answers 403 for them anyway.

use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    config::Config,
    error::AppResult,
    federation::{
        fetch_actor::{Signer, containment::ensure_same_host, fetch_document, fetch_signer},
        json::{as_array, value_or_id},
        note,
    },
    jobs::{AttemptInfo, HandlerFuture, JobError, QUEUE_BACKGROUND, enqueue_keyed, load_user},
    models::{
        featured_live::{self, Collection},
        featured_tag,
        job::NewJob,
        user::{User, featured_tags},
    },
    state::AppState,
    util::url::{parse_http_url, same_origin},
};

/// The [`JobRegistry`](crate::jobs::JobRegistry) key of the featured-tags
/// sync job: args `{"user_id": "<uuid>", "collection": "<url>"}`.
pub const KIND_SYNC: &str = "federator.featured_tags";

/// The failure budget of a `federator.featured_tags` job: three tries, then
/// the stored tags stay as they are until the next actor refresh.
pub const SYNC_MAX_ATTEMPTS: i32 = 3;

/// The unique-key prefix of a sync job, followed by the account's id: at most
/// one live sync per account.
const SYNC_KEY_PREFIX: &str = "featured_tags:";

/// The `type` of a featured-tags collection.
const COLLECTION: &str = "Collection";
/// The `type` of one item.
const HASHTAG: &str = "Hashtag";
/// Most items read from one remote collection: far above the ten tags an
/// account may feature, so a hostile collection cannot make the read grow.
const MAX_ITEMS: usize = 50;
/// Cap on one fetched collection document: 1 MiB, as the actor fetch allows.
const MAX_COLLECTION_BYTES: usize = 1024 * 1024;

/// The `featuredTags` collection of the local account `user`.
///
/// Every featured tag is a `Hashtag` object whose `href` is this instance's
/// page for the tag, inline in one `Collection` (at most ten items). An
/// account that is not local and active lists nothing.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn featured_tags_document(
    pool: &PgPool,
    config: &Config,
    user: &User,
) -> AppResult<Value> {
    let entries = if user.is_local_active() {
        featured_tag::list(pool, user.id).await?
    } else {
        Vec::new()
    };
    Ok(collection_json(
        &featured_tags(&user.ap_id),
        config,
        &entries,
    ))
}

/// The collection document for the featured `entries`.
///
/// Each item's `name` keeps the owner's casing; its `href` slug is the
/// lowercase tag.
fn collection_json(id: &str, config: &Config, entries: &[featured_tag::Entry]) -> Value {
    let items: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "type": HASHTAG,
                "href": format!("{}/tags/{}", config.base_url, entry.tag_name),
                "name": format!("#{}", entry.name),
            })
        })
        .collect();
    json!({
        "@context": note::json_ld_context(config),
        "id": id,
        "type": COLLECTION,
        "totalItems": items.len(),
        "items": items,
    })
}

/// The dedupe key of the sync job of the account `user_id`.
#[must_use]
pub fn sync_key(user_id: Uuid) -> String {
    format!("{SYNC_KEY_PREFIX}{user_id}")
}

/// Syncs the featured tags of the remote `user` after an actor fetch.
///
/// An absent or inline `featuredTags` is applied at once, as it needs no
/// network. A collection URL is queued as a [`KIND_SYNC`] job. A suspended
/// account is skipped, and its stored tags are left alone. Never fails the
/// fetch that called it: a refused enqueue is logged.
pub(crate) async fn enqueue_sync(state: &AppState, user: &User, document: &Value) {
    if user.local.get() || user.is_suspended() {
        return;
    }
    let reference = document
        .get("featuredTags")
        .filter(|field| !field.is_null());
    let Some(url) = reference
        .filter(|candidate| !has_items(candidate))
        .and_then(value_or_id)
    else {
        sync_remote(state, user, document, None).await;
        return;
    };
    let unique_key = sync_key(user.id);
    let new_job = NewJob {
        queue: QUEUE_BACKGROUND,
        kind: KIND_SYNC,
        args: json!({ "user_id": user.id.to_string(), "collection": url }),
        run_at: None,
        max_attempts: Some(SYNC_MAX_ATTEMPTS),
        unique_key: Some(&unique_key),
    };
    let _queued = enqueue_keyed(&state.db, new_job, "featured tags sync").await;
}

/// The [`HandlerFn`](crate::jobs::HandlerFn) bound to [`KIND_SYNC`].
pub fn handle(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move { handle_sync(state, args).await })
}

/// The `federator.featured_tags` handler: refreshes one remote account's
/// featured tags from the collection the job names.
///
/// # Errors
///
/// [`JobError::Discard`] for args no enqueue should have built or an account
/// that is gone; [`JobError::Retry`] for a failure to load the fetch signer.
/// A collection that cannot be read, or an account suspended since the job
/// was queued, is a quiet completion.
pub async fn handle_sync(state: AppState, args: Value) -> Result<(), JobError> {
    let Some(raw_id) = args.get("user_id").and_then(Value::as_str) else {
        return Err(JobError::Discard(
            "unusable featured tags args: no user id".to_owned(),
        ));
    };
    let Ok(user_id) = Uuid::parse_str(raw_id) else {
        return Err(JobError::Discard(format!(
            "unusable featured tags args: `{raw_id}` is not a user id"
        )));
    };
    let Some(collection) = args.get("collection").and_then(Value::as_str) else {
        return Err(JobError::Discard(
            "unusable featured tags args: no collection".to_owned(),
        ));
    };
    let user = load_user(&state, user_id, "featured tags", false).await?;
    if user.local.get() || user.is_suspended() {
        return Ok(());
    }
    let signer = fetch_signer(&state)
        .await
        .map_err(|err| JobError::Retry(format!("no fetch signer: {err}")))?;
    sync_remote(
        &state,
        &user,
        &json!({ "featuredTags": collection }),
        signer.as_ref(),
    )
    .await;
    Ok(())
}

/// Replaces the featured tags of the mirrored remote `user` with those its
/// actor document `actor` advertises as `featuredTags`.
///
/// Never fails the refresh that called it: a collection that cannot be read
/// keeps the stored set, and a database failure is logged.
pub(crate) async fn sync_remote(
    state: &AppState,
    user: &User,
    actor: &Value,
    signer: Option<&Signer>,
) {
    if featured_live::is_recent(&state.db, user.id, Collection::Tags).await {
        debug!(actor = %user.ap_id, "a live tag change is recent; the collection may be cached, tags kept");
        return;
    }
    let names = match actor.get("featuredTags").filter(|field| !field.is_null()) {
        None => Vec::new(),
        Some(reference) => match load_collection(
            state,
            &user.ap_id,
            reference,
            signer,
            CollectionKind::FeaturedTags,
        )
        .await
        {
            Some(collection) => hashtag_names(&collection),
            None => return,
        },
    };
    match featured_tag::replace_all(&state.db, user.id, &names).await {
        Ok(()) => debug!(actor = %user.ap_id, count = names.len(), "featured tags stored"),
        Err(err) => warn!(%err, actor = %user.ap_id, "could not store featured tags"),
    }
}

/// Which of an actor's collections [`load_collection`] reads, for its log lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectionKind {
    /// The `featuredTags` collection, read by the tags sync.
    FeaturedTags,
    /// The `featured` (pins) collection, read by the pins sync.
    Featured,
    /// The `outbox` collection, read by the outbox backfill.
    Outbox,
}

impl CollectionKind {
    /// The words that name the collection in a log line.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::FeaturedTags => "featured tags",
            Self::Featured => "featured",
            Self::Outbox => "outbox",
        }
    }
}

/// The collection `reference` names, `None` when it cannot be read.
///
/// An inline collection is taken as it is; a URL on the actor's own origin
/// is fetched, and so is its `first` page when the collection is paged.
/// The actor's featured pins and outbox read theirs the same way; `kind`
/// names the collection in the log lines of a failed or refused fetch.
pub(crate) async fn load_collection(
    state: &AppState,
    actor_id: &str,
    reference: &Value,
    signer: Option<&Signer>,
    kind: CollectionKind,
) -> Option<Value> {
    if has_items(reference) {
        return Some(reference.clone());
    }
    let document = fetch_contained(state, actor_id, reference, signer, kind).await?;
    if has_items(&document) {
        return Some(document);
    }
    match document.get("first") {
        Some(first) if has_items(first) => Some(first.clone()),
        Some(first) => fetch_contained(state, actor_id, first, signer, kind).await,
        None => Some(document),
    }
}

/// The document `reference` names, fetched when it is on the actor's origin.
///
/// A collection on another host is not the actor's to speak for, and neither
/// is a response that left the host it was asked of. The document's own `id`
/// is not checked, as Mastodon's `fetch_collection_page` does not: Pleroma
/// omits it on an empty page. The items keep their own origin checks. `kind`
/// names the collection in the log lines.
async fn fetch_contained(
    state: &AppState,
    actor_id: &str,
    reference: &Value,
    signer: Option<&Signer>,
    kind: CollectionKind,
) -> Option<Value> {
    let url = value_or_id(reference)?;
    let actor = parse_http_url(actor_id)?;
    if !parse_http_url(&url).is_some_and(|target| same_origin(&actor, &target)) {
        debug!(%url, actor = %actor_id, collection = kind.label(), "an actor's collection on another origin");
        return None;
    }
    let fetched = fetch_document(&state.http_client, &url, signer, MAX_COLLECTION_BYTES)
        .await
        .and_then(|(document, served)| ensure_same_host(&url, &served).map(|()| document));
    match fetched {
        Ok(document) => Some(document),
        Err(err) => {
            warn!(%err, %url, collection = kind.label(), "could not fetch the actor's collection");
            None
        }
    }
}

/// Whether `value` carries its items inline (`items` or `orderedItems`).
fn has_items(value: &Value) -> bool {
    value.get("items").is_some() || value.get("orderedItems").is_some()
}

/// The tag names of the items of `collection`, as written.
///
/// Each is the item's `name`, or the last path segment of its `href` when it
/// names nothing; the store normalizes them. Items that are not objects are
/// skipped.
fn hashtag_names(collection: &Value) -> Vec<String> {
    let Some(items) = collection
        .get("orderedItems")
        .or_else(|| collection.get("items"))
    else {
        return Vec::new();
    };
    as_array(items)
        .iter()
        .take(MAX_ITEMS)
        .filter_map(hashtag_name)
        .collect()
}

/// The tag name of one `Hashtag` object, as written.
///
/// It is the object's `name`, or the last path segment of its `href` when it
/// names nothing; the store normalizes it. `None` for an object with neither.
pub(crate) fn hashtag_name(item: &Value) -> Option<String> {
    let name = item.get("name").and_then(Value::as_str);
    let from_href = || {
        let href = item.get("href").and_then(Value::as_str)?;
        href.trim_end_matches('/').rsplit('/').next()
    };
    name.or_else(from_href).map(str::to_owned)
}

#[cfg(test)]
mod tests;
