//! An invite of a user on another server, countersigned by that server.
//!
//! Per the Server-Server API ("Inviting to a room"), an invite of a user of
//! another server only counts once the invitee's server has signed it.
//! [`countersign`] takes the invite event the room's server built (not yet
//! stored) and:
//!
//! 1. checks the auth rules against the room's state, so no server is asked
//!    to sign an invite the sender may not send;
//! 2. sends it with `PUT /v2/invite/{roomId}/{eventId}`, together with the
//!    room version and the room's state as full PDUs, in every room version
//!    (MSC4311): `m.room.create`, `join_rules`, `name`, `avatar`,
//!    `canonical_alias`, `encryption`, `topic` and the inviter's
//!    `m.room.member`;
//! 3. checks what comes back: the same event, apart from `signatures` and
//!    `unsigned`, carrying this server's signature and the invitee server's,
//!    both of which verify.
//!
//! The caller stores the returned event. A refusal by the invitee's server
//! is a 403 `M_FORBIDDEN` with its reason; a server that cannot be reached
//! is a 500 `M_UNKNOWN`.
//!
//! Spec: `data/api/server-server/invites-v2.yaml`.

use ruma::{
    CanonicalJsonObject, CanonicalJsonValue,
    signatures::{PublicKeyMap, PublicKeySet},
};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            check::{IncomingPdu, Verdict, check_event},
            context::compute_context,
        },
        federation::{client::FederationError, fetch::encode, keyring::PublicKey, pdu_json},
        signing::{self, to_canonical_object},
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

#[cfg(test)]
pub(in crate::matrix::client) mod tests;

/// The path of the federation API's `v2` endpoints.
const V2: &str = "/_matrix/federation/v2";
/// The prefix of the key ids this server can check.
const ED25519_PREFIX: &str = "ed25519:";
/// The room-wide state events an invite carries, each with the state key `""`.
const ROOM_STATE_TYPES: [&str; 7] = [
    "m.room.create",
    "m.room.join_rules",
    "m.room.name",
    "m.room.avatar",
    "m.room.canonical_alias",
    "m.room.encryption",
    "m.room.topic",
];

/// A 500 `M_UNKNOWN` for a failure that is this server's.
fn internal(detail: String) -> MatrixError {
    MatrixError::from(AppError::Internal(detail))
}

/// The error a failed call to `destination` becomes for the client.
///
/// A 403 passes the remote reason on; any other answer of the server is
/// reported with its reason; everything else means the server was not
/// reached.
fn failure(destination: &str, error: &FederationError) -> MatrixError {
    match error {
        FederationError::Remote {
            status: 403,
            error: reason,
            ..
        } => {
            if reason.is_empty() {
                MatrixError::forbidden(&format!("{destination} refused the invite"))
            } else {
                MatrixError::forbidden(reason)
            }
        }
        FederationError::Remote { error: reason, .. } => MatrixError::unknown(&format!(
            "{destination} did not accept the invite: {reason}"
        )),
        FederationError::InvalidResponse(_) => {
            MatrixError::unknown(&format!("{destination} sent an unusable answer"))
        }
        FederationError::Disabled
        | FederationError::OwnServer
        | FederationError::InvalidRequest(_)
        | FederationError::InvalidDestination(_)
        | FederationError::Blocked(_)
        | FederationError::Dns(_)
        | FederationError::Timeout
        | FederationError::Tls(_)
        | FederationError::Network(_)
        | FederationError::TooLarge
        | FederationError::Signing(_)
        | FederationError::Interrupted => {
            MatrixError::unknown(&format!("could not reach {destination}"))
        }
    }
}

/// Refuses an invite the auth rules do not allow.
///
/// The event is checked against the room's state as it would be if stored,
/// so a sender without the power to invite never has a server asked.
async fn authorise(state: &AppState, matrix: &MatrixState, pdu: &Pdu) -> Result<(), MatrixError> {
    let context = compute_context(
        &state.db,
        &matrix.state_res_permits,
        pdu.version,
        &pdu.room_id,
        &pdu.prev_events,
    )
    .await
    .map_err(|err| {
        internal(format!(
            "could not compute the state before the invite: {err}"
        ))
    })?;
    let json = serde_json::to_value(&pdu.json)
        .map_err(|err| internal(format!("the invite is not JSON: {err}")))?;
    let incoming = IncomingPdu {
        event_id: &pdu.event_id,
        json: &json,
        outlier: false,
    };
    match check_event(&state.db, pdu.version, &incoming, &context).await? {
        Verdict::Accepted => Ok(()),
        Verdict::Rejected { reason } | Verdict::SoftFailed { reason } => {
            Err(MatrixError::forbidden(&reason))
        }
    }
}

