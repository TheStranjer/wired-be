//! Remote-status ingestion: folding one received `Note`-family object into
//! a stored status.
//!
//! [`ingest_note`] is the database half of a federated `Create`: given the
//! already-parsed author's object document and the [`User`] mirror it was
//! delivered by, it decides whether this instance gains a post, and writes
//! everything that post owns — the `statuses` row with its reply link and
//! context, its `status_mentions` and hashtag links, its
//! `media_attachments`, its `polls`/`poll_options` rows and the
//! `custom_emojis` its `Emoji` tags announce — in one transaction, so a
//! half-folded remote post never stands visible. The reference is
//! Pleroma's `Pleroma.Web.ActivityPub.Transmogrifier.handle_incoming`
//! `Create` clause feeding `SideEffects.handle_incoming`
//! (`lib/pleroma/web/activity_pub/transmogrifier.ex`,
//! `lib/pleroma/web/activity_pub/side_effects.ex`); the ticket rules here
//! are authoritative where the two differ.
//!
//! The [`crate::federation::note_parser`] did the document half already:
//! [`parse_note`](crate::federation::note_parser::parse_note) answers a
//! [`ParsedNote`] of insert-ready parts. This
//! module resolves what only a live database (and, for unknown mention
//! actors, the network) can settle, in the order the ticket fixes:
//!
//! 1. parse; a malformed or refusing document is a
//!    [`FederationError::Permanent`] the dispatcher discards the job for;
//! 2. the `uri` dedupe: a status with the same object id is nobody's news
//!    twice — a live one answers [`IngestOutcome::Existing`], a tombstone
//!    [`IngestOutcome::Ignored`] with `"tombstoned"` (a deleted remote post
//!    is never re-imported, the reason its `uri` stays reserved);
//! 3. a deactivated author [`IngestOutcome::Ignored`]s the post: the
//!    mirror was retired, its new content is not admitted;
//! 4. the reply link: a stored parent (by `uri`) supplies
//!    `in_reply_to_id`, `in_reply_to_account_id` and its `conversation_id`;
//!    an unstored one keeps the `in_reply_to_ap_id` reference and, when a
//!    stored status shares the object's `context`, that status's
//!    conversation — a thread joins itself together before its root ever
//!    arrives; with neither, [`status::insert`] makes the new row its own
//!    conversation. The quote `uri` resolves locally here: a stored, live
//!    original becomes `quote_of_id`, anything else leaves the quote
//!    unlinked with its `quote_uri` kept, to be linked after the write
//!    (steps 11 and 12);
//! 5. mentions: each `Mention` tag `href` maps to a stored user by
//!    `ap_id`; an unknown one is fetched through
//!    [`get_or_fetch_by_ap_id`] under `MENTION_LOOKUP_TIMEOUT`, at most
//!    `MAX_MENTION_LOOKUPS` of them per status, and whatever stays
//!    unresolved — a dead peer, an elapsed timeout, a mention past the
//!    cap — is dropped rather than refused. The local accounts named in
//!    `to`/`cc` join them as silent mentions (stored rows only, never
//!    fetched), so an untagged direct post still reaches its recipient;
//! 6. remote emojis upsert `custom_emojis` under the author's domain —
//!    only once the unsolicited gate has let the post through, and only
//!    the image URL of an emoji already stored, so a moderator's flags
//!    survive;
//! 7. attachments become `media_attachments` rows with no `user_id` (nobody
//!    uploaded them) and `remote_url` beside `url` (the media proxy decides
//!    what to mirror), ordered as the document lists them, written on the
//!    status's own transaction; a `Question`'s poll likewise lands its
//!    options and the counts the remote reported;
//! 8. the status itself is inserted with `local = false` and every counter
//!    at zero — the counters move only with the `Announce`es and `Like`s
//!    that arrive later. What the object's own `likes`, `shares` and
//!    `replies` totals say is stored apart, in the `remote_*_count` columns
//!    (`record_object_engagement`), both here and whenever a stored
//!    object's document is seen again;
//! 9. after the commit, the create path's `after_status_created` hook
//!    runs over the row exactly as it does for a local post — mention and
//!    subscriber notifications, the link-card job, DM-thread participation
//!    — every one of which decides on the *recipient's* locality and none
//!    on the author's;
//! 10. [`Config::accept_unsolicited_public`](crate::config::Config::accept_unsolicited_public)
//!     off drops `public` and
//!     `unlisted` statuses from authors no local account follows, unless a
//!     local user is mentioned or the status answers a local one — the
//!     explicit anti-spam gate, evaluated after mentions and the reply
//!     link are known and before anything is written;
//! 11. a created row that carries an unresolved `in_reply_to_ap_id` gets a
//!     [`federator.backfill`] job on the `background` queue (deduped per
//!     status id), so the thread closes on its own once the parent is
//!     fetchable — see [`crate::federation::fetch_object`];
//! 12. a created row whose quote stayed unlinked gets a
//!     [`federator.quote_backfill`] job (deduped per status id) that
//!     fetches the quoted object and links it; and, the other way round,
//!     the new row's own `uri` links every stored quote that was waiting
//!     for it (`quote_uri`, written in the status's transaction). An object
//!     fetched *for* a quote queues neither a quote nor a reply backfill of
//!     its own, so a quote chain costs one fetch.
//!
//! An [`IngestDepth::history()`] object (a post read out of an actor's outbox)
//! takes steps 1 to 8 and then only the link-card job of step 9
//! (`after_status_backfilled`): the step 10 gate, steps 11 and 12 and the
//! rest of the hook are skipped, so a backfilled old post notifies no one,
//! reaches no stream and queues no further fetch. Its id is a `UUIDv7` of
//! its `published` time, so it sorts among the posts of its own day and not
//! above them.
//!
//! An [`IngestDepth::discovery()`] object (a Connected background fetch) is a
//! leaf too, and a row it creates is marked `discovery_only` after step 8
//! when nothing local is involved. Every other ingest clears that flag on the
//! stored row it restates, and on the stored parent and quoted post of a row
//! it creates.
//!
//! [`federator.backfill`]: crate::federation::fetch_object::KIND_BACKFILL
//! [`federator.quote_backfill`]: crate::federation::fetch_object::KIND_QUOTE_BACKFILL
//! Database failures are [`FederationError::Transient`]: the dispatcher
//! releases the dedupe row and the retry folds the activity again — safe
//! because the whole write is one transaction and a status committed
//! before a retry's death answers step 2's `Existing` instead of doubling.
//!
//! The module is a tree, the fold's halves in children: `resolve` keeps the
//! database- and network-backed reference arms (steps 4 to 6), `write` the
//! row assembly and the one-transaction write of status, media and poll
//! (steps 7 and 8), `engagement` the document's totals, and here the
//! ordering itself — [`ingest_note`] with its
//! dedupe read `seen_before`, the unsolicited gate `drops_unsolicited` and
//! the backfill enqueue `enqueue_backfill`. `test_support` holds the
//! fixtures the children's unit tests share, and each module's own `tests`
//! the tests beside the code they cover. The `pub(crate)` helpers the
//! inbound edit handler calls are re-exported here, so an outside path
//! stays `crate::services::ingest::…`.

