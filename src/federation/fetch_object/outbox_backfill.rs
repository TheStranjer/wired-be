//! The `federator.outbox_backfill` job: read the first page of a remote
//! actor's outbox and store its recent posts, so a profile viewed for the
//! first time is not empty.
//!
//! The outbox is read through
//! [`load_collection`](crate::federation::featured_tags::load_collection),
//! the collection reader the featured pins use: the root is fetched on the
//! actor's own origin, signed by the instance actor when `SIGN_FETCHES` is
//! on, and its `first` page is followed whether it is inline or a URL. One
//! page only. The first [`MAX_ITEMS`] items are folded oldest first, so a
//! reply stored in the same pass finds its parent already stored.
//!
//! Only `Create` items of the actor itself count. An embedded object must
//! have an `id` on the actor's origin and is ingested as it stands; a bare id
//! on the actor's origin is resolved through the object fetcher. Both go
//! through the history ingest ([`IngestDepth::history()`]): the posts are
//! history, not deliveries, so they notify no one, reach no stream, queue no
//! thread walk and sort by their `published` time.
//!
//! `Announce` items are skipped. The inbound Announce fold
//! (`handlers/interactions/announces.rs`) runs `after_reblog_changed`, which
//! notifies and streams, so recording a reblog from history would break the
//! no-side-effects rule. Every other activity type is skipped too.

use chrono::Utc;
use serde_json::{Value, json};
use tracing::debug;
use uuid::Uuid;

use super::{FetchBudget, resolve::resolve_history_uri};
use crate::{
    error::AppResult,
    federation::{
        dispatch::FederationError,
        featured_tags::{CollectionKind, load_collection},
        fetch_actor::fetch_signer,
        json::{as_array, first_type, value_or_id},
        mrf,
    },
    jobs::{AttemptInfo, HandlerFuture, JobError, QUEUE_BACKGROUND, enqueue_keyed, load_user},
    models::{
        activitypub_actor::{self, OUTBOX_BACKFILL_COOLDOWN},
        job::NewJob,
        user::User,
    },
    services::ingest::{IngestDepth, IngestOutcome, ingest_note_with},
    state::AppState,
    util::url::{parse_http_url, same_origin},
};

/// The failure budget of a `federator.outbox_backfill` job: three tries,
/// then the profile stays as it is until the cooldown lets a view queue it
/// again.
pub const OUTBOX_BACKFILL_MAX_ATTEMPTS: i32 = 3;
/// The unique-key prefix of an outbox backfill job, followed by the
/// account's id: at most one live job per account.
const OUTBOX_BACKFILL_KEY_PREFIX: &str = "outbox_backfill:";
/// Most items read from one outbox page.
const MAX_ITEMS: usize = 20;

/// The dedupe key of the outbox backfill job of the account `user_id`.
#[must_use]
pub fn outbox_backfill_key(user_id: Uuid) -> String {
    format!("{OUTBOX_BACKFILL_KEY_PREFIX}{user_id}")
}

/// Queues the outbox backfill of the remote account `user`, when one is due.
///
/// Nothing is queued while `REMOTE_OUTBOX_BACKFILL` is off, for a local or
/// deactivated account, or for one with no stored outbox. Otherwise the
/// claim of [`claim_outbox_backfill`](activitypub_actor::claim_outbox_backfill)
/// decides: it succeeds once per cooldown, atomically, so concurrent views
/// queue one job. A refused enqueue is logged by `enqueue_keyed`, not
/// returned.
///
/// # Errors
///
/// Any database failure of the claim arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn queue_outbox_backfill(state: &AppState, user: &User) -> AppResult<()> {
    if !state.config.remote_outbox_backfill.get() || user.local.get() || !user.is_active.get() {
        return Ok(());
    }
    let claimed = activitypub_actor::claim_outbox_backfill(
        &state.db,
        user.id,
        Utc::now(),
        OUTBOX_BACKFILL_COOLDOWN,
    )
    .await?;
    if claimed.is_none() {
        return Ok(());
    }
    let unique_key = outbox_backfill_key(user.id);
    let new_job = NewJob {
        queue: QUEUE_BACKGROUND,
        kind: super::KIND_OUTBOX_BACKFILL,
        args: json!({ "user_id": user.id.to_string() }),
        run_at: None,
        max_attempts: Some(OUTBOX_BACKFILL_MAX_ATTEMPTS),
        unique_key: Some(&unique_key),
    };
    let _queued = enqueue_keyed(&state.db, new_job, "outbox backfill").await;
    Ok(())
}

/// The [`HandlerFn`](crate::jobs::HandlerFn) `crate::serve` binds to
/// [`KIND_OUTBOX_BACKFILL`](super::KIND_OUTBOX_BACKFILL).
pub fn handle_outbox(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move { handle_outbox_backfill(state, args).await })
}

/// The `federator.outbox_backfill` handler: stores the recent posts of one
/// remote account's outbox.
///
/// `args` is `{"user_id": "<uuid>"}`. A missing, local or deactivated
/// account, an account without an outbox, a host the MRF policy rejects, a
/// collection that cannot be read and a spent fetch budget all complete
/// quietly. Retries are safe: ingest dedupes by `uri`.
///
/// # Errors
///
/// [`JobError::Discard`] for args no enqueue should have built, an account
/// that is gone, or a refusal no retry changes; [`JobError::Retry`] for a
/// database or network failure that may pass on a later attempt.
pub async fn handle_outbox_backfill(state: AppState, args: Value) -> Result<(), JobError> {
    let Some(raw_id) = args.get("user_id").and_then(Value::as_str) else {
        return Err(JobError::Discard(
            "unusable outbox backfill args: no user id".to_owned(),
        ));
    };
    let Ok(user_id) = Uuid::parse_str(raw_id) else {
        return Err(JobError::Discard(format!(
            "unusable outbox backfill args: `{raw_id}` is not a user id"
        )));
    };
    let user = load_user(&state, user_id, "outbox backfill", false).await?;
    if user.local.get() || !user.is_active.get() {
        return Ok(());
    }
    match backfill(&state, &user).await {
        Ok(()) => Ok(()),
        Err(FederationError::Transient(detail)) => Err(JobError::Retry(detail)),
        Err(FederationError::Permanent(detail)) => Err(JobError::Discard(detail)),
    }
}

