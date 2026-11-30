//! The body of one transaction, built from queued rows.
//!
//! [`build`] turns a batch of outbox rows into the `PUT /v1/send/{txnId}`
//! body: the PDUs are read from `matrix_events` by the event IDs the rows
//! hold, the EDUs are the rows' own JSON. [`pdu_errors`] reads the per-PDU
//! results of the answer.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tracing::warn;

use crate::{
    error::AppResult,
    models::{
        matrix_event,
        matrix_federation_outbox::{KIND_EDU, KIND_PDU, OutboxRow},
    },
};

/// A transaction to send.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Transaction {
    /// The JSON body.
    pub(super) body: Value,
    /// How many PDUs the body holds.
    pub(super) pdus: usize,
    /// How many EDUs the body holds.
    pub(super) edus: usize,
    /// The event IDs of the PDUs the body holds.
    pub(super) event_ids: Vec<String>,
}

impl Transaction {
    /// Whether there is nothing in the transaction to send.
    pub(super) const fn is_empty(&self) -> bool {
        self.pdus == 0 && self.edus == 0
    }
}

/// The transaction `rows` make, from `origin` at `origin_server_ts`.
///
/// A PDU row whose event is not stored, or was rejected, adds nothing: there
/// is nothing to send for it, and it is logged. The rows stay in `rows` for
/// the caller to delete.
///
/// # Errors
///
/// Any database failure while reading the events.
pub(super) async fn build(
    pool: &PgPool,
    origin: &str,
    rows: &[OutboxRow],
    origin_server_ts: i64,
) -> AppResult<Transaction> {
    let event_ids: Vec<String> = rows
        .iter()
        .filter(|row| row.kind == KIND_PDU)
        .filter_map(|row| row.payload.as_str().map(str::to_owned))
        .collect();
    let stored: HashMap<String, matrix_event::MatrixEvent> =
        matrix_event::get_many(pool, &event_ids)
            .await?
            .into_iter()
            .map(|event| (event.event_id.clone(), event))
            .collect();
    let mut pdus = Vec::new();
    let mut edus = Vec::new();
    let mut included = Vec::new();
    for row in rows {
        if row.kind == KIND_EDU {
            edus.push(row.payload.clone());
            continue;
        }
        let Some(event_id) = row.payload.as_str() else {
            warn!(
                row_id = row.id,
                "a queued PDU does not name an event; dropped"
            );
            continue;
        };
        match stored.get(event_id) {
            Some(event) if event.rejected_reason.is_none() => {
                pdus.push(pdu_json(&event.json));
                included.push(event.event_id.clone());
            }
            Some(_) => warn!(event_id, "a queued PDU was rejected; not sent"),
            None => warn!(event_id, "a queued PDU is not stored; not sent"),
        }
    }
    let (pdu_count, edu_count) = (pdus.len(), edus.len());
    Ok(Transaction {
        body: json!({
            "origin": origin,
            "origin_server_ts": origin_server_ts,
            "pdus": pdus,
            "edus": edus,
        }),
        pdus: pdu_count,
        edus: edu_count,
        event_ids: included,
    })
}

/// PDU rows naming `event_ids`, for [`build`] to read when no queue holds them.
pub(super) fn pdu_rows(event_ids: &[String]) -> Vec<OutboxRow> {
    event_ids
        .iter()
        .map(|event_id| OutboxRow {
            id: 0,
            kind: KIND_PDU.to_owned(),
            payload: Value::String(event_id.clone()),
        })
        .collect()
}

/// The event JSON as it goes over federation: without `unsigned`.
///
/// `unsigned` is local to this server and covered by no signature or hash.
fn pdu_json(stored: &Value) -> Value {
    let mut event = stored.clone();
    if let Some(object) = event.as_object_mut() {
        let _removed = object.remove("unsigned");
    }
    event
}

/// The PDUs the answer to a transaction says failed, as `(event ID, error)`.
///
/// The answer maps each PDU's event ID to `{}` when it was accepted or to
/// `{"error": ...}` when it was not.
pub(super) fn pdu_errors(answer: &Value) -> Vec<(String, String)> {
    let empty = Map::new();
    let results = answer
        .get("pdus")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    results
        .iter()
        .filter_map(|(event_id, result)| {
            let error = result.get("error")?;
            let text = error
                .as_str()
                .map_or_else(|| error.to_string(), str::to_owned);
            Some((event_id.clone(), text))
        })
        .collect()
}