use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    federation::{
        dispatch::{FederationError, TransientExt as _},
        fetch_object::{
            BACKFILL_MAX_ATTEMPTS, KIND_BACKFILL, KIND_QUOTE_BACKFILL, QUOTE_BACKFILL_MAX_ATTEMPTS,
            backfill_key, quote_backfill_key,
        },
        note_parser::{self, ParsedNote},
    },
    jobs::QUEUE_BACKGROUND,
    models::{
        activitypub_actor, follow,
        job::{self, NewJob},
        status::{self, Status, Visibility},
        user::User,
    },
    services::{
        create_status::{after_status_backfilled, after_status_created},
        notify,
    },
    state::AppState,
};

#[cfg(doc)]
use crate::federation::fetch_actor::get_or_fetch_by_ap_id;

pub mod engagement;
pub mod resolve;
pub mod write;

#[cfg(test)]
mod test_support;

pub(crate) use engagement::record_object_engagement;

pub(crate) use self::{
    resolve::{resolve_local_audience, resolve_mentions, upsert_emojis},
    write::{insert_media, insert_poll},
};
use self::{
    resolve::{resolve_quote, resolve_reply},
    write::{Written, build_new_status, write_ingested},
};

/// The time one unknown-mention actor fetch is waited on before the mention
/// is dropped from the status being ingested: ten seconds.
///
/// A peer that has never seen our instance actor verifies its signed GET
/// before it answers, which routinely takes more than three seconds.
/// Ingestion runs in a `federator.incoming` job, not a user request, so the
/// wait costs no user-visible latency. The fetch itself is not cancelled
/// when the wait ends: it finishes in the background and stores the actor
/// (see [`crate::util::budget::run_detached`]).
const MENTION_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How many unknown mention actors one status may look up over the
/// network; further mentions of the same document drop out unresolved, the
/// way [`crate::services::mentions`] caps its acct lookups through
/// [`crate::config::Config::max_remote_mention_lookups`].
const MAX_MENTION_LOOKUPS: usize = 10;

