//! Canonical JSON, hashing, redaction and signing of Matrix events.
//!
//! Thin wrappers over `ruma::canonical_json` and `ruma::signatures`, so the
//! rest of the Matrix code has one place that hashes, signs and checks JSON.
//! Events (PDUs) are [`CanonicalJsonObject`]s: integers are limited to
//! ±(2^53−1) and floats do not exist. The room version decides the redaction
//! algorithm; callers pass a [`RoomVersionId`] and get the rules from ruma.

use std::{error::Error, fmt};

use ruma::{
    CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, canonical_json as ruma_json,
    room_version_rules::RoomVersionRules,
    signatures::{self as ruma_sig, Ed25519KeyPair, PublicKeyMap, Verified},
};
use serde::Serialize;

/// Why hashing, signing or canonicalising JSON failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigningError {
    /// The value is not valid canonical JSON (a float, an integer outside
    /// ±(2^53−1), a non-string key); the detail is ruma's.
    Canonical(String),
    /// The value had to be a JSON object and was not.
    NotAnObject,
    /// ruma has no rules for this room version.
    UnsupportedRoomVersion(String),
    /// Redacting, hashing or signing failed; the detail is ruma's.
    Sign(String),
    /// A signature did not verify, or a key or signature was missing.
    Verification(String),
}

impl fmt::Display for SigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canonical(detail) => write!(f, "not canonical JSON: {detail}"),
            Self::NotAnObject => f.write_str("expected a JSON object"),
            Self::UnsupportedRoomVersion(version) => {
                write!(f, "unsupported room version: {version}")
            }
            Self::Sign(detail) => write!(f, "cannot hash or sign: {detail}"),
            Self::Verification(detail) => write!(f, "verification failed: {detail}"),
        }
    }
}

impl Error for SigningError {}

/// What checking a received event's hash and signatures found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The signatures are good and the content hash matches.
    Verified,
    /// The signatures are good but the content hash differs: keep the event
    /// in its redacted form.
    Redact,
    /// A signature is bad or missing: reject the event.
    Fail,
}

/// The rules ruma has for `room_version`.
fn rules_for(room_version: &RoomVersionId) -> Result<RoomVersionRules, SigningError> {
    room_version
        .rules()
        .ok_or_else(|| SigningError::UnsupportedRoomVersion(room_version.as_str().to_owned()))
}

/// Parses `value` into a canonical JSON value.
///
/// Refuses floats and integers outside ±(2^53−1).
fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<CanonicalJsonValue, SigningError> {
    ruma_json::to_canonical_value(value).map_err(|err| SigningError::Canonical(err.to_string()))
}

/// The canonical JSON text of `value`: sorted keys, no whitespace, UTF-8.
///
/// # Errors
///
/// [`SigningError::Canonical`] on a float or an integer outside ±(2^53−1).
pub fn canonical_json<T: Serialize + ?Sized>(value: &T) -> Result<String, SigningError> {
    let canonical = to_value(value)?;
    serde_json::to_string(&canonical).map_err(|err| SigningError::Canonical(err.to_string()))
}

/// Converts `value`, which must be a JSON object, to a canonical object.
///
/// # Errors
///
/// [`SigningError::Canonical`] on a float or an integer outside ±(2^53−1);
/// [`SigningError::NotAnObject`] if `value` is not an object.
pub fn to_canonical_object<T: Serialize + ?Sized>(
    value: &T,
) -> Result<CanonicalJsonObject, SigningError> {
    if let CanonicalJsonValue::Object(object) = to_value(value)? {
        Ok(object)
    } else {
        Err(SigningError::NotAnObject)
    }
}

/// The unpadded base64 SHA-256 of `pdu` without `unsigned`, `signatures` and `hashes`.
///
/// # Errors
///
/// [`SigningError::Sign`] if the event is too large to hash.
pub fn content_hash(pdu: &CanonicalJsonObject) -> Result<String, SigningError> {
    ruma_sig::content_hash(pdu)
        .map(|hash| hash.encode())
        .map_err(|err| SigningError::Sign(err.to_string()))
}

