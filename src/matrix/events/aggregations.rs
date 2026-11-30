//! Bundled aggregations: `unsigned["m.relations"]` of served events.
//!
//! Clients show edits and thread replies without fetching every relation
//! because the server bundles them into the parent event (client-server spec,
//! "Aggregations of child events"). [`bundled_for`] computes the bundle of
//! every event of one response with one read of the relation index and one
//! visibility pass, whatever the number of events:
//!
//! - `m.replace`: the most recent valid edit, as a whole client event. An edit
//!   is valid when it has the parent's sender and type and neither is a state
//!   event, and the parent is not itself an edit. Ties on `origin_server_ts`
//!   go to the greater event ID.
//! - `m.thread`: `{latest_event, count, current_user_participated}` over the
//!   thread replies the viewer may see; the viewer participated when they sent
//!   the thread root or any reply.
//! - `m.reference`: `{chunk: [{event_id}]}` of the visible references.
//!
//! Annotations are not bundled (the spec dropped them). A redacted event gets
//! no bundle, and a redacted child is never counted. Children the viewer may
//! not see are left out.
//!
//! The tests are with the history endpoints', which share their fixtures:
//! `src/matrix/client/messages/tests/aggregations.rs`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::BuildHasher,
};

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::{
    render::{Extras, render_with},
    visibility::filter_for_user,
};
use crate::{error::AppResult, matrix::auth::MatrixUser, models::matrix_event::MatrixEvent};

/// The children of the parents `$1` that are bundled, with the parent's sender.
///
/// Edits must pass the validity rules here; outliers, rejected, soft-failed
/// and redacted children, and children of redacted parents, are left out.
/// The order is the order of the room's timeline.
const CHILDREN_SQL: &str = "SELECT r.relates_to_id, r.rel_type, p.sender AS parent_sender, e.*
     FROM matrix_event_relations r
     JOIN matrix_events p ON p.event_id = r.relates_to_id
     JOIN matrix_events e ON e.event_id = r.event_id
    WHERE r.relates_to_id = ANY($1)
      AND r.rel_type IN ('m.replace', 'm.thread', 'm.reference')
      AND e.room_id = p.room_id
      AND NOT e.outlier AND e.rejected_reason IS NULL AND NOT e.soft_failed
      AND e.redacted_by IS NULL AND p.redacted_by IS NULL
      AND (r.rel_type <> 'm.replace'
           OR (e.sender = p.sender AND e.\"type\" = p.\"type\"
               AND e.state_key IS NULL AND p.state_key IS NULL
               AND NOT EXISTS (SELECT 1 FROM matrix_event_relations pr
                                WHERE pr.event_id = p.event_id AND pr.rel_type = 'm.replace')))
 ORDER BY e.topological_ordering, e.stream_ordering";

/// The user and device a response is built for.
#[derive(Clone, Copy, Debug)]
pub struct Viewer<'a> {
    /// The user whose visibility rules apply.
    pub user_id: &'a str,
    /// The requesting device, for `unsigned.transaction_id`.
    pub device_id: Option<&'a str>,
}

impl<'a> From<&'a MatrixUser> for Viewer<'a> {
    fn from(value: &'a MatrixUser) -> Self {
        Self {
            user_id: value.user_id.as_str(),
            device_id: Some(value.device_id.as_str()),
        }
    }
}

/// One row of [`CHILDREN_SQL`]: a child event and how it relates.
#[derive(Debug, sqlx::FromRow)]
struct Child {
    /// The parent event.
    relates_to_id: String,
    /// The relation type.
    rel_type: String,
    /// The sender of the parent event.
    parent_sender: String,
    /// The child event.
    #[sqlx(flatten)]
    event: MatrixEvent,
}

/// What is bundled into one parent.
#[derive(Default)]
struct Bundle<'a> {
    /// The most recent valid edit.
    edit: Option<&'a MatrixEvent>,
    /// How many visible thread replies there are.
    count: usize,
    /// The newest visible thread reply.
    latest: Option<&'a MatrixEvent>,
    /// The visible references.
    references: Vec<&'a str>,
}

/// The parents of `rows` the viewer started or replied in a thread of.
fn participations(rows: &[Child], user_id: &str) -> HashSet<String> {
    rows.iter()
        .filter(|child| child.rel_type == "m.thread")
        .filter(|child| child.event.sender == user_id || child.parent_sender == user_id)
        .map(|child| child.relates_to_id.clone())
        .collect()
}

