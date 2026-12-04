//! `PUT /_matrix/federation/v1/send/{txnId}`: transactions from other servers.
//!
//! A transaction carries up to 50 PDUs (room events) and 100 EDUs (ephemeral
//! data). It is answered `200 {"pdus": {event_id: {} | {error}}}` even when
//! some PDUs failed: a failure is per event, and, as in Synapse, only a
//! failure before processing (server ACL, format, signatures) is an
//! `error`; a PDU of a room this server is not in is left out. The transaction is checked
//! against the authenticated origin, de-duplicated by `(origin, txn_id)` (a
//! repeat gets the stored answer and is not processed again), and handled
//! one at a time per origin, under an advisory lock.
//!
//! PDUs go to the [`PduHandler`], EDUs to the [`EduHandlers`] registry; both
//! live in [`FederationHandlers`], on [`MatrixState`](crate::matrix::state_handle::MatrixState).
//!
//! Spec: Server-Server API, "Transactions" and "EDUs". Reference: Synapse
//! `federation_server.py` (`on_incoming_transaction`).

pub mod pdu;
pub mod receive;
mod store;

#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Instant};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::put,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use self::{pdu::PduHandler, receive::ReceivingPduHandler};
use super::{auth::FederationRequest, edu::EduHandlers};
use crate::{matrix::error::MatrixError, state::AppState};

/// The most PDUs a transaction may carry.
pub const MAX_PDUS: usize = 50;
/// The most EDUs a transaction may carry.
pub const MAX_EDUS: usize = 100;

/// Who takes the PDUs and EDUs of the transactions received.
#[derive(Clone, Debug)]
pub struct FederationHandlers {
    /// Takes every PDU.
    pub pdu: Arc<dyn PduHandler>,
    /// Takes the EDUs, by type.
    pub edu: EduHandlers,
}

impl Default for FederationHandlers {
    /// The handlers of a running server: PDUs are checked and persisted.
    fn default() -> Self {
        Self {
            pdu: Arc::new(ReceivingPduHandler::default()),
            edu: EduHandlers::default(),
        }
    }
}

/// The transactions area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/send/{txn_id}", put(send))
}

/// The body of a transaction.
///
/// `origin_server_ts` is not read: nothing here depends on it.
#[derive(Debug, Deserialize)]
struct Transaction {
    /// The server that sent it; must be the authenticated one.
    origin: String,
    /// Room events, as sent; the handler judges them.
    #[serde(default)]
    pdus: Vec<Value>,
    /// Ephemeral data units, as sent.
    #[serde(default)]
    edus: Vec<Value>,
}

/// 400 when the transaction carries more than the limits allow.
fn check_limits(transaction: &Transaction) -> Result<(), MatrixError> {
    if transaction.pdus.len() > MAX_PDUS {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_TOO_LARGE",
            "Transaction contains too many PDUs",
        ));
    }
    if transaction.edus.len() > MAX_EDUS {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_TOO_LARGE",
            "Transaction contains too many EDUs",
        ));
    }
    Ok(())
}

/// The value a PDU's result takes in the answer: `{}` or `{"error": ...}`.
fn result_json(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({}),
        Err(error) => json!({ "error": error }),
    }
}

/// Hands every PDU to the PDU handler and builds the answer from the results.
async fn process_pdus(
    state: &AppState,
    handlers: &FederationHandlers,
    origin: &str,
    pdus: &[Value],
) -> Value {
    let mut results = Map::new();
    for pdu in pdus {
        let Some(outcome) = handlers.pdu.handle_pdu(state, origin, pdu).await else {
            warn!(%origin, "leaving a PDU out of the answer: no event ID, or an unknown room");
            continue;
        };
        let _previous = results.insert(outcome.event_id, result_json(outcome.result));
    }
    json!({ "pdus": results })
}

/// Hands every EDU to the handler of its type; unknown types are ignored.
async fn process_edus(
    state: &AppState,
    handlers: &FederationHandlers,
    origin: &str,
    edus: &[Value],
) {
    let no_content = Value::Null;
    for edu in edus {
        let Some(edu_type) = edu.get("edu_type").and_then(Value::as_str) else {
            warn!(%origin, "ignoring an EDU with no type");
            continue;
        };
        let content = edu.get("content").unwrap_or(&no_content);
        if let Err(error) = handlers
            .edu
            .dispatch(state, origin, edu_type, content)
            .await
        {
            warn!(%origin, edu_type, %error, "an EDU was not handled");
        }
    }
}

/// The answer to `transaction`, from the store or by processing it, once per `(origin, txn_id)`.
///
/// Holds the origin's lock from before the lookup until the answer is stored,
/// so a second transaction of the origin waits and a repeat finds the answer.
async fn receive(
    state: &AppState,
    handlers: &FederationHandlers,
    origin: &str,
    txn_id: &str,
    transaction: &Transaction,
) -> Result<Value, MatrixError> {
    let mut db = state
        .db
        .begin()
        .await
        .map_err(|err| store::db_failure(&err))?;
    store::lock(&mut db, origin).await?;
    store::sweep(&mut db).await?;
    if let Some(stored) = store::find(&mut db, origin, txn_id).await? {
        return Ok(stored);
    }
    let response = process_pdus(state, handlers, origin, &transaction.pdus).await;
    process_edus(state, handlers, origin, &transaction.edus).await;
    store::save(&mut db, origin, txn_id, &response).await?;
    db.commit().await.map_err(|err| store::db_failure(&err))?;
    Ok(response)
}

/// `PUT /v1/send/{txnId}`: takes a transaction from the authenticated origin.
///
/// 403 `M_FORBIDDEN` when the body names another origin; 400 `M_TOO_LARGE`
/// above 50 PDUs or 100 EDUs.
async fn send(
    State(state): State<AppState>,
    Path(txn_id): Path<String>,
    request: FederationRequest<Transaction>,
) -> Result<Json<Value>, MatrixError> {
    let started = Instant::now();
    let FederationRequest {
        origin,
        body: transaction,
    } = request;
    if transaction.origin != origin.as_str() {
        return Err(MatrixError::forbidden(
            "The transaction origin is not the authenticated server",
        ));
    }
    check_limits(&transaction)?;
    let matrix = state
        .matrix
        .as_ref()
        .ok_or_else(|| MatrixError::unknown("Matrix federation is not running"))?;
    let response = receive(
        &state,
        &matrix.inbound,
        origin.as_str(),
        &txn_id,
        &transaction,
    )
    .await?;
    info!(
        origin = %origin,
        txn_id = %txn_id,
        pdu_count = transaction.pdus.len(),
        edu_count = transaction.edus.len(),
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "received a federation transaction"
    );
    Ok(Json(response))
}