/// The `invite_room_state` of the invite `pdu`: full PDUs of the room's current state.
///
/// These are the [`ROOM_STATE_TYPES`] the room has, `m.room.create` among
/// them, and the member event of the inviter.
async fn invite_room_state(state: &AppState, pdu: &Pdu) -> Result<Vec<Value>, MatrixError> {
    let Some(CanonicalJsonValue::String(inviter)) = pdu.json.get("sender") else {
        return Err(internal("the invite has no sender".to_owned()));
    };
    let mut events = Vec::new();
    for kind in ROOM_STATE_TYPES {
        let event =
            matrix_room_state::current_state_event(&state.db, &pdu.room_id, kind, "").await?;
        events.extend(event.map(|found| pdu_json(&found.json)));
    }
    let member =
        matrix_room_state::current_state_event(&state.db, &pdu.room_id, "m.room.member", inviter)
            .await?;
    events.extend(member.map(|found| pdu_json(&found.json)));
    Ok(events)
}

/// `object` without its `signatures` and `unsigned`.
fn unsigned_form(object: &CanonicalJsonObject) -> CanonicalJsonObject {
    let mut bare = object.clone();
    for field in ["signatures", "unsigned"] {
        let _removed = bare.remove(field);
    }
    bare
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

/// Verifies that `object` is signed by this server and by `destination`, and by nobody else.
///
/// The signatures are checked over the event's redacted form, as for any
/// event. The error says what is wrong.
async fn verify_signatures(
    matrix: &MatrixState,
    pdu: &Pdu,
    destination: &str,
    object: &CanonicalJsonObject,
) -> Result<(), String> {
    let own = &matrix.signing_key;
    if !signature_key_ids(object, &own.server_name).contains(&own.key_id) {
        return Err("it lacks the signature of this server".to_owned());
    }
    let Some(CanonicalJsonValue::Integer(timestamp)) = object.get("origin_server_ts") else {
        return Err("it has no origin_server_ts".to_owned());
    };
    let valid_at = i64::from(*timestamp);
    let mut ours = PublicKeySet::new();
    let _own_key = ours.insert(
        own.key_id.clone(),
        PublicKey::new(own.keypair.public_key().to_vec()),
    );
    let mut theirs = PublicKeySet::new();
    for key_id in signature_key_ids(object, destination) {
        let key = matrix
            .key_ring
            .get(destination, &key_id, valid_at)
            .await
            .map_err(|err| format!("no key {key_id} of {destination}: {err}"))?;
        let _their_key = theirs.insert(key_id, key);
    }
    if theirs.is_empty() {
        return Err(format!("it carries no signature of {destination}"));
    }
    let mut keys = PublicKeyMap::new();
    let _own_set = keys.insert(own.server_name.clone(), ours);
    let _their_set = keys.insert(destination.to_owned(), theirs);
    let redacted =
        signing::redact(object, &pdu.version.room_version_id()).map_err(|err| err.to_string())?;
    signing::verify_json(&redacted, &keys).map_err(|err| err.to_string())
}

/// The invite that `answer` carries, if it is `sent` plus the signature of `destination`.
///
/// The returned event is `sent` with the signatures of the answer and
/// without `unsigned`.
///
/// # Errors
///
/// 500 `M_UNKNOWN` when the answer has no event, the event differs from
/// `sent` in anything but its signatures, or the signatures do not verify.
async fn checked(
    matrix: &MatrixState,
    sent: &Pdu,
    destination: &str,
    answer: &Value,
) -> Result<Pdu, MatrixError> {
    let refuse = |why: &str| {
        MatrixError::unknown(&format!(
            "{destination} returned an invite that cannot be used: {why}"
        ))
    };
    let raw = answer
        .get("event")
        .filter(|event| event.is_object())
        .ok_or_else(|| refuse("the answer has no event"))?;
    let mut returned =
        to_canonical_object(raw).map_err(|err| refuse(&format!("it is not canonical: {err}")))?;
    let _unsigned = returned.remove("unsigned");
    if unsigned_form(&returned) != unsigned_form(&sent.json) {
        return Err(refuse("it is not the event that was sent"));
    }
    verify_signatures(matrix, sent, destination, &returned)
        .await
        .map_err(|why| refuse(&why))?;
    Ok(Pdu {
        json: returned,
        ..sent.clone()
    })
}

/// Has `destination` countersign the invite `pdu`, and returns the signed event.
///
/// Nothing is stored here. See the [module docs](self) for the steps.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the auth rules refuse the invite or the server
/// answers 403 (with its reason); 500 `M_UNKNOWN` when the server cannot be
/// reached, answers otherwise with an error, or returns an event that is
/// not the invite with its signature.
pub(super) async fn countersign(
    state: &AppState,
    pdu: &Pdu,
    destination: &str,
) -> Result<Pdu, MatrixError> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| internal("Matrix is not enabled".to_owned()))?;
    authorise(state, matrix, pdu).await?;
    let body = json!({
        "event": serde_json::to_value(&pdu.json)
            .map_err(|err| internal(format!("the invite is not JSON: {err}")))?,
        "room_version": pdu.version.as_str(),
        "invite_room_state": invite_room_state(state, pdu).await?,
    });
    let path = format!(
        "{V2}/invite/{}/{}",
        encode(&pdu.room_id),
        encode(&pdu.event_id)
    );
    let answer = matrix
        .federation
        .put_json(destination, &path, &body)
        .await
        .map_err(|err| failure(destination, &err))?;
    checked(matrix, pdu, destination, &answer).await
}
