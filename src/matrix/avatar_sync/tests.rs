//! Tests of the avatar sync between `WiredBE` and Matrix.

use std::io::Cursor;

use bytes::Bytes;
use image::{ImageFormat, Rgba, RgbaImage};
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use uuid::Uuid;

use super::{KIND_SYNC, adopt_avatar, handle_sync, is_mxc_uri, queue_sync, sync_to_matrix};
use crate::{
    api::accounts::avatar_update::replace_avatar,
    jobs::{AttemptInfo, JobError},
    matrix::media::{NewUpload, store_upload},
    models::{
        matrix_account, matrix_media,
        matrix_profile::{self, MatrixProfile},
        user::{self, User, update_avatar_url},
    },
    protocols::{adapter::ProtocolAdapter as _, events::AccountEvent, matrix::Matrix},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
    uploads::key_for_public_url,
};

/// A small valid PNG whose red channel is `shade`.
fn png(shade: u8) -> Bytes {
    let image = RgbaImage::from_pixel(2, 2, Rgba([shade, 0, 0, 255]));
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("the fixture encodes");
    Bytes::from(out)
}

/// A state storing uploads in a throwaway directory, with a Matrix account named `nickname`.
async fn setup(pool: &PgPool, nickname: &str) -> (AppState, TempDir, User) {
    let dir = TempDir::new().expect("uploads directory");
    let path = dir.path().to_path_buf();
    let state = app_state_with(pool, |config| config.uploads_dir = path);
    let user = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    (state, dir, user)
}

/// `user` with a stored PNG avatar, the way `update_credentials` makes one.
async fn with_avatar(state: &AppState, user: &User, shade: u8) -> User {
    replace_avatar(state, user, png(shade))
        .await
        .expect("the avatar is stored")
}

/// The arguments of every queued sync job.
async fn queued(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar::<_, Value>("SELECT args FROM jobs WHERE kind = $1 ORDER BY inserted_at")
        .bind(KIND_SYNC)
        .fetch_all(pool)
        .await
        .expect("jobs read")
}

/// How many files the Matrix media repository holds.
async fn media_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_media")
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Runs the sync job for `user_id`.
async fn run_job(state: &AppState, user_id: Uuid) -> Result<(), JobError> {
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 5,
    };
    handle_sync(state.clone(), attempt, json!({ "user_id": user_id })).await
}

/// The stored row of `user_id`.
async fn reload(pool: &PgPool, user_id: Uuid) -> User {
    user::get_by_id(pool, user_id)
        .await
        .expect("read")
        .expect("the user exists")
}

/// The stored Matrix profile of `user_id`.
async fn profile_of(pool: &PgPool, user_id: Uuid) -> MatrixProfile {
    matrix_profile::get(pool, user_id)
        .await
        .expect("read")
        .unwrap_or_default()
}

/// Uploads `bytes` as `content_type` into the Matrix repository and returns its `mxc://` URI.
async fn upload(state: &AppState, owner: &User, content_type: &str, bytes: Bytes) -> String {
    store_upload(
        state,
        &NewUpload {
            owner: owner.id,
            uploader: "@someone:test.example",
            filename: None,
            content_type,
        },
        bytes,
    )
    .await
    .expect("the upload is stored")
}

