//! Tests for the training examples.

use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    models::{
        connected_served, connected_show_less, favourite,
        status::{NewStatus, Status, insert},
        user::User,
    },
    services::connected::{features::FEATURE_COUNT, score::Ranked},
    test_fixtures::local_user,
};

/// A served row nothing happened to, scored 1.
fn row() -> ServedRow {
    (
        vec![0.5; FEATURE_COUNT],
        1.0,
        false,
        None,
        false,
        false,
        false,
        false,
        false,
    )
}

/// The example `served` makes.
fn example(served: &ServedRow) -> Example {
    example_of(served).expect("a full feature vector")
}

/// Whether `actual` is `expected`, within rounding.
fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

/// A favourite, a reply, a boost and a show-less each set their own target.
#[test]
fn each_action_sets_its_own_target() {
    let mut liked = row();
    liked.5 = true;
    let mut replied = row();
    replied.6 = true;
    let mut boosted = row();
    boosted.7 = true;
    let mut hidden = row();
    hidden.8 = true;
    let none = Targets::default();

    assert_eq!(example(&row()).targets, none, "nothing done");
    assert_eq!(
        example(&liked).targets,
        Targets { like: 1.0, ..none },
        "liked"
    );
    assert_eq!(
        example(&replied).targets,
        Targets { reply: 1.0, ..none },
        "replied"
    );
    assert_eq!(
        example(&boosted).targets,
        Targets { boost: 1.0, ..none },
        "boosted"
    );
    assert_eq!(
        example(&hidden).targets,
        Targets {
            show_less: 1.0,
            ..none
        },
        "asked for less"
    );
}

/// An opened post held its reader fully, however short the dwell.
#[test]
fn an_opened_post_has_full_dwell() {
    let mut opened = row();
    opened.3 = Some(10);
    opened.4 = true;

    let dwell = example(&opened).targets.dwell;

    assert!(close(dwell, 1.0), "opened: {dwell}");
}

/// Dwell is logarithmic, full at a minute, and nothing when not reported.
#[test]
fn dwell_is_on_a_log_scale() {
    for (dwell_ms, expected) in [
        (None, 0.0),
        (Some(0), 0.0),
        (Some(60_000), 1.0),
        (Some(3_600_000), 1.0),
    ] {
        let dwell = dwell_of(false, dwell_ms);
        assert!(close(dwell, expected), "{dwell_ms:?}: {dwell}");
    }
    let five_seconds = dwell_of(false, Some(5_000));
    assert!(
        five_seconds > 0.4 && five_seconds < 0.5,
        "ln 6 / ln 61: {five_seconds}"
    );
}

/// Exploration slots count five times, and the score is the baseline.
#[test]
fn weight_baseline_and_features_come_from_the_row() {
    let mut explored = row();
    explored.1 = 2.5;
    explored.2 = true;

    let plain = example(&row());
    let slot = example(&explored);

    assert!(close(plain.weight, 1.0), "ranked: {}", plain.weight);
    assert!(close(slot.weight, 5.0), "explored: {}", slot.weight);
    assert!(close(slot.baseline, 2.5), "the score: {}", slot.baseline);
    assert!(
        slot.features.iter().all(|value| close(*value, 0.5)),
        "as served: {:?}",
        slot.features
    );
}

/// A vector of another length drops the row.
#[test]
fn a_wrong_feature_length_drops_the_row() {
    for length in [FEATURE_COUNT - 1, FEATURE_COUNT + 1] {
        let mut served = row();
        served.0 = vec![0.5; length];
        assert_eq!(example_of(&served), None, "{length} features");
    }
}

/// Positives are the engaged examples: acted on or held, and not hidden.
#[test]
fn positives_counts_engaged_examples() {
    let mut liked = row();
    liked.5 = true;
    let mut opened = row();
    opened.4 = true;
    let mut glanced = row();
    glanced.3 = Some(5_000);
    let mut hidden = liked.clone();
    hidden.8 = true;
    let examples: Vec<Example> = [liked, opened, glanced, hidden, row()]
        .iter()
        .map(example)
        .collect();

    assert_eq!(positives(&examples), 2, "liked and opened");
    assert_eq!(positives(&[]), 0, "no examples");
}

/// A public post by the local account `author`.
async fn post(pool: &PgPool, author: &User) -> Status {
    insert(pool, TEST_BASE_URL, &NewStatus::local(author, "hello"))
        .await
        .expect("the fixture status inserts")
}

/// Logs `status_id` as served to `reader` with `score`, `hours` ago.
async fn serve(pool: &PgPool, reader: &User, status_id: Uuid, score: f64, hours: i32) {
    let page = [Ranked {
        status_id,
        reasons: Vec::new(),
        features: [0.5; FEATURE_COUNT],
        is_exploration: false,
        score,
    }];
    let added = connected_served::record_page(pool, reader.id, &page)
        .await
        .expect("the page records");
    assert_eq!(added, 1, "a new row");
    let aged = sqlx::query(
        "UPDATE connected_served SET served_at = now() - make_interval(hours => $3)
          WHERE user_id = $1 AND status_id = $2",
    )
    .bind(reader.id)
    .bind(status_id)
    .bind(hours)
    .execute(pool)
    .await
    .expect("the row back-dates")
    .rows_affected();
    assert_eq!(aged, 1, "one row back-dated");
}