/// One run: reads the outbox page and folds its items.
async fn backfill(state: &AppState, user: &User) -> Result<(), FederationError> {
    let Some(page) = read_outbox(state, user).await? else {
        return Ok(());
    };
    let budget = FetchBudget::new(state.config.fetch.limits.max_fetches_per_activity);
    let mut stored = 0_usize;
    // Oldest first, so a reply of this page finds its parent stored.
    for item in page_items(&page).iter().take(MAX_ITEMS).rev() {
        match fold_item(state, user, item, &budget).await {
            Ok(Folded::Stored) => stored += 1,
            Ok(Folded::Skipped) => {}
            Ok(Folded::BudgetSpent) => {
                debug!(account = %user.ap_id, "the fetch budget is spent; the backfill stops");
                break;
            }
            Err(err @ FederationError::Transient(_)) => return Err(err),
            Err(FederationError::Permanent(detail)) => {
                debug!(account = %user.ap_id, %detail, "an outbox item that cannot be folded; skipped");
            }
        }
    }
    debug!(account = %user.ap_id, stored, "an outbox was backfilled");
    Ok(())
}

/// The outbox page of `user`, `None` when there is nothing to read: the
/// account has no outbox, its host is rejected, or the collection cannot be
/// fetched.
async fn read_outbox(state: &AppState, user: &User) -> Result<Option<Value>, FederationError> {
    let row = activitypub_actor::get(&state.db, user.id)
        .await
        .map_err(|err| FederationError::Transient(format!("the outbox url read failed: {err}")))?;
    let Some(outbox) = row.and_then(|actor| actor.outbox) else {
        debug!(account = %user.ap_id, "no outbox to backfill");
        return Ok(None);
    };
    if let Err(refusal) = mrf::refuse_rejected(state, &outbox).await {
        debug!(account = %user.ap_id, %refusal, "the outbox is on a rejected host; not fetched");
        return Ok(None);
    }
    let signer = fetch_signer(state)
        .await
        .map_err(|err| FederationError::Transient(format!("no fetch signer: {err}")))?;
    let page = load_collection(
        state,
        &user.ap_id,
        &Value::String(outbox),
        signer.as_ref(),
        CollectionKind::Outbox,
    )
    .await;
    if page.is_none() {
        debug!(account = %user.ap_id, "the outbox could not be read");
    }
    Ok(page)
}

/// The items of an outbox page: its `orderedItems`, else its `items`, else
/// nothing.
fn page_items(page: &Value) -> &[Value] {
    let empty: &[Value] = &[];
    page.get("orderedItems")
        .or_else(|| page.get("items"))
        .map_or(empty, as_array)
}

/// What one outbox item came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Folded {
    /// A post of the actor is stored (or already was).
    Stored,
    /// The item is not a post this backfill takes.
    Skipped,
    /// The item needs a fetch and the run's budget has none left.
    BudgetSpent,
}

/// Whether `uri` names the actor's own origin.
fn on_actors_origin(user: &User, uri: &str) -> bool {
    parse_http_url(&user.ap_id)
        .zip(parse_http_url(uri))
        .is_some_and(|(actor, target)| same_origin(&actor, &target))
}

/// Folds one outbox `item` as history when it is a `Create` of `user`'s own.
///
/// # Errors
///
/// [`FederationError`] from the ingest or the resolver; the caller skips a
/// permanent one and retries on a transient one.
async fn fold_item(
    state: &AppState,
    user: &User,
    item: &Value,
    budget: &FetchBudget,
) -> Result<Folded, FederationError> {
    let is_create = item
        .get("type")
        .and_then(first_type)
        .is_some_and(|kind| kind == "Create");
    let by_actor = item
        .get("actor")
        .and_then(value_or_id)
        .is_some_and(|actor| actor == user.ap_id);
    let Some(object) = item.get("object").filter(|_| is_create && by_actor) else {
        return Ok(Folded::Skipped);
    };
    let depth = IngestDepth::history(state.config.fetch.limits.thread_fetch_depth);
    if object.is_object() && object.get("type").is_some() {
        let id = object.get("id").and_then(Value::as_str);
        if !id.is_some_and(|id| on_actors_origin(user, id)) {
            debug!(actor = %user.ap_id, "an embedded outbox object off the actor's origin; skipped");
            return Ok(Folded::Skipped);
        }
        let outcome = ingest_note_with(state, user, object, depth).await?;
        return Ok(match outcome {
            IngestOutcome::Created(_) | IngestOutcome::Existing(_) => Folded::Stored,
            IngestOutcome::Ignored(_) => Folded::Skipped,
        });
    }
    let Some(uri) = value_or_id(object).filter(|uri| on_actors_origin(user, uri)) else {
        debug!(actor = %user.ap_id, "an outbox object off the actor's origin; skipped");
        return Ok(Folded::Skipped);
    };
    if budget.is_spent() {
        return Ok(Folded::BudgetSpent);
    }
    let resolved = resolve_history_uri(state, &uri, user, budget).await?;
    Ok(if resolved.is_some() {
        Folded::Stored
    } else {
        Folded::Skipped
    })
}
