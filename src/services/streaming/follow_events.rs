//! Pleroma's `pleroma:follow_relationships_update`: the live push that a
//! follow changed state.
//!
//! The reference is Pleroma's `Pleroma.FollowingRelationship` (`after_update`
//! hands the row to `Streamer.stream("follow_relationship", …)`) and
//! `StreamerView`'s `follow_relationships_update.json`. Soapbox reads the
//! event to move a relationship from `requested` to `following` without
//! re-fetching `/api/v1/accounts/relationships`. The follower is the only
//! audience, as in Pleroma's `user_topic = "user:#{item.follower.id}"`.

use serde_json::{Value, json};
use tracing::warn;

use crate::{
    error::AppResult,
    models::{
        follow::{Follow, FollowState},
        user::{self, User},
    },
    state::AppState,
    streaming::hub::{Audience, StreamEvent},
};

/// The `state` a follow-relationship update reports, spelled as Pleroma does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpdate {
    /// The follow was created and waits for the followee's answer.
    Pending,
    /// The follow was granted.
    Accept,
    /// The follow was refused or revoked, and its row is gone.
    Reject,
}

impl FollowUpdate {
    /// The update a stored row's state stands for.
    #[must_use]
    pub const fn of(state: FollowState) -> Self {
        match state {
            FollowState::Pending => Self::Pending,
            FollowState::Accepted => Self::Accept,
            FollowState::Rejected => Self::Reject,
        }
    }

    /// The wire spelling of the state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "follow_pending",
            Self::Accept => "follow_accept",
            Self::Reject => "follow_reject",
        }
    }
}

/// Publish `pleroma:follow_relationships_update` for `follow`'s state change.
///
/// The event rides the follower's one `user:{follower}` stream with the
/// follower as the whole [`Audience::Users`], and carries its payload as the
/// JSON text Pleroma ships: the `state`, and both accounts' id and counts as
/// they stand now, so the counts read after the write that changed the state.
/// The followee's counts are reported as 0 when that account hides its
/// followers or follows (or their counts), as Pleroma's view does.
///
/// A follower this instance does not own has no socket here, so it publishes
/// nothing. Best-effort like the other emitters: the row is already
/// committed, so a failed read is a log line and nothing published.
pub async fn follow_relationship_updated(state: &AppState, follow: &Follow, update: FollowUpdate) {
    let (maker, target) = match read_pair(state, follow).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return,
        Err(err) => {
            warn!(
                follow = %follow.id,
                %err,
                "follow relationship stream event skipped: reading the accounts failed"
            );
            return;
        }
    };
    if !maker.local.get() {
        return;
    }
    state.hub.publish(StreamEvent {
        streams: vec![format!("user:{}", maker.id)],
        event: "pleroma:follow_relationships_update".to_owned(),
        payload: Some(payload(update, &maker, &target).to_string()),
        audience: Audience::Users(vec![maker.id]),
        render: None,
        local_only: false,
    });
}

/// The follower and the followee of `follow` as they stand now, or `None`
/// when either account is gone.
async fn read_pair(state: &AppState, follow: &Follow) -> AppResult<Option<(User, User)>> {
    let Some(maker) = user::get_by_id(&state.db, follow.follower_id).await? else {
        return Ok(None);
    };
    let Some(target) = user::get_by_id(&state.db, follow.followee_id).await? else {
        return Ok(None);
    };
    Ok(Some((maker, target)))
}

/// The event's payload object: Pleroma's exact shape.
///
/// `maker` is the follower and `target` the followed account.
fn payload(update: FollowUpdate, maker: &User, target: &User) -> Value {
    let hides_followers = target.hide_followers.get() || target.hide_followers_count.get();
    let hides_follows = target.hide_follows.get() || target.hide_follows_count.get();
    json!({
        "state": update.as_str(),
        "follower": {
            "id": maker.id.to_string(),
            "follower_count": maker.followers_count,
            "following_count": maker.following_count,
        },
        "following": {
            "id": target.id.to_string(),
            "follower_count": if hides_followers { 0 } else { target.followers_count },
            "following_count": if hides_follows { 0 } else { target.following_count },
        },
    })
}

#[cfg(test)]
mod tests {
    use crate::{
        config::TEST_BASE_URL,
        models::follow,
        services::streaming::test_support::{
            assert_empty, emitted, local_user, remote_user, user_stream,
        },
        test_support::app_state,
    };

    use super::*;

    /// Parses an event's payload text.
    fn parsed(event: &StreamEvent) -> Value {
        serde_json::from_str(
            event
                .payload
                .as_deref()
                .expect("the event carries a payload"),
        )
        .expect("the payload is JSON")
    }

    #[test]
    fn the_states_spell_as_pleroma_does() {
        assert_eq!(FollowUpdate::Pending.as_str(), "follow_pending");
        assert_eq!(FollowUpdate::Accept.as_str(), "follow_accept");
        assert_eq!(FollowUpdate::Reject.as_str(), "follow_reject");
        assert_eq!(
            FollowUpdate::of(FollowState::Pending),
            FollowUpdate::Pending
        );
        assert_eq!(
            FollowUpdate::of(FollowState::Accepted),
            FollowUpdate::Accept
        );
        assert_eq!(
            FollowUpdate::of(FollowState::Rejected),
            FollowUpdate::Reject
        );
    }

