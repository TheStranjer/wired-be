//! Cross-signing: the public keys users sign each other's devices and keys with.
//!
//! Each user has a master key, a self-signing key (signs their own devices)
//! and a user-signing key (signs other users' master keys). The server stores
//! and serves the public keys and the signatures made with them; it never
//! holds a private key.
//!
//! * [`upload`]: `POST /keys/device_signing/upload`, behind user-interactive
//!   auth unless the keys are new or a reset is approved.
//! * [`signatures`]: `POST /keys/signatures/upload`.
//! * [`read`]: the keys and signatures `/keys/query` reports.
//! * `store`: the SQL over `matrix_cross_signing_keys`, `matrix_e2e_signatures`
//!   and `matrix_cross_signing_reset_approvals`.
//!
//! Spec: "Cross-signing" in the end-to-end encryption module. Reference:
//! Synapse `E2eKeysHandler.upload_signing_keys_for_user` and
//! `E2eKeysHandler.upload_signatures_for_device_keys`.

pub mod read;
pub mod signatures;
mod store;
pub mod upload;

use axum::http::StatusCode;
use ruma::{
    serde::Base64,
    signatures::{PublicKeyMap, PublicKeySet},
};
use serde_json::{Map, Value};

use crate::matrix::{
    error::MatrixError,
    signing::{to_canonical_object, verify_json},
};

/// The algorithm every cross-signing key and signature uses.
const ALGORITHM_PREFIX: &str = "ed25519:";

/// The length of an Ed25519 public key.
const PUBLIC_KEY_LEN: usize = 32;

/// The three kinds of cross-signing key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyType {
    /// The root of a user's trust; signs the other two.
    Master,
    /// Signs the user's own devices.
    SelfSigning,
    /// Signs other users' master keys.
    UserSigning,
}

impl KeyType {
    /// Every kind, in the order `/keys/query` lists them.
    pub const ALL: [Self; 3] = [Self::Master, Self::SelfSigning, Self::UserSigning];

    /// The name stored in the database and listed in a key's `usage`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Master => "master",
            Self::SelfSigning => "self_signing",
            Self::UserSigning => "user_signing",
        }
    }

    /// The kind called `name`, if there is one.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// The 400 `M_INVALID_SIGNATURE` answer with `error`.
fn invalid_signature(error: &str) -> MatrixError {
    MatrixError::new(StatusCode::BAD_REQUEST, "M_INVALID_SIGNATURE", error)
}

/// The one key of a cross-signing key object: its id (`ed25519:ID`) and its public key.
///
/// `None` unless `keys` holds exactly one `ed25519` key with a string value.
fn sole_key(key: &Value) -> Option<(&str, &str)> {
    let mut entries = key.get("keys")?.as_object()?.iter();
    let (id, public) = entries.next()?;
    if entries.next().is_some() || !id.starts_with(ALGORITHM_PREFIX) {
        return None;
    }
    Some((id.as_str(), public.as_str()?))
}

/// The id of a cross-signing key without its `ed25519:` prefix.
fn bare_id(key: &Value) -> Option<&str> {
    sole_key(key).and_then(|(id, _public)| id.strip_prefix(ALGORITHM_PREFIX))
}

/// Whether `public` is the unpadded base64 of an Ed25519 public key.
fn is_public_key(public: &str) -> bool {
    Base64::parse(public).is_ok_and(|bytes: Base64| bytes.as_bytes().len() == PUBLIC_KEY_LEN)
}

/// `key` without what the server or a signer, not the key, owns.
fn content_of(key: &Value) -> Value {
    let mut content = key.clone();
    if let Some(object) = content.as_object_mut() {
        let _signatures = object.remove("signatures");
        let _unsigned = object.remove("unsigned");
    }
    content
}

/// Checks that `subject` carries a good signature by `maker` made with the key `key_id`.
///
/// `public` is that key's unpadded base64. Only that one signature is
/// checked; others in `subject` are ignored.
///
/// # Errors
///
/// 400 `M_INVALID_SIGNATURE` when the signature is missing or does not verify.
fn verify_signature(
    maker: &str,
    key_id: &str,
    public: &str,
    subject: &Value,
) -> Result<(), MatrixError> {
    let signature = subject
        .get("signatures")
        .and_then(|all| all.get(maker))
        .and_then(|by_key| by_key.get(key_id))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_signature(&format!("Missing signature by {maker} {key_id}")))?;
    let public: Base64 = Base64::parse(public)
        .map_err(|_bad| invalid_signature(&format!("The key {key_id} is not valid base64")))?;
    let mut content = content_of(subject);
    if let Some(object) = content.as_object_mut() {
        let mut by_key = Map::new();
        let _key = by_key.insert(key_id.to_owned(), Value::String(signature.to_owned()));
        let mut by_maker = Map::new();
        let _maker = by_maker.insert(maker.to_owned(), Value::Object(by_key));
        let _all = object.insert("signatures".to_owned(), Value::Object(by_maker));
    }
    let object = to_canonical_object(&content).map_err(|err| {
        invalid_signature(&format!("The signed key is not canonical JSON: {err}"))
    })?;
    let keys = PublicKeyMap::from([(
        maker.to_owned(),
        PublicKeySet::from([(key_id.to_owned(), public)]),
    )]);
    verify_json(&object, &keys)
        .map_err(|_bad| invalid_signature(&format!("The signature by {key_id} does not verify")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A valid 32 byte public key, unpadded base64.
    const PUBLIC: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    /// Every kind round-trips through its name, and unknown names are none.
    #[test]
    fn key_types_round_trip_through_their_names() {
        for kind in KeyType::ALL {
            assert_eq!(KeyType::from_name(kind.name()), Some(kind));
        }
        assert_eq!(KeyType::from_name("device"), None);
    }

    /// Only a key object with exactly one `ed25519` key has a sole key.
    #[test]
    fn sole_key_needs_exactly_one_ed25519_key() {
        let one = json!({"keys": {"ed25519:abc": PUBLIC}});
        assert_eq!(sole_key(&one), Some(("ed25519:abc", PUBLIC)));
        assert_eq!(bare_id(&one), Some("abc"));
        let two = json!({"keys": {"ed25519:a": PUBLIC, "ed25519:b": PUBLIC}});
        assert_eq!(sole_key(&two), None);
        let other = json!({"keys": {"curve25519:a": PUBLIC}});
        assert_eq!(sole_key(&other), None);
        let not_text = json!({"keys": {"ed25519:a": 1}});
        assert_eq!(sole_key(&not_text), None);
        assert_eq!(sole_key(&json!({})), None);
    }

    /// A public key is 32 bytes of base64.
    #[test]
    fn public_keys_are_32_bytes_of_base64() {
        assert!(is_public_key(PUBLIC));
        assert!(!is_public_key("AAEC"), "too short");
        assert!(!is_public_key("not base64!"), "not base64");
    }

    /// A signature that is absent is refused with `M_INVALID_SIGNATURE`.
    #[test]
    fn a_missing_signature_is_invalid() {
        let key = json!({"user_id": "@a:x", "keys": {"ed25519:abc": PUBLIC}});
        let err = verify_signature("@a:x", "ed25519:abc", PUBLIC, &key).expect_err("unsigned");
        assert_eq!(err.errcode(), "M_INVALID_SIGNATURE");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }
}
