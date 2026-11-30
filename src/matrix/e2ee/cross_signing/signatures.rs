//! `POST /keys/signatures/upload`: a user publishes signatures over keys.
//!
//! Three kinds of signature are accepted, each checked against the signer's
//! public key: the self-signing key over one of the user's own devices, a
//! device over the user's own master key, and the user-signing key over
//! another user's master key. Valid signatures are stored; the others are
//! reported under `failures`.
//!
//! Spec: client-server API, "Cross-signing". Reference: Synapse
//! `E2eKeysHandler.upload_signatures_for_device_keys`.

use std::collections::{BTreeMap, BTreeSet};

use ruma::OwnedUserId;
use serde_json::Value;
use sqlx::PgConnection;

use super::{
    ALGORITHM_PREFIX, KeyType, bare_id, content_of, invalid_signature, sole_key,
    store::{self, SignatureRef},
    verify_signature,
};
use crate::{
    matrix::{
        auth::MatrixUser,
        e2ee::{
            device_list::{notify_device_list_change, record_device_list_change},
            keys::db_error,
            remote::failure_entry,
        },
        error::MatrixError,
    },
    models::matrix_account,
    state::AppState,
};

/// The signed keys of a request: per user, per key id, the key with its signatures.
pub type SignedKeys = BTreeMap<String, BTreeMap<String, Value>>;

/// The keys refused: per user, per key id, an `errcode` and `error`.
pub type Failures = BTreeMap<String, BTreeMap<String, Value>>;

/// A signature accepted for storing: the signing key's id and the signature.
type Accepted<'a> = (&'a str, &'a str);

/// A user's stored keys.
#[derive(Debug, Default)]
struct UserKeys {
    /// The cross-signing keys, by kind.
    cross: BTreeMap<KeyType, Value>,
    /// The device keys, by device id.
    devices: BTreeMap<String, Value>,
}

/// Who a signature over a key must come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signer {
    /// The signing user's self-signing key, over a device.
    SelfSigning,
    /// The signing user's user-signing key, over another user's master key.
    UserSigning,
    /// One of the signing user's devices, over their own master key.
    Device,
}

/// The two sides of a signature: the user signing, and the user whose key is signed.
#[derive(Debug)]
struct Parties<'a> {
    /// The Matrix ID of the signing user.
    signer_id: &'a str,
    /// The signing user's keys.
    signer: &'a UserKeys,
    /// The Matrix ID of the user whose key is signed.
    target_id: &'a str,
    /// The keys of the user whose key is signed.
    target: &'a UserKeys,
}

/// The stored keys of the local user `user_id`; empty for a user this server does not know.
async fn load_user_keys(state: &AppState, user_id: &str) -> Result<UserKeys, MatrixError> {
    let Ok(parsed) = OwnedUserId::try_from(user_id) else {
        return Ok(UserKeys::default());
    };
    if parsed.server_name().as_str() != state.config.matrix.server_name {
        return Ok(UserKeys::default());
    }
    let Some(account) = matrix_account::get_by_localpart(&state.db, parsed.localpart()).await?
    else {
        return Ok(UserKeys::default());
    };
    let mut conn = state.db.acquire().await.map_err(db_error)?;
    Ok(UserKeys {
        cross: store::user_keys(&mut conn, user_id).await?,
        devices: store::device_keys(&mut conn, account.user_id).await?,
    })
}

/// The key `key_id` of the signed user that a signature may be made over, and who may sign it.
fn find_target<'a>(
    parties: &Parties<'a>,
    key_id: &str,
) -> Result<(&'a Value, Signer), MatrixError> {
    let own = parties.signer_id == parties.target_id;
    if own && let Some(device) = parties.target.devices.get(key_id) {
        return Ok((device, Signer::SelfSigning));
    }
    let signer = if own {
        Signer::Device
    } else {
        Signer::UserSigning
    };
    parties
        .target
        .cross
        .get(&KeyType::Master)
        .filter(|master| bare_id(master) == Some(key_id))
        .map(|master| (master, signer))
        .ok_or_else(|| MatrixError::not_found(&format!("Unknown key {key_id}")))
}

/// The public key, unpadded base64, that `signer` may sign with under the id `sig_key_id`.
fn signing_public<'a>(keys: &'a UserKeys, signer: Signer, sig_key_id: &str) -> Option<&'a str> {
    let kind = match signer {
        Signer::SelfSigning => KeyType::SelfSigning,
        Signer::UserSigning => KeyType::UserSigning,
        Signer::Device => {
            let device = sig_key_id.strip_prefix(ALGORITHM_PREFIX)?;
            return keys
                .devices
                .get(device)?
                .get("keys")?
                .get(sig_key_id)?
                .as_str();
        }
    };
    keys.cross
        .get(&kind)
        .and_then(sole_key)
        .filter(|(id, _public)| *id == sig_key_id)
        .map(|(_id, public)| public)
}

