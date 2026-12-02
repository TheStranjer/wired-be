//! The unread notification counts of a joined room: `unread_notifications`.
//!
//! The counts come from `matrix_event_push_actions`, the rows after the user's
//! latest `m.read` or `m.read.private` receipt
//! ([`unread_counts`](crate::models::matrix_push_action::unread_counts)). With
//! the `unread_thread_notifications` filter on, `unread_notifications` counts
//! the room's main timeline only and `unread_thread_notifications` counts each
//! thread that has unread notifications, by the ID of its root; otherwise
//! `unread_notifications` counts every thread together. Shape follows
//! Synapse's `_generate_room_entry`.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use crate::{
    matrix::{error::MatrixError, sync::context::SyncContext},
    models::matrix_push_action::{self, MAIN_THREAD},
};

/// A notification count and a highlight count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Count {
    /// Unread events that notify.
    notification_count: i64,
    /// Unread events that are highlighted.
    highlight_count: i64,
}

impl Count {
    /// This count with `other` added.
    const fn plus(self, other: Self) -> Self {
        Self {
            notification_count: self
                .notification_count
                .saturating_add(other.notification_count),
            highlight_count: self.highlight_count.saturating_add(other.highlight_count),
        }
    }

    /// The count as the spec's `unread_notifications` object.
    fn to_json(self) -> Value {
        json!({
            "notification_count": self.notification_count,
            "highlight_count": self.highlight_count,
        })
    }
}

/// The unread counts of one room.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RoomCounts {
    /// Every thread together.
    all: Count,
    /// The main timeline.
    main: Count,
    /// Each thread with unread notifications, by the ID of its root.
    threads: BTreeMap<String, Count>,
}

impl RoomCounts {
    /// Adds the counts of one thread.
    fn add(&mut self, thread_id: &str, count: Count) {
        self.all = self.all.plus(count);
        if thread_id == MAIN_THREAD {
            self.main = self.main.plus(count);
        } else {
            let _old: Option<Count> = self.threads.insert(thread_id.to_owned(), count);
        }
    }

    /// The fields to add to the room's entry in the response.
    ///
    /// `unread_notifications` is always there; `unread_thread_notifications`
    /// only when `threaded` and some thread has unread notifications.
    pub(super) fn entry_fields(&self, threaded: bool) -> Map<String, Value> {
        let mut fields = Map::new();
        if !threaded {
            drop(fields.insert("unread_notifications".to_owned(), self.all.to_json()));
            return fields;
        }
        drop(fields.insert("unread_notifications".to_owned(), self.main.to_json()));
        let threads: Map<String, Value> = self
            .threads
            .iter()
            .filter(|(_root, count)| **count != Count::default())
            .map(|(root, count)| (root.clone(), count.to_json()))
            .collect();
        if !threads.is_empty() {
            drop(fields.insert(
                "unread_thread_notifications".to_owned(),
                Value::Object(threads),
            ));
        }
        fields
    }
}

/// The unread counts of the requesting user in each of `room_ids`.
///
/// A room with nothing unread is absent from the answer; its counts are
/// [`RoomCounts::default`].
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails.
pub(super) async fn room_counts(
    ctx: &SyncContext<'_>,
    room_ids: &[String],
) -> Result<HashMap<String, RoomCounts>, MatrixError> {
    let rows = matrix_push_action::unread_counts(&ctx.state.db, ctx.user_id, room_ids).await?;
    let mut counts: HashMap<String, RoomCounts> = HashMap::new();
    for row in rows {
        counts.entry(row.room_id).or_default().add(
            &row.thread_id,
            Count {
                notification_count: row.notification_count,
                highlight_count: row.highlight_count,
            },
        );
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A count of `notifications` notifications and `highlights` highlights.
    const fn count(notifications: i64, highlights: i64) -> Count {
        Count {
            notification_count: notifications,
            highlight_count: highlights,
        }
    }

    #[test]
    fn a_room_without_counts_reports_zero() {
        assert_eq!(
            RoomCounts::default().entry_fields(false)["unread_notifications"],
            json!({"notification_count": 0, "highlight_count": 0})
        );
    }

    #[test]
    fn without_the_thread_filter_every_thread_counts_in_the_room() {
        let mut room = RoomCounts::default();
        room.add("main", count(2, 1));
        room.add("$root", count(3, 0));

        let fields = room.entry_fields(false);

        assert_eq!(
            fields["unread_notifications"],
            json!({"notification_count": 5, "highlight_count": 1})
        );
        assert!(!fields.contains_key("unread_thread_notifications"));
    }

    #[test]
    fn with_the_thread_filter_the_room_counts_main_and_threads_count_apart() {
        let mut room = RoomCounts::default();
        room.add("main", count(2, 1));
        room.add("$root", count(3, 0));

        let fields = room.entry_fields(true);

        assert_eq!(
            fields["unread_notifications"],
            json!({"notification_count": 2, "highlight_count": 1})
        );
        assert_eq!(
            fields["unread_thread_notifications"],
            json!({"$root": {"notification_count": 3, "highlight_count": 0}})
        );
    }

    #[test]
    fn a_thread_with_nothing_unread_is_left_out_of_the_thread_counts() {
        let mut room = RoomCounts::default();
        room.add("$quiet", count(0, 0));
        room.add("$busy", count(1, 1));

        let fields = room.entry_fields(true);
        assert_eq!(
            fields["unread_thread_notifications"],
            json!({"$busy": {"notification_count": 1, "highlight_count": 1}})
        );

        let mut only_quiet = RoomCounts::default();
        only_quiet.add("$quiet", count(0, 0));
        assert!(
            !only_quiet
                .entry_fields(true)
                .contains_key("unread_thread_notifications")
        );
    }

    #[test]
    fn with_the_thread_filter_and_no_threads_the_thread_object_is_left_out() {
        let fields = RoomCounts::default().entry_fields(true);
        assert!(fields.contains_key("unread_notifications"));
        assert!(!fields.contains_key("unread_thread_notifications"));
    }
}