#[tokio::test]
async fn a_wiredbe_avatar_becomes_a_matrix_mxc_in_a_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_to_matrix").await;
    let user = with_avatar(&state, &user, 10).await;

    Matrix
        .on_account_event(&state, &user, AccountEvent::ProfileChanged)
        .await
        .expect("the hook queues");
    let jobs = queued(db.pool()).await;
    assert_eq!(jobs, vec![json!({ "user_id": user.id })], "one job");
    assert_eq!(
        profile_of(db.pool(), user.id).await,
        MatrixProfile::default(),
        "nothing is copied inline"
    );

    run_job(&state, user.id).await.expect("the job runs");

    let profile = profile_of(db.pool(), user.id).await;
    let mxc = profile.avatar_mxc.expect("an mxc");
    let server = &state.config.matrix.server_name;
    let media_id = mxc
        .strip_prefix(&format!("mxc://{server}/"))
        .expect("an mxc of this server");
    assert_eq!(profile.avatar_synced_url, user.avatar_url, "marked in step");
    let row = matrix_media::get(&state.db, server, media_id)
        .await
        .expect("read")
        .expect("a media row");
    assert_eq!(row.content_type, "image/png", "typed by its bytes");
    assert_eq!(row.uploader, format!("@avatar_to_matrix:{server}"));
    let key = key_for_public_url(
        &state.config,
        user.avatar_url.as_deref().expect("an avatar"),
    )
    .expect("our own file");
    assert_ne!(row.storage_key, key, "a copy, not the same file");
    let copy = state.uploader.read(&row.storage_key).await.expect("copy");
    let original = state.uploader.read(&key).await.expect("original");
    assert_eq!(copy, original, "the same bytes");
}

#[tokio::test]
async fn a_changed_avatar_gets_a_new_mxc() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_changes").await;
    let first = with_avatar(&state, &user, 10).await;
    run_job(&state, user.id).await.expect("first sync");
    let first_mxc = profile_of(db.pool(), user.id).await.avatar_mxc;

    let second = with_avatar(&state, &first, 90).await;
    run_job(&state, user.id).await.expect("second sync");

    let profile = profile_of(db.pool(), user.id).await;
    assert_ne!(profile.avatar_mxc, first_mxc, "a new mxc");
    assert_eq!(profile.avatar_synced_url, second.avatar_url, "in step");
    assert_eq!(media_count(db.pool()).await, 2, "one file per avatar");
}

#[tokio::test]
async fn removing_the_avatar_clears_the_mxc() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_removed").await;
    let user = with_avatar(&state, &user, 10).await;
    run_job(&state, user.id).await.expect("sync");
    assert!(profile_of(db.pool(), user.id).await.avatar_mxc.is_some());

    let cleared = update_avatar_url(&state.db, &user, None)
        .await
        .expect("write")
        .expect("the row exists");
    Matrix
        .on_account_event(&state, &cleared, AccountEvent::ProfileChanged)
        .await
        .expect("the hook queues");
    assert_eq!(queued(db.pool()).await.len(), 1, "the removal is queued");
    run_job(&state, user.id).await.expect("the job runs");

    assert_eq!(
        profile_of(db.pool(), user.id).await,
        MatrixProfile::default(),
        "the mxc and the marker are cleared"
    );
}

#[tokio::test]
async fn a_matrix_avatar_of_this_server_updates_wiredbe() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_to_wired").await;
    let mxc = upload(&state, &user, "image/png", png(30)).await;

    adopt_avatar(&state, &user, &mxc).await.expect("adopted");

    let after = reload(db.pool(), user.id).await;
    let url = after.avatar_url.clone().expect("a WiredBE avatar");
    let key = key_for_public_url(&state.config, &url).expect("our own file");
    assert!(state.uploader.read(&key).await.is_ok(), "the file is there");
    assert_eq!(
        profile_of(db.pool(), user.id).await,
        MatrixProfile {
            avatar_mxc: Some(mxc),
            avatar_synced_url: Some(url),
        },
        "both sides are in step"
    );
}

#[tokio::test]
async fn an_update_from_matrix_does_not_echo_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_no_echo").await;
    let mxc = upload(&state, &user, "image/png", png(30)).await;
    adopt_avatar(&state, &user, &mxc).await.expect("adopted");
    let after = reload(db.pool(), user.id).await;
    let before_media = media_count(db.pool()).await;

    queue_sync(&state, &after).await.expect("queue");
    Matrix
        .on_account_event(&state, &after, AccountEvent::ProfileChanged)
        .await
        .expect("the hook");
    sync_to_matrix(&state, &after).await.expect("sync");

    assert!(queued(db.pool()).await.is_empty(), "no job is queued");
    assert_eq!(media_count(db.pool()).await, before_media, "nothing copied");
    assert_eq!(
        profile_of(db.pool(), user.id).await.avatar_mxc,
        Some(mxc),
        "the mxc is the one the client set"
    );
}

