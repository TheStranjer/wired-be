//! Indexing of event relations in the persist pipeline.
//!
//! An event relates to another through `content["m.relates_to"]`: a
//! `rel_type` and the parent's `event_id`, and for a reaction a `key`. Even an
//! encrypted event keeps `m.relates_to` in the clear. [`index`] records the
//! link in `matrix_event_relations`, in the same transaction that stores the
//! event, so `GET /rooms/{roomId}/relations/{eventId}` can list the children
//! of an event.
//!
//! Only an accepted event that is not an outlier is indexed. A relation to
//! the event itself, or to an event stored in another room, is ignored. A
//! parent this server does not hold yet cannot be checked, so the relation
//! is kept; the endpoint only lists children of a parent in the room asked
//! about.

use ruma::OwnedEventId;
use serde_json::Value;
use sqlx::PgConnection;

use super::Job;
use crate::{
    error::AppResult,
    matrix::events::check::Verdict,
    models::{
        matrix_event,
        matrix_event_relation::{self, NewRelation},
    },
};

/// The link an event's `m.relates_to` makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Link<'a> {
    /// The parent event's ID.
    parent: &'a str,
    /// The relation type.
    rel_type: &'a str,
    /// The relation's `key`, if it has a string one.
    key: Option<&'a str>,
}

/// The link `json` (a PDU) makes through `content["m.relates_to"]`.
///
/// `None` unless it has a non-empty string `rel_type` and an `event_id` that
/// is a valid event ID.
fn link_of(json: &Value) -> Option<Link<'_>> {
    let relates = json.get("content")?.get("m.relates_to")?;
    let rel_type = relates
        .get("rel_type")?
        .as_str()
        .filter(|name| !name.is_empty())?;
    let parent = relates.get("event_id")?.as_str()?;
    if OwnedEventId::try_from(parent).is_err() {
        return None;
    }
    Some(Link {
        parent,
        rel_type,
        key: relates.get("key").and_then(Value::as_str),
    })
}

/// Whether `link` of the event `event_id` in `room_id` is worth recording.
///
/// Not a relation of an event to itself, nor to an event stored in another
/// room (`parent_room`); a parent that is not stored (`None`) passes.
fn counts(link: &Link<'_>, event_id: &str, room_id: &str, parent_room: Option<&str>) -> bool {
    link.parent != event_id && parent_room.is_none_or(|room| room == room_id)
}

/// Records the relation the event makes, if it makes one that counts.
pub(super) async fn index(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<()> {
    if !matches!(job.verdict, Verdict::Accepted) || job.opts.outlier {
        return Ok(());
    }
    let Some(link) = link_of(job.json) else {
        return Ok(());
    };
    let parent = matrix_event::get(&mut *conn, link.parent).await?;
    let parent_room = parent.as_ref().map(|stored| stored.room_id.as_str());
    if !counts(&link, &job.pdu.event_id, &job.pdu.room_id, parent_room) {
        return Ok(());
    }
    let new = NewRelation {
        event_id: &job.pdu.event_id,
        relates_to_id: link.parent,
        rel_type: link.rel_type,
        aggregation_key: link.key,
        room_id: &job.pdu.room_id,
    };
    matrix_event_relation::insert(conn, &new).await.map(drop)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A link to `$parent`.
    const LINK: Link<'static> = Link {
        parent: "$parent",
        rel_type: "m.thread",
        key: None,
    };

    #[test]
    fn a_relation_to_itself_does_not_count() {
        assert!(!counts(&LINK, "$parent", "!room:x", None), "itself");
        assert!(counts(&LINK, "$child", "!room:x", None), "another event");
    }

    #[test]
    fn a_relation_across_rooms_does_not_count() {
        assert!(
            !counts(&LINK, "$child", "!room:x", Some("!other:x")),
            "other"
        );
        assert!(counts(&LINK, "$child", "!room:x", Some("!room:x")), "same");
        assert!(counts(&LINK, "$child", "!room:x", None), "unknown parent");
    }

    #[test]
    fn a_reaction_has_its_key() {
        let event = json!({"content": {"m.relates_to": {
            "rel_type": "m.annotation", "event_id": "$parent", "key": "👍"
        }}});
        assert_eq!(
            link_of(&event),
            Some(Link {
                parent: "$parent",
                rel_type: "m.annotation",
                key: Some("👍")
            })
        );
    }

    #[test]
    fn a_reply_without_a_rel_type_is_no_link() {
        let event = json!({"content": {"m.relates_to": {
            "m.in_reply_to": {"event_id": "$parent"}
        }}});
        assert_eq!(link_of(&event), None);
    }

    #[test]
    fn an_empty_or_non_string_rel_type_is_no_link() {
        let empty = json!({"content": {"m.relates_to": {"rel_type": "", "event_id": "$p"}}});
        let number = json!({"content": {"m.relates_to": {"rel_type": 3, "event_id": "$p"}}});
        assert_eq!(link_of(&empty), None, "empty");
        assert_eq!(link_of(&number), None, "number");
    }

    #[test]
    fn a_parent_that_is_no_event_id_is_no_link() {
        let bare = json!({"content": {"m.relates_to": {"rel_type": "m.thread", "event_id": "p"}}});
        let number = json!({"content": {"m.relates_to": {"rel_type": "m.thread", "event_id": 4}}});
        let missing = json!({"content": {"m.relates_to": {"rel_type": "m.thread"}}});
        assert_eq!(link_of(&bare), None, "no sigil");
        assert_eq!(link_of(&number), None, "not a string");
        assert_eq!(link_of(&missing), None, "absent");
    }

    #[test]
    fn a_non_string_key_is_dropped_and_no_relation_is_no_link() {
        let numeric = json!({"content": {"m.relates_to": {
            "rel_type": "m.annotation", "event_id": "$p", "key": 1
        }}});
        assert_eq!(link_of(&numeric).map(|link| link.key), Some(None));
        assert_eq!(link_of(&json!({"content": {}})), None, "no m.relates_to");
        assert_eq!(link_of(&json!({})), None, "no content");
    }
}
