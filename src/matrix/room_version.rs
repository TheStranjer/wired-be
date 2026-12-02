//! The room versions this server runs (3 to 12) and the IDs they imply.
//!
//! A room's version fixes its auth rules, its redaction algorithm and the
//! shape of its event and room IDs. [`SupportedRoomVersion`] is the closed set
//! of versions the server creates and accepts; every other version (1 and 2
//! among them) is refused with `M_UNSUPPORTED_ROOM_VERSION`. Version 11 is the
//! default for new rooms.
//!
//! Versions 3 to 9 share the event structure of version 10: the event ID is the
//! reference hash of the event, the create event carries `creator` and is
//! listed in `auth_events`, and `redacts` is a top-level field. They differ in
//! the alphabet of the event ID (version 3 uses standard unpadded base64, so
//! an ID may hold `+` and `/`; later versions use URL-safe base64) and in that
//! power levels may be numeric strings (before version 10). Ruma's rules for
//! each version drive auth, redaction and signatures.

use rand::{Rng as _, distributions::Alphanumeric, rngs::OsRng};
use ruma::{
    CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, room_version_rules::RoomVersionRules,
};
use serde_json::{Value, json};

use super::{
    error::MatrixError,
    signing::{self, SigningError},
};

/// The number of random alphanumerics in a v10/v11 room ID's localpart.
const ROOM_ID_LOCALPART_LEN: usize = 18;

/// A room version this server supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SupportedRoomVersion {
    /// Room version 3.
    V3,
    /// Room version 4.
    V4,
    /// Room version 5.
    V5,
    /// Room version 6.
    V6,
    /// Room version 7.
    V7,
    /// Room version 8.
    V8,
    /// Room version 9.
    V9,
    /// Room version 10.
    V10,
    /// Room version 11.
    V11,
    /// Room version 12.
    V12,
}

impl SupportedRoomVersion {
    /// The version of a new room when the client names none.
    pub const DEFAULT: Self = Self::V11;

    /// Every supported version, oldest first.
    pub const ALL: [Self; 10] = [
        Self::V3,
        Self::V4,
        Self::V5,
        Self::V6,
        Self::V7,
        Self::V8,
        Self::V9,
        Self::V10,
        Self::V11,
        Self::V12,
    ];