/// What [`ingest_note`] decided about one received object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestOutcome {
    /// The instance gained the post: the fresh row, hook already run.
    Created(Status),
    /// The object's `uri` names a status this instance already stores —
    /// a redelivered `Create`, a second activity about the same object:
    /// the stored row, written again by nobody.
    Existing(Status),
    /// Nothing was written; the reason is static and rides the
    /// dispatcher's debug log.
    Ignored(&'static str),
}

/// Why an object is being ingested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// A delivery, a user-triggered lookup or a thread, quote or outbox walk.
    Federated,
    /// A Connected background fetch (the trend puller): a candidate for discovery-only.
    Discovery,
}

/// Where an ingestion sits in the fetch walks that led to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngestDepth {
    /// Links above the reply that started the thread walk; the
    /// `federator.backfill` job of the new row is queued at this depth.
    pub backfill: i64,
    /// Whether an unlinked quote of the new row queues a
    /// `federator.quote_backfill` job. Off for an object fetched *for* a
    /// quote, so a quote chain costs one fetch.
    pub follow_quotes: bool,
    /// Whether the object is history, not a delivery: stored under an id
    /// minted from its `published` time and past the unsolicited-post gate,
    /// but with no notification, streaming event, DM thread, federation
    /// fan-out or follow-up backfill, only its link card queued. Set for the
    /// posts an outbox backfill folds in.
    pub history: bool,
    /// Why the object is being ingested; a new row of a
    /// [`Provenance::Discovery`] ingest is marked discovery-only when nothing
    /// local is involved.
    pub provenance: Provenance,
}

impl IngestDepth {
    /// A thread-walk depth, with quotes followed.
    #[must_use]
    pub const fn walk(backfill: i64) -> Self {
        Self {
            backfill,
            follow_quotes: true,
            history: false,
            provenance: Provenance::Federated,
        }
    }

    /// The depth of an object read out of an actor's outbox: a leaf, ingested
    /// as history (see the `history` field).
    ///
    /// `thread_fetch_depth` is
    /// [`FetchLimits::thread_fetch_depth`](crate::config::FetchLimits::thread_fetch_depth):
    /// the row sits at the limit, so it queues no thread backfill.
    #[must_use]
    pub fn history(thread_fetch_depth: usize) -> Self {
        Self {
            backfill: i64::try_from(thread_fetch_depth).unwrap_or(i64::MAX),
            follow_quotes: false,
            history: true,
            provenance: Provenance::Federated,
        }
    }

