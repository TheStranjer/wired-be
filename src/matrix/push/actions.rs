//! Push actions: recording which events notify which local users.
//!
//! The persist pipeline queues one [`KIND_EVALUATE`] job per accepted live
//! event on `matrix_background` ([`schedule`]), so a send does not wait for
//! push rules. [`handle_evaluate`] runs [`evaluate_for_room`] for the event
//! and stores a `matrix_event_push_actions` row ([`crate::models::matrix_push_action`])
//! for each local member it notifies or highlights. `/sync` counts the rows
//! after a user's latest read receipt, and `GET /notifications` lists them.
//!
//! The rows appear a moment after the event does, so a `/sync` that returns
//! the event right away may carry counts that do not include it yet; the next
//! sync that returns the room does. A daily job ([`KIND_CLEANUP`]) deletes
//! rows older than [`RETENTION_DAYS`] days. Reference:
//! `synapse/storage/databases/main/event_push_actions.py`.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::info;

use super::evaluate::{Actions, evaluate_for_room};
use crate::{
    error::AppResult,
    jobs::{
        AttemptInfo, HandlerFuture, JobError, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        enqueue_keyed, parse_args, scheduler::PeriodicJob,
    },
    models::{
        job::NewJob,
        matrix_event::{self, MatrixEvent},
        matrix_event_relation,
        matrix_push_action::{self, MAIN_THREAD, NewPushAction},
    },
    state::AppState,
};

/// The job kind that evaluates one event, handled by [`handle_evaluate`].
pub const KIND_EVALUATE: &str = "matrix.push_actions";
/// The job kind of the daily cleanup, handled by [`handle_cleanup`].
pub const KIND_CLEANUP: &str = "matrix.push_actions_cleanup";
/// How many days a push action is kept.
pub const RETENTION_DAYS: i64 = 30;

/// How many relations deep [`resolve_thread_id`] looks for a thread.
const MAX_RELATION_HOPS: usize = 4;

/// The name of the evaluation job in the text of a failure.
const EVALUATE_JOB: &str = "Matrix push evaluation";

/// The `{event_id}` argument of the evaluation job.
#[derive(Debug, Deserialize)]
struct EvaluateArgs {
    /// The event to evaluate.
    event_id: String,
}

/// Queues the evaluation of `event_id` on `matrix_background`.
///
/// The job is keyed by the event, so an event is queued once at a time. A
/// failed enqueue is logged, not returned: the event is stored either way, and
/// missing rows only mean a missing notification count.
pub async fn schedule(state: &AppState, event_id: &str) {
    let key = format!("matrix_push_actions:{event_id}");
    let request = NewJob {
        queue: QUEUE_MATRIX_BACKGROUND,
        kind: KIND_EVALUATE,
        args: json!({ "event_id": event_id }),
        run_at: None,
        max_attempts: None,
        unique_key: Some(&key),
    };
    drop(enqueue_keyed(&state.db, request, "Matrix push evaluation").await);
}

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

/// Whether the event moves the room and so can notify: it is live, not rejected or soft-failed.
const fn is_live(event: &MatrixEvent) -> bool {
    !event.outlier
        && event.rejected_reason.is_none()
        && !event.soft_failed
        && event.stream_ordering > 0
}

/// Evaluates the stored event `event_id` and stores a row for each local member it notifies.
///
/// Returns how many rows the event produced. An event that is not live (an
/// outlier, backfilled, rejected or soft-failed) produces none.
///
/// # Errors
///
/// [`JobError::Discard`] when the event is not stored or Matrix is off;
/// [`JobError::Retry`] on a database failure or a ruleset that cannot be read.
pub async fn evaluate_event(state: &AppState, event_id: &str) -> Result<usize, JobError> {
    let matrix = state.matrix.as_deref().ok_or_else(|| {
        JobError::Discard(format!("{EVALUATE_JOB} ran while Matrix is not enabled"))
    })?;
    let stored = matrix_event::get(&state.db, event_id)
        .await
        .job_retry(EVALUATE_JOB)?;
    let Some(event) = stored else {
        return Err(JobError::Discard(format!(
            "{EVALUATE_JOB} names {event_id}, which is not stored"
        )));
    };
    if !is_live(&event) {
        return Ok(0);
    }
    let evaluated = evaluate_for_room(
        &state.db,
        matrix.signing_key.server_name.as_str(),
        &event,
        &event.room_id,
    )
    .await
    .job_retry(EVALUATE_JOB)?;
    let thread_id = resolve_thread_id(&state.db, &event.json)
        .await
        .job_retry(EVALUATE_JOB)?;
    let mut conn = state.db.acquire().await.job_retry(EVALUATE_JOB)?;
    let mut stored_rows: usize = 0;
    for (user_id, actions) in evaluated {
        if !actions.notify && !actions.highlight {
            continue;
        }
        let list = actions_json(&actions);
        matrix_push_action::insert(
            &mut conn,
            &NewPushAction {
                event_id: &event.event_id,
                user_id: user_id.as_str(),
                room_id: &event.room_id,
                stream_ordering: event.stream_ordering,
                notify: actions.notify,
                highlight: actions.highlight,
                thread_id: &thread_id,
                actions: &list,
            },
        )
        .await
        .job_retry(EVALUATE_JOB)?;
        stored_rows = stored_rows.saturating_add(1);
    }
    Ok(stored_rows)
}

/// The [`JobRegistry`](crate::jobs::JobRegistry) handler for [`KIND_EVALUATE`].
///
/// An event that is gone is [`JobError::Discard`]; a failed read or write is
/// [`JobError::Retry`], and a retry stores the same rows again harmlessly.
pub fn handle_evaluate(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let args = parse_args::<EvaluateArgs>(&args, EVALUATE_JOB)?;
        let rows = evaluate_event(&state, &args.event_id).await?;
        info!(event_id = %args.event_id, rows, "matrix push actions stored");
        Ok(())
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
    fn the_cleanup_is_scheduled_and_both_handlers_are_registered() {
        assert!(
            periodic_jobs().contains(&cleanup_job()),
            "the cleanup is on the periodic schedule"
        );
        let kinds: Vec<&str> = Matrix
            .job_handlers()
            .iter()
            .map(|&(kind, _)| kind)
            .collect();
        assert!(kinds.contains(&KIND_EVALUATE), "the evaluation handler");
        assert!(kinds.contains(&KIND_CLEANUP), "the cleanup handler");
    }
}
