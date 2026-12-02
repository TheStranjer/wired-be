//! Forwarded activities: another actor's `Create`, `Update` or `Delete`,
//! confirmed at its origin before it is processed.
//!
//! Mastodon passes on replies to its users' posts, and the edits and
//! deletions of posts its users boosted or quoted, signed by the forwarder
//! with the original author as `actor`
//! (`app/lib/activitypub/forwarder.rb`). The HTTP signature proves only the
//! forwarder, and the `LD` signature in the body is not read, so nothing
//! the body says is trusted. As `GoToSocial` does, the object is refetched
//! from its origin instead:
//!
//! - the activity id, the `actor` and the object id must share one host,
//!   and the `actor` may be neither this instance's nor on a rejected host;
//! - a `Delete` of a stored remote status stands when the origin answers
//!   404, 410 or a `Tombstone`;
//! - a `Create` or `Update` stands when the origin's document is
//!   `attributedTo` the `actor`, and that document replaces the forwarded
//!   `object`.
//!
//! A confirmed activity then runs through the ordinary
//! [`dispatch`] pipeline with its author as the signer, exactly as if the
//! author had delivered it. Anything unconfirmed is dropped; a transport or
//! status failure of a fetch retries the job.

use serde_json::{Value, json};
use tracing::debug;

use crate::{
    federation::{
        dispatch,
        fetch_actor::{FetchError as ActorError, get_or_fetch_by_ap_id, is_local_ap_id},
        fetch_object::{FetchError, fetch_object_json},
        handlers::create::names_actor,
        json::{first_type, http_host},
        policy::host_refused,
    },
    jobs::{AttemptInfo, HandlerFuture, JobError, JobErrorExt as _},
    models::{status, user::User},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The job kind of one forwarded activity.
///
/// Args `{"activity": <the received JSON>, "forwarder_id": <users.id of the
/// signer>, "inbox_owner": <users.id or null>}`, on
/// [`QUEUE_FEDERATOR_INCOMING`](crate::jobs::QUEUE_FEDERATOR_INCOMING).
pub const KIND_INCOMING_FORWARDED: &str = "federator.incoming_forwarded";

/// What a forwarded body claims.
///
/// The little of it that is read before the origin confirms.
#[derive(Debug)]
struct Claim {
    /// The activity type.
    kind: String,
    /// The author the activity names.
    actor: String,
    /// The id of the object the activity is about.
    object: String,
    /// The host the activity id, the actor and the object share.
    host: String,
}

impl Claim {
    /// Reads the claim of `activity`.
    ///
    /// `None` unless it has a type and its `id`, `actor` and `object` are
    /// `http(s)` ids on one host.
    fn read(activity: &Value) -> Option<Self> {
        let kind = activity.get("type").and_then(first_type)?;
        let id = activity.get("id").and_then(Value::as_str)?;
        let actor = activity.get("actor").and_then(reference_id)?;
        let object = activity.get("object").and_then(reference_id)?;
        let host = http_host(actor)?;
        let shared = [id, object]
            .into_iter()
            .all(|url| http_host(url).as_ref() == Some(&host));
        shared.then(|| Self {
            kind,
            actor: actor.to_owned(),
            object: object.to_owned(),
            host,
        })
    }
}

/// The id of a reference: the string itself, or an object's `id`.
fn reference_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("id").and_then(Value::as_str))
}

/// The [`HandlerFn`](crate::jobs::HandlerFn) of [`KIND_INCOMING_FORWARDED`].
pub fn handle(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move { handle_forwarded(state, args).await })
}

/// Confirms one forwarded activity at its origin and processes it.
///
/// A confirmed activity is processed as its author's own delivery.
///
/// # Errors
///
/// [`JobError::Discard`] for args no inbox route should have built;
/// [`JobError::Retry`] for a database failure or a fetch that failed in
/// transport or status; otherwise those of
/// [`dispatch::handle_incoming`]. An unconfirmed claim is not an error.
pub async fn handle_forwarded(state: AppState, args: Value) -> Result<(), JobError> {
    let Some(mut activity) = args.get("activity").cloned() else {
        return Err(JobError::Discard(format!(
            "unusable {KIND_INCOMING_FORWARDED} args: no activity"
        )));
    };
    let Some(claim) = admissible_claim(&state, &activity).await? else {
        return Ok(());
    };
    if !confirm(&state, &claim, &mut activity).await? {
        return Ok(());
    }
    let Some(author) = author_of(&state, &claim).await? else {
        return Ok(());
    };
    let delivery = json!({
        "activity": activity,
        "signer_id": author.id,
        "inbox_owner": args.get("inbox_owner"),
    });
    dispatch::handle_incoming(state, delivery).await
}

