//! Keeps a local user's Matrix avatar in step with their `WiredBE` avatar.
//!
//! `WiredBE` avatars are files served over https; Matrix avatars are `mxc://`
//! URIs, kept in `matrix_profiles.avatar_mxc`. Two flows keep them together:
//!
//! - **`WiredBE` to Matrix.** The Matrix adapter's `on_account_event` calls
//!   [`queue_sync`] for a profile change, which enqueues a [`KIND_SYNC`] job on
//!   `matrix_background`. [`handle_sync`] copies the new avatar file into the
//!   Matrix media repository as a new `mxc://` and stores it; a removed avatar
//!   clears the `mxc://`.
//! - **Matrix to `WiredBE`.** `PUT /v3/profile/{user}/avatar_url` calls
//!   [`adopt_avatar`]. An `mxc://` of this server whose file is an acceptable
//!   image becomes the `WiredBE` avatar, through the model function and the
//!   storage rules `update_credentials` uses. An `mxc://` of another server,
//!   or a local one that cannot be an avatar, is stored on the Matrix side only.
//!
//! # No echo
//!
//! `matrix_profiles.avatar_synced_url` is the `WiredBE` avatar URL the Matrix
//! avatar is in step with. Each flow records it when it finishes, and a sync
//! whose `WiredBE` avatar already equals it has nothing to do. The Matrix to
//! `WiredBE` flow writes it before it announces the profile change, so the sync
//! that change queues finds the sides equal and stops. A `WiredBE` to Matrix
//! write touches no `WiredBE` column, so it announces nothing.

use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;
use uuid::Uuid;

use super::{
    account_events::queue_profile_fanout,
    media::{NewUpload, store_upload},
};
use crate::{
    api::accounts::avatar_update::replace_avatar,
    error::{AppError, AppResult},
    jobs::{
        AttemptInfo, HandlerFuture, JobError, QUEUE_MATRIX_BACKGROUND, load_user, parse_args, retry,
    },
    models::{
        job::{NewJob, enqueue},
        matrix_account, matrix_media, matrix_profile,
        user::User,
    },
    protocols::{
        events::{AccountEvent, dispatch},
        matrix::matrix_user_id,
    },
    state::AppState,
    uploads,
};

/// The job kind of one avatar sync, handled by [`handle_sync`].
pub const KIND_SYNC: &str = "matrix.avatar_sync";

/// The most bytes the server name of an `mxc://` URI may take.
const MXC_SERVER_MAX_BYTES: usize = 255;

/// What an uploaded file is stored as when `infer` cannot name its type.
const OCTET_STREAM: &str = "application/octet-stream";

/// The arguments of a [`KIND_SYNC`] job.
#[derive(Debug, Deserialize)]
struct SyncArgs {
    /// The account whose avatar to sync.
    user_id: Uuid,
}

/// The Matrix account of `user` when it has a live one.
async fn live_account(
    state: &AppState,
    user: &User,
) -> AppResult<Option<matrix_account::MatrixAccount>> {
    let account = matrix_account::get(&state.db, user.id).await?;
    Ok(account.filter(|found| found.deactivated_at.is_none()))
}

/// The `mxc://` avatar Matrix serves for `user` now, if any.
async fn current_mxc(state: &AppState, user: &User) -> AppResult<Option<String>> {
    matrix_profile::avatar_mxc(&state.db, user.id).await
}

/// Queues an avatar sync for `user` when their `WiredBE` avatar is not the one Matrix is in step with.
///
/// Does nothing for an account without a live Matrix identity. The sync runs
/// as a job on `matrix_background`, never inline.
///
/// # Errors
///
/// Any database failure while reading the account or writing the job.
pub async fn queue_sync(state: &AppState, user: &User) -> AppResult<()> {
    if live_account(state, user).await?.is_none() {
        return Ok(());
    }
    let profile = matrix_profile::get(&state.db, user.id)
        .await?
        .unwrap_or_default();
    if profile.avatar_synced_url == user.avatar_url {
        return Ok(());
    }
    let job = NewJob {
        queue: QUEUE_MATRIX_BACKGROUND,
        kind: KIND_SYNC,
        args: json!({ "user_id": user.id }),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    };
    enqueue(&state.db, job).await.map(drop)
}

/// The handler of [`KIND_SYNC`]: brings the Matrix avatar of the job's user in step with the `WiredBE` one.
///
/// A file that is gone was replaced since the job was queued, and that
/// replacement queued its own sync, so the job is discarded; any other failure
/// is retried.
pub fn handle_sync(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        const JOB: &str = "matrix avatar sync";
        let args: SyncArgs = parse_args(&args, JOB)?;
        let user = load_user(&state, args.user_id, JOB, true).await?;
        let before = current_mxc(&state, &user)
            .await
            .map_err(|err| retry(JOB, &err))?;
        match sync_to_matrix(&state, &user).await {
            Ok(()) => {
                // A new avatar is a new profile: tell the rooms the user is in.
                let after = current_mxc(&state, &user)
                    .await
                    .map_err(|err| retry(JOB, &err))?;
                if after != before {
                    queue_profile_fanout(&state, &user)
                        .await
                        .map_err(|err| retry(JOB, &err))?;
                }
                Ok(())
            }
            Err(AppError::NotFound) => Err(JobError::Discard(format!(
                "{JOB}: the avatar file of {} is gone",
                user.id
            ))),
            Err(err) => Err(retry(JOB, &err)),
        }
    })
}

