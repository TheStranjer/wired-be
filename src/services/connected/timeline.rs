//! The stored ranking a Connected feed is paged from.
//!
//! Ranking moves every few seconds, so paging a live ranking would repeat and
//! skip posts. [`build`] ranks once and stores the ordered ids, their reasons
//! and their details under a token; [`load`] reads them back for
//! [`SNAPSHOT_TTL_MINUTES`].

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use super::{
    candidates,
    features::Features,
    learning::Heads,
    score::{self, Ranked},
};
use crate::{
    entities::status::Reason,
    error::{AppError, AppResult},
    models::{
        connected_model,
        connected_preferences::{self, Consent},
        connected_weights,
        user::User,
    },
    services::runtime_config::connected_settings,
    state::AppState,
    util::id::new_id,
};

/// Most posts one snapshot ranks.
pub const SNAPSHOT_SIZE: usize = 200;
/// How long a snapshot stays readable, in minutes.
pub const SNAPSHOT_TTL_MINUTES: i64 = 15;

/// Stores one ranking.
const INSERT_SQL: &str = "INSERT INTO connected_snapshots \
     (token, user_id, status_ids, reasons, details) VALUES ($1, $2, $3, $4, $5)";

/// Reads a ranking its owner `$2` made less than `$3` minutes ago.
const SELECT_SQL: &str = "SELECT status_ids, reasons, details FROM connected_snapshots \
     WHERE token = $1 AND user_id = $2 AND created_at > now() - make_interval(mins => $3::int)";

/// The `status_ids`, `reasons` and `details` of one row.
type StoredRow = (Vec<Uuid>, serde_json::Value, Option<serde_json::Value>);

/// What one placed post was ranked with, as `details` stores it.
///
/// The short field names are the storage format.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct PlacedDetails {
    /// The features.
    f: Features,
    /// Whether the post filled an exploration slot.
    x: bool,
    /// The score before author diversity.
    s: f64,
}

/// One stored ranking.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// The name the pages of this ranking are asked for by.
    pub token: Uuid,
    /// The posts in feed order, each with its reasons and details.
    pub ranked: Vec<Ranked>,
}

/// Ranks `viewer`'s feed now and stores it under a new token.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`], reasons or details
/// that do not encode as [`AppError::Internal`].
pub async fn build(state: &AppState, viewer: &User) -> AppResult<Snapshot> {
    let weights = connected_weights::get(&state.db, viewer.id).await?;
    let gathered = candidates::load(&state.db, viewer).await?;
    let learned = learned_model(state, viewer).await?;
    let ranked = score::rank(
        &gathered,
        &weights,
        Utc::now(),
        SNAPSHOT_SIZE,
        learned.as_ref(),
    );
    let token = new_id();
    let status_ids: Vec<Uuid> = ranked.iter().map(|post| post.status_id).collect();
    let reasons: Vec<&[Reason]> = ranked.iter().map(|post| post.reasons.as_slice()).collect();
    let encoded =
        serde_json::to_value(reasons).map_err(|err| AppError::Internal(err.to_string()))?;
    let details: Vec<PlacedDetails> = ranked
        .iter()
        .map(|post| PlacedDetails {
            f: post.features,
            x: post.is_exploration,
            s: post.score,
        })
        .collect();
    let encoded_details =
        serde_json::to_value(details).map_err(|err| AppError::Internal(err.to_string()))?;
    sqlx::query(INSERT_SQL)
        .bind(token)
        .bind(viewer.id)
        .bind(&status_ids)
        .bind(encoded)
        .bind(encoded_details)
        .execute(&state.db)
        .await
        .map(drop)?;
    debug!(
        viewer = %viewer.id,
        candidates = gathered.len(),
        placed = ranked.len(),
        "snapshot built"
    );
    Ok(Snapshot { token, ranked })
}

/// The learned heads that rank `viewer`'s feed, `None` for the hand weights.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
async fn learned_model(state: &AppState, viewer: &User) -> AppResult<Option<Heads>> {
    Ok(learned_choice(state, viewer)
        .await?
        .inspect(|_| debug!(viewer = %viewer.id, "ranking: learned"))
        .inspect_err(|reason| debug!(viewer = %viewer.id, reason, "ranking: hand weights"))
        .ok())
}