/// The rows of `rows` whose event the viewer may see, in order.
async fn visible_rows(
    conn: &mut PgConnection,
    user_id: &str,
    rows: Vec<Child>,
) -> AppResult<Vec<Child>> {
    let events: Vec<MatrixEvent> = rows.iter().map(|child| child.event.clone()).collect();
    let seen: HashSet<String> = filter_for_user(conn, user_id, events)
        .await?
        .into_iter()
        .map(|event| event.event_id)
        .collect();
    Ok(rows
        .into_iter()
        .filter(|child| seen.contains(&child.event.event_id))
        .collect())
}

/// Sorts the visible children of `rows` into one [`Bundle`] per parent.
fn group(rows: &[Child]) -> BTreeMap<&str, Bundle<'_>> {
    let mut bundles: BTreeMap<&str, Bundle<'_>> = BTreeMap::new();
    for child in rows {
        let bundle = bundles.entry(child.relates_to_id.as_str()).or_default();
        match child.rel_type.as_str() {
            "m.replace" => {
                let newer = bundle.edit.is_none_or(|current| {
                    (child.event.origin_server_ts, &child.event.event_id)
                        > (current.origin_server_ts, &current.event_id)
                });
                if newer {
                    bundle.edit = Some(&child.event);
                }
            }
            "m.thread" => {
                bundle.count = bundle.count.saturating_add(1);
                bundle.latest = Some(&child.event);
            }
            _ => bundle.references.push(child.event.event_id.as_str()),
        }
    }
    bundles
}

/// The `m.relations` object of one parent; `None` when nothing is bundled.
fn relations_of(
    bundle: &Bundle<'_>,
    participated: bool,
    rendered: &HashMap<String, Value>,
) -> Option<Value> {
    let mut relations = Map::new();
    let shown = |found: Option<&MatrixEvent>| found.and_then(|hit| rendered.get(&hit.event_id));
    if let Some(edit) = shown(bundle.edit) {
        drop(relations.insert("m.replace".to_owned(), edit.clone()));
    }
    if let Some(latest) = shown(bundle.latest) {
        let summary = json!({
            "latest_event": latest,
            "count": bundle.count,
            "current_user_participated": participated,
        });
        drop(relations.insert("m.thread".to_owned(), summary));
    }
    if !bundle.references.is_empty() {
        let chunk: Vec<Value> = bundle
            .references
            .iter()
            .map(|id| json!({ "event_id": id }))
            .collect();
        drop(relations.insert("m.reference".to_owned(), json!({ "chunk": chunk })));
    }
    (!relations.is_empty()).then_some(Value::Object(relations))
}

/// Puts the bundle `bundles` holds for `event` into its `unsigned["m.relations"]`.
///
/// For events serialized without a bundle; one with no bundle, or no
/// `unsigned` object, is left as it is.
pub fn attach_bundle<S: BuildHasher>(event: &mut Value, bundles: &HashMap<String, Value, S>) {
    let found = event
        .get("event_id")
        .and_then(Value::as_str)
        .and_then(|id| bundles.get(id))
        .cloned();
    let Some(bundle) = found else {
        return;
    };
    if let Some(unsigned) = event.get_mut("unsigned").and_then(Value::as_object_mut) {
        drop(unsigned.insert("m.relations".to_owned(), bundle));
    }
}

/// The `m.relations` bundle of every event of `event_ids` that has one.
///
/// Events with nothing to bundle, and redacted events, are absent from the
/// map. `now_ms` is the current time for the `unsigned.age` of the bundled
/// events, which are rendered like the events of the response but carry no
/// bundle themselves.
///
/// # Errors
///
/// [`AppError::Internal`](crate::error::AppError) when a bundled event's room
/// has no usable version or a stored PDU is not an object; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn bundled_for(
    conn: &mut PgConnection,
    viewer: Viewer<'_>,
    event_ids: &[String],
    now_ms: i64,
) -> AppResult<HashMap<String, Value>> {
    if event_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, Child>(CHILDREN_SQL)
        .bind(event_ids)
        .fetch_all(&mut *conn)
        .await?;
    let participated = participations(&rows, viewer.user_id);
    let visible = visible_rows(conn, viewer.user_id, rows).await?;
    let bundles = group(&visible);
    let to_render: BTreeMap<&str, &MatrixEvent> = bundles
        .values()
        .flat_map(|bundle| [bundle.edit, bundle.latest])
        .flatten()
        .map(|event| (event.event_id.as_str(), event))
        .collect();
    let events: Vec<MatrixEvent> = to_render.into_values().cloned().collect();
    let views = render_with(conn, viewer.device_id, &Extras::default(), &events, now_ms).await?;
    let rendered: HashMap<String, Value> = events
        .into_iter()
        .map(|event| event.event_id)
        .zip(views)
        .collect();
    Ok(bundles
        .iter()
        .filter_map(|(parent, bundle)| {
            relations_of(bundle, participated.contains(*parent), &rendered)
                .map(|relations| ((*parent).to_owned(), relations))
        })
        .collect())
}