    /// The supported version named `version`.
    ///
    /// # Errors
    ///
    /// `M_UNSUPPORTED_ROOM_VERSION` for any other string.
    pub fn parse(version: &str) -> Result<Self, MatrixError> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == version)
            .ok_or_else(|| {
                MatrixError::unsupported_room_version(&format!(
                    "Room version {version} is not supported"
                ))
            })
    }

    /// The version's identifier, as it appears in `m.room.create`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "3",
            Self::V4 => "4",
            Self::V5 => "5",
            Self::V6 => "6",
            Self::V7 => "7",
            Self::V8 => "8",
            Self::V9 => "9",
            Self::V10 => "10",
            Self::V11 => "11",
            Self::V12 => "12",
        }
    }

    /// The version as ruma's room version identifier.
    #[must_use]
    pub const fn room_version_id(self) -> RoomVersionId {
        match self {
            Self::V3 => RoomVersionId::V3,
            Self::V4 => RoomVersionId::V4,
            Self::V5 => RoomVersionId::V5,
            Self::V6 => RoomVersionId::V6,
            Self::V7 => RoomVersionId::V7,
            Self::V8 => RoomVersionId::V8,
            Self::V9 => RoomVersionId::V9,
            Self::V10 => RoomVersionId::V10,
            Self::V11 => RoomVersionId::V11,
            Self::V12 => RoomVersionId::V12,
        }
    }

    /// The auth, redaction, event-format and state-resolution rules of the version.
    ///
    /// # Errors
    ///
    /// `M_UNSUPPORTED_ROOM_VERSION` if ruma has no rules for the version.
    pub fn rules(self) -> Result<RoomVersionRules, MatrixError> {
        self.room_version_id().rules().ok_or_else(|| {
            MatrixError::unsupported_room_version(&format!(
                "No rules for room version {}",
                self.as_str()
            ))
        })
    }

    /// Whether the room ID is the hash of the `m.room.create` event (v12).
    ///
    /// In such a room the create event carries no `room_id`, and its
    /// `additional_creators` are creators beside its sender.
    #[must_use]
    pub const fn creates_room_id_from_hash(self) -> bool {
        match self {
            Self::V3
            | Self::V4
            | Self::V5
            | Self::V6
            | Self::V7
            | Self::V8
            | Self::V9
            | Self::V10
            | Self::V11 => false,
            Self::V12 => true,
        }
    }

    /// Whether the create event names its creator in `content.creator` (v3 to v10).
    ///
    /// Version 11 dropped the field: the creator is the sender.
    #[must_use]
    pub const fn has_creator_field(self) -> bool {
        match self {
            Self::V3
            | Self::V4
            | Self::V5
            | Self::V6
            | Self::V7
            | Self::V8
            | Self::V9
            | Self::V10 => true,
            Self::V11 | Self::V12 => false,
        }
    }

    /// Whether `redacts` of a redaction event is a top-level field (v3 to v10).
    ///
    /// From version 11 on it is in the content.
    #[must_use]
    pub const fn redacts_at_top_level(self) -> bool {
        self.has_creator_field()
    }

    /// Whether power levels must be integers (v10 on).
    ///
    /// Earlier versions also accept integers written as strings, such as `"50"`.
    #[must_use]
    pub const fn requires_integer_power_levels(self) -> bool {
        match self {
            Self::V3 | Self::V4 | Self::V5 | Self::V6 | Self::V7 | Self::V8 | Self::V9 => false,
            Self::V10 | Self::V11 | Self::V12 => true,
        }
    }

    /// The room creators named by an `m.room.create` event.
    ///
    /// Versions 3 to 10: `content.creator`, or the sender when it is absent.
    /// Later: the sender, plus the `additional_creators` of its content when
    /// the version has them (v12). Only v12 creators have an infinite power level.
    #[must_use]
    pub fn creators(self, create: &CanonicalJsonObject) -> Vec<String> {
        let from_content = content_creator(create).filter(|_| self.has_creator_field());
        let from_sender = match create.get("sender") {
            Some(CanonicalJsonValue::String(sender)) => Some(sender.as_str()),
            _ => None,
        };
        let mut creators: Vec<String> = from_content
            .or(from_sender)
            .map(str::to_owned)
            .into_iter()
            .collect();
        let extras = if self.creates_room_id_from_hash() {
            additional_creators(create)
        } else {
            Vec::new()
        };
        for extra in extras {
            if !creators.iter().any(|creator| creator == extra) {
                creators.push(extra.to_owned());
            }
        }
        creators
    }

    /// The ID of a new room whose `m.room.create` event is `create`.
    ///
    /// v12: `!` and the reference hash of `create`, no server part. Earlier
    /// versions: `!<18 random alphanumerics>:<server_name>`, ignoring `create`.
    ///
    /// # Errors
    ///
    /// [`SigningError`] if a v12 create event cannot be hashed.
    pub fn room_id_for(
        self,
        server_name: &str,
        create: &CanonicalJsonObject,
    ) -> Result<String, SigningError> {
        if self.creates_room_id_from_hash() {
            let hash = signing::reference_hash(create, &self.room_version_id())?;
            Ok(format!("!{hash}"))
        } else {
            Ok(random_room_id(server_name))
        }
    }
}

/// The string `content.creator` of an `m.room.create` event.
fn content_creator(create: &CanonicalJsonObject) -> Option<&str> {
    let Some(CanonicalJsonValue::Object(content)) = create.get("content") else {
        return None;
    };
    match content.get("creator") {
        Some(CanonicalJsonValue::String(creator)) => Some(creator.as_str()),
        _ => None,
    }
}

/// The strings of `content.additional_creators` in an `m.room.create` event.
fn additional_creators(create: &CanonicalJsonObject) -> Vec<&str> {
    let Some(CanonicalJsonValue::Object(content)) = create.get("content") else {
        return Vec::new();
    };
    let Some(CanonicalJsonValue::Array(list)) = content.get("additional_creators") else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            if let CanonicalJsonValue::String(user) = entry {
                Some(user.as_str())
            } else {
                None
            }
        })
        .collect()
}

/// `!` and 18 random alphanumerics, then `:` and `server_name`.
#[must_use]
pub fn random_room_id(server_name: &str) -> String {
    let localpart: String = OsRng
        .sample_iter(&Alphanumeric)
        .take(ROOM_ID_LOCALPART_LEN)
        .map(char::from)
        .collect();
    format!("!{localpart}:{server_name}")
}