/// The activated heads for `viewer`, or why the hand weights rank instead.
///
/// The admin's switch must be on, the viewer in the learning tier and a model
/// activated.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
async fn learned_choice(state: &AppState, viewer: &User) -> AppResult<Result<Heads, &'static str>> {
    if !connected_settings(&state.db).await?.learned_ranking {
        return Ok(Err("learned ranking is off"));
    }
    let consent = connected_preferences::get(&state.db, viewer.id)
        .await?
        .consent;
    if consent != Some(Consent::Learning) {
        return Ok(Err("the viewer is not in the learning tier"));
    }
    let active = connected_model::active(&state.db).await?;
    Ok(active
        .map(|(heads, _)| heads)
        .ok_or("no model is activated"))
}

/// The live snapshot `token` of `viewer`, or `None` when unknown, foreign or expired.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`], stored reasons or
/// details that do not decode as [`AppError::Internal`].
pub async fn load(pool: &PgPool, viewer_id: Uuid, token: Uuid) -> AppResult<Option<Snapshot>> {
    let row: Option<StoredRow> = sqlx::query_as(SELECT_SQL)
        .bind(token)
        .bind(viewer_id)
        .bind(SNAPSHOT_TTL_MINUTES)
        .fetch_optional(pool)
        .await?;
    let Some((status_ids, encoded, encoded_details)) = row else {
        debug!(viewer = %viewer_id, "snapshot expired");
        return Ok(None);
    };
    let decoded: Vec<Vec<Reason>> = serde_json::from_value(encoded)
        .map_err(|err| AppError::Internal(format!("snapshot reasons do not decode: {err}")))?;
    let details = decode_details(encoded_details, status_ids.len())?;
    let ranked = status_ids
        .into_iter()
        .zip(decoded)
        .zip(details)
        .map(|((status_id, reasons), placed)| Ranked {
            status_id,
            reasons,
            features: placed.f,
            is_exploration: placed.x,
            score: placed.s,
        })
        .collect();
    Ok(Some(Snapshot { token, ranked }))
}

