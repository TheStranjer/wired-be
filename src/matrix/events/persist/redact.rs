//! Applying redactions in the persist pipeline.
//!
//! [`apply`] runs in the write transaction, after the event is stored:
//!
//! - An accepted `m.room.redaction` that is not an outlier marks its target
//!   (`matrix_events.redacted_by`) when the target is stored, in the same room
//!   and the redaction is authorised. A target this server does not hold yet
//!   is recorded in `matrix_pending_redactions`.
//! - Any newly stored event that has a pending redaction takes it over: the
//!   pending row is removed and the redaction applied the same way.
//!
//! A redaction is authorised when its sender is on the target sender's server,
//! or has the room's `redact` power level, judged by the power levels among the
//! redaction's own `auth_events`; see [`rules`]. Neither a target in another
//! room nor the create event is ever marked. A redacted state event stays in
//! the room's state, which keeps pointing at it. Shape follows Synapse's
//! `_store_redaction` and `_maybe_redact_event_row`.

use serde_json::Value;
use sqlx::PgConnection;

use super::Job;
use crate::{
    error::AppResult,
    matrix::events::{
        check::Verdict,
        redaction::{self as rules, REDACTION},
    },
    models::{matrix_event, matrix_redaction},
};

/// A redaction event, as far as applying it needs.
#[derive(Clone, Copy, Debug)]
struct Redaction<'a> {
    /// The redaction's event ID.
    event_id: &'a str,
    /// The room it was sent in.
    room_id: &'a str,
    /// The sender.
    sender: &'a str,
    /// The whole PDU.
    json: &'a Value,
}

/// The event a redaction names, as far as applying needs.
#[derive(Clone, Copy, Debug)]
struct Target<'a> {
    /// The target's event ID.
    event_id: &'a str,
    /// Its room.
    room_id: &'a str,
    /// Its type.
    kind: &'a str,
    /// Its sender.
    sender: &'a str,
}

/// The content of the power-levels event among the `auth_events` of `pdu`.
async fn power_levels_of(conn: &mut PgConnection, pdu: &Value) -> AppResult<Option<Value>> {
    let ids: Vec<String> = pdu
        .get("auth_events")
        .and_then(Value::as_array)
        .map_or_default(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let stored = matrix_event::get_many(&mut *conn, &ids).await?;
    Ok(stored
        .into_iter()
        .find(|event| event.kind == rules::POWER_LEVELS && event.state_key.as_deref() == Some(""))
        .and_then(|event| event.json.get("content").cloned()))
}

/// Whether `redaction` may take effect on `target`.
async fn authorised(
    conn: &mut PgConnection,
    redaction: &Redaction<'_>,
    target: &Target<'_>,
) -> AppResult<bool> {
    if rules::same_server(redaction.sender, target.sender) {
        return Ok(true);
    }
    let levels = power_levels_of(conn, redaction.json).await?;
    rules::can_redact_others(
        &mut *conn,
        redaction.room_id,
        redaction.sender,
        levels.as_ref(),
    )
    .await
}

/// Marks `target` as redacted by `redaction`, if the rules allow it.
async fn redact(
    conn: &mut PgConnection,
    redaction: &Redaction<'_>,
    target: &Target<'_>,
) -> AppResult<()> {
    let applicable = target.room_id == redaction.room_id
        && target.event_id != redaction.event_id
        && !rules::is_protected(target.kind);
    if !applicable || !authorised(conn, redaction, target).await? {
        return Ok(());
    }
    matrix_redaction::set_redacted_by(&mut *conn, target.event_id, redaction.event_id)
        .await
        .map(drop)
}

/// Applies the redaction `job`'s event is, or records it as pending.
async fn redact_target(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<()> {
    let Some(target_id) = rules::target_of(job.version, job.json) else {
        return Ok(());
    };
    let redaction = Redaction {
        event_id: &job.pdu.event_id,
        room_id: &job.pdu.room_id,
        sender: job.fields.sender,
        json: job.json,
    };
    let Some(stored) = matrix_event::get(&mut *conn, target_id).await? else {
        return matrix_redaction::insert_pending(&mut *conn, target_id, redaction.event_id).await;
    };
    let target = Target {
        event_id: &stored.event_id,
        room_id: &stored.room_id,
        kind: &stored.kind,
        sender: &stored.sender,
    };
    redact(conn, &redaction, &target).await
}

/// Applies the redaction that was waiting for the event `job` stores, if any.
async fn apply_pending(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<()> {
    let Some(redaction_id) = matrix_redaction::take_pending(&mut *conn, &job.pdu.event_id).await?
    else {
        return Ok(());
    };
    let Some(stored) = matrix_event::get(&mut *conn, &redaction_id).await? else {
        return Ok(());
    };
    if stored.outlier || stored.rejected_reason.is_some() || stored.soft_failed {
        return Ok(());
    }
    let redaction = Redaction {
        event_id: &stored.event_id,
        room_id: &stored.room_id,
        sender: &stored.sender,
        json: &stored.json,
    };
    let target = Target {
        event_id: &job.pdu.event_id,
        room_id: &job.pdu.room_id,
        kind: job.fields.kind,
        sender: job.fields.sender,
    };
    redact(conn, &redaction, &target).await
}

/// Applies the redactions the stored event is part of: as the redaction, and as the target.
pub(super) async fn apply(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<()> {
    if job.fields.kind == REDACTION && matches!(job.verdict, Verdict::Accepted) && !job.opts.outlier
    {
        redact_target(conn, job).await?;
    }
    apply_pending(conn, job).await
}