#[tokio::test]
async fn an_update_from_wiredbe_does_not_echo_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_no_loop").await;
    let user = with_avatar(&state, &user, 10).await;
    run_job(&state, user.id).await.expect("sync");
    let before = profile_of(db.pool(), user.id).await;
    let before_media = media_count(db.pool()).await;

    queue_sync(&state, &user).await.expect("queue");
    run_job(&state, user.id).await.expect("a second run");

    assert!(queued(db.pool()).await.is_empty(), "no job is queued");
    assert_eq!(media_count(db.pool()).await, before_media, "nothing copied");
    assert_eq!(profile_of(db.pool(), user.id).await, before, "unchanged");
    assert_eq!(
        reload(db.pool(), user.id).await.avatar_url,
        user.avatar_url,
        "WiredBE is untouched"
    );
}

#[tokio::test]
async fn a_foreign_mxc_is_stored_on_the_matrix_side_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_foreign").await;
    let with = with_avatar(&state, &user, 10).await;
    run_job(&state, user.id).await.expect("sync");

    adopt_avatar(&state, &with, "mxc://elsewhere.example/abcdef")
        .await
        .expect("stored");

    let profile = profile_of(db.pool(), user.id).await;
    assert_eq!(
        profile.avatar_mxc.as_deref(),
        Some("mxc://elsewhere.example/abcdef"),
        "Matrix has it"
    );
    assert_eq!(profile.avatar_synced_url, with.avatar_url, "marker kept");
    let stored = reload(db.pool(), user.id).await;
    assert_eq!(stored.avatar_url, with.avatar_url, "WiredBE is untouched");

    run_job(&state, user.id).await.expect("a later sync");
    assert_eq!(
        profile_of(db.pool(), user.id).await.avatar_mxc.as_deref(),
        Some("mxc://elsewhere.example/abcdef"),
        "a profile change does not undo it"
    );
}

#[tokio::test]
async fn a_local_mxc_that_cannot_be_an_avatar_is_matrix_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_not_image").await;
    let text = upload(&state, &user, "text/plain", Bytes::from_static(b"hello")).await;
    let unknown = format!("mxc://{}/doesnotexist", state.config.matrix.server_name);

    for mxc in [&text, &unknown] {
        adopt_avatar(&state, &user, mxc).await.expect("stored");

        let profile = profile_of(db.pool(), user.id).await;
        assert_eq!(profile.avatar_mxc.as_ref(), Some(mxc), "Matrix has it");
        assert_eq!(profile.avatar_synced_url, None, "not in step with WiredBE");
        let stored = reload(db.pool(), user.id).await;
        assert_eq!(stored.avatar_url, None, "WiredBE has no avatar");
    }
}

#[test]
fn mxc_uris_are_checked_for_shape() {
    assert!(is_mxc_uri("mxc://example.org/AbC_-123"), "a plain URI");
    assert!(
        is_mxc_uri("mxc://example.org:8448/id"),
        "a server with a port"
    );
    assert!(is_mxc_uri("mxc://[::1]:8448/id"), "an IPv6 server");
    assert!(!is_mxc_uri("mxc://example.org/id?x=1"), "a query");
    assert!(!is_mxc_uri("LemurLover"), "not a URI");
    assert!(!is_mxc_uri("mxc://example.org/a/b"), "a slash in the id");
    assert!(!is_mxc_uri("mxc://example.org/"), "no id");
    assert!(!is_mxc_uri(""), "empty");
    assert!(
        !is_mxc_uri("MXC://example.org/id"),
        "the scheme is lowercase"
    );
    let long = format!("mxc://{}/id", "a".repeat(256));
    assert!(!is_mxc_uri(&long), "an over-long server name");
}

