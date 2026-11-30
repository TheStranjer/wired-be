//! The cross-signing keys and signatures `/keys/query` reports.
//!
//! A queried local user's master and self-signing keys are public; their
//! user-signing key is shown to that user alone. Signatures stored in
//! `matrix_e2e_signatures` are merged into the keys they cover, device keys
//! included. Of the signatures over a user's keys, a viewer sees the user's
//! own and the ones their own user-signing key made.

use std::collections::BTreeMap;

use ruma::{OwnedDeviceId, OwnedUserId};
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::{
    KeyType, bare_id,
    store::{self, SignatureRow},
};
use crate::matrix::error::MatrixError;

/// Cross-signing keys by user, as `/keys/query` reports them.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CrossSigningKeys {
    /// Each user's master key.
    #[serde(rename = "master_keys")]
    pub master: BTreeMap<OwnedUserId, Value>,
    /// Each user's self-signing key.
    #[serde(rename = "self_signing_keys")]
    pub self_signing: BTreeMap<OwnedUserId, Value>,
    /// Each user's user-signing key; only the requester's own is ever shown.
    #[serde(rename = "user_signing_keys")]
    pub user_signing: BTreeMap<OwnedUserId, Value>,
}

impl CrossSigningKeys {
    /// The map holding keys of kind `kind`.
    const fn of_kind(&mut self, kind: KeyType) -> &mut BTreeMap<OwnedUserId, Value> {
        match kind {
            KeyType::Master => &mut self.master,
            KeyType::SelfSigning => &mut self.self_signing,
            KeyType::UserSigning => &mut self.user_signing,
        }
    }
}

/// The signatures a viewer may see over the keys of some users.
#[derive(Clone, Debug, Default)]
pub struct SignatureIndex(Vec<SignatureRow>);

impl SignatureIndex {
    /// Reads the signatures `viewer` may see over the keys of `users`.
    ///
    /// # Errors
    ///
    /// A database failure arrives as a 500 `M_UNKNOWN`.
    pub async fn load(pool: &PgPool, users: &[String], viewer: &str) -> Result<Self, MatrixError> {
        if users.is_empty() {
            return Ok(Self::default());
        }
        store::signatures_on(pool, users, viewer).await.map(Self)
    }

    /// Adds the signatures over `key_id` of `user` to `key`'s `signatures`.
    pub fn merge_into(&self, user: &str, key_id: &str, key: &mut Value) {
        let Some(object) = key.as_object_mut() else {
            return;
        };
        let found = self
            .0
            .iter()
            .filter(|row| row.target_user == user && row.target_key_id == key_id);
        for row in found {
            let signatures = object
                .entry("signatures")
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(signatures) = signatures.as_object_mut() else {
                continue;
            };
            let by_signer = signatures
                .entry(row.signer_user.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(by_signer) = by_signer.as_object_mut() {
                let _previous = by_signer.insert(
                    row.signer_key_id.clone(),
                    Value::String(row.signature.clone()),
                );
            }
        }
    }

    /// Adds the stored signatures to each of `user`'s device keys.
    pub fn merge_devices(&self, user: &str, devices: &mut BTreeMap<OwnedDeviceId, Value>) {
        for (device, keys) in devices {
            self.merge_into(user, device.as_str(), keys);
        }
    }
}

/// The cross-signing keys of the local users `users` for `viewer`'s `/keys/query`.
///
/// `signatures` is merged into each key. A user-signing key appears only
/// when `viewer` is its owner; users without keys are absent.
///
/// # Errors
///
/// A database failure arrives as a 500 `M_UNKNOWN`.
pub async fn cross_signing_keys(
    pool: &PgPool,
    users: &[String],
    viewer: &str,
    signatures: &SignatureIndex,
) -> Result<CrossSigningKeys, MatrixError> {
    let mut answer = CrossSigningKeys::default();
    if users.is_empty() {
        return Ok(answer);
    }
    for (user, kind, mut key) in store::keys_of(pool, users).await? {
        if kind == KeyType::UserSigning && user != viewer {
            continue;
        }
        let Ok(owner) = OwnedUserId::try_from(user.as_str()) else {
            continue;
        };
        if let Some(id) = bare_id(&key).map(str::to_owned) {
            signatures.merge_into(&user, &id, &mut key);
        }
        let _previous = answer.of_kind(kind).insert(owner, key);
    }
    Ok(answer)
}
