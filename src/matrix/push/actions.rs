//! Push actions: recording which events notify which local users.
//!
//! The persist pipeline evaluates every live event before it stores it
//! ([`evaluate_new_event`], which runs [`evaluate_for_room`]), and writes a
//! `matrix_event_push_actions` row ([`crate::models::matrix_push_action`]) for
//! each local member the event notifies or highlights in the transaction that
//! stores the event ([`Evaluation::store`]). `/sync` counts the rows after a
//! user's latest read receipt, and `GET /notifications` lists them.
//!
//! An event and its counts therefore become visible together: the `/sync` that
//! returns an event counts it. This matters because an incremental sync leaves
//! out a room where only the counts changed. An evaluation that fails does not
//! refuse the event, which is then stored without rows. A daily job
//! ([`KIND_CLEANUP`]) deletes rows older than [`RETENTION_DAYS`] days.
//! Reference: `synapse/push/bulk_push_rule_evaluator.py` and
//! `synapse/storage/databases/main/event_push_actions.py`.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use ruma::OwnedUserId;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tracing::info;

use super::evaluate::{Actions, EventToEvaluate, evaluate_for_room};
use crate::{
    error::AppResult,
    jobs::{
        AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        scheduler::PeriodicJob,
    },
    matrix::error::MatrixError,
    models::{
        matrix_event_relation,
        matrix_push_action::{self, MAIN_THREAD, NewPushAction},
    },
    state::AppState,
};

/// The job kind of the daily cleanup, handled by [`handle_cleanup`].
pub const KIND_CLEANUP: &str = "matrix.push_actions_cleanup";
/// How many days a push action is kept.
pub const RETENTION_DAYS: i64 = 30;

/// How many relations deep [`resolve_thread_id`] looks for a thread.
const MAX_RELATION_HOPS: usize = 4;

/// The thread an event is in: the root of its `m.thread` relation, else [`MAIN_THREAD`].
#[must_use]
pub fn thread_id_of(event: &Value) -> String {
    let relation = event.pointer("/content/m.relates_to");
    let is_thread = relation
        .and_then(|relates| relates.get("rel_type"))
        .and_then(Value::as_str)
        == Some("m.thread");
    relation
        .and_then(|relates| relates.get("event_id"))
        .and_then(Value::as_str)
        .filter(|_root| is_thread)
        .map_or_else(|| MAIN_THREAD.to_owned(), str::to_owned)
}

/// The event a relation of `event` points at, whatever its type.
fn related_event_of(event: &Value) -> Option<&str> {
    let relation = event.pointer("/content/m.relates_to")?;
    let _rel_type: &str = relation.get("rel_type").and_then(Value::as_str)?;
    relation.get("event_id").and_then(Value::as_str)
}

/// The thread `event` counts in: [`thread_id_of`], else the thread of the event it relates to.
///
/// A reaction, edit or reference to an event inside a thread is in that
/// thread; one to the thread's root, or to a main-timeline event, is in the
/// main timeline. Relations are followed a few hops deep.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn resolve_thread_id(db: &PgPool, event: &Value) -> AppResult<String> {
    let direct = thread_id_of(event);
    if direct != MAIN_THREAD {
        return Ok(direct);
    }
    let mut parent = related_event_of(event).map(str::to_owned);
    for _hop in 0..MAX_RELATION_HOPS {
        let Some(parent_id) = parent else { break };
        let Some(link) = matrix_event_relation::get(db, &parent_id).await? else {
            break;
        };
        if link.rel_type == "m.thread" {
            return Ok(link.relates_to_id);
        }
        parent = Some(link.relates_to_id);
    }
    Ok(MAIN_THREAD.to_owned())
}

/// The action list an [`Actions`] stands for, in the form `/notifications` returns.
#[must_use]
pub fn actions_json(actions: &Actions) -> Value {
    let mut list = Vec::new();
    if actions.notify {
        list.push(json!("notify"));
    }
    if let Some(sound) = &actions.sound {
        list.push(json!({"set_tweak": "sound", "value": sound}));
    }
    if actions.highlight {
        list.push(json!({"set_tweak": "highlight"}));
    }
    Value::Array(list)
}

/// The push actions of an event, worked out before it has a stream position.
///
/// The default holds none, for an event that cannot notify.
#[derive(Debug, Default)]
pub struct Evaluation {
    /// The thread the event counts in.
    thread_id: String,
    /// The local members the event notifies or highlights.
    notified: Vec<(OwnedUserId, Actions)>,
}

impl Evaluation {
    /// Stores one row per notified member for the event `event_id` of `room_id`.
    ///
    /// `stream_ordering` is the event's position. Storing the same rows again
    /// changes nothing.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn store(
        &self,
        conn: &mut PgConnection,
        event_id: &str,
        room_id: &str,
        stream_ordering: i64,
    ) -> AppResult<()> {
        for (user_id, actions) in &self.notified {
            let list = actions_json(actions);
            let row = NewPushAction {
                event_id,
                user_id: user_id.as_str(),
                room_id,
                stream_ordering,
                notify: actions.notify,
                highlight: actions.highlight,
                thread_id: &self.thread_id,
                actions: &list,
            };
            matrix_push_action::insert(&mut *conn, &row).await?;
        }
        Ok(())
    }
}

