//! Who may report what: the visibility rules behind the report endpoints.

use serde_json::Value;

use crate::{
    error::AppResult,
    models::{matrix_event::MatrixEvent, matrix_room_access as facts, matrix_room_state},
    state::AppState,
};

/// The history visibility of a room that never set one.
const DEFAULT_VISIBILITY: &str = "shared";

/// The event type of a membership change.
const MEMBER_TYPE: &str = "m.room.member";

/// Whether a user may read an event, from the facts that decide it.
///
/// `visibility` is the room's `history_visibility` at the event, `at_event`
/// the user's membership at the event and `now` their membership today, each
/// `None` when unset. Anyone reads a `world_readable` room; a user who was
/// joined at the event reads it; one who was invited reads it under `invited`
/// or `shared`; a user joined today also reads `shared` history from before
/// they joined.
pub(super) fn event_visible(
    visibility: Option<&str>,
    at_event: Option<&str>,
    now: Option<&str>,
) -> bool {
    let visibility = visibility.unwrap_or(DEFAULT_VISIBILITY);
    if visibility == "world_readable" {
        return true;
    }
    if at_event == Some("join") {
        return true;
    }
    if at_event == Some("invite") {
        return matches!(visibility, "invited" | "shared");
    }
    visibility == DEFAULT_VISIBILITY && now == Some("join")
}

/// Whether `user_id` may read `event` of its room.
///
/// A user always reads the membership events about themselves.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn can_see_event(
    state: &AppState,
    user_id: &str,
    event: &MatrixEvent,
) -> AppResult<bool> {
    if event.kind == MEMBER_TYPE && event.state_key.as_deref() == Some(user_id) {
        return Ok(true);
    }
    let visibility =
        facts::history_visibility_at(&state.db, &event.room_id, event.stream_ordering).await?;
    let at_event =
        facts::membership_at(&state.db, &event.room_id, user_id, event.stream_ordering).await?;
    let now = facts::current_membership(&state.db, &event.room_id, user_id).await?;
    Ok(event_visible(
        visibility.as_deref(),
        at_event.as_deref(),
        now.as_deref(),
    ))
}

/// Whether `user_id` may report the room.
///
/// It must exist here, and the user must have been joined to it or it must be
/// public.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn can_report_room(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    if !facts::room_exists(&state.db, room_id).await? {
        return Ok(false);
    }
    if facts::ever_joined(&state.db, room_id, user_id).await? {
        return Ok(true);
    }
    let rules =
        matrix_room_state::current_state_event(&state.db, room_id, "m.room.join_rules", "").await?;
    Ok(rules.is_some_and(|event| {
        event
            .json
            .pointer("/content/join_rule")
            .and_then(Value::as_str)
            == Some("public")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `world_readable` shows everything to everyone.
    #[test]
    fn world_readable_is_visible_to_all() {
        assert!(
            event_visible(Some("world_readable"), None, None),
            "stranger"
        );
        assert!(
            event_visible(Some("world_readable"), Some("leave"), Some("ban")),
            "banned user"
        );
    }

    /// A user joined at the event reads it under every other setting.
    #[test]
    fn joined_at_the_event_is_visible() {
        for setting in [None, Some("shared"), Some("invited"), Some("joined")] {
            assert!(
                event_visible(setting, Some("join"), None),
                "joined at the event reads it"
            );
        }
    }

    /// An invitee reads `invited` and `shared` history but not `joined`.
    #[test]
    fn invitees_read_invited_and_shared() {
        assert!(
            event_visible(Some("invited"), Some("invite"), None),
            "invited"
        );
        assert!(
            event_visible(Some("shared"), Some("invite"), None),
            "shared"
        );
        assert!(
            !event_visible(Some("joined"), Some("invite"), None),
            "joined"
        );
    }

    /// Shared history is open to a current member, other settings are not.
    #[test]
    fn shared_history_is_open_to_current_members() {
        assert!(event_visible(None, None, Some("join")), "default is shared");
        assert!(
            event_visible(Some("shared"), Some("leave"), Some("join")),
            "rejoined"
        );
        assert!(
            !event_visible(Some("joined"), None, Some("join")),
            "joined-only"
        );
        assert!(
            !event_visible(Some("invited"), None, Some("join")),
            "invited-only"
        );
    }

    /// Strangers and people who left read nothing that is not world readable.
    #[test]
    fn strangers_and_leavers_read_nothing() {
        assert!(!event_visible(None, None, None), "stranger");
        assert!(
            !event_visible(Some("shared"), Some("leave"), Some("leave")),
            "left"
        );
        assert!(!event_visible(Some("shared"), None, Some("ban")), "banned");
    }
}