/// The signatures by the signing user on `subject`, once checked.
///
/// Signatures made with keys that may not sign this kind of key (such as the
/// device's own signature on its device keys) are left alone.
///
/// # Errors
///
/// 400 `M_INVALID_SIGNATURE` when `subject` is not the stored key, carries no
/// signature by a permitted key, or has one that does not verify.
fn checked_signatures<'a>(
    parties: &Parties<'_>,
    stored: &Value,
    role: Signer,
    subject: &'a Value,
) -> Result<Vec<Accepted<'a>>, MatrixError> {
    if content_of(stored) != content_of(subject) {
        return Err(invalid_signature("The key does not match the stored key"));
    }
    let made = subject
        .get("signatures")
        .and_then(|all| all.get(parties.signer_id))
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_signature("The key carries no signature by the requesting user"))?;
    let mut accepted = Vec::new();
    for (sig_key_id, signature) in made {
        let Some(public) = signing_public(parties.signer, role, sig_key_id) else {
            continue;
        };
        verify_signature(parties.signer_id, sig_key_id, public, subject)?;
        let text = signature
            .as_str()
            .ok_or_else(|| invalid_signature("A signature is not a string"))?;
        accepted.push((sig_key_id.as_str(), text));
    }
    if accepted.is_empty() {
        return Err(invalid_signature(
            "The key carries no signature by a key that may sign it",
        ));
    }
    Ok(accepted)
}

/// Checks the signatures `subject` carries over the key `key_id`.
fn check_signed<'a>(
    parties: &Parties<'_>,
    key_id: &str,
    subject: &'a Value,
) -> Result<Vec<Accepted<'a>>, MatrixError> {
    let (stored, role) = find_target(parties, key_id)?;
    checked_signatures(parties, stored, role, subject)
}

/// What one user's part of a request did.
#[derive(Debug, Default)]
struct UserOutcome {
    /// The keys refused, by key id.
    failures: BTreeMap<String, Value>,
    /// Whether a signature over the user's keys was stored.
    stored: bool,
}

/// Checks and stores the signatures over the keys of `target_id`.
async fn sign_user(
    state: &AppState,
    conn: &mut PgConnection,
    signer: (&str, &UserKeys),
    request: (&str, &BTreeMap<String, Value>),
) -> Result<UserOutcome, MatrixError> {
    let (signer_id, signer_keys) = signer;
    let (target_id, keys) = request;
    let target_keys = load_user_keys(state, target_id).await?;
    let parties = Parties {
        signer_id,
        signer: signer_keys,
        target_id,
        target: &target_keys,
    };
    let mut outcome = UserOutcome::default();
    for (key_id, signed) in keys {
        match check_signed(&parties, key_id, signed) {
            Ok(accepted) => {
                for (signer_key_id, signature) in accepted {
                    let at = SignatureRef {
                        signer_user: signer_id,
                        signer_key_id,
                        target_user: target_id,
                        target_key_id: key_id,
                    };
                    store::put_signature(conn, &at, signature).await?;
                    outcome.stored = true;
                }
            }
            Err(err) => {
                let _previous = outcome.failures.insert(key_id.clone(), failure_entry(&err));
            }
        }
    }
    Ok(outcome)
}

/// Stores the valid signatures in `signed` made by `caller`, and reports the rest.
///
/// A user whose keys gained a signature has a device-list change recorded, so
/// clients that track them query their keys again.
///
/// # Errors
///
/// A database failure is a 500 `M_UNKNOWN`; a signature that is refused is not
/// an error but an entry of the returned [`Failures`].
pub async fn upload_signatures(
    state: &AppState,
    caller: &MatrixUser,
    signed: &SignedKeys,
) -> Result<Failures, MatrixError> {
    let signer_id = caller.user_id.as_str();
    let signer_keys = load_user_keys(state, signer_id).await?;
    let mut failures = Failures::new();
    let mut touched = BTreeSet::new();
    let mut tx = state.db.begin().await.map_err(db_error)?;
    for (target_id, keys) in signed {
        let outcome = sign_user(
            state,
            &mut tx,
            (signer_id, &signer_keys),
            (target_id.as_str(), keys),
        )
        .await?;
        if outcome.stored {
            record_device_list_change(&mut *tx, target_id).await?;
            let _new = touched.insert(target_id);
        }
        if !outcome.failures.is_empty() {
            let _previous = failures.insert(target_id.clone(), outcome.failures);
        }
    }
    tx.commit().await.map_err(db_error)?;
    for target_id in touched {
        notify_device_list_change(state, target_id).await;
    }
    Ok(failures)
}
