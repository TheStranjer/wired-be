//! Reading and checking a `/_matrix/key/v2/server` document.
//!
//! [`parse_origin`] accepts a document only if it names the server it was
//! asked for and is signed by that server with a key it lists;
//! [`verify_signature`] checks one entity's signature, which the notary
//! path uses for the notary's own signature too.

use std::{collections::BTreeMap, fmt};

use ruma::{
    CanonicalJsonObject,
    serde::Base64,
    signatures::{PublicKeyMap, PublicKeySet},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::matrix::signing::{to_canonical_object, verify_json};

/// The length of an ed25519 public key in bytes.
const KEY_LEN: usize = 32;

/// One entry of `verify_keys`.
#[derive(Deserialize)]
struct RawKey {
    /// The unpadded standard base64 of the public key.
    key: String,
}

/// One entry of `old_verify_keys`.
#[derive(Deserialize)]
struct RawOldKey {
    /// The unpadded standard base64 of the public key.
    key: String,
    /// Milliseconds since the epoch the key stopped being used.
    expired_ts: i64,
}

/// The fields of a key document the key ring reads.
#[derive(Deserialize)]
struct RawDocument {
    /// The server the document claims to be for.
    server_name: String,
    /// Milliseconds since the epoch the current keys are valid until.
    valid_until_ts: i64,
    /// The current keys by key id.
    verify_keys: BTreeMap<String, RawKey>,
    /// The retired keys by key id.
    #[serde(default)]
    old_verify_keys: BTreeMap<String, RawOldKey>,
}

/// Why a key document was refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DocumentError(pub(super) String);

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One key of a document, as the cache stores it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DocumentKey {
    /// The full key id, `ed25519:<id>`.
    pub(super) key_id: String,
    /// The unpadded standard base64 of the public key.
    pub(super) public_key: String,
    /// The time the key is good until: the document's `valid_until_ts` for a
    /// current key, the `expired_ts` for a retired one.
    pub(super) valid_until_ts: i64,
}

/// The keys of an accepted document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct KeyDocument {
    /// Every key in it: retired ones first, then the current ones.
    pub(super) keys: Vec<DocumentKey>,
}

/// Decodes `key` as an ed25519 public key.
fn decode_key(key_id: &str, key: &str) -> Result<Base64, DocumentError> {
    let decoded = Base64::parse(key)
        .map_err(|err| DocumentError(format!("key {key_id} is not base64: {err}")))?;
    if decoded.as_bytes().len() == KEY_LEN {
        Ok(decoded)
    } else {
        Err(DocumentError(format!(
            "key {key_id} is not {KEY_LEN} bytes long"
        )))
    }
}

/// `document` as the origin `server` served it: for that server, and signed
/// by it with a key it lists in `verify_keys`.
///
/// # Errors
///
/// [`DocumentError`] when the document is malformed, names another server,
/// has an unusable key, or is not self-signed.
pub(super) fn parse_origin(server: &str, document: &Value) -> Result<KeyDocument, DocumentError> {
    let raw: RawDocument = serde_json::from_value(document.clone())
        .map_err(|err| DocumentError(format!("malformed key document: {err}")))?;
    if raw.server_name != server {
        return Err(DocumentError(format!(
            "key document is for {}, not {server}",
            raw.server_name
        )));
    }
    let mut keys: Vec<DocumentKey> = Vec::new();
    for (key_id, old) in &raw.old_verify_keys {
        keys.push(DocumentKey {
            key_id: key_id.clone(),
            public_key: decode_key(key_id, &old.key)?.encode(),
            valid_until_ts: old.expired_ts,
        });
    }
    let mut current: BTreeMap<String, Base64> = BTreeMap::new();
    for (key_id, listed) in &raw.verify_keys {
        let decoded = decode_key(key_id, &listed.key)?;
        keys.push(DocumentKey {
            key_id: key_id.clone(),
            public_key: decoded.encode(),
            valid_until_ts: raw.valid_until_ts,
        });
        drop(current.insert(key_id.clone(), decoded));
    }
    if verify_signature(document, server, &current) {
        Ok(KeyDocument { keys })
    } else {
        Err(DocumentError(format!(
            "key document is not signed by {server} with a key it lists"
        )))
    }
}

/// `document` carrying only the signatures `kept` of `entity`, as canonical JSON.
fn reduced_to(
    document: &Value,
    entity: &str,
    kept: &Map<String, Value>,
) -> Option<CanonicalJsonObject> {
    let mut reduced = document.clone();
    drop(
        reduced
            .as_object_mut()?
            .insert("signatures".to_owned(), json!({ (entity): kept })),
    );
    to_canonical_object(&reduced).ok()
}

/// Whether `document` carries a valid signature of `entity` made with one of `keys`.
///
/// Signatures of other entities, and of `entity` with a key not in `keys`,
/// are ignored.
pub(super) fn verify_signature(
    document: &Value,
    entity: &str,
    keys: &BTreeMap<String, Base64>,
) -> bool {
    let Some(signatures) = document
        .get("signatures")
        .and_then(|all| all.get(entity))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let kept: Map<String, Value> = signatures
        .iter()
        .filter(|(key_id, _)| keys.contains_key(*key_id))
        .map(|(key_id, signature)| (key_id.clone(), signature.clone()))
        .collect();
    let public: PublicKeySet = keys
        .iter()
        .filter(|(key_id, _)| kept.contains_key(*key_id))
        .map(|(key_id, key)| (key_id.clone(), key.clone()))
        .collect();
    if public.is_empty() {
        return false;
    }
    reduced_to(document, entity, &kept).is_some_and(|canonical| {
        let map = PublicKeyMap::from([(entity.to_owned(), public)]);
        verify_json(&canonical, &map).is_ok()
    })
}