/// The ID of `pdu` in a room of `version`: `$` and its reference hash.
///
/// The hash is unpadded base64: standard (`+` and `/`) in version 3, URL-safe
/// (`-` and `_`) from version 4 on. Ruma picks the alphabet from the version's rules.
///
/// # Errors
///
/// [`SigningError`] if the event cannot be redacted or hashed.
pub fn event_id_for(
    pdu: &CanonicalJsonObject,
    version: SupportedRoomVersion,
) -> Result<String, SigningError> {
    let hash = signing::reference_hash(pdu, &version.room_version_id())?;
    Ok(format!("${hash}"))
}

/// The `m.room_versions` object of `GET /capabilities`.
///
/// The default is 11; 3 to 12 are all `stable`.
#[must_use]
pub fn capabilities_room_versions() -> Value {
    let available: serde_json::Map<String, Value> = SupportedRoomVersion::ALL
        .into_iter()
        .map(|version| (version.as_str().to_owned(), json!("stable")))
        .collect();
    json!({
        "default": SupportedRoomVersion::DEFAULT.as_str(),
        "available": available,
    })
}

#[cfg(test)]
mod tests {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
    };
    use sha2::{Digest as _, Sha256};

    use super::*;

    /// `value` as a canonical object.
    fn object(value: &Value) -> CanonicalJsonObject {
        signing::to_canonical_object(value).expect("an object")
    }

    /// A signed message event of a room with a domain.
    fn message() -> CanonicalJsonObject {
        object(&json!({
            "type": "m.room.message",
            "room_id": "!abcdefghijklmnopqr:example.org",
            "sender": "@alice:example.org",
            "origin_server_ts": 1_000_000,
            "content": { "msgtype": "m.text", "body": "hello" },
            "prev_events": ["$prev"],
            "auth_events": ["$auth"],
            "depth": 4,
            "hashes": { "sha256": "5jM4wQpv6lnBo7CLIghJuHdW+s2CMBJPUOGOC89ncos" },
            "signatures": { "example.org": { "ed25519:1": "c2ln" } },
            "unsigned": { "age": 7 },
        }))
    }

    /// A v12 `m.room.create` event: no `room_id`, one additional creator.
    fn v12_create() -> CanonicalJsonObject {
        object(&json!({
            "type": "m.room.create",
            "state_key": "",
            "sender": "@alice:example.org",
            "origin_server_ts": 1_000_000,
            "content": {
                "room_version": "12",
                "additional_creators": ["@bob:example.org", "@alice:example.org"],
            },
            "prev_events": [],
            "auth_events": [],
            "depth": 1,
        }))
    }

    /// The reference hash computed by the spec's steps, independently of ruma's hasher.
    fn spec_reference_hash(pdu: &CanonicalJsonObject, version: SupportedRoomVersion) -> String {
        let mut redacted =
            signing::redact(pdu, &version.room_version_id()).expect("the event redacts");
        let _signatures = redacted.remove("signatures");
        let _unsigned = redacted.remove("unsigned");
        let text = signing::canonical_json(&redacted).expect("canonical");
        let digest = Sha256::digest(text.as_bytes());
        if version == SupportedRoomVersion::V3 {
            STANDARD_NO_PAD.encode(digest)
        } else {
            URL_SAFE_NO_PAD.encode(digest)
        }
    }

    /// Whether `id` has the shape of the spec's example event ID, in `version`'s alphabet.
    fn has_spec_event_id_shape(id: &str, version: SupportedRoomVersion) -> bool {
        // The spec's example: `$Rqnc-F-dvnEYJTyHq_iKxU2bZ1CI92-kuZq3a5lr5Zg`.
        let example = "$Rqnc-F-dvnEYJTyHq_iKxU2bZ1CI92-kuZq3a5lr5Zg";
        let extra = if version == SupportedRoomVersion::V3 {
            ['+', '/']
        } else {
            ['-', '_']
        };
        id.starts_with('$')
            && id.len() == example.len()
            && id
                .chars()
                .skip(1)
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    }

    /// A message whose reference hash holds `-`/`_` in URL-safe base64, hence `+`/`/` in v3.
    fn message_with_special_hash() -> CanonicalJsonObject {
        for depth in 1_i32..500 {
            let mut candidate = message();
            let _old = candidate.insert(
                "depth".to_owned(),
                CanonicalJsonValue::Integer(depth.into()),
            );
            let id = event_id_for(&candidate, SupportedRoomVersion::V4).expect("an id");
            if id.contains('-') && id.contains('_') {
                return candidate;
            }
        }
        panic!("no message hashed to an ID with both `-` and `_`");
    }

    /// The event ID follows the spec: `$` and the unpadded reference hash, in the version's alphabet.
    #[test]
    fn event_id_is_the_unpadded_reference_hash() {
        for version in SupportedRoomVersion::ALL {
            let id = event_id_for(&message(), version).expect("an id");
            assert!(
                has_spec_event_id_shape(&id, version),
                "{id} is shaped like the spec's example"
            );
            assert_eq!(
                id,
                format!("${}", spec_reference_hash(&message(), version)),
                "v{} id is `$` + the spec's reference hash",
                version.as_str()
            );
        }
    }

    /// The same event has a standard-base64 ID in v3 and a URL-safe one in v4 to v12.
    #[test]
    fn v3_event_ids_use_the_standard_alphabet() {
        let pdu = message_with_special_hash();
        let v3 = event_id_for(&pdu, SupportedRoomVersion::V3).expect("an id");
        let v4 = event_id_for(&pdu, SupportedRoomVersion::V4).expect("an id");
        assert_ne!(v3, v4, "different alphabets");
        assert!(
            !v3.contains(['-', '_']) && (v3.contains('+') || v3.contains('/')),
            "v3 uses `+` and `/`: {v3}"
        );
        assert!(!v4.contains(['+', '/']), "v4 has neither `+` nor `/`: {v4}");
        assert_eq!(
            v3,
            v4.replace('-', "+").replace('_', "/"),
            "the same hash, written in the other alphabet"
        );
        assert_eq!(
            event_id_for(&pdu, SupportedRoomVersion::V5).expect("an id"),
            v4,
            "v5 is URL-safe too"
        );
    }

    /// Signatures and `unsigned` do not change the ID; the content does.
    #[test]
    fn event_id_ignores_signatures_and_tracks_content() {
        let base = event_id_for(&message(), SupportedRoomVersion::V11).expect("an id");
        let mut resigned = message();
        let old_signatures = resigned.insert(
            "signatures".to_owned(),
            signing::to_canonical_object(&json!({"other.org": {"ed25519:2": "eA"}}))
                .map(CanonicalJsonValue::Object)
                .expect("an object"),
        );
        assert!(old_signatures.is_some(), "the event was signed");
        let old_unsigned = resigned.remove("unsigned");
        assert!(old_unsigned.is_some(), "the event had unsigned data");
        assert_eq!(
            event_id_for(&resigned, SupportedRoomVersion::V11).expect("an id"),
            base,
            "signatures and unsigned are outside the reference hash"
        );
        let mut moved = message();
        let old_depth = moved.insert("depth".to_owned(), CanonicalJsonValue::Integer(5.into()));
        assert!(old_depth.is_some(), "the event had a depth");
        assert_ne!(
            event_id_for(&moved, SupportedRoomVersion::V11).expect("an id"),
            base,
            "depth is kept by redaction, so it changes the ID"
        );
    }

    /// v3 to v11 room IDs are `!` + 18 alphanumerics + `:` + the server name.
    #[test]
    fn legacy_room_ids_carry_a_random_localpart_and_the_server() {
        for version in SupportedRoomVersion::ALL
            .into_iter()
            .filter(|version| *version != SupportedRoomVersion::V12)
        {
            let id = version
                .room_id_for("example.org", &v12_create())
                .expect("an id");
            let (localpart, server) = id
                .strip_prefix('!')
                .and_then(|rest| rest.split_once(':'))
                .expect("`!localpart:server`");
            assert_eq!(server, "example.org", "server part");
            assert_eq!(localpart.len(), 18, "18 characters");
            assert!(
                localpart.chars().all(|c| c.is_ascii_alphanumeric()),
                "alphanumerics only: {localpart}"
            );
        }
        assert_ne!(
            random_room_id("example.org"),
            random_room_id("example.org"),
            "each ID is fresh"
        );
    }

    /// A v12 room ID is `!` and the create event's reference hash, with no server part.
    #[test]
    fn v12_room_id_is_the_create_event_hash() {
        let create = v12_create();
        let id = SupportedRoomVersion::V12
            .room_id_for("example.org", &create)
            .expect("an id");
        let event_id = event_id_for(&create, SupportedRoomVersion::V12).expect("an id");
        assert_eq!(
            id,
            format!("!{}", event_id.trim_start_matches('$')),
            "the room ID is the event ID with sigil `!`"
        );
        assert_eq!(
            id,
            format!(
                "!{}",
                spec_reference_hash(&create, SupportedRoomVersion::V12)
            ),
            "and the spec's reference hash"
        );
        assert!(!id.contains(':'), "no server part: {id}");
        assert_eq!(id.len(), 44, "`!` and 43 characters of hash");
    }

    /// Only v12 derives its room ID from the create event.
    #[test]
    fn only_v12_creates_the_room_id_from_the_hash() {
        for version in SupportedRoomVersion::ALL {
            assert_eq!(
                version.creates_room_id_from_hash(),
                version == SupportedRoomVersion::V12,
                "v{}",
                version.as_str()
            );
        }
    }

    /// Versions 3 to 10 have `content.creator`, top-level `redacts` and may hold string levels.
    #[test]
    fn version_features_split_at_10_and_11() {
        for version in SupportedRoomVersion::ALL {
            let old = version != SupportedRoomVersion::V11 && version != SupportedRoomVersion::V12;
            let text = version.as_str();
            assert_eq!(version.has_creator_field(), old, "creator field of v{text}");
            assert_eq!(version.redacts_at_top_level(), old, "redacts of v{text}");
            let integers = !matches!(
                version,
                SupportedRoomVersion::V3
                    | SupportedRoomVersion::V4
                    | SupportedRoomVersion::V5
                    | SupportedRoomVersion::V6
                    | SupportedRoomVersion::V7
                    | SupportedRoomVersion::V8
                    | SupportedRoomVersion::V9
            );
            assert_eq!(
                version.requires_integer_power_levels(),
                integers,
                "integer levels of v{text}"
            );
        }
    }

    /// Before v11 the creator is `content.creator`, or the sender when it is absent.
    #[test]
    fn creators_of_v3_to_v10_come_from_the_content() {
        let named = object(&json!({
            "sender": "@alice:example.org",
            "content": {"creator": "@carol:example.org"},
        }));
        let bare = object(&json!({"sender": "@alice:example.org", "content": {}}));
        let odd = object(&json!({
            "sender": "@alice:example.org",
            "content": {"creator": 7},
        }));
        for version in SupportedRoomVersion::ALL
            .into_iter()
            .filter(|version| version.has_creator_field())
        {
            let text = version.as_str();
            assert_eq!(version.creators(&named), ["@carol:example.org"], "v{text}");
            assert_eq!(version.creators(&bare), ["@alice:example.org"], "v{text}");
            assert_eq!(version.creators(&odd), ["@alice:example.org"], "v{text}");
        }
        assert_eq!(
            SupportedRoomVersion::V11.creators(&named),
            ["@alice:example.org"],
            "v11 ignores the field"
        );
    }

    /// v12 creators are the sender and the additional creators, without repeats.
    #[test]
    fn v12_creators_include_additional_creators() {
        assert_eq!(
            SupportedRoomVersion::V12.creators(&v12_create()),
            vec![
                "@alice:example.org".to_owned(),
                "@bob:example.org".to_owned()
            ],
            "sender first, then the others, deduplicated"
        );
    }

    /// Before v12 there are no additional creators, whatever the content says.
    #[test]
    fn earlier_versions_have_only_the_sender_as_creator() {
        for version in SupportedRoomVersion::ALL
            .into_iter()
            .filter(|version| *version != SupportedRoomVersion::V12)
        {
            assert_eq!(
                version.creators(&v12_create()),
                vec!["@alice:example.org".to_owned()],
                "v{}",
                version.as_str()
            );
        }
    }

    /// Missing or malformed creator fields yield what is usable.
    #[test]
    fn creators_tolerate_missing_and_malformed_fields() {
        let bare = object(&json!({"type": "m.room.create"}));
        assert!(
            SupportedRoomVersion::V12.creators(&bare).is_empty(),
            "no sender"
        );
        let no_list = object(&json!({"sender": "@a:x", "content": {}}));
        assert_eq!(
            SupportedRoomVersion::V12.creators(&no_list),
            ["@a:x"],
            "no list"
        );
        let odd = object(&json!({
            "sender": "@a:x",
            "content": {"additional_creators": ["@b:x", 3]},
        }));
        assert_eq!(
            SupportedRoomVersion::V12.creators(&odd),
            ["@a:x", "@b:x"],
            "skips non-strings"
        );
        let not_array =
            object(&json!({"sender": "@a:x", "content": {"additional_creators": "@b:x"}}));
        assert_eq!(
            SupportedRoomVersion::V12.creators(&not_array),
            ["@a:x"],
            "not an array"
        );
    }

    /// Versions 3 to 12 parse, round-trip and map to ruma's ids and rules.
    #[test]
    fn supported_versions_parse_and_map_to_ruma() {
        for (text, version, id) in [
            ("3", SupportedRoomVersion::V3, RoomVersionId::V3),
            ("4", SupportedRoomVersion::V4, RoomVersionId::V4),
            ("5", SupportedRoomVersion::V5, RoomVersionId::V5),
            ("6", SupportedRoomVersion::V6, RoomVersionId::V6),
            ("7", SupportedRoomVersion::V7, RoomVersionId::V7),
            ("8", SupportedRoomVersion::V8, RoomVersionId::V8),
            ("9", SupportedRoomVersion::V9, RoomVersionId::V9),
            ("10", SupportedRoomVersion::V10, RoomVersionId::V10),
            ("11", SupportedRoomVersion::V11, RoomVersionId::V11),
            ("12", SupportedRoomVersion::V12, RoomVersionId::V12),
        ] {
            assert_eq!(
                SupportedRoomVersion::parse(text).expect("parses"),
                version,
                "{text}"
            );
            assert_eq!(version.as_str(), text, "as_str");
            assert_eq!(version.room_version_id(), id, "ruma id");
            assert!(version.rules().is_ok(), "rules of {text}");
        }
        assert_eq!(
            SupportedRoomVersion::DEFAULT,
            SupportedRoomVersion::V11,
            "default"
        );
        assert_eq!(SupportedRoomVersion::ALL.len(), 10, "3 to 12");
    }

    /// The rules of each new version differ where the spec says they do.
    #[test]
    fn rules_of_v3_to_v9_follow_the_spec() {
        let rules = |version: SupportedRoomVersion| version.rules().expect("rules");
        assert!(
            !rules(SupportedRoomVersion::V4).enforce_key_validity,
            "v4 has no key validity check"
        );
        assert!(
            rules(SupportedRoomVersion::V5).enforce_key_validity,
            "v5 adds it"
        );
        assert!(
            !rules(SupportedRoomVersion::V5)
                .authorization
                .strict_canonical_json,
            "v5 tolerates loose JSON"
        );
        assert!(
            rules(SupportedRoomVersion::V6)
                .authorization
                .strict_canonical_json,
            "v6 is strict"
        );
        assert!(
            !rules(SupportedRoomVersion::V6).authorization.knocking,
            "no knocking in v6"
        );
        assert!(
            rules(SupportedRoomVersion::V7).authorization.knocking,
            "knocking in v7"
        );
        assert!(
            !rules(SupportedRoomVersion::V7)
                .authorization
                .restricted_join_rule,
            "no restricted joins in v7"
        );
        assert!(
            rules(SupportedRoomVersion::V8)
                .authorization
                .restricted_join_rule,
            "restricted joins in v8"
        );
        assert!(
            !rules(SupportedRoomVersion::V9)
                .authorization
                .knock_restricted_join_rule,
            "no knock_restricted in v9"
        );
        assert!(
            rules(SupportedRoomVersion::V10)
                .authorization
                .knock_restricted_join_rule,
            "knock_restricted in v10"
        );
        assert!(
            !rules(SupportedRoomVersion::V9)
                .authorization
                .integer_power_levels,
            "string levels in v9"
        );
        assert!(
            rules(SupportedRoomVersion::V10)
                .authorization
                .integer_power_levels,
            "integer levels in v10"
        );
    }

    /// Versions 1 and 2, and anything unknown, are refused with `M_UNSUPPORTED_ROOM_VERSION`.
    #[test]
    fn other_versions_are_refused() {
        for text in ["1", "2", "13", "", "11 ", "v11", "org.example.custom", "03"] {
            let error = SupportedRoomVersion::parse(text).expect_err(text);
            assert_eq!(error.errcode(), "M_UNSUPPORTED_ROOM_VERSION", "{text:?}");
            assert_eq!(
                error.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{text:?}"
            );
        }
    }

    /// The capabilities object lists versions 3 to 12 as stable, defaulting to 11.
    #[test]
    fn capabilities_list_the_stable_versions() {
        assert_eq!(
            capabilities_room_versions(),
            json!({
                "default": "11",
                "available": {
                    "3": "stable", "4": "stable", "5": "stable", "6": "stable",
                    "7": "stable", "8": "stable", "9": "stable", "10": "stable",
                    "11": "stable", "12": "stable",
                },
            }),
            "m.room_versions"
        );
    }
}
