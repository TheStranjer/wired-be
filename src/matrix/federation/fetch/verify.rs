//! Checking the PDUs another server sent before anything uses them.
//!
//! Each PDU is named by its reference hash, so the event ID it really has is
//! computed and, when one was asked for, compared. Its signatures are then
//! verified with the keys of the servers that must have signed it, fetched
//! through the [`KeyRing`]; a good signature with a wrong content hash keeps
//! the event in its redacted form, a bad one refuses it. The keys of a batch
//! are fetched once per origin server, concurrently across origins.
//!
//! Spec: Server-Server API, "Validating hashes and signatures on received events".

use std::collections::BTreeMap;

use futures::future::join_all;
use ruma::{
    CanonicalJsonObject, CanonicalJsonValue,
    room_version_rules::RoomVersionRules,
    signatures::{PublicKeyMap, PublicKeySet, required_server_signatures_to_verify_event},
};
use serde_json::Value;
use tracing::warn;

use super::error::PduError;
use crate::matrix::{
    events::builder::Pdu,
    federation::keyring::KeyRing,
    room_version::{SupportedRoomVersion, event_id_for},
    signing::{self, Outcome, to_canonical_object},
};

/// The type of a room's creation event.
const CREATE: &str = "m.room.create";
/// The prefix of the key ids this server can check.
const ED25519_PREFIX: &str = "ed25519:";

/// The key ids each server must be asked for, with the latest time each is needed at.
type KeyNeeds = BTreeMap<String, BTreeMap<String, i64>>;

/// A PDU that parsed, with its computed event ID.
#[derive(Debug)]
struct Parsed {
    /// The event ID, from the reference hash.
    event_id: String,
    /// The event.
    object: CanonicalJsonObject,
    /// When the event says it was sent, the time its keys must have been valid at.
    origin_server_ts: i64,
}

/// Verifies the PDUs of a room of one version.
#[derive(Debug)]
pub(super) struct Verifier<'a> {
    /// Where the signing keys come from.
    key_ring: &'a KeyRing,
    /// The room version of the events.
    version: SupportedRoomVersion,
    /// ruma's rules for `version`.
    rules: RoomVersionRules,
}

impl<'a> Verifier<'a> {
    /// A verifier for events of `version`.
    ///
    /// # Errors
    ///
    /// [`PduError::Malformed`] when ruma has no rules for the version.
    pub(super) fn new(
        key_ring: &'a KeyRing,
        version: SupportedRoomVersion,
    ) -> Result<Self, PduError> {
        let rules = version.room_version_id().rules().ok_or_else(|| {
            PduError::Malformed(format!("no rules for room version {}", version.as_str()))
        })?;
        Ok(Self {
            key_ring,
            version,
            rules,
        })
    }

    /// The PDU in `raw`, which must be the event `expected`.
    ///
    /// # Errors
    ///
    /// [`PduError`] when it is malformed, is another event or fails its signatures.
    pub(super) async fn verify_one(&self, raw: &Value, expected: &str) -> Result<Pdu, PduError> {
        let parsed = self.parse(raw)?;
        if parsed.event_id != expected {
            return Err(PduError::EventIdMismatch {
                expected: expected.to_owned(),
                computed: parsed.event_id,
            });
        }
        let keys = self.keys_for(self.key_needs(&[&parsed])).await;
        self.check(parsed, &keys)
    }

    /// Every PDU of `raws`, in order, each verified or refused on its own.
    pub(super) async fn verify_all(&self, raws: &[Value]) -> Vec<Result<Pdu, PduError>> {
        let parsed: Vec<Result<Parsed, PduError>> =
            raws.iter().map(|raw| self.parse(raw)).collect();
        let usable: Vec<&Parsed> = parsed
            .iter()
            .filter_map(|entry| entry.as_ref().ok())
            .collect();
        let keys = self.keys_for(self.key_needs(&usable)).await;
        parsed
            .into_iter()
            .map(|entry| entry.and_then(|event| self.check(event, &keys)))
            .collect()
    }

    /// `raw` as an event object, with its computed ID.
    fn parse(&self, raw: &Value) -> Result<Parsed, PduError> {
        let object =
            to_canonical_object(raw).map_err(|err| PduError::Malformed(err.to_string()))?;
        let origin_server_ts = integer(&object, "origin_server_ts")?;
        let event_id = event_id_for(&object, self.version)
            .map_err(|err| PduError::Malformed(err.to_string()))?;
        Ok(Parsed {
            event_id,
            object,
            origin_server_ts,
        })
    }

    /// The keys `events` need: for each required signer, each key that signed.
    fn key_needs(&self, events: &[&Parsed]) -> KeyNeeds {
        let mut needs = KeyNeeds::new();
        for event in events {
            self.add_needs(&mut needs, event);
        }
        needs
    }