/// Logs each PDU of `answer` that `destination` did not accept.
///
/// These are not retried: the destination looked at the event and refused it.
pub(super) fn log_pdu_errors(destination: &str, answer: &Value) {
    for (event_id, error) in pdu_errors(answer) {
        warn!(
            destination,
            event_id = %event_id,
            error = %error,
            "the destination refused a PDU"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PDU row for `event_id`.
    fn pdu_row(id: i64, event_id: &str) -> OutboxRow {
        OutboxRow {
            id,
            kind: KIND_PDU.to_owned(),
            payload: json!(event_id),
        }
    }

    /// Stores an event with a body and an `unsigned`.
    async fn store(pool: &PgPool, event_id: &str, rejected: Option<&str>) {
        sqlx::query(
            "INSERT INTO matrix_events
                 (event_id, room_id, \"type\", sender, origin_server_ts, depth,
                  topological_ordering, json, rejected_reason)
             VALUES ($1, '!r:x.test', 'm.room.message', '@a:x.test', 1, 1, 1, $2, $3)",
        )
        .bind(event_id)
        .bind(json!({"event_id": event_id, "content": {"body": "hi"}, "unsigned": {"age": 3}}))
        .bind(rejected)
        .execute(pool)
        .await
        .map(drop)
        .expect("the event is stored");
    }

    /// An empty `pdus` map, a missing one and a non-map name no errors.
    #[test]
    fn an_answer_without_errors_names_none() {
        assert!(pdu_errors(&json!({"pdus": {"$a:x": {}}})).is_empty(), "ok");
        assert!(pdu_errors(&json!({})).is_empty(), "no pdus key");
        assert!(pdu_errors(&json!({"pdus": []})).is_empty(), "not a map");
    }

    /// Each PDU with an `error` is named, string or not.
    #[test]
    fn a_refused_pdu_is_named_with_its_error() {
        let answer = json!({"pdus": {"$a:x": {}, "$b:x": {"error": "bad"}, "$c:x": {"error": 7}}});
        assert_eq!(
            pdu_errors(&answer),
            [
                ("$b:x".to_owned(), "bad".to_owned()),
                ("$c:x".to_owned(), "7".to_owned())
            ],
            "the two refused, sorted by event id"
        );
    }

    /// The body holds the stored events, minus `unsigned`, and the EDUs as queued.
    #[tokio::test]
    async fn the_body_holds_events_and_edus() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        store(db.pool(), "$a:x.test", None).await;
        let edu = json!({"edu_type": "m.typing", "content": {"typing": true}});
        let rows = [
            pdu_row(1, "$a:x.test"),
            OutboxRow {
                id: 2,
                kind: KIND_EDU.to_owned(),
                payload: edu.clone(),
            },
        ];

        let txn = build(db.pool(), "us.test", &rows, 1234)
            .await
            .expect("built");

        assert_eq!((txn.pdus, txn.edus), (1, 1), "one of each");
        assert!(!txn.is_empty(), "something to send");
        assert_eq!(
            txn.body,
            json!({
                "origin": "us.test",
                "origin_server_ts": 1234,
                "pdus": [{"event_id": "$a:x.test", "content": {"body": "hi"}}],
                "edus": [edu],
            }),
            "the body, with no unsigned"
        );
    }

    /// A PDU that is missing or was rejected leaves the transaction empty.
    #[tokio::test]
    async fn missing_and_rejected_events_are_left_out() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        store(db.pool(), "$bad:x.test", Some("auth_error")).await;
        let rows = [
            pdu_row(1, "$ghost:x.test"),
            pdu_row(2, "$bad:x.test"),
            OutboxRow {
                id: 3,
                kind: KIND_PDU.to_owned(),
                payload: json!(5),
            },
        ];

        let txn = build(db.pool(), "us.test", &rows, 1).await.expect("built");

        assert!(txn.is_empty(), "nothing is sendable");
    }
}