/// `pdu` redacted by the algorithm of `room_version`.
///
/// # Errors
///
/// [`SigningError::UnsupportedRoomVersion`] without rules for the version;
/// [`SigningError::Sign`] if redaction fails.
pub fn redact(
    pdu: &CanonicalJsonObject,
    room_version: &RoomVersionId,
) -> Result<CanonicalJsonObject, SigningError> {
    let rules = rules_for(room_version)?;
    ruma_json::redact(pdu.clone(), &rules.redaction, None)
        .map_err(|err| SigningError::Sign(err.to_string()))
}

/// The reference hash of `pdu`, computed over its redacted form.
///
/// The text is unpadded base64; its alphabet depends on the room version.
///
/// # Errors
///
/// [`SigningError::UnsupportedRoomVersion`] without rules for the version;
/// [`SigningError::Sign`] if the event is too large or cannot be redacted.
pub fn reference_hash(
    pdu: &CanonicalJsonObject,
    room_version: &RoomVersionId,
) -> Result<String, SigningError> {
    let rules = rules_for(room_version)?;
    ruma_sig::reference_hash(pdu, &rules).map_err(|err| SigningError::Sign(err.to_string()))
}

/// Adds the content hash to `pdu`, then signs it as `server_name` with `key`.
///
/// # Errors
///
/// [`SigningError::UnsupportedRoomVersion`] without rules for the version;
/// [`SigningError::Sign`] if hashing or signing fails.
pub fn hash_and_sign_event(
    server_name: &str,
    key: &Ed25519KeyPair,
    pdu: &mut CanonicalJsonObject,
    room_version: &RoomVersionId,
) -> Result<(), SigningError> {
    let rules = rules_for(room_version)?;
    ruma_sig::hash_and_sign_event(server_name, key, pdu, &rules.redaction)
        .map_err(|err| SigningError::Sign(err.to_string()))
}

/// Signs `object` as `server_name` with `key`, adding it to `signatures`.
///
/// # Errors
///
/// [`SigningError::Sign`] if `object` cannot be canonicalised.
pub fn sign_json(
    server_name: &str,
    key: &Ed25519KeyPair,
    object: &mut CanonicalJsonObject,
) -> Result<(), SigningError> {
    ruma_sig::sign_json(server_name, key, object).map_err(|err| SigningError::Sign(err.to_string()))
}

/// Checks the signatures and the content hash of a received event.
///
/// A room version ruma has no rules for is [`Outcome::Fail`].
#[must_use]
pub fn verify_event(
    pdu: &CanonicalJsonObject,
    room_version: &RoomVersionId,
    public_keys: &PublicKeyMap,
) -> Outcome {
    let Ok(rules) = rules_for(room_version) else {
        return Outcome::Fail;
    };
    match ruma_sig::verify_event(public_keys, pdu, &rules) {
        Ok(Verified::All) => Outcome::Verified,
        Ok(Verified::Signatures) => Outcome::Redact,
        Err(_) => Outcome::Fail,
    }
}