    /// A leaf fetched for discovery: no thread or quote backfill, discovery provenance.
    #[must_use]
    pub fn discovery(thread_fetch_depth: usize) -> Self {
        Self {
            backfill: i64::try_from(thread_fetch_depth).unwrap_or(i64::MAX),
            follow_quotes: false,
            history: false,
            provenance: Provenance::Discovery,
        }
    }
}

/// The reply facts [`ingest_note`] resolved against stored statuses.
#[derive(Clone, Debug, Default)]
struct ReplyLink {
    /// The stored parent the object answers, when this instance has it.
    parent: Option<Status>,
    /// The answered object's `uri` when no stored row answers it — kept as
    /// the status's `in_reply_to_ap_id` so a later fetch of the parent can
    /// close the link.
    unresolved_ap_id: Option<String>,
    /// The conversation of the oldest stored status sharing the object's
    /// `context`, consulted only when the parent is not stored.
    context_conversation: Option<Uuid>,
}

/// Ingests one received `Note`-family object authored by `author`.
///
/// `object` is the embedded document (the dispatcher's routing already
/// proved its `type` one the create handlers register and, for a `Create`,
/// that its host matches the actor's); `author` is the [`User`] mirror
/// the delivery was authenticated by — the document's `attributedTo` must
/// name exactly that account, which [`note_parser::parse_note`] enforces.
///
/// The function owns the whole fold the [module docs](self) lay out and
/// reports what it decided as an [`IngestOutcome`].
///
/// # Errors
///
/// [`FederationError::Permanent`] when the document refuses parsing — it
/// is no note, carries no usable id, or fails containment; no retry can
/// make it one. [`FederationError::Transient`] for any database failure
/// (or a mention fetch's own database write failing): the dedupe ledger
/// row goes back and the activity is folded again.
pub async fn ingest_note(
    state: &AppState,
    author: &User,
    object: &Value,
) -> Result<IngestOutcome, FederationError> {
    ingest_note_at_depth(state, author, object, 0).await
}

/// [`ingest_note`] for an object fetched at a known thread-walk depth.
///
/// The object sits `backfill_depth` links above the reply that started the
/// walk. The `federator.backfill` job queued for the new row carries that
/// depth, so the walk's depth limit binds across jobs instead of restarting
/// at zero. A depth at or past
/// [`FetchLimits::thread_fetch_depth`](crate::config::FetchLimits::thread_fetch_depth)
/// queues no backfill at all.
///
/// # Errors
///
/// As [`ingest_note`].
pub async fn ingest_note_at_depth(
    state: &AppState,
    author: &User,
    object: &Value,
    backfill_depth: i64,
) -> Result<IngestOutcome, FederationError> {
    ingest_note_with(state, author, object, IngestDepth::walk(backfill_depth)).await
}

/// [`ingest_note`] under an explicit [`IngestDepth`]: how deep in a thread
/// walk the object sits and whether its own quote may be fetched.
///
/// # Errors
///
/// As [`ingest_note`].
pub async fn ingest_note_with(
    state: &AppState,
    author: &User,
    object: &Value,
    depth: IngestDepth,
) -> Result<IngestOutcome, FederationError> {
    ingest_note_inner(state, author, object, None, depth).await
}

/// [`ingest_note`] for a delivery to a personal inbox: `owner` is the local
/// account whose inbox received the object, if any.
///
/// Senders strip `bto`/`bcc` before delivery, so a privately addressed post
/// can arrive with nothing naming its recipient, and a `direct` status is
/// only visible to its `status_mentions`. Like Mastodon's
/// `delivered_to_account_id` handling, a local `owner` is therefore added
/// to the mentioned accounts when the document did not mention them. Only
/// `direct` posts get this: every other visibility already reaches the
/// owner through follows, and a mention would notify them for each post a
/// followed account delivers to their personal inbox.
///
/// # Errors
///
/// As [`ingest_note`].
pub async fn ingest_note_delivered(
    state: &AppState,
    author: &User,
    object: &Value,
    owner: Option<&User>,
) -> Result<IngestOutcome, FederationError> {
    ingest_note_inner(state, author, object, owner, IngestDepth::walk(0)).await
}