    /// Adds to `needs` the keys that must have signed `event`.
    fn add_needs(&self, needs: &mut KeyNeeds, event: &Parsed) {
        let Ok(servers) =
            required_server_signatures_to_verify_event(&event.object, &self.rules.signatures)
        else {
            return;
        };
        for server in servers {
            let wanted = needs.entry(server.to_string()).or_default();
            for key_id in signature_key_ids(&event.object, server.as_str()) {
                let latest = wanted.entry(key_id).or_insert(event.origin_server_ts);
                *latest = (*latest).max(event.origin_server_ts);
            }
        }
    }

    /// The keys of `needs` the ring can give; a server's keys are asked for in one go.
    async fn keys_for(&self, needs: KeyNeeds) -> PublicKeyMap {
        let lookups = needs
            .into_iter()
            .map(|(server, key_ids)| self.server_keys(server, key_ids));
        join_all(lookups).await.into_iter().collect()
    }

    /// The keys `key_ids` of `server` that the ring can give, each valid until its time.
    async fn server_keys(
        &self,
        server: String,
        key_ids: BTreeMap<String, i64>,
    ) -> (String, PublicKeySet) {
        let mut keys = PublicKeySet::new();
        for (key_id, valid_until_ts) in key_ids {
            match self.key_ring.get(&server, &key_id, valid_until_ts).await {
                Ok(key) => drop(keys.insert(key_id, key)),
                Err(err) => {
                    warn!(server, key_id, error = %err, "no signing key to verify events");
                }
            }
        }
        (server, keys)
    }

    /// `event` as a [`Pdu`] if its signatures verify, redacted if its hash does not.
    fn check(&self, event: Parsed, keys: &PublicKeyMap) -> Result<Pdu, PduError> {
        let version_id = self.version.room_version_id();
        match signing::verify_event(&event.object, &version_id, keys) {
            Outcome::Verified => self.build_pdu(event.event_id, event.object),
            Outcome::Redact => {
                let redacted = signing::redact(&event.object, &version_id)
                    .map_err(|err| PduError::Malformed(err.to_string()))?;
                self.build_pdu(event.event_id, redacted)
            }
            Outcome::Fail => Err(PduError::BadSignature {
                event_id: event.event_id,
            }),
        }
    }

    /// The [`Pdu`] of `object`, whose ID is `event_id`.
    fn build_pdu(&self, event_id: String, object: CanonicalJsonObject) -> Result<Pdu, PduError> {
        let room_id = self.room_id_of(&event_id, &object)?;
        Ok(Pdu {
            depth: integer(&object, "depth")?,
            prev_events: string_list(&object, "prev_events")?,
            auth_events: string_list(&object, "auth_events")?,
            event_id,
            room_id,
            version: self.version,
            json: object,
        })
    }

    /// The room of `object`: its `room_id`, or for a v12 create event the room it creates.
    fn room_id_of(&self, event_id: &str, object: &CanonicalJsonObject) -> Result<String, PduError> {
        if let Some(CanonicalJsonValue::String(room_id)) = object.get("room_id") {
            return Ok(room_id.clone());
        }
        let kind = object.get("type");
        let is_create = matches!(kind, Some(CanonicalJsonValue::String(text)) if text == CREATE);
        if is_create && self.version == SupportedRoomVersion::V12 {
            let hash = event_id.strip_prefix('$').unwrap_or(event_id);
            return Ok(format!("!{hash}"));
        }
        Err(PduError::Malformed("the event has no room_id".to_owned()))
    }
}

/// The ed25519 key ids `object` carries a signature of `server` for.
fn signature_key_ids(object: &CanonicalJsonObject, server: &str) -> Vec<String> {
    let Some(CanonicalJsonValue::Object(all)) = object.get("signatures") else {
        return Vec::new();
    };
    let Some(CanonicalJsonValue::Object(signed)) = all.get(server) else {
        return Vec::new();
    };
    signed
        .keys()
        .filter(|key_id| key_id.starts_with(ED25519_PREFIX))
        .cloned()
        .collect()
}

/// The integer `field` of `object`.
fn integer(object: &CanonicalJsonObject, field: &str) -> Result<i64, PduError> {
    if let Some(CanonicalJsonValue::Integer(value)) = object.get(field) {
        Ok(i64::from(*value))
    } else {
        Err(PduError::Malformed(format!("`{field}` is not an integer")))
    }
}

/// The list of strings `field` of `object`.
fn string_list(object: &CanonicalJsonObject, field: &str) -> Result<Vec<String>, PduError> {
    let Some(CanonicalJsonValue::Array(items)) = object.get(field) else {
        return Err(PduError::Malformed(format!("`{field}` is not a list")));
    };
    items
        .iter()
        .map(|item| {
            if let CanonicalJsonValue::String(text) = item {
                Ok(text.clone())
            } else {
                Err(PduError::Malformed(format!("`{field}` holds a non-string")))
            }
        })
        .collect()
}
