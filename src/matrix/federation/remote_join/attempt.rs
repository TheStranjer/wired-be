//! The two requests of a join: ask a server for a template, send it back signed.

use serde_json::{Map, Value, json};

use super::{Failure, RemoteJoin};
use crate::matrix::{
    events::builder::Pdu,
    federation::{client::CallOptions, fetch::encode, leaves::remote::sign_leave},
    room_version::SupportedRoomVersion,
    state_handle::MatrixState,
};

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";
/// The path of the federation API's `v2` endpoints.
const V2: &str = "/_matrix/federation/v2";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The membership of a join.
const JOIN: &str = "join";
/// The version of a room whose server names none, as the spec has it.
const DEFAULT_VERSION: &str = "1";

/// A join event that is signed and ready to send.
#[derive(Debug)]
pub(super) struct Made {
    /// The room's version, as the resident server said.
    pub(super) version: SupportedRoomVersion,
    /// The join, hashed, signed and named.
    pub(super) event: Pdu,
}

/// The text field `name` of `event`.
fn text<'e>(event: &'e Map<String, Value>, name: &str) -> Option<&'e str> {
    event.get(name).and_then(Value::as_str)
}

/// Checks that `event` is the join of the user to the room that was asked for.
///
/// The spec has the joining server discard a template whose `room_id`
/// differs, whose `sender` and `state_key` are not the user, which is not an
/// `m.room.member` event or whose membership is not `join`.
fn check_template(event: &Map<String, Value>, join: &RemoteJoin) -> Result<(), Failure> {
    let membership = event
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str);
    let valid = text(event, "type") == Some(MEMBER)
        && text(event, "sender") == Some(join.user_id.as_str())
        && text(event, "state_key") == Some(join.user_id.as_str())
        && membership == Some(JOIN)
        && text(event, "room_id").is_none_or(|id| id == join.room_id);
    if valid {
        Ok(())
    } else {
        Err(Failure::Next(
            "the template is not a join of the user to the room".to_owned(),
        ))
    }
}

/// The template's content with ours laid over it.
///
/// What the resident server put there (a restricted room's
/// `join_authorised_via_users_server`) stays; the membership, display name,
/// avatar and reason are the user's.
fn merged_content(template: &Map<String, Value>, ours: &Map<String, Value>) -> Value {
    let mut content = template
        .get("content")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    content.extend(ours.iter().map(|(key, value)| (key.clone(), value.clone())));
    content.extend([("membership".to_owned(), Value::from(JOIN))]);
    Value::Object(content)
}

/// Fills in the template: the room, origin, time and content of the join.
fn fill(
    template: &Map<String, Value>,
    join: &RemoteJoin,
    origin: &str,
    now_ms: i64,
) -> Map<String, Value> {
    let mut event = template.clone();
    event.extend([
        ("room_id".to_owned(), json!(join.room_id)),
        ("origin".to_owned(), json!(origin)),
        ("origin_server_ts".to_owned(), json!(now_ms)),
        (
            "content".to_owned(),
            merged_content(template, &join.content),
        ),
    ]);
    event
}

/// Asks `server` for a template of the join, then fills it in and signs it.
///
/// The versions this server runs are offered as `ver`.
///
/// # Errors
///
/// [`Failure::Final`] for a refusal (403) and for a room of a version this
/// server does not run; [`Failure::Next`] for anything else that goes wrong.
pub(super) async fn make_join(
    matrix: &MatrixState,
    server: &str,
    join: &RemoteJoin,
) -> Result<Made, Failure> {
    let versions: Vec<String> = SupportedRoomVersion::ALL
        .iter()
        .map(|version| format!("ver={}", version.as_str()))
        .collect();
    let path = format!(
        "{V1}/make_join/{}/{}?{}",
        encode(&join.room_id),
        encode(&join.user_id),
        versions.join("&")
    );
    let answer = matrix.federation.get_json(server, &path).await?;
    let version = SupportedRoomVersion::parse(
        answer
            .get("room_version")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_VERSION),
    )?;
    let template = answer
        .get("event")
        .and_then(Value::as_object)
        .ok_or_else(|| Failure::Next("the answer has no event".to_owned()))?;
    check_template(template, join)?;
    let event = fill(
        template,
        join,
        &matrix.signing_key.server_name,
        matrix.federation.now_ms(),
    );
    let event = sign_leave(&matrix.signing_key, version, event)
        .map_err(|error| Failure::Next(error.to_string()))?;
    Ok(Made { version, event })
}