/// The stored details of `posts` posts, or blank ones when the row has none that fit.
///
/// # Errors
///
/// Stored details of another shape arrive as [`AppError::Internal`].
fn decode_details(
    encoded: Option<serde_json::Value>,
    posts: usize,
) -> AppResult<Vec<PlacedDetails>> {
    let stored: Vec<PlacedDetails> = encoded
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| AppError::Internal(format!("snapshot details do not decode: {err}")))?
        .unwrap_or_default();
    Ok(if stored.len() == posts {
        stored
    } else {
        vec![PlacedDetails::default(); posts]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            connected_model::TrainingRecord,
            connected_preferences::{ConnectedPreferences, put},
            connected_served,
            favourite::favourite,
            follow::follow,
            status::{NewStatus, insert},
        },
        services::connected::{features::FEATURE_COUNT, learning::Head},
        test_fixtures::local_user,
        test_support::app_state,
    };

    /// A public post of `text` by `author`, answering its id.
    async fn post(pool: &PgPool, author: &User, text: &str) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, text))
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// The stored ranking reads back in order, each post with its reasons.
    #[tokio::test]
    async fn build_stores_ids_and_reasons_in_order() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        follow(&pool, TEST_BASE_URL, &alice, &bob)
            .await
            .map(drop)
            .expect("the follow stores");
        let followed = post(&pool, &bob, "from bob").await;
        let stranger = post(&pool, &carol, "from carol").await;
        favourite(&pool, TEST_BASE_URL, carol.id, followed)
            .await
            .map(drop)
            .expect("the favourite stores");

        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");

        let order: Vec<Uuid> = built.ranked.iter().map(|placed| placed.status_id).collect();
        assert_eq!(order, vec![followed, stranger], "the engaged post leads");
        assert_eq!(
            built
                .ranked
                .first()
                .and_then(|placed| placed.reasons.first()),
            Some(&Reason::Followed),
            "the followed author's post says so first"
        );
        let loaded = read(&pool, &alice, built.token)
            .await
            .expect("the snapshot is there");
        assert_eq!(loaded.token, built.token, "the same snapshot");
        assert_eq!(loaded.ranked.len(), built.ranked.len(), "every post");
        for (stored, ranked) in loaded.ranked.iter().zip(&built.ranked) {
            assert_same(stored, ranked);
        }
        let followed_flag = loaded
            .ranked
            .first()
            .and_then(|placed| placed.features.get(6))
            .copied();
        assert!(
            followed_flag.is_some_and(|flag| (flag - 1.0).abs() < 1e-9),
            "the followed flag is stored"
        );
    }

    /// Alice's pool: followed bob's favourited post, then stranger carol's post.
    ///
    /// The hand weights put bob's first.
    async fn two_posts(pool: &PgPool) -> (User, [Uuid; 2]) {
        let alice = local_user(pool, "alice").await;
        let bob = local_user(pool, "bob").await;
        let carol = local_user(pool, "carol").await;
        follow(pool, TEST_BASE_URL, &alice, &bob)
            .await
            .map(drop)
            .expect("the follow stores");
        let followed = post(pool, &bob, "from bob").await;
        let stranger = post(pool, &carol, "from carol").await;
        favourite(pool, TEST_BASE_URL, carol.id, followed)
            .await
            .map(drop)
            .expect("the favourite stores");
        (alice, [followed, stranger])
    }

    /// Activates a model that expects followed authors' posts to be refused.
    async fn activate_model(pool: &PgPool) {
        let even = Head {
            bias: 0.0,
            weights: [0.0; FEATURE_COUNT],
        };
        let wary = Head {
            weights: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0],
            ..even
        };
        let heads = Heads {
            like: even,
            reply: even,
            boost: even,
            show_less: wary,
            dwell: even,
        };
        let record = TrainingRecord {
            trained_at: Utc::now(),
            examples: 2500,
            positives: 60,
            auc_model: Some(0.75),
            auc_baseline: Some(0.5),
            activated: true,
        };
        connected_model::insert(pool, &record, Some(&heads))
            .await
            .map(drop)
            .expect("the model stores");
    }

    /// Stores the admin's learned ranking switch as on.
    async fn switch_on(pool: &PgPool) {
        sqlx::query(
            "INSERT INTO config_entries (group_name, key, value)
             VALUES (':wired', ':connected', '{\"learned_ranking\": true}'::jsonb)",
        )
        .execute(pool)
        .await
        .map(drop)
        .expect("the switch stores");
    }

    /// Stores `consent` as `viewer`'s choice.
    async fn choose(pool: &PgPool, viewer: &User, consent: Consent) {
        let prefs = ConnectedPreferences {
            consent: Some(consent),
            ..ConnectedPreferences::DEFAULT
        };
        put(pool, viewer.id, &prefs)
            .await
            .expect("the choice stores");
    }

    /// The posts of a fresh ranking for `viewer`, in feed order.
    async fn built_order(pool: &PgPool, viewer: &User) -> Vec<Uuid> {
        build(&app_state(pool), viewer)
            .await
            .expect("the snapshot builds")
            .ranked
            .iter()
            .map(|placed| placed.status_id)
            .collect()
    }

    /// Posts served by one build rank lower in the next.
    #[tokio::test]
    async fn build_pushes_down_what_was_served() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        let dave = local_user(&pool, "dave").await;
        let erin = local_user(&pool, "erin").await;
        for author in [&bob, &carol] {
            follow(&pool, TEST_BASE_URL, &alice, author)
                .await
                .map(drop)
                .expect("the follow stores");
        }
        let hot = post(&pool, &bob, "twice liked").await;
        let warm = post(&pool, &carol, "liked once").await;
        // Neither liker is followed, so the likes are engagement and nothing more.
        for (liker, liked) in [(&dave, hot), (&erin, hot), (&dave, warm)] {
            favourite(&pool, TEST_BASE_URL, liker.id, liked)
                .await
                .map(drop)
                .expect("the favourite stores");
        }
        let first = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");
        let top = first.ranked.get(..1).expect("a top post");
        let logged = connected_served::record_page(&pool, alice.id, top)
            .await
            .expect("the page records");
        assert_eq!(logged, 1, "the top post is logged");

        let second = built_order(&pool, &alice).await;

        assert_eq!(top.first().map(|placed| placed.status_id), Some(hot));
        assert_eq!(second, [warm, hot], "the served post drops");
    }

    /// With the switch, a model and the learning tier, the heads decide.
    #[tokio::test]
    async fn build_ranks_a_learning_reader_with_the_activated_model() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let (alice, [followed, stranger]) = two_posts(&pool).await;
        switch_on(&pool).await;
        choose(&pool, &alice, Consent::Learning).await;
        activate_model(&pool).await;

        let order = built_order(&pool, &alice).await;

        assert_eq!(order, vec![stranger, followed], "the model's order");
    }

    /// Asserts that `viewer` is ranked by hand, for `reason`.
    async fn assert_by_hand(pool: &PgPool, viewer: &User, posts: [Uuid; 2], reason: &str) {
        let choice = learned_choice(&app_state(pool), viewer)
            .await
            .expect("the choice reads");
        assert_eq!(choice.err(), Some(reason), "why");
        assert_eq!(built_order(pool, viewer).await, posts, "{reason}");
    }

    /// Without the switch, the learning tier or a model, the hand weights rank.
    #[tokio::test]
    async fn build_keeps_the_hand_weights_unless_every_condition_holds() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let (alice, posts) = two_posts(&pool).await;
        choose(&pool, &alice, Consent::Learning).await;
        activate_model(&pool).await;
        assert_by_hand(&pool, &alice, posts, "learned ranking is off").await;

        switch_on(&pool).await;
        choose(&pool, &alice, Consent::Connected).await;
        let outside_tier = "the viewer is not in the learning tier";
        assert_by_hand(&pool, &alice, posts, outside_tier).await;

        choose(&pool, &alice, Consent::Learning).await;
        sqlx::query("DELETE FROM connected_models")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the model goes");
        assert_by_hand(&pool, &alice, posts, "no model is activated").await;
    }

    /// Asserts that `stored` holds what was `ranked`, floats within rounding.
    fn assert_same(stored: &Ranked, ranked: &Ranked) {
        assert_eq!(stored.status_id, ranked.status_id, "the post");
        assert_eq!(stored.reasons, ranked.reasons, "its reasons");
        assert_eq!(stored.is_exploration, ranked.is_exploration, "its slot");
        assert!((stored.score - ranked.score).abs() < 1e-9, "its score");
        assert!(
            stored
                .features
                .iter()
                .zip(ranked.features)
                .all(|(own, built)| (own - built).abs() < 1e-9),
            "its features: {:?}",
            stored.features
        );
    }

    /// A row without details, or with too few, loads with blank ones.
    #[tokio::test]
    async fn load_blanks_missing_or_mismatched_details() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let posted = post(&pool, &bob, "from bob").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");
        let order: Vec<Uuid> = built.ranked.iter().map(|placed| placed.status_id).collect();
        assert_eq!(order, vec![posted], "one post ranked");

        for change in [
            "UPDATE connected_snapshots SET details = NULL",
            "UPDATE connected_snapshots SET details = '[]'::jsonb",
        ] {
            sqlx::query(change)
                .execute(&pool)
                .await
                .map(drop)
                .expect("the row changes");

            let loaded = read(&pool, &alice, built.token)
                .await
                .expect("the snapshot is there");

            let placed = loaded.ranked.first().expect("the post pages still");
            assert!(placed.features.iter().all(|v| v.abs() < 1e-9), "{change}");
            assert!(!placed.is_exploration, "{change}");
            assert!(placed.score.abs() < 1e-9, "{change}");
        }
    }

    /// Stored details of another shape are a server error.
    #[tokio::test]
    async fn load_fails_on_undecodable_details() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");
        sqlx::query("UPDATE connected_snapshots SET details = '{}'::jsonb")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row changes");

        let outcome = load(&pool, alice.id, built.token).await;

        assert!(
            matches!(outcome, Err(AppError::Internal(_))),
            "an internal error"
        );
    }

    /// What `viewer` reads under `token`.
    async fn read(pool: &PgPool, viewer: &User, token: Uuid) -> Option<Snapshot> {
        load(pool, viewer.id, token)
            .await
            .expect("the snapshot reads")
    }

    /// An old, foreign or unknown token names no snapshot.
    #[tokio::test]
    async fn load_answers_none_when_expired() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");

        assert!(
            read(&pool, &alice, built.token).await.is_some(),
            "while fresh"
        );
        assert_eq!(read(&pool, &bob, built.token).await, None, "another user");
        assert_eq!(
            read(&pool, &alice, new_id()).await,
            None,
            "an unknown token"
        );

        sqlx::query("UPDATE connected_snapshots SET created_at = now() - interval '16 minutes'")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row back-dates");
        assert_eq!(
            read(&pool, &alice, built.token).await,
            None,
            "after the TTL"
        );
    }

    /// Stored reasons of another shape are a server error, not an empty feed.
    #[tokio::test]
    async fn load_fails_on_undecodable_reasons() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");
        sqlx::query("UPDATE connected_snapshots SET reasons = '{}'::jsonb")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row changes");

        let outcome = load(&pool, alice.id, built.token).await;

        assert!(
            matches!(outcome, Err(AppError::Internal(_))),
            "an internal error"
        );
    }
}