/// Evaluates an event of `room_id` that is about to be stored.
///
/// The room is read as it is before the event. Only live events are to be
/// evaluated: not outliers, backfilled, rejected or soft-failed ones.
///
/// # Errors
///
/// A database failure, or a ruleset that cannot be read, is a [`MatrixError`].
pub async fn evaluate_new_event(
    db: &PgPool,
    server_name: &str,
    room_id: &str,
    event: EventToEvaluate<'_>,
) -> Result<Evaluation, MatrixError> {
    let mut notified = evaluate_for_room(db, server_name, event, room_id).await?;
    notified.retain(|(_, actions)| actions.notify || actions.highlight);
    let thread_id = resolve_thread_id(db, event.json).await?;
    Ok(Evaluation {
        thread_id,
        notified,
    })
}

/// Deletes the push actions older than [`RETENTION_DAYS`] days as of `now` and returns how many.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn cleanup(state: &AppState, now: DateTime<Utc>) -> AppResult<u64> {
    let cutoff = now - TimeDelta::days(RETENTION_DAYS);
    matrix_push_action::delete_older_than(&state.db, cutoff).await
}

/// The cleanup's [`PeriodicJob`] entry: [`KIND_CLEANUP`] on `matrix_background` every day.
///
/// [`periodic_jobs`](crate::jobs::scheduler::periodic_jobs) lists it.
#[must_use]
pub const fn cleanup_job() -> PeriodicJob {
    PeriodicJob {
        kind: KIND_CLEANUP,
        queue: QUEUE_MATRIX_BACKGROUND,
        every: Duration::from_hours(24),
    }
}

/// The job handler of [`KIND_CLEANUP`]: runs [`cleanup`] as of now.
///
/// A failed pass is retried; tomorrow's pass runs regardless.
pub fn handle_cleanup(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        let deleted = cleanup(&state, Utc::now())
            .await
            .job_retry("matrix push actions cleanup failed")?;
        info!(deleted, "matrix push actions cleanup");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        jobs::scheduler::periodic_jobs,
        protocols::{adapter::ProtocolAdapter as _, matrix::Matrix},
    };

    #[test]
    fn an_event_without_a_thread_relation_is_in_the_main_thread() {
        assert_eq!(thread_id_of(&json!({"content": {}})), "main");
        let reply = json!({"content": {"m.relates_to": {
            "rel_type": "m.annotation", "event_id": "$other"}}});
        assert_eq!(
            thread_id_of(&reply),
            "main",
            "other relations are not threads"
        );
        let bare = json!({"content": {"m.relates_to": {"rel_type": "m.thread"}}});
        assert_eq!(thread_id_of(&bare), "main", "a thread needs a root");
    }

    #[test]
    fn a_thread_event_is_in_the_thread_of_its_root() {
        let event = json!({"content": {"m.relates_to": {
            "rel_type": "m.thread", "event_id": "$root"}}});
        assert_eq!(thread_id_of(&event), "$root");
    }

    #[test]
    fn the_related_event_is_the_target_of_any_typed_relation() {
        let reaction = json!({"content": {"m.relates_to": {
            "rel_type": "m.annotation", "event_id": "$msg", "key": "x"}}});
        assert_eq!(related_event_of(&reaction), Some("$msg"));
        let reply = json!({"content": {"m.relates_to": {
            "m.in_reply_to": {"event_id": "$msg"}}}});
        assert_eq!(
            related_event_of(&reply),
            None,
            "a rich reply is no relation"
        );
        assert_eq!(related_event_of(&json!({"content": {}})), None);
    }

    #[test]
    fn actions_list_notify_sound_and_highlight_in_the_spec_form() {
        let actions = Actions {
            notify: true,
            highlight: true,
            sound: Some("default".to_owned()),
        };
        assert_eq!(
            actions_json(&actions),
            json!([
                "notify",
                {"set_tweak": "sound", "value": "default"},
                {"set_tweak": "highlight"}
            ])
        );
        let plain = Actions {
            notify: true,
            ..Actions::default()
        };
        assert_eq!(actions_json(&plain), json!(["notify"]));
    }

    #[test]
    fn the_cleanup_runs_daily_on_the_background_queue() {
        let job = cleanup_job();
        assert_eq!(job.kind, KIND_CLEANUP);
        assert_eq!(job.queue, "matrix_background");
        assert_eq!(job.every, Duration::from_hours(24));
    }

    #[test]
    fn the_cleanup_is_scheduled_and_its_handler_is_registered() {
        assert!(
            periodic_jobs().contains(&cleanup_job()),
            "the cleanup is on the periodic schedule"
        );
        let registered = Matrix
            .job_handlers()
            .iter()
            .any(|&(kind, _)| kind == KIND_CLEANUP);
        assert!(registered, "the cleanup handler");
    }
}
