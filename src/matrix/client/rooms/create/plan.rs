//! What `POST /createRoom` sends: the request body and the events it implies.
//!
//! [`plan`] turns a [`CreateRoomBody`] into a [`Plan`]: the content of the
//! `m.room.create` event and the other events, in the order the spec lists
//! them ("Create a new room" in the client-server API). It only reads the
//! request; sending the events is the handler's job. Reference: Synapse's
//! `RoomCreationHandler._send_events_for_new_room`.

use axum::http::StatusCode;
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::matrix::{
    client::content::check_power_levels, error::MatrixError, room_version::SupportedRoomVersion,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The `m.room.power_levels` event type.
const POWER_LEVELS: &str = "m.room.power_levels";
/// The `m.room.canonical_alias` event type.
const CANONICAL_ALIAS: &str = "m.room.canonical_alias";
/// The `power_level` of an `m.room.tombstone` in room versions before 12.
const TOMBSTONE_LEVEL: u32 = 100;
/// The `power_level` of an `m.room.tombstone` in v12, which must exceed `state_default`.
const TOMBSTONE_LEVEL_V12: u32 = 150;

/// The body of `POST /createRoom`.
#[derive(Debug, Deserialize)]
pub(super) struct CreateRoomBody {
    /// `public` or `private`: whether the room is published in the room directory.
    pub(super) visibility: Option<String>,
    /// The local part of an alias to create for the room.
    pub(super) room_alias_name: Option<String>,
    /// The room's name.
    pub(super) name: Option<String>,
    /// The room's topic.
    pub(super) topic: Option<String>,
    /// The users to invite.
    #[serde(default)]
    pub(super) invite: Vec<String>,
    /// The third-party identifiers to invite.
    #[serde(default)]
    pub(super) invite_3pid: Vec<Value>,
    /// The room version.
    pub(super) room_version: Option<String>,
    /// Extra keys for the content of the create event.
    pub(super) creation_content: Option<Map<String, Value>>,
    /// State events to set in the room.
    #[serde(default)]
    pub(super) initial_state: Vec<InitialState>,
    /// `private_chat`, `trusted_private_chat` or `public_chat`.
    pub(super) preset: Option<String>,
    /// Whether the invites are for a direct chat.
    #[serde(default)]
    pub(super) is_direct: bool,
    /// What to change in the default power levels.
    pub(super) power_level_content_override: Option<Map<String, Value>>,
}

/// One entry of `initial_state`.
#[derive(Debug, Deserialize)]
pub(super) struct InitialState {
    /// The event type.
    #[serde(rename = "type")]
    pub(super) kind: String,
    /// The state key; empty when the request names none.
    #[serde(default)]
    pub(super) state_key: String,
    /// The event content.
    pub(super) content: Map<String, Value>,
}

/// One event to send after the create event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Step {
    /// The event type.
    pub(super) kind: String,
    /// The state key.
    pub(super) state_key: String,
    /// The event content.
    pub(super) content: Value,
    /// Whether the room's new alias is made just before this event is sent.
    pub(super) claims_alias: bool,
    /// Whether the event invites the user named by its state key.
    pub(super) is_invite: bool,
    /// What the event is for, beyond its type.
    pub(super) role: Role,
}

/// What a [`Step`] is for, when that changes how it is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    /// Any other event.
    Other,
    /// The creator's own join, which carries their profile.
    CreatorJoin,
}

impl Step {
    /// A state event.
    fn new(kind: &str, state_key: &str, content: Value) -> Self {
        Self {
            kind: kind.to_owned(),
            state_key: state_key.to_owned(),
            content,
            claims_alias: false,
            is_invite: false,
            role: Role::Other,
        }
    }

    /// The join of `creator`, the room's first member.
    fn creator_join(creator: &str) -> Self {
        Self {
            role: Role::CreatorJoin,
            ..Self::new(MEMBER, creator, json!({"membership": "join"}))
        }
    }

    /// The invite of `invitee` with `content`.
    fn invite(invitee: &str, content: Value) -> Self {
        Self {
            is_invite: true,
            ..Self::new(MEMBER, invitee, content)
        }
    }

    /// The canonical alias event that names `alias`, sent once the alias exists.
    fn canonical_alias(alias: &str) -> Self {
        Self {
            claims_alias: true,
            ..Self::new(CANONICAL_ALIAS, "", json!({"alias": alias}))
        }
    }
}