/// Checks the signatures of any signed JSON object (not an event).
///
/// # Errors
///
/// [`SigningError::Verification`] if a signature or key is missing or a
/// signature is bad.
pub fn verify_json(
    object: &CanonicalJsonObject,
    public_keys: &PublicKeyMap,
) -> Result<(), SigningError> {
    ruma_sig::verify_json(public_keys, object)
        .map_err(|err| SigningError::Verification(err.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use base64::{
        Engine as _,
        alphabet::STANDARD,
        engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    };
    use ruma::{serde::Base64, signatures::PublicKeySet};
    use serde_json::{Value, json};

    use super::*;

    /// The appendix's signing key seed (its last base64 digit has stray low bits).
    const SEED: &str = "YJDBA9Xnr2sVqXD9Vj7XVUnmFZcZrlw8Md7kMW+3XA1";
    /// The `PKCS#8` v1 header of an Ed25519 key; the 32 byte seed follows.
    const PKCS8_PREFIX: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    /// Unpadded standard base64 that accepts the seed's stray trailing bits.
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone),
    );

    /// The appendix's test key, `ed25519:1`.
    fn key() -> Ed25519KeyPair {
        let seed = LENIENT.decode(SEED).expect("the seed is base64");
        let mut der = Vec::from(PKCS8_PREFIX);
        der.extend_from_slice(&seed);
        Ed25519KeyPair::from_der(&der, "1".to_owned()).expect("the seed makes a key")
    }

    /// The public keys of `domain` for `pair`.
    fn keys_of(pair: &Ed25519KeyPair) -> PublicKeyMap {
        PublicKeyMap::from([(
            "domain".to_owned(),
            PublicKeySet::from([(
                "ed25519:1".to_owned(),
                Base64::new(pair.public_key().to_vec()),
            )]),
        )])
    }

    /// `value` as a canonical object.
    fn object(value: &Value) -> CanonicalJsonObject {
        to_canonical_object(value).expect("an object")
    }

    /// The canonical text of a canonical object.
    fn text(object: &CanonicalJsonObject) -> String {
        canonical_json(object).expect("canonical")
    }

    /// The room version the appendix vectors were made for.
    fn v6() -> RoomVersionId {
        RoomVersionId::V6
    }

    /// The appendix's minimally-sized event.
    fn minimal_event() -> Value {
        json!({
            "room_id": "!x:domain",
            "sender": "@a:domain",
            "origin": "domain",
            "origin_server_ts": 1_000_000,
            "signatures": {},
            "hashes": {},
            "type": "X",
            "content": {},
            "prev_events": [],
            "auth_events": [],
            "depth": 3,
            "unsigned": { "age_ts": 1_000_000 },
        })
    }

    /// The appendix's event with redactable content.
    fn redactable_event() -> Value {
        json!({
            "content": { "body": "Here is the message content" },
            "event_id": "$0:domain",
            "origin": "domain",
            "origin_server_ts": 1_000_000,
            "type": "m.room.message",
            "room_id": "!r:domain",
            "sender": "@u:domain",
            "signatures": {},
            "unsigned": { "age_ts": 1_000_000 },
        })
    }

    /// The signed form of `event`, as `hash_and_sign_event` leaves it.
    fn signed(event: &Value) -> CanonicalJsonObject {
        let mut pdu = object(event);
        hash_and_sign_event("domain", &key(), &mut pdu, &v6()).expect("signs");
        pdu
    }

    /// Keys sort, whitespace goes, and nesting is canonicalised too.
    #[test]
    fn canonical_json_sorts_keys() {
        let rendered =
            canonical_json(&json!({"b": 2, "a": {"d": [3, {"z": 1, "y": null}], "c": true}}))
                .expect("canonical");
        assert_eq!(
            rendered, r#"{"a":{"c":true,"d":[3,{"y":null,"z":1}]},"b":2}"#,
            "keys are sorted at every depth"
        );
    }

    /// Keys sort by code point, so uppercase precedes lowercase.
    #[test]
    fn canonical_json_orders_keys_bytewise() {
        let rendered = canonical_json(&json!({"a": 1, "B": 2, "_": 3})).expect("canonical");
        assert_eq!(
            rendered, r#"{"B":2,"_":3,"a":1}"#,
            "byte order, not locale order"
        );
    }

    /// Non-ASCII text stays UTF-8; only quotes, backslashes and controls escape.
    #[test]
    fn canonical_json_keeps_unicode_and_escapes_controls() {
        let rendered =
            canonical_json(&json!({"a": "日本語 é", "b": "q\"\\\n\u{1}"})).expect("canonical");
        assert_eq!(
            rendered, "{\"a\":\"日本語 é\",\"b\":\"q\\\"\\\\\\n\\u0001\"}",
            "unicode is not \\u-escaped"
        );
    }

    /// The safe integer range is closed at both ends.
    #[test]
    fn canonical_json_accepts_the_integer_bounds() {
        let max = 9_007_199_254_740_991_i64;
        assert_eq!(
            canonical_json(&json!([max, -max, 0])).expect("in range"),
            "[9007199254740991,-9007199254740991,0]",
            "±(2^53−1) are allowed"
        );
    }

    /// One past either bound is refused, including a `u64` beyond `i64`.
    #[test]
    fn canonical_json_refuses_integers_out_of_range() {
        let over = 9_007_199_254_740_992_i64;
        for value in [json!(over), json!(-over), json!(u64::MAX)] {
            assert!(
                matches!(canonical_json(&value), Err(SigningError::Canonical(_))),
                "{value} is outside ±(2^53−1)"
            );
        }
    }

    /// Floats are refused, even whole ones, nested anywhere.
    #[test]
    fn canonical_json_refuses_floats() {
        for value in [json!(1.5), json!(1.0), json!({"a": [{"b": 0.1}]})] {
            assert!(
                matches!(canonical_json(&value), Err(SigningError::Canonical(_))),
                "{value} holds a float"
            );
        }
    }

    /// A non-object is not an object.
    #[test]
    fn to_canonical_object_refuses_non_objects() {
        assert!(
            matches!(
                to_canonical_object(&json!([1])),
                Err(SigningError::NotAnObject)
            ),
            "an array is not an object"
        );
        assert!(
            matches!(
                to_canonical_object(&json!({"a": 1.5})),
                Err(SigningError::Canonical(_))
            ),
            "a float inside fails first"
        );
    }

    /// Appendix: signing `{}`.
    #[test]
    fn sign_json_matches_the_empty_object_vector() {
        let mut empty = object(&json!({}));
        sign_json("domain", &key(), &mut empty).expect("signs");
        let expected = json!({"signatures": {"domain": {"ed25519:1":
            "K8280/U9SSy9IVtjBuVeLr+HpOB4BQFWbg+UZaADMtTdGYI7Geitb76LTrr5QV/7Xg4ahLwYGYZzuHGZKM5ZAQ"
        }}});
        assert_eq!(
            text(&empty),
            text(&object(&expected)),
            "the published signature"
        );
    }

    /// Appendix: signing a simple object.
    #[test]
    fn sign_json_matches_the_simple_object_vector() {
        let mut simple = object(&json!({"one": 1, "two": "Two"}));
        sign_json("domain", &key(), &mut simple).expect("signs");
        let expected = json!({
            "one": 1,
            "signatures": {"domain": {"ed25519:1":
                "KqmLSbO39/Bzb0QIYE82zqLwsA+PDzYIpIRA2sRQ4sL53+sN6/fpNSoqE7BP7vBZhG6kYdD13EIMJpvhJI+6Bw"
            }},
            "two": "Two",
        });
        assert_eq!(
            text(&simple),
            text(&object(&expected)),
            "the published signature"
        );
    }

    /// `verify_json` accepts a signed object and refuses a changed or unsigned one.
    #[test]
    fn verify_json_checks_the_signature() {
        let pair = key();
        let mut simple = object(&json!({"one": 1, "two": "Two"}));
        sign_json("domain", &pair, &mut simple).expect("signs");
        assert!(
            verify_json(&simple, &keys_of(&pair)).is_ok(),
            "an untouched object verifies"
        );

        let mut changed = simple.clone();
        let _old = changed.insert("one".to_owned(), CanonicalJsonValue::String("2".to_owned()));
        assert!(
            matches!(
                verify_json(&changed, &keys_of(&pair)),
                Err(SigningError::Verification(_))
            ),
            "a changed body fails"
        );
        assert!(
            matches!(
                verify_json(&object(&json!({"one": 1})), &keys_of(&pair)),
                Err(SigningError::Verification(_))
            ),
            "an unsigned object fails"
        );
    }

    /// Appendix: the minimally-sized event.
    #[test]
    fn hash_and_sign_matches_the_minimal_event_vector() {
        let pdu = signed(&minimal_event());
        let expected = json!({
            "auth_events": [],
            "content": {},
            "depth": 3,
            "hashes": {"sha256": "5jM4wQpv6lnBo7CLIghJuHdW+s2CMBJPUOGOC89ncos"},
            "origin": "domain",
            "origin_server_ts": 1_000_000,
            "prev_events": [],
            "room_id": "!x:domain",
            "sender": "@a:domain",
            "signatures": {"domain": {"ed25519:1":
                "KxwGjPSDEtvnFgU00fwFz+l6d2pJM6XBIaMEn81SXPTRl16AqLAYqfIReFGZlHi5KLjAWbOoMszkwsQma+lYAg"
            }},
            "type": "X",
            "unsigned": {"age_ts": 1_000_000},
        });
        assert_eq!(text(&pdu), text(&object(&expected)), "the published event");
    }

    /// Appendix: the event with redactable content.
    #[test]
    fn hash_and_sign_matches_the_redactable_event_vector() {
        let pdu = signed(&redactable_event());
        let expected = json!({
            "content": {"body": "Here is the message content"},
            "event_id": "$0:domain",
            "hashes": {"sha256": "onLKD1bGljeBWQhWZ1kaP9SorVmRQNdN5aM2JYU2n/g"},
            "origin": "domain",
            "origin_server_ts": 1_000_000,
            "type": "m.room.message",
            "room_id": "!r:domain",
            "sender": "@u:domain",
            "signatures": {"domain": {"ed25519:1":
                "Wm+VzmOUOz08Ds+0NTWb1d4CZrVsJSikkeRxh6aCcUwu6pNC78FunoD7KNWzqFn241eYHYMGCA5McEiVPdhzBA"
            }},
            "unsigned": {"age_ts": 1_000_000},
        });
        assert_eq!(text(&pdu), text(&object(&expected)), "the published event");
    }

    /// The content hash ignores `unsigned`, `signatures` and `hashes`.
    #[test]
    fn content_hash_ignores_unsigned_signatures_and_hashes() {
        let plain = content_hash(&object(&minimal_event())).expect("hashes");
        assert_eq!(
            plain, "5jM4wQpv6lnBo7CLIghJuHdW+s2CMBJPUOGOC89ncos",
            "the vector"
        );
        assert_eq!(
            content_hash(&signed(&minimal_event())).expect("hashes"),
            plain,
            "signing does not move the hash"
        );
        let mut other = minimal_event();
        other["unsigned"] = json!({"age_ts": 5});
        assert_eq!(
            content_hash(&object(&other)).expect("hashes"),
            plain,
            "`unsigned` is outside the hash"
        );
        other["depth"] = json!(4);
        assert_ne!(
            content_hash(&object(&other)).expect("hashes"),
            plain,
            "`depth` is inside the hash"
        );
    }

    /// Redaction strips the content and `unsigned` and keeps the rest.
    #[test]
    fn redact_strips_content_and_unsigned() {
        let redacted = redact(&object(&redactable_event()), &v6()).expect("redacts");
        assert!(
            redacted
                .get("content")
                .and_then(CanonicalJsonValue::as_object)
                .is_some_and(BTreeMap::is_empty),
            "the message body is gone"
        );
        assert!(!redacted.contains_key("unsigned"), "`unsigned` is dropped");
        assert!(redacted.contains_key("origin"), "`origin` survives in v6");
        assert!(redacted.contains_key("sender"), "`sender` survives");
    }

    /// The reference hash covers the redacted form only.
    #[test]
    fn reference_hash_is_over_the_redacted_form() {
        let base = reference_hash(&object(&redactable_event()), &v6()).expect("hashes");
        assert_eq!(base.len(), 43, "an unpadded SHA-256");
        let mut reworded = redactable_event();
        reworded["content"]["body"] = json!("something else");
        assert_eq!(
            reference_hash(&object(&reworded), &v6()).expect("hashes"),
            base,
            "redactable content is outside the reference hash"
        );
        let mut moved = redactable_event();
        moved["sender"] = json!("@v:domain");
        assert_ne!(
            reference_hash(&object(&moved), &v6()).expect("hashes"),
            base,
            "`sender` is inside it"
        );
    }

    /// A room version ruma has no rules for is refused everywhere.
    #[test]
    fn unsupported_room_versions_are_refused() {
        let custom: RoomVersionId = serde_json::from_value(json!("custom.version")).expect("an id");
        let pdu = object(&minimal_event());
        assert!(
            matches!(
                redact(&pdu, &custom),
                Err(SigningError::UnsupportedRoomVersion(version)) if version == "custom.version"
            ),
            "redact"
        );
        assert!(reference_hash(&pdu, &custom).is_err(), "reference_hash");
        let mut mutable = pdu.clone();
        assert!(
            hash_and_sign_event("domain", &key(), &mut mutable, &custom).is_err(),
            "hash_and_sign_event"
        );
        assert_eq!(
            verify_event(&pdu, &custom, &keys_of(&key())),
            Outcome::Fail,
            "verify_event"
        );
    }

    /// An untouched signed event is `Verified`.
    #[test]
    fn verify_event_accepts_a_good_event() {
        let pair = key();
        for event in [minimal_event(), redactable_event()] {
            assert_eq!(
                verify_event(&signed(&event), &v6(), &keys_of(&pair)),
                Outcome::Verified,
                "good signature, matching hash"
            );
        }
    }

    /// Changing redactable content keeps the signature good and the hash wrong.
    #[test]
    fn verify_event_redacts_on_a_wrong_content_hash() {
        let pair = key();
        let mut pdu = signed(&redactable_event());
        let tampered = to_canonical_object(&json!({"body": "edited"})).expect("an object");
        let _old = pdu.insert("content".to_owned(), CanonicalJsonValue::Object(tampered));
        assert_eq!(
            verify_event(&pdu, &v6(), &keys_of(&pair)),
            Outcome::Redact,
            "the redacted form still verifies"
        );
    }

    /// A changed protected field, a wrong key and no signature are all `Fail`.
    #[test]
    fn verify_event_fails_on_a_bad_signature() {
        let pair = key();
        let mut pdu = signed(&minimal_event());
        let _old = pdu.insert(
            "depth".to_owned(),
            CanonicalJsonValue::Integer(4_i32.into()),
        );
        assert_eq!(
            verify_event(&pdu, &v6(), &keys_of(&pair)),
            Outcome::Fail,
            "a protected field changed"
        );

        let good = signed(&minimal_event());
        let other = Ed25519KeyPair::from_der(&Ed25519KeyPair::generate(), "1".to_owned())
            .expect("a generated key");
        assert_eq!(
            verify_event(&good, &v6(), &keys_of(&other)),
            Outcome::Fail,
            "another server key"
        );
        assert_eq!(
            verify_event(&good, &v6(), &PublicKeyMap::new()),
            Outcome::Fail,
            "no known keys"
        );
        assert_eq!(
            verify_event(&object(&minimal_event()), &v6(), &keys_of(&pair)),
            Outcome::Fail,
            "no signature"
        );
    }

    /// The error texts name what failed.
    #[test]
    fn errors_display_their_cause() {
        assert_eq!(
            SigningError::NotAnObject.to_string(),
            "expected a JSON object",
            "not an object"
        );
        assert_eq!(
            SigningError::Canonical("float".to_owned()).to_string(),
            "not canonical JSON: float",
            "canonical"
        );
        assert_eq!(
            SigningError::UnsupportedRoomVersion("x".to_owned()).to_string(),
            "unsupported room version: x",
            "version"
        );
        assert_eq!(
            SigningError::Sign("big".to_owned()).to_string(),
            "cannot hash or sign: big",
            "sign"
        );
        assert_eq!(
            SigningError::Verification("bad".to_owned()).to_string(),
            "verification failed: bad",
            "verify"
        );
    }
}