/// Copies `user`'s `WiredBE` avatar into the Matrix media repository, or clears the Matrix avatar.
///
/// Does nothing when the account has no live Matrix identity, when the Matrix
/// avatar is already in step, or when the avatar is a file this instance does
/// not hold.
///
/// # Errors
///
/// [`AppError::NotFound`] when the avatar file is gone; any storage or database failure.
pub async fn sync_to_matrix(state: &AppState, user: &User) -> AppResult<()> {
    let Some(account) = live_account(state, user).await? else {
        return Ok(());
    };
    let profile = matrix_profile::get(&state.db, user.id)
        .await?
        .unwrap_or_default();
    if profile.avatar_synced_url == user.avatar_url {
        return Ok(());
    }
    let Some(url) = user.avatar_url.as_deref() else {
        return matrix_profile::set_synced_avatar(&state.db, user.id, None, None).await;
    };
    let Some(key) = uploads::key_for_public_url(&state.config, url) else {
        debug!(user_id = %user.id, "the avatar is not one of our files; Matrix keeps its own");
        return Ok(());
    };
    let bytes = state.uploader.read(&key).await?;
    let content_type = infer::get(&bytes).map_or(OCTET_STREAM, |kind| kind.mime_type());
    let uploader = matrix_user_id(&state.config.matrix, &account.localpart)
        .ok_or_else(|| AppError::Internal("a stored Matrix localpart is not valid".to_owned()))?
        .to_string();
    let mxc = store_upload(
        state,
        &NewUpload {
            owner: user.id,
            uploader: &uploader,
            filename: None,
            content_type,
        },
        bytes,
    )
    .await?;
    matrix_profile::set_synced_avatar(&state.db, user.id, Some(&mxc), Some(url)).await
}

/// The bytes of the file `mxc` names when it is a file of this server, `None` otherwise.
///
/// `None` for another server's URI, an unknown media id and bytes the uploader no longer holds.
async fn local_media_bytes(state: &AppState, mxc: &str) -> AppResult<Option<Bytes>> {
    if !is_mxc_uri(mxc) {
        return Ok(None);
    }
    let Some((server, media_id)) = mxc
        .strip_prefix("mxc://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return Ok(None);
    };
    let local = &state.config.matrix.server_name;
    if !server.eq_ignore_ascii_case(local) {
        return Ok(None);
    }
    let Some(row) = matrix_media::get(&state.db, local, media_id).await? else {
        return Ok(None);
    };
    match state.uploader.read(&row.storage_key).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(AppError::NotFound) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether `uri` is `mxc://<server>/<id>`.
///
/// The server name is non-empty, at most 255 bytes, and made of letters,
/// digits and `. - : [ ]`; the media ID is non-empty and made of letters,
/// digits, `_` and `-`.
#[must_use]
pub fn is_mxc_uri(uri: &str) -> bool {
    let Some((server, media_id)) = uri
        .strip_prefix("mxc://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let server_ok = !server.is_empty()
        && server.len() <= MXC_SERVER_MAX_BYTES
        && server
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c));
    let id_ok = !media_id.is_empty()
        && media_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    server_ok && id_ok
}

/// Stores `mxc` as the Matrix avatar of `user`, and as their `WiredBE` avatar when it can be.
///
/// An `mxc://` of this server whose file is an image `update_credentials`
/// would accept replaces the `WiredBE` avatar and is announced as a profile
/// change. Any other value, including one that is no `mxc://` URI at all, is
/// stored on the Matrix side only; the empty string clears the Matrix avatar
/// and leaves the `WiredBE` one alone.
///
/// # Errors
///
/// Any storage or database failure.
pub async fn adopt_avatar(state: &AppState, user: &User, mxc: &str) -> AppResult<()> {
    if mxc.is_empty() {
        let synced = matrix_profile::get(&state.db, user.id)
            .await?
            .and_then(|profile| profile.avatar_synced_url);
        matrix_profile::set_synced_avatar(&state.db, user.id, None, synced.as_deref()).await?;
        return queue_profile_fanout(state, user).await;
    }
    if let Some(bytes) = local_media_bytes(state, mxc).await? {
        match replace_avatar(state, user, bytes).await {
            Ok(updated) => {
                matrix_profile::set_synced_avatar(
                    &state.db,
                    user.id,
                    Some(mxc),
                    updated.avatar_url.as_deref(),
                )
                .await?;
                dispatch(state, &updated, AccountEvent::ProfileChanged).await;
                return Ok(());
            }
            Err(AppError::Unprocessable(reason)) => {
                debug!(user_id = %user.id, %reason, "the Matrix avatar cannot be a WiredBE avatar");
            }
            Err(err) => return Err(err),
        }
    }
    matrix_profile::set_avatar_mxc(&state.db, user.id, mxc).await?;
    queue_profile_fanout(state, user).await
}

#[cfg(test)]
mod tests;