/// The fold itself, shared by [`ingest_note_delivered`] and
/// [`ingest_note_with`]: `depth` is where the new row's backfill jobs are
/// queued.
async fn ingest_note_inner(
    state: &AppState,
    author: &User,
    object: &Value,
    owner: Option<&User>,
    depth: IngestDepth,
) -> Result<IngestOutcome, FederationError> {
    let followers_url = activitypub_actor::followers_url(&state.db, author.id)
        .await
        .transient("the author's followers collection could not be read")?;
    let parsed = note_parser::parse_note(object, author, followers_url.as_deref(), Utc::now())
        .map_err(|err| {
            FederationError::Permanent(format!("the object is not ingestable: {err}"))
        })?;
    let uri =
        parsed.status.uri.as_deref().ok_or_else(|| {
            FederationError::Permanent("the parsed object carries no uri".to_owned())
        })?;
    if let Some(decision) = seen_before(state, uri).await? {
        if let IngestOutcome::Existing(row) = &decision {
            keep_touched(state, depth.provenance, [Some(row.id)]).await?;
            record_object_engagement(state, row, author, object).await;
        }
        return Ok(decision);
    }
    if !author.is_active.get() {
        debug!(account = %author.ap_id, "a deactivated author's post is not ingested");
        return Ok(IngestOutcome::Ignored("deactivated author"));
    }
    let reply = resolve_reply(state, &parsed).await?;
    let quote_of_id = resolve_quote(state, parsed.quote_uri.as_deref()).await?;
    let mentioned = resolve_mentions(state, &parsed.mention_hrefs).await?;
    let mut silent = resolve_local_audience(state, &parsed.audience, &mentioned).await?;
    if let Some(owner) = owner
        && parsed.status.visibility == Visibility::Direct
        && owner.local.get()
        && mentioned
            .iter()
            .chain(&silent)
            .all(|account| account.id != owner.id)
    {
        silent.push(owner.clone());
    }
    if !depth.history && drops_unsolicited(state, &parsed, author, &reply, &mentioned).await? {
        debug!(account = %author.ap_id, "an unsolicited public post from an unfollowed author is dropped");
        return Ok(IngestOutcome::Ignored("unsolicited public"));
    }
    upsert_emojis(state, &parsed.emojis).await?;
    let mut new = build_new_status(&parsed, &reply, quote_of_id, &mentioned, &silent);
    if depth.history {
        new.id_at = new.inserted_at;
    }
    let (row, late_quotes) = match write_ingested(state, &new, &parsed).await? {
        Written::Created(row, late_quotes) => (*row, late_quotes),
        Written::Raced => return raced_outcome(state, uri, depth.provenance).await,
    };
    record_object_engagement(state, &row, author, object).await;
    mark_discovered(state, row.id, depth.provenance).await;
    if depth.history {
        after_status_backfilled(state, &row).await;
        debug!(status = %row.id, "a remote note was ingested as history");
    } else {
        run_delivery_steps(state, &row, parsed.quote_uri.as_deref(), late_quotes, depth).await;
    }
    // Last, so a failed write costs the new row none of its hooks.
    let linked = [row.in_reply_to_id, row.quote_of_id];
    keep_touched(state, depth.provenance, linked).await?;
    Ok(IngestOutcome::Created(row))
}