#[tokio::test]
async fn a_value_that_is_no_mxc_uri_never_reaches_wiredbe() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_not_mxc").await;

    for value in ["LemurLover", "https://test.example/a.png"] {
        adopt_avatar(&state, &user, value).await.expect("stored");

        let profile = profile_of(db.pool(), user.id).await;
        assert_eq!(profile.avatar_mxc.as_deref(), Some(value), "Matrix has it");
        let stored = reload(db.pool(), user.id).await;
        assert_eq!(stored.avatar_url, None, "WiredBE has no avatar");
    }
}

#[tokio::test]
async fn clearing_the_matrix_avatar_keeps_the_wiredbe_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_clear").await;
    let with = with_avatar(&state, &user, 10).await;
    run_job(&state, user.id).await.expect("sync");

    adopt_avatar(&state, &with, "").await.expect("cleared");

    let profile = profile_of(db.pool(), user.id).await;
    assert_eq!(profile.avatar_mxc, None, "Matrix has none");
    assert_eq!(profile.avatar_synced_url, with.avatar_url, "marker kept");
    let stored = reload(db.pool(), user.id).await;
    assert_eq!(stored.avatar_url, with.avatar_url, "WiredBE is untouched");
}

#[tokio::test]
async fn an_account_without_a_matrix_identity_syncs_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, _user) = setup(db.pool(), "avatar_has_matrix").await;
    let plain = local_user(db.pool(), "avatar_no_matrix").await;
    let plain = with_avatar(&state, &plain, 10).await;

    queue_sync(&state, &plain).await.expect("queue");
    sync_to_matrix(&state, &plain).await.expect("sync");

    assert!(queued(db.pool()).await.is_empty(), "no job");
    assert_eq!(media_count(db.pool()).await, 0, "no file");
    assert_eq!(
        profile_of(db.pool(), plain.id).await,
        MatrixProfile::default()
    );
}

#[tokio::test]
async fn only_a_profile_change_queues_a_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_other_events").await;
    let user = with_avatar(&state, &user, 10).await;

    for event in [
        AccountEvent::Registered,
        AccountEvent::PasswordChanged,
        AccountEvent::Suspended,
        AccountEvent::Unsuspended,
        AccountEvent::Deactivated,
        AccountEvent::Reactivated,
        AccountEvent::Deleted,
    ] {
        Matrix
            .on_account_event(&state, &user, event)
            .await
            .expect("the hook");
    }

    assert!(queued(db.pool()).await.is_empty(), "no job");
}

#[tokio::test]
async fn the_job_discards_what_cannot_succeed_and_skips_what_is_not_ours() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir, user) = setup(db.pool(), "avatar_job_edges").await;

    let missing = run_job(&state, Uuid::now_v7()).await;
    assert!(matches!(missing, Err(JobError::Discard(_))), "{missing:?}");

    let gone_url = format!("{}/{}/gone.png", state.config.media_base_url, user.id);
    let gone = update_avatar_url(&state.db, &user, Some(&gone_url))
        .await
        .expect("write")
        .expect("the row exists");
    let outcome = run_job(&state, user.id).await;
    assert!(matches!(outcome, Err(JobError::Discard(_))), "{outcome:?}");

    let elsewhere = update_avatar_url(&state.db, &gone, Some("https://elsewhere.example/a.png"))
        .await
        .expect("write")
        .expect("the row exists");
    run_job(&state, user.id)
        .await
        .expect("a foreign file is skipped");
    assert_eq!(
        profile_of(db.pool(), elsewhere.id).await,
        MatrixProfile::default(),
        "nothing is recorded"
    );
}