/// Everything the handler sends for one request.
#[derive(Debug)]
pub(super) struct Plan {
    /// The version of the new room.
    pub(super) version: SupportedRoomVersion,
    /// Whether the room goes in the room directory.
    pub(super) is_public: bool,
    /// The content for the `m.room.create` event, before the builder adds the version.
    pub(super) create_content: Value,
    /// The events after the create event, in the order they are sent.
    pub(super) steps: Vec<Step>,
    /// The full alias to make for the room, when the request named one.
    pub(super) alias: Option<String>,
}

/// The presets of `/createRoom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preset {
    /// `private_chat`: invite only.
    Private,
    /// `trusted_private_chat`: invite only, and the invitees are creators too.
    TrustedPrivate,
    /// `public_chat`: anyone may join.
    Public,
}

impl Preset {
    /// The preset named `name`.
    fn parse(name: &str) -> Result<Self, MatrixError> {
        match name {
            "private_chat" => Ok(Self::Private),
            "trusted_private_chat" => Ok(Self::TrustedPrivate),
            "public_chat" => Ok(Self::Public),
            other => Err(MatrixError::invalid_param(&format!(
                "Invalid preset: {other}"
            ))),
        }
    }

    /// The `join_rule` the preset sets.
    const fn join_rule(self) -> &'static str {
        match self {
            Self::Private | Self::TrustedPrivate => "invite",
            Self::Public => "public",
        }
    }

    /// The `guest_access` the preset sets, `None` when it sends no such event.
    ///
    /// `public_chat` means "forbidden", which is also the default without the
    /// event, so it sends none, as Synapse does.
    const fn guest_access(self) -> Option<&'static str> {
        match self {
            Self::Private | Self::TrustedPrivate => Some("can_join"),
            Self::Public => None,
        }
    }

    /// The power level needed to invite: anyone may in a private room, a moderator in a public one.
    const fn invite_level(self) -> u32 {
        match self {
            Self::Private | Self::TrustedPrivate => 0,
            Self::Public => 50,
        }
    }
}

/// The 400 for a request that is valid but not served yet.
fn unsupported(message: &str) -> MatrixError {
    MatrixError::new(StatusCode::BAD_REQUEST, "M_UNKNOWN", message)
}

/// Whether `visibility` asks for a public room.
fn is_public(visibility: Option<&str>) -> Result<bool, MatrixError> {
    match visibility {
        None | Some("private") => Ok(false),
        Some("public") => Ok(true),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Invalid visibility: {other}"
        ))),
    }
}

/// The user IDs in `ids` other than `creator`, once each, in order.
fn user_ids(ids: &[String], creator: &str, field: &str) -> Result<Vec<String>, MatrixError> {
    let mut found: Vec<String> = Vec::new();
    for id in ids {
        OwnedUserId::try_from(id.as_str())
            .map(drop)
            .map_err(|_invalid| {
                MatrixError::invalid_param(&format!("Invalid user ID in {field}: {id}"))
            })?;
        if id != creator && !found.contains(id) {
            found.push(id.clone());
        }
    }
    Ok(found)
}

/// The `additional_creators` of a v12 room: the request's, plus trusted invitees.
fn additional_creators(
    requested: Option<&Value>,
    creator: &str,
    trusted_invitees: &[String],
) -> Result<Vec<String>, MatrixError> {
    let mut named: Vec<String> = Vec::new();
    if let Some(value) = requested {
        let list = value.as_array().ok_or_else(|| {
            MatrixError::invalid_param("additional_creators must be a list of user IDs")
        })?;
        for entry in list {
            let id = entry.as_str().ok_or_else(|| {
                MatrixError::invalid_param("additional_creators must be a list of user IDs")
            })?;
            named.push(id.to_owned());
        }
    }
    named.extend(trusted_invitees.iter().cloned());
    user_ids(&named, creator, "additional_creators")
}