    #[tokio::test]
    async fn an_accepted_follow_publishes_to_the_follower_alone_with_the_counts() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let row = follow::follow(&pool, TEST_BASE_URL, &alice, &bob)
            .await
            .expect("the follow writes");
        let mut rx = state.hub.subscribe();

        follow_relationship_updated(&state, &row, FollowUpdate::of(row.state)).await;

        let event = emitted(&mut rx).await;
        assert_eq!(event.event, "pleroma:follow_relationships_update");
        assert_eq!(event.streams, vec![user_stream(alice.id)], "follower only");
        assert_eq!(event.audience, Audience::Users(vec![alice.id]));
        assert!(event.render.is_none(), "the payload is the whole entity");
        assert!(!event.local_only);
        assert_eq!(
            parsed(&event),
            json!({
                "state": "follow_accept",
                "follower": {
                    "id": alice.id.to_string(),
                    "follower_count": 0,
                    "following_count": 1,
                },
                "following": {
                    "id": bob.id.to_string(),
                    "follower_count": 1,
                    "following_count": 0,
                },
            }),
            "Pleroma's payload with the counts after the change"
        );
        assert_empty(&mut rx);
    }

    #[tokio::test]
    async fn a_pending_follow_reports_follow_pending_with_unmoved_counts() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);
        let alice = local_user(&pool, "alice").await;
        let mirror = remote_user(&pool, "carol").await;
        let row = follow::follow(&pool, TEST_BASE_URL, &alice, &mirror)
            .await
            .expect("the follow writes");
        assert_eq!(row.state, FollowState::Pending, "a remote target waits");
        let mut rx = state.hub.subscribe();

        follow_relationship_updated(&state, &row, FollowUpdate::of(row.state)).await;

        let value = parsed(&emitted(&mut rx).await);
        assert_eq!(value["state"], "follow_pending");
        assert_eq!(value["follower"]["following_count"], 0, "nothing counted");
        assert_eq!(value["following"]["follower_count"], 0, "nothing counted");
    }

    #[tokio::test]
    async fn a_removed_follow_reports_follow_reject_with_the_counts_stepped_down() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let row = follow::follow(&pool, TEST_BASE_URL, &alice, &bob)
            .await
            .expect("the follow writes");
        let removed = follow::reject(&pool, row.id)
            .await
            .expect("the follow is rejected");
        let mut rx = state.hub.subscribe();

        follow_relationship_updated(&state, &removed, FollowUpdate::Reject).await;

        let value = parsed(&emitted(&mut rx).await);
        assert_eq!(value["state"], "follow_reject");
        assert_eq!(value["follower"]["following_count"], 0);
        assert_eq!(value["following"]["follower_count"], 0);
    }

    #[tokio::test]
    async fn a_followee_hiding_its_counts_reports_zeros() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);
        let alice = local_user(&pool, "alice").await;
        let carol = local_user(&pool, "carol").await;
        let dave = local_user(&pool, "dave").await;
        let row = follow::follow(&pool, TEST_BASE_URL, &alice, &carol)
            .await
            .expect("the follow writes");
        let _other = follow::follow(&pool, TEST_BASE_URL, &carol, &dave)
            .await
            .expect("carol follows dave");
        let mut rx = state.hub.subscribe();

        for (hide_followers, hide_follows_count) in [(true, false), (false, true)] {
            let _hidden = sqlx::query(
                "UPDATE users SET hide_followers = $2, hide_follows_count = $3 WHERE id = $1",
            )
            .bind(carol.id)
            .bind(hide_followers)
            .bind(hide_follows_count)
            .execute(&pool)
            .await
            .expect("the privacy flags write");
            follow_relationship_updated(&state, &row, FollowUpdate::Accept).await;
            let value = parsed(&emitted(&mut rx).await);
            let expected_followers = i32::from(!hide_followers);
            let expected_following = i32::from(!hide_follows_count);
            assert_eq!(
                value["following"]["follower_count"], expected_followers,
                "follower_count is zeroed only when followers are hidden"
            );
            assert_eq!(
                value["following"]["following_count"], expected_following,
                "following_count is zeroed only when follows are hidden"
            );
            assert_eq!(
                value["follower"]["following_count"], 1,
                "the follower's own counts are never hidden"
            );
        }
    }

    #[tokio::test]
    async fn a_remote_follower_publishes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);
        let mirror = remote_user(&pool, "carol").await;
        let bob = local_user(&pool, "bob").await;
        let row = follow::follow(&pool, TEST_BASE_URL, &mirror, &bob)
            .await
            .expect("the follow writes");
        let mut rx = state.hub.subscribe();

        follow_relationship_updated(&state, &row, FollowUpdate::Accept).await;

        assert_empty(&mut rx);
    }
}