/// Steps 9, 11 and 12 for a new row that is not history.
async fn run_delivery_steps(
    state: &AppState,
    row: &Status,
    quote_uri: Option<&str>,
    late_quotes: Vec<Uuid>,
    depth: IngestDepth,
) {
    after_status_created(state, row).await;
    for quoting_id in late_quotes {
        notify::on_quote_linked(state, quoting_id).await;
    }
    enqueue_backfill(state, row, depth.backfill).await;
    if depth.follow_quotes {
        enqueue_quote_backfill(state, row, quote_uri).await;
    }
    debug!(
        status = %row.id,
        visibility = %row.visibility,
        "a remote note was ingested"
    );
}

/// Clears the discovery-only flag of the stored posts a federated object touches.
///
/// A [`Provenance::Discovery`] ingest is no local audience and writes nothing.
async fn keep_touched<const N: usize>(
    state: &AppState,
    provenance: Provenance,
    ids: [Option<Uuid>; N],
) -> Result<(), FederationError> {
    if provenance != Provenance::Federated {
        return Ok(());
    }
    for id in ids.into_iter().flatten() {
        status::clear_discovery_only(&state.db, id)
            .await
            .transient("the discovery flag clear failed")?;
    }
    Ok(())
}

/// Flags the just-created row `id` of a discovery ingest, unless anything local is involved.
///
/// Any other `provenance` writes nothing. A failed write is logged and
/// swallowed: the post stays an ordinary, kept post, which is the safe side.
async fn mark_discovered(state: &AppState, id: Uuid, provenance: Provenance) {
    if provenance != Provenance::Discovery {
        return;
    }
    match status::mark_discovery_only(&state.db, id).await {
        Ok(marked) => debug!(status = %id, marked, "discovery provenance"),
        Err(err) => warn!(%err, status = %id, "discovery flag not written"),
    }
}

/// Step 11: a remote reply stored with an unresolved parent id gets the
/// [`federator.backfill`] job that closes the thread once the parent can
/// be fetched (see [`crate::federation::fetch_object`]). A row without a
/// deferred link has nothing to backfill; an enqueue the database refuses
/// is logged and swallowed — losing one backfill pass is cheaper than
/// refusing a post whose row is already committed, and the same unique
/// key keeps a redelivered `Create` from queueing the work twice.
///
/// The job is queued at `depth`, the row's distance from the reply that
/// started the walk. At or past the configured thread-fetch depth nothing is
/// queued: the walk ends at this row, so a hostile endless `inReplyTo` chain
/// cannot keep the queue fetching.
///
/// [`federator.backfill`]: crate::federation::fetch_object::KIND_BACKFILL
async fn enqueue_backfill(state: &AppState, row: &Status, depth: i64) {
    let Some(parent_ap_id) = row.in_reply_to_ap_id.as_deref() else {
        return;
    };
    let limit = i64::try_from(state.config.fetch.limits.thread_fetch_depth).unwrap_or(i64::MAX);
    if depth >= limit {
        debug!(
            status = %row.id,
            depth, limit, "the thread backfill stops at its depth limit"
        );
        return;
    }
    let unique_key = backfill_key(row.id);
    let args = json!({ "status_id": row.id.to_string(), "depth": depth });
    debug!(status = %row.id, parent = %parent_ap_id, "queueing the thread backfill of a deferred reply");
    let new_job = NewJob {
        queue: QUEUE_BACKGROUND,
        kind: KIND_BACKFILL,
        args,
        run_at: None,
        max_attempts: Some(BACKFILL_MAX_ATTEMPTS),
        unique_key: Some(&unique_key),
    };
    if let Err(err) = job::enqueue(&state.db, new_job).await {
        debug!(status = %row.id, %err, "the backfill enqueue failed");
    }
}