/// The content of the create event the request asks for.
///
/// `creation_content` less the keys the server owns, and for v12 the
/// `additional_creators`.
fn create_content(
    body: &CreateRoomBody,
    version: SupportedRoomVersion,
    creator: &str,
    trusted_invitees: &[String],
) -> Result<Value, MatrixError> {
    let mut content = body.creation_content.clone().unwrap_or_default();
    let _creator = content.remove("creator");
    let _version = content.remove("room_version");
    if version == SupportedRoomVersion::V12 {
        let creators = additional_creators(
            content.get("additional_creators"),
            creator,
            trusted_invitees,
        )?;
        let _previous = if creators.is_empty() {
            content.remove("additional_creators")
        } else {
            content.insert("additional_creators".to_owned(), json!(creators))
        };
    }
    Ok(Value::Object(content))
}

/// Merges `over` into `base`: objects are merged key by key, anything else replaces.
fn merge(base: &mut Map<String, Value>, over: &Map<String, Value>) {
    for (key, value) in over {
        let merged = match (base.get_mut(key), value) {
            (Some(Value::Object(inner)), Value::Object(changes)) => {
                merge(inner, changes);
                true
            }
            _ => false,
        };
        if !merged {
            let _previous = base.insert(key.clone(), value.clone());
        }
    }
}

/// The content of the `m.room.power_levels` event.
///
/// The spec's defaults with the preset's `invite` level, then the request's
/// override on top. v12 creators have infinite power and are not listed by the
/// defaults.
fn power_levels(
    body: &CreateRoomBody,
    version: SupportedRoomVersion,
    preset: Preset,
    creator: &str,
    invitees: &[String],
) -> Map<String, Value> {
    let mut users = Map::new();
    if !version.creates_room_id_from_hash() {
        let _creator = users.insert(creator.to_owned(), json!(100));
        if preset == Preset::TrustedPrivate {
            for invitee in invitees {
                let _invitee = users.insert(invitee.clone(), json!(100));
            }
        }
    }
    let tombstone = if version.creates_room_id_from_hash() {
        TOMBSTONE_LEVEL_V12
    } else {
        TOMBSTONE_LEVEL
    };
    let defaults = json!({
        "users": users,
        "users_default": 0,
        "events": {
            "m.room.name": 50,
            "m.room.power_levels": 100,
            "m.room.history_visibility": 100,
            "m.room.canonical_alias": 50,
            "m.room.avatar": 50,
            "m.room.tombstone": tombstone,
            "m.room.server_acl": 100,
            "m.room.encryption": 100,
        },
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "redact": 50,
        "invite": preset.invite_level(),
        "historical": 100,
    });
    let mut content = defaults.as_object().cloned().unwrap_or_default();
    if let Some(over) = &body.power_level_content_override {
        merge(&mut content, over);
    }
    content
}