/// `reader` likes `status_id`.
async fn like(pool: &PgPool, reader: &User, status_id: Uuid) {
    let liked = favourite::favourite(pool, TEST_BASE_URL, reader.id, status_id)
        .await
        .expect("the favourite records");
    assert!(liked.is_some(), "a new favourite");
}

/// `reader` replies to `status_id`, answering the reply's id.
async fn reply(pool: &PgPool, reader: &User, status_id: Uuid) -> Uuid {
    let answer = NewStatus {
        in_reply_to_id: Some(status_id),
        ..NewStatus::local(reader, "a reply")
    };
    insert(pool, TEST_BASE_URL, &answer)
        .await
        .expect("the reply inserts")
        .id
}

/// `reader` boosts `status_id`, answering the boost's id.
async fn boost(pool: &PgPool, reader: &User, status_id: Uuid) -> Uuid {
    let repeat = NewStatus {
        reblog_of_id: Some(status_id),
        ..NewStatus::local(reader, "")
    };
    insert(pool, TEST_BASE_URL, &repeat)
        .await
        .expect("the boost inserts")
        .id
}

/// Rows a day to thirty days old of this schema load, oldest first.
#[tokio::test]
async fn load_reads_the_rows_in_the_window_oldest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let liked = post(&pool, &bob).await.id;
    let answered = post(&pool, &bob).await.id;
    let fresh = post(&pool, &bob).await.id;
    let stale = post(&pool, &bob).await.id;
    let outdated = post(&pool, &bob).await.id;
    serve(&pool, &alice, liked, 1.0, 48).await;
    serve(&pool, &alice, answered, 2.0, 49).await;
    serve(&pool, &alice, fresh, 3.0, 2).await;
    serve(&pool, &alice, stale, 4.0, 31 * 24).await;
    serve(&pool, &alice, outdated, 5.0, 48).await;
    let changed =
        sqlx::query("UPDATE connected_served SET schema_version = 0 WHERE status_id = $1")
            .bind(outdated)
            .execute(&pool)
            .await
            .expect("the version changes")
            .rows_affected();
    assert_eq!(changed, 1, "one row of another schema");
    like(&pool, &alice, liked).await;
    let _answer = reply(&pool, &alice, answered).await;

    let examples = load(&pool).await.expect("the examples load");

    let baselines: Vec<f64> = examples.iter().map(|one| one.baseline).collect();
    let targets: Vec<Targets> = examples.iter().map(|one| one.targets).collect();
    assert_eq!(baselines.len(), 2, "the window: {baselines:?}");
    assert!(
        close(baselines.iter().sum(), 3.0) && baselines.first() > baselines.last(),
        "oldest first: {baselines:?}"
    );
    let none = Targets::default();
    assert_eq!(
        targets,
        [
            Targets { reply: 1.0, ..none },
            Targets { like: 1.0, ..none }
        ],
        "what alice did"
    );
}

/// Boosts and show-less count; deleted posts and other readers' actions do not.
#[tokio::test]
async fn load_counts_only_the_readers_live_actions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let boosted = post(&pool, &bob).await;
    let withdrawn = post(&pool, &bob).await.id;
    serve(&pool, &alice, boosted.id, 1.0, 50).await;
    serve(&pool, &alice, withdrawn, 2.0, 48).await;
    let _boost = boost(&pool, &alice, boosted.id).await;
    connected_show_less::record(&pool, alice.id, &boosted)
        .await
        .expect("the show-less records");
    let gone = [
        reply(&pool, &alice, withdrawn).await,
        boost(&pool, &alice, withdrawn).await,
    ];
    let deleted = sqlx::query("UPDATE statuses SET deleted_at = now() WHERE id = ANY($1)")
        .bind(gone.to_vec())
        .execute(&pool)
        .await
        .expect("the posts tombstone")
        .rows_affected();
    assert_eq!(deleted, 2, "both withdrawn");
    like(&pool, &bob, withdrawn).await;

    let examples = load(&pool).await.expect("the examples load");

    let targets: Vec<Targets> = examples.iter().map(|one| one.targets).collect();
    let none = Targets::default();
    let expected = Targets {
        boost: 1.0,
        show_less: 1.0,
        ..none
    };
    assert_eq!(targets, [expected, none], "alice's standing actions");
}

/// Any one of the four opens fills the dwell.
#[tokio::test]
async fn load_treats_every_kind_of_open_as_full_dwell() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    for open in [
        "UPDATE connected_served SET opened_thread = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_media = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_profile = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_link = true WHERE status_id = $1",
    ] {
        let shown = post(&pool, &alice).await.id;
        serve(&pool, &alice, shown, 1.0, 48).await;
        let opened = sqlx::query(open)
            .bind(shown)
            .execute(&pool)
            .await
            .expect("the open records")
            .rows_affected();
        assert_eq!(opened, 1, "one row opened");
    }

    let examples = load(&pool).await.expect("the examples load");

    assert_eq!(examples.len(), 4, "a row each");
    assert!(
        examples.iter().all(|one| close(one.targets.dwell, 1.0)),
        "all held: {examples:?}"
    );
}
