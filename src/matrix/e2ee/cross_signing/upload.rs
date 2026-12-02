//! `POST /keys/device_signing/upload`: a user publishes their cross-signing keys.
//!
//! The first keys a user uploads need no authentication; replacing them needs
//! user-interactive auth, unless the keys are unchanged or a reset was
//! approved for the user (`matrix_cross_signing_reset_approvals`). An
//! application service is never asked to authenticate (MSC4190). The
//! self-signing and user-signing keys must be signed by the master key.
//!
//! Spec: client-server API, "Cross-signing". Reference: Synapse
//! `SigningKeyUploadServlet`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use tracing::warn;

use super::{KeyType, bare_id, is_public_key, sole_key, store, verify_signature};
use crate::{
    matrix::{
        auth::MatrixUser,
        e2ee::{
            device_list::{
                federation::{ChangedSigningKeys, send_signing_key_update},
                notify_device_list_change, record_device_list_change,
            },
            keys::db_error,
        },
        error::MatrixError,
        uia::{Flow, PASSWORD, UiaContext, UiaSession, require_uia},
    },
    state::AppState,
};

/// The flows of a replacement: the password stage alone.
static FLOWS: [Flow; 1] = [Flow::new(&[PASSWORD])];

/// What a client is told when the account has no password to authenticate with.
const NO_PASSWORD: &str = "This account has no password to authenticate the change with";

/// The body member that carries each kind of key.
const MEMBERS: [(KeyType, &str); 3] = [
    (KeyType::Master, "master_key"),
    (KeyType::SelfSigning, "self_signing_key"),
    (KeyType::UserSigning, "user_signing_key"),
];

/// The keys a request carries, or a user has stored, by kind.
type Keys = BTreeMap<KeyType, Value>;

/// How a request may proceed without, or with, authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Nothing to authenticate: the keys are the user's first, or no key is replaced.
    Open,
    /// An approved reset lets the replacement through; the approval is used up.
    Approved,
    /// An application service replaces its user's keys: it is never asked to authenticate.
    AppService,
    /// The client must pass user-interactive auth.
    Authenticate,
}

/// Checks the shape of `key`, a key of kind `kind` for `user_id`.
fn check_key(user_id: &str, kind: KeyType, key: &Value) -> Result<(), MatrixError> {
    let name = kind.name();
    if !key.is_object() {
        return Err(MatrixError::invalid_param(&format!(
            "The {name} key must be an object"
        )));
    }
    if key.get("user_id").and_then(Value::as_str) != Some(user_id) {
        return Err(MatrixError::invalid_param(&format!(
            "The {name} key's user_id does not match the requesting user"
        )));
    }
    let listed = key
        .get("usage")
        .and_then(Value::as_array)
        .is_some_and(|usage| usage.iter().any(|entry| entry.as_str() == Some(name)));
    if !listed {
        return Err(MatrixError::invalid_param(&format!(
            "The {name} key's usage must include {name}"
        )));
    }
    let valid = sole_key(key).is_some_and(|(_id, public)| is_public_key(public));
    if !valid {
        return Err(MatrixError::invalid_param(&format!(
            "The {name} key must hold exactly one ed25519 key"
        )));
    }
    Ok(())
}

/// The keys `body` carries, after checking each one's shape.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a key that is malformed or someone else's, and
/// 400 `M_MISSING_PARAM` for a body with no key at all.
fn uploaded_keys(user_id: &str, body: &Value) -> Result<Keys, MatrixError> {
    let mut uploaded = Keys::new();
    for (kind, member) in MEMBERS {
        let Some(key) = body.get(member).filter(|key| !key.is_null()) else {
            continue;
        };
        check_key(user_id, kind, key)?;
        let _previous = uploaded.insert(kind, key.clone());
    }
    if uploaded.is_empty() {
        return Err(MatrixError::missing_param("No cross-signing key was given"));
    }
    Ok(uploaded)
}

/// Whether the stored key of `kind`, if any, is the same key as `key`.
fn same_key(stored: &Keys, kind: KeyType, key: &Value) -> bool {
    stored
        .get(&kind)
        .is_some_and(|old| sole_key(old) == sole_key(key))
}

/// Whether `uploaded` replaces a stored key with a different one.
fn replaces(stored: &Keys, uploaded: &Keys) -> bool {
    uploaded
        .iter()
        .any(|(kind, key)| stored.contains_key(kind) && !same_key(stored, *kind, key))
}

/// Checks that the self-signing and user-signing keys are signed by the master key.
///
/// The master key is the uploaded one, or else the stored one.
fn check_master_signatures(
    user_id: &str,
    uploaded: &Keys,
    stored: &Keys,
) -> Result<(), MatrixError> {
    let master = uploaded
        .get(&KeyType::Master)
        .or_else(|| stored.get(&KeyType::Master));
    let signed = [KeyType::SelfSigning, KeyType::UserSigning]
        .into_iter()
        .filter_map(|kind| uploaded.get(&kind));
    for key in signed {
        let (id, public) = master.and_then(sole_key).ok_or_else(|| {
            MatrixError::missing_param("A master key is needed to sign the other keys")
        })?;
        verify_signature(user_id, id, public, key)?;
    }
    Ok(())
}

/// What the request needs before it may change anything.
async fn access(
    state: &AppState,
    user_id: &str,
    uploaded: &Keys,
    now: DateTime<Utc>,
) -> Result<Access, MatrixError> {
    let mut conn = state.db.acquire().await.map_err(db_error)?;
    let stored = store::user_keys(&mut conn, user_id).await?;
    if !stored.contains_key(&KeyType::Master) || !replaces(&stored, uploaded) {
        return Ok(Access::Open);
    }
    if store::reset_approved(&mut conn, user_id, now).await? {
        return Ok(Access::Approved);
    }
    Ok(Access::Authenticate)
}