/// Refuses power levels, the override included, that the new room may not start with.
///
/// `create` is the content of the room's create event, which names the other
/// creators of a v12 room.
fn check_levels(
    levels: &Map<String, Value>,
    version: SupportedRoomVersion,
    creator: &str,
    create: &Value,
) -> Result<(), MatrixError> {
    let mut creators = vec![creator.to_owned()];
    let others = create.get("additional_creators").and_then(Value::as_array);
    creators.extend(
        others
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    check_power_levels(levels, version, &creators)
}

/// The events the preset sets: join rules, history visibility and, for private presets, guest access.
fn preset_steps(preset: Preset) -> Vec<Step> {
    let mut steps = vec![
        Step::new(
            "m.room.join_rules",
            "",
            json!({"join_rule": preset.join_rule()}),
        ),
        Step::new(
            "m.room.history_visibility",
            "",
            json!({"history_visibility": "shared"}),
        ),
    ];
    if let Some(guest_access) = preset.guest_access() {
        steps.push(Step::new(
            "m.room.guest_access",
            "",
            json!({"guest_access": guest_access}),
        ));
    }
    steps
}

/// The steps of the room's name and topic, when the request has them.
fn naming_steps(body: &CreateRoomBody) -> Vec<Step> {
    let mut steps = Vec::new();
    if let Some(name) = &body.name {
        steps.push(Step::new("m.room.name", "", json!({"name": name})));
    }
    if let Some(topic) = &body.topic {
        steps.push(Step::new(
            "m.room.topic",
            "",
            json!({"topic": topic, "m.topic": {"m.text": [{"body": topic}]}}),
        ));
    }
    steps
}

/// The invite of each of `invitees`.
fn invite_steps(invitees: &[String], is_direct: bool) -> Vec<Step> {
    invitees
        .iter()
        .map(|invitee| {
            let mut content = json!({"membership": "invite"});
            if is_direct && let Some(object) = content.as_object_mut() {
                let _previous = object.insert("is_direct".to_owned(), json!(true));
            }
            Step::invite(invitee, content)
        })
        .collect()
}

/// The events to send for `body`, with `creator` as the creating user.
///
/// `alias` is the full alias to make for the room, already checked: its
/// canonical alias event follows the power levels.
///
/// # Errors
///
/// `M_UNSUPPORTED_ROOM_VERSION` for a room version this server does not run;
/// `M_INVALID_PARAM` for an unknown preset or visibility or a malformed user
/// ID, or a v12 creator in the override's `users`; `M_BAD_JSON` for malformed
/// power levels; `M_UNKNOWN` for `invite_3pid`, which is not supported yet.
pub(super) fn plan(
    body: &CreateRoomBody,
    creator: &str,
    alias: Option<&str>,
) -> Result<Plan, MatrixError> {
    let version = body.room_version.as_deref().map_or(
        Ok(SupportedRoomVersion::DEFAULT),
        SupportedRoomVersion::parse,
    )?;
    if !body.invite_3pid.is_empty() {
        return Err(unsupported("third-party invites not supported yet"));
    }
    let public = is_public(body.visibility.as_deref())?;
    let preset = match body.preset.as_deref() {
        Some(name) => Preset::parse(name)?,
        None if public => Preset::Public,
        None => Preset::Private,
    };
    let invitees = user_ids(&body.invite, creator, "invite")?;
    let trusted = if preset == Preset::TrustedPrivate {
        invitees.as_slice()
    } else {
        &[]
    };
    let creation = create_content(body, version, creator, trusted)?;
    let levels = power_levels(body, version, preset, creator, trusted);
    check_levels(&levels, version, creator, &creation)?;
    let mut steps = vec![
        Step::creator_join(creator),
        Step::new(POWER_LEVELS, "", Value::Object(levels)),
    ];
    steps.extend(alias.map(Step::canonical_alias));
    steps.extend(preset_steps(preset));
    steps.extend(
        body.initial_state
            .iter()
            .filter(|entry| entry.kind != POWER_LEVELS)
            .map(|entry| {
                Step::new(
                    &entry.kind,
                    &entry.state_key,
                    Value::Object(entry.content.clone()),
                )
            }),
    );
    steps.extend(naming_steps(body));
    steps.extend(invite_steps(&invitees, body.is_direct));
    Ok(Plan {
        version,
        is_public: public,
        create_content: creation,
        steps,
        alias: alias.map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The creator in these tests.
    const ALICE: &str = "@alice:example.test";
    /// An invitee.
    const BOB: &str = "@bob:example.test";

    /// The body `value` parses to.
    fn body(value: &Value) -> CreateRoomBody {
        serde_json::from_value(value.clone()).expect("the body parses")
    }

    /// The plan of the body `value`.
    fn planned(value: &Value) -> Plan {
        plan(&body(value), ALICE, None).expect("the request plans")
    }

    /// The event types of a plan, in order.
    fn kinds(plan: &Plan) -> Vec<&str> {
        plan.steps.iter().map(|step| step.kind.as_str()).collect()
    }

    /// The content of the plan's first step of type `kind`.
    fn content_of<'p>(plan: &'p Plan, kind: &str) -> &'p Value {
        &plan
            .steps
            .iter()
            .find(|step| step.kind == kind)
            .expect("the plan has the step")
            .content
    }

    #[test]
    fn steps_follow_the_spec_order() {
        let plan = planned(&json!({
            "name": "N",
            "topic": "T",
            "invite": [BOB],
            "initial_state": [
                {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}}
            ],
        }));

        assert_eq!(
            kinds(&plan),
            [
                "m.room.member",
                "m.room.power_levels",
                "m.room.join_rules",
                "m.room.history_visibility",
                "m.room.guest_access",
                "m.room.encryption",
                "m.room.name",
                "m.room.topic",
                "m.room.member",
            ],
            "the events come in the spec's order"
        );
    }

    #[test]
    fn presets_set_their_rules() {
        let private = planned(&json!({"preset": "private_chat"}));
        let public = planned(&json!({"preset": "public_chat"}));
        let by_visibility = planned(&json!({"visibility": "public"}));

        assert_eq!(
            content_of(&private, "m.room.join_rules")["join_rule"],
            "invite",
            "a private chat is invite only"
        );
        assert_eq!(
            content_of(&private, "m.room.guest_access")["guest_access"],
            "can_join",
            "guests may join a private chat"
        );
        assert_eq!(
            content_of(&private, "m.room.power_levels")["invite"],
            0,
            "anyone may invite to a private chat"
        );
        assert_eq!(
            content_of(&public, "m.room.join_rules")["join_rule"],
            "public",
            "a public chat is open"
        );
        assert!(
            !kinds(&public).contains(&"m.room.guest_access"),
            "a public chat sends no guest_access event, so guests stay forbidden"
        );
        assert_eq!(
            content_of(&public, "m.room.power_levels")["invite"],
            50,
            "a moderator invites to a public chat"
        );
        assert!(
            by_visibility.is_public,
            "visibility public publishes the room"
        );
        assert_eq!(
            content_of(&by_visibility, "m.room.join_rules")["join_rule"],
            "public",
            "visibility public implies public_chat"
        );
        assert!(!private.is_public, "a private room is not published");
    }

    #[test]
    fn each_preset_sends_its_own_events() {
        let private = planned(&json!({"preset": "private_chat"}));
        let trusted = planned(&json!({"preset": "trusted_private_chat"}));
        let public = planned(&json!({"preset": "public_chat"}));

        let with_guests = [
            "m.room.member",
            "m.room.power_levels",
            "m.room.join_rules",
            "m.room.history_visibility",
            "m.room.guest_access",
        ];
        assert_eq!(kinds(&private), with_guests, "private_chat sends can_join");
        assert_eq!(
            kinds(&trusted),
            with_guests,
            "trusted_private_chat sends can_join"
        );
        assert_eq!(
            content_of(&trusted, "m.room.guest_access")["guest_access"],
            "can_join",
            "guests may join a trusted private chat"
        );
        assert_eq!(
            kinds(&public),
            [
                "m.room.member",
                "m.room.power_levels",
                "m.room.join_rules",
                "m.room.history_visibility",
            ],
            "public_chat sends no guest_access"
        );
    }

    #[test]
    fn power_level_override_is_merged_deeply() {
        let plan = planned(&json!({
            "power_level_content_override": {"events": {"m.room.name": 10}, "ban": 75},
        }));

        let levels = content_of(&plan, "m.room.power_levels");
        assert_eq!(levels["events"]["m.room.name"], 10, "the override wins");
        assert_eq!(levels["events"]["m.room.avatar"], 50, "the rest stays");
        assert_eq!(levels["ban"], 75, "a top-level key is replaced");
        assert_eq!(levels["users"][ALICE], 100, "the creator is an admin");
    }

    #[test]
    fn versions_3_to_9_plan_like_version_10() {
        for text in ["3", "4", "5", "6", "7", "8", "9"] {
            let plan = planned(&json!({
                "room_version": text,
                "creation_content": {"creator": "@forged:x.test"},
            }));

            assert_eq!(plan.version.as_str(), text, "the version is kept");
            assert!(
                plan.create_content.get("creator").is_none(),
                "the builder names the creator, not the request (v{text})"
            );
            let levels = content_of(&plan, "m.room.power_levels");
            assert_eq!(levels["users"][ALICE], 100, "the creator is an admin");
            assert_eq!(levels["state_default"], 50, "the defaults (v{text})");
        }
    }

    #[test]
    fn v12_leaves_the_creator_out_of_the_power_levels() {
        let plan = planned(&json!({
            "room_version": "12",
            "creation_content": {"additional_creators": [BOB, ALICE, BOB]},
        }));

        let levels = content_of(&plan, "m.room.power_levels");
        assert_eq!(levels["users"], json!({}), "creators are implicit");
        assert_eq!(
            levels["events"]["m.room.tombstone"], 150,
            "above state_default"
        );
        assert_eq!(
            plan.create_content["additional_creators"],
            json!([BOB]),
            "additional creators are deduplicated and exclude the creator"
        );
    }

    #[test]
    fn trusted_invitees_become_creators_or_admins() {
        let v11 = planned(&json!({"preset": "trusted_private_chat", "invite": [BOB]}));
        let v12 = planned(&json!({
            "preset": "trusted_private_chat",
            "invite": [BOB],
            "room_version": "12",
        }));

        assert_eq!(
            content_of(&v11, "m.room.power_levels")["users"][BOB],
            100,
            "the invitee is an admin before v12"
        );
        assert_eq!(
            v12.create_content["additional_creators"],
            json!([BOB]),
            "the invitee is a creator in v12"
        );
    }

    #[test]
    fn invites_carry_is_direct_when_asked() {
        let direct = planned(&json!({"invite": [BOB], "is_direct": true}));
        let plain = planned(&json!({"invite": [BOB]}));

        let invite = direct.steps.last().expect("an invite");
        assert_eq!(
            invite.content,
            json!({"membership": "invite", "is_direct": true}),
            "the flag is on the invite"
        );
        assert_eq!(invite.state_key, BOB, "the invitee is the target");
        assert!(invite.is_invite, "the step is marked as an invite");
        assert!(
            direct.steps.iter().filter(|step| step.is_invite).count() == 1,
            "only the invite is marked"
        );
        assert_eq!(
            plain.steps.last().expect("an invite").content,
            json!({"membership": "invite"}),
            "no flag without the request"
        );
    }

    #[test]
    fn initial_power_levels_are_ignored() {
        let plan = planned(&json!({
            "initial_state": [{"type": "m.room.power_levels", "content": {"ban": 1}}],
        }));

        assert_eq!(
            kinds(&plan)
                .iter()
                .filter(|kind| **kind == POWER_LEVELS)
                .count(),
            1,
            "only the default power levels are sent"
        );
        assert_eq!(
            content_of(&plan, POWER_LEVELS)["ban"],
            50,
            "the default stands"
        );
    }

    #[test]
    fn creation_content_cannot_set_server_keys() {
        let plan = planned(&json!({
            "creation_content": {"m.federate": false, "creator": "@x:y", "room_version": "1"},
        }));

        assert_eq!(
            plan.create_content,
            json!({"m.federate": false}),
            "the server's keys are dropped"
        );
    }

    #[test]
    fn an_alias_adds_a_canonical_alias_step_after_the_power_levels() {
        let plan = plan(&body(&json!({})), ALICE, Some("#pub:example.test")).expect("plans");

        assert_eq!(
            kinds(&plan).into_iter().take(3).collect::<Vec<_>>(),
            [
                "m.room.member",
                "m.room.power_levels",
                "m.room.canonical_alias"
            ],
            "the alias event is third"
        );
        let step = plan.steps.get(2).expect("the third step");
        assert_eq!(
            step.content,
            json!({"alias": "#pub:example.test"}),
            "it names the alias"
        );
        assert!(step.claims_alias, "the alias is made before it is sent");
        assert_eq!(plan.alias.as_deref(), Some("#pub:example.test"), "the plan");
        assert!(
            planned(&json!({})).alias.is_none(),
            "no alias without a request"
        );
    }

    #[test]
    fn bad_requests_are_refused() {
        let refused =
            |value: Value| plan(&body(&value), ALICE, None).expect_err("the request fails");

        assert_eq!(
            refused(json!({"room_version": "1"})).errcode,
            "M_UNSUPPORTED_ROOM_VERSION",
            "an unknown version"
        );
        assert_eq!(
            refused(json!({"preset": "x"})).errcode,
            "M_INVALID_PARAM",
            "an unknown preset"
        );
        assert_eq!(
            refused(json!({"visibility": "x"})).errcode,
            "M_INVALID_PARAM",
            "an unknown visibility"
        );
        assert_eq!(
            refused(json!({"invite": ["bob"]})).errcode,
            "M_INVALID_PARAM",
            "a malformed user ID"
        );
        assert_eq!(
            refused(json!({"invite_3pid": [{}]})).errcode,
            "M_UNKNOWN",
            "third-party invites are not supported yet"
        );
        assert_eq!(
            refused(json!({"room_version": "12", "creation_content": {"additional_creators": 1}}))
                .errcode,
            "M_INVALID_PARAM",
            "additional_creators must be a list"
        );
    }
}