/// Sends the signed join to `server` and returns its answer: the room's state and auth chain.
///
/// The request asks for the members to be left out (`omit_members=true`), so
/// a big room answers quickly; a server that does not know the parameter
/// sends the whole state, which is stored as a full join. The answer may be as
/// big as [`CallOptions::large`] allows.
///
/// # Errors
///
/// [`Failure::Final`] for a refusal (403); [`Failure::Next`] for anything
/// else that goes wrong, including an answer that is not an object.
pub(super) async fn send_join(
    matrix: &MatrixState,
    server: &str,
    made: &Made,
) -> Result<Value, Failure> {
    let path = format!(
        "{V2}/send_join/{}/{}?omit_members=true",
        encode(&made.event.room_id),
        encode(&made.event.event_id)
    );
    let body = serde_json::to_value(&made.event.json)
        .map_err(|error| Failure::Next(format!("the join is not JSON: {error}")))?;
    let answer = matrix
        .federation
        .put_json_with(server, &path, &body, &CallOptions::large())
        .await?;
    if answer.is_object() {
        Ok(answer)
    } else {
        Err(Failure::Next("the answer is not an object".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wish of `@bob:ours.test` to join `!room:remote.test`, with a display name.
    fn wish() -> RemoteJoin {
        RemoteJoin {
            user_id: "@bob:ours.test".to_owned(),
            room_id: "!room:remote.test".to_owned(),
            via: Vec::new(),
            alias_server: None,
            named_by_client: false,
            content: serde_json::from_value(json!({
                "membership": "join",
                "displayname": "Bob",
                "reason": "hello",
            }))
            .expect("an object"),
        }
    }

    /// A good template, as an object.
    fn template() -> Map<String, Value> {
        serde_json::from_value(json!({
            "type": "m.room.member",
            "sender": "@bob:ours.test",
            "state_key": "@bob:ours.test",
            "room_id": "!room:remote.test",
            "content": {
                "membership": "join",
                "join_authorised_via_users_server": "@alice:remote.test",
            },
            "depth": 5,
            "origin_server_ts": 1,
        }))
        .expect("an object")
    }

    #[test]
    fn a_template_of_the_user_joining_the_room_is_accepted() {
        assert!(check_template(&template(), &wish()).is_ok(), "a good one");
        let mut without_room = template();
        drop(without_room.remove("room_id"));
        assert!(
            check_template(&without_room, &wish()).is_ok(),
            "the room ID may be left out"
        );
    }

    #[test]
    fn a_template_of_something_else_is_refused() {
        let mut other_room = template();
        other_room.extend([("room_id".to_owned(), json!("!other:remote.test"))]);
        let mut other_user = template();
        other_user.extend([("state_key".to_owned(), json!("@mallory:ours.test"))]);
        let mut other_type = template();
        other_type.extend([("type".to_owned(), json!("m.room.message"))]);
        let mut leave = template();
        leave.extend([("content".to_owned(), json!({"membership": "leave"}))]);

        for (name, event) in [
            ("another room", other_room),
            ("another user", other_user),
            ("another type", other_type),
            ("a leave", leave),
        ] {
            assert!(
                matches!(check_template(&event, &wish()), Err(Failure::Next(_))),
                "refused: {name}"
            );
        }
    }

    #[test]
    fn the_user_content_goes_over_the_template_and_keeps_its_extras() {
        let event = fill(&template(), &wish(), "ours.test", 42);

        assert_eq!(
            event.get("content"),
            Some(&json!({
                "membership": "join",
                "displayname": "Bob",
                "reason": "hello",
                "join_authorised_via_users_server": "@alice:remote.test",
            })),
            "ours over theirs"
        );
        assert_eq!(event.get("origin"), Some(&json!("ours.test")), "origin");
        assert_eq!(event.get("origin_server_ts"), Some(&json!(42)), "now");
        assert_eq!(event.get("depth"), Some(&json!(5)), "the rest is kept");
    }
}