/// Runs user-interactive auth when `needed` asks for it.
///
/// Returns the finished session, for the caller to delete once it is done.
async fn authenticate(
    state: &AppState,
    caller: &MatrixUser,
    body: &Value,
    now: DateTime<Utc>,
    needed: Access,
) -> Result<Option<String>, MatrixError> {
    if needed != Access::Authenticate {
        return Ok(None);
    }
    if caller.user.password_hash.is_none() {
        return Err(MatrixError::forbidden(NO_PASSWORD));
    }
    let ctx = UiaContext {
        state,
        user: Some(&caller.user),
        now,
    };
    let done = require_uia(&ctx, &FLOWS, body).await?;
    Ok(Some(done.session_id))
}

/// Stores the keys of `uploaded` that differ from the stored ones.
///
/// Returns whether any key changed. A replaced key takes the signatures it
/// made, and those over it, with it.
async fn store_changes(
    conn: &mut PgConnection,
    user_id: &str,
    uploaded: &Keys,
    stored: &Keys,
) -> Result<bool, MatrixError> {
    let mut changed = false;
    for (kind, key) in uploaded {
        if same_key(stored, *kind, key) {
            continue;
        }
        if let Some(old) = stored.get(kind)
            && let Some((old_id, _public)) = sole_key(old)
        {
            let bare = bare_id(old).unwrap_or(old_id);
            store::forget_signatures(conn, user_id, old_id, bare).await?;
        }
        let mut clean = key.clone();
        if let Some(object) = clean.as_object_mut() {
            let _unsigned = object.remove("unsigned");
        }
        store::put_key(conn, user_id, *kind, &clean).await?;
        changed = true;
    }
    Ok(changed)
}

/// Writes `uploaded` in one transaction, as `needed` allowed.
///
/// A change records a device-list change for the user and wakes their
/// roommates after the commit.
async fn write_keys(
    state: &AppState,
    user_id: &str,
    uploaded: &Keys,
    needed: Access,
) -> Result<(), MatrixError> {
    let mut tx = state.db.begin().await.map_err(db_error)?;
    store::lock_user(&mut tx, user_id).await?;
    let stored = store::user_keys(&mut tx, user_id).await?;
    if needed == Access::Open
        && stored.contains_key(&KeyType::Master)
        && replaces(&stored, uploaded)
    {
        return Err(MatrixError::forbidden(
            "The cross-signing keys changed while this request was made; try again",
        ));
    }
    check_master_signatures(user_id, uploaded, &stored)?;
    let changed = store_changes(&mut tx, user_id, uploaded, &stored).await?;
    if changed {
        record_device_list_change(&mut *tx, user_id).await?;
    }
    if needed == Access::Approved {
        store::consume_reset(&mut tx, user_id).await?;
    }
    tx.commit().await.map_err(db_error)?;
    if changed {
        notify_device_list_change(state, user_id).await;
        announce(state, user_id, uploaded, &stored).await;
    }
    Ok(())
}

/// Queues an `m.signing_key_update` for the master and self-signing keys of `uploaded` that changed.
///
/// A failure costs a log line: the keys are stored, and other servers fetch
/// them when they next query.
async fn announce(state: &AppState, user_id: &str, uploaded: &Keys, stored: &Keys) {
    let changed = |kind: KeyType| {
        uploaded
            .get(&kind)
            .filter(|key| !same_key(stored, kind, key))
            .map(|key| {
                let mut clean = key.clone();
                if let Some(object) = clean.as_object_mut() {
                    let _unsigned = object.remove("unsigned");
                }
                clean
            })
    };
    let master = changed(KeyType::Master);
    let self_signing = changed(KeyType::SelfSigning);
    let keys = ChangedSigningKeys {
        master: master.as_ref(),
        self_signing: self_signing.as_ref(),
    };
    if let Err(err) = send_signing_key_update(state, user_id, keys).await {
        warn!(%err, user_id, "could not queue a signing key update for federation");
    }
}

/// Stores the cross-signing keys `body` carries for `caller`.
///
/// `body` is the whole request body; its `auth` member answers
/// user-interactive auth when replacing keys needs it.
///
/// # Errors
///
/// 401 with the flows until the client has authenticated, when the request
/// replaces keys, no reset is approved and no application service made it; 403
/// `M_FORBIDDEN` when that needs a
/// password the account lacks; 400 `M_INVALID_PARAM` for a malformed key,
/// 400 `M_MISSING_PARAM` for a body without keys, and 400
/// `M_INVALID_SIGNATURE` for a self-signing or user-signing key the master key
/// did not sign; a database failure is a 500.
pub async fn upload_signing_keys(
    state: &AppState,
    caller: &MatrixUser,
    body: &Value,
    now: DateTime<Utc>,
) -> Result<(), MatrixError> {
    let user_id = caller.user_id.as_str();
    let uploaded = uploaded_keys(user_id, body)?;
    let mut needed = access(state, user_id, &uploaded, now).await?;
    if needed == Access::Authenticate && caller.app_service.is_some() {
        needed = Access::AppService;
    }
    let session = authenticate(state, caller, body, now, needed).await?;
    write_keys(state, user_id, &uploaded, needed).await?;
    if let Some(id) = session {
        UiaSession::delete(&state.db, &id).await?;
    }
    Ok(())
}