/// Step 12: a created row whose quote is still unlinked gets the
/// [`federator.quote_backfill`] job that fetches the quoted object.
///
/// A row without a quote reference, or one whose quote already links, has
/// nothing to fetch. Like [`enqueue_backfill`], a refused enqueue is logged
/// and swallowed — the row is committed, and the quoted object's own
/// arrival still links the quote — and the unique key keeps a redelivered
/// `Create` from queueing the work twice.
///
/// [`federator.quote_backfill`]: crate::federation::fetch_object::KIND_QUOTE_BACKFILL
async fn enqueue_quote_backfill(state: &AppState, row: &Status, quote_uri: Option<&str>) {
    let Some(quote_uri) = quote_uri else {
        return;
    };
    if row.quote_of_id.is_some() {
        return;
    }
    let unique_key = quote_backfill_key(row.id);
    debug!(status = %row.id, quoted = %quote_uri, "queueing the fetch of an unlinked quote");
    let new_job = NewJob {
        queue: QUEUE_BACKGROUND,
        kind: KIND_QUOTE_BACKFILL,
        args: json!({ "status_id": row.id.to_string() }),
        run_at: None,
        max_attempts: Some(QUOTE_BACKFILL_MAX_ATTEMPTS),
        unique_key: Some(&unique_key),
    };
    if let Err(err) = job::enqueue(&state.db, new_job).await {
        debug!(status = %row.id, %err, "the quote backfill enqueue failed");
    }
}

/// Step 2: what a repeat sight of `uri` answers — the tombstone's refusal,
/// the live row's restatement, or [`None`] when this instance has never
/// stored the object.
async fn seen_before(
    state: &AppState,
    uri: &str,
) -> Result<Option<IngestOutcome>, FederationError> {
    let stored = status::get_by_uri(&state.db, uri)
        .await
        .transient("the status uri read failed")?;
    Ok(stored.map(|row| {
        if row.deleted_at.is_some() {
            IngestOutcome::Ignored("tombstoned")
        } else {
            IngestOutcome::Existing(row)
        }
    }))
}

/// What a lost insert race on `uri` answers: the winner's row, read back.
///
/// The concurrent job that stored the object owns its hooks and backfills,
/// so this attempt runs none and the caller carries on with the stored row
/// in the same attempt, exactly as for a redelivery, its discovery-only flag
/// cleared unless this attempt was a discovery too.
async fn raced_outcome(
    state: &AppState,
    uri: &str,
    provenance: Provenance,
) -> Result<IngestOutcome, FederationError> {
    let decision = seen_before(state, uri).await?.ok_or_else(|| {
        FederationError::Transient("the raced status vanished before it was read back".to_owned())
    })?;
    if let IngestOutcome::Existing(row) = &decision {
        keep_touched(state, provenance, [Some(row.id)]).await?;
    }
    Ok(decision)
}

/// Step 10: whether the `ACCEPT_UNSOLICITED_PUBLIC` gate drops this post.
///
/// The gate answers `true` — drop — only while the setting is off, for a
/// `public` or `unlisted` status whose author no local account follows and
/// that neither mentions a local user (a `Mention` tag — naming a local
/// account only in `to`/`cc` does not count, any remote actor can do that)
/// nor answers a local status. Every
/// other post keeps its author's reasons for having arrived here:
/// followers-addressed and direct posts were aimed at somebody on this
/// instance, and a followed author's post is solicited by definition.
async fn drops_unsolicited(
    state: &AppState,
    parsed: &ParsedNote,
    author: &User,
    reply: &ReplyLink,
    mentioned: &[User],
) -> Result<bool, FederationError> {
    if state.config.accept_unsolicited_public.get() {
        return Ok(false);
    }
    if !matches!(
        parsed.status.visibility,
        Visibility::Public | Visibility::Unlisted
    ) {
        return Ok(false);
    }
    if reply.parent.as_ref().is_some_and(|parent| parent.local)
        || mentioned.iter().any(|account| account.local.get())
    {
        return Ok(false);
    }
    let solicited = follow::has_local_followers(&state.db, author.id)
        .await
        .transient("the follower gate read failed")?;
    Ok(!solicited)
}

#[cfg(test)]
mod tests;