/// The claim of `activity`, `None` when it is not worth asking the origin.
///
/// That is a claim that does not hold together, or one by a local actor
/// (those never arrive by forwarding) or a rejected host (which is not to be
/// fetched from).
async fn admissible_claim(state: &AppState, activity: &Value) -> Result<Option<Claim>, JobError> {
    let Some(claim) = Claim::read(activity) else {
        debug!("a forwarded activity whose id, actor and object share no host; dropping");
        return Ok(None);
    };
    let refused = is_local_ap_id(&state.config, &claim.actor)
        || host_refused(state, &claim.host)
            .await
            .job_retry("the instance policy read failed")?;
    if refused {
        debug!(actor = %claim.actor, "a forwarded activity by a local or rejected actor");
        return Ok(None);
    }
    Ok(Some(claim))
}

/// Asks the object's origin about `claim`; `false` drops the activity.
///
/// A confirmed `Create` or `Update` has its `object` replaced by the
/// origin's document.
async fn confirm(state: &AppState, claim: &Claim, activity: &mut Value) -> Result<bool, JobError> {
    match claim.kind.as_str() {
        "Delete" => confirm_deletion(state, &claim.object).await,
        "Create" | "Update" => {
            let document = authored_object(state, claim).await?;
            Ok(document
                .zip(activity.as_object_mut())
                .map(|(fetched, fields)| fields.insert("object".to_owned(), fetched))
                .is_some())
        }
        kind => {
            debug!(kind, "no way to confirm a forwarded activity of this type");
            Ok(false)
        }
    }
}

/// Whether the origin of the stored remote status `uri` no longer serves it.
///
/// A `uri` naming no such status is not fetched at all.
async fn confirm_deletion(state: &AppState, uri: &str) -> Result<bool, JobError> {
    let stored = status::get_by_uri(&state.db, uri)
        .await
        .job_retry("the forwarded object could not be looked up")?;
    if stored.is_none_or(|row| row.local) {
        debug!(object = %uri, "a forwarded Delete of no stored remote status");
        return Ok(false);
    }
    match fetch_object_json(state, uri).await {
        Err(FetchError::Gone | FetchError::NotFound) => Ok(true),
        Ok(document) => {
            let kind = document.get("type").and_then(first_type);
            Ok(kind.as_deref() == Some("Tombstone"))
        }
        Err(err @ FetchError::Http(_)) => Err(retry_fetch(&err)),
        Err(err @ FetchError::Invalid(_)) => {
            debug!(%err, object = %uri, "the forwarded Delete could not be confirmed");
            Ok(false)
        }
    }
}

/// The origin's document of the claimed object, when its author agrees.
///
/// `None` when the origin has none that is `attributedTo` the claimed actor.
async fn authored_object(state: &AppState, claim: &Claim) -> Result<Option<Value>, JobError> {
    match fetch_object_json(state, &claim.object).await {
        Ok(document) if names_actor(&document, &claim.actor) => Ok(Some(document)),
        Ok(_) => {
            debug!(object = %claim.object, "the origin attributes the object to someone else");
            Ok(None)
        }
        Err(err @ FetchError::Http(_)) => Err(retry_fetch(&err)),
        Err(err) => {
            debug!(%err, object = %claim.object, "the forwarded object could not be fetched");
            Ok(None)
        }
    }
}

/// The retry of an object fetch that may yet succeed.
fn retry_fetch(err: &FetchError) -> JobError {
    JobError::Retry(format!(
        "the forwarded object could not be confirmed: {err}"
    ))
}

/// The claimed author's row, `None` when there is no usable actor.
async fn author_of(state: &AppState, claim: &Claim) -> Result<Option<User>, JobError> {
    match get_or_fetch_by_ap_id(state, &claim.actor).await {
        Ok(author) => Ok(Some(author)),
        Err(err @ ActorError::Http(_)) => Err(JobError::Retry(format!(
            "the forwarded activity's author could not be fetched: {err}"
        ))),
        Err(err) => {
            debug!(%err, actor = %claim.actor, "the forwarded activity has no usable author");
            Ok(None)
        }
    }
}
