//! Replacing a local account's avatar from image bytes.
//!
//! [`replace_avatar`] is the avatar half of `PATCH /api/v1/accounts/update_credentials`
//! for a caller that holds the bytes already, such as the Matrix adapter
//! adopting an avatar a Matrix client set. It applies the endpoint's rules
//! (the byte limit, the accepted image types, the normalization that drops
//! metadata), stores the file under a fresh key, writes the column through
//! [`update_avatar_url`](crate::models::user::update_avatar_url) and removes the file it replaced.
//! Announcing the change ([`AccountEvent::ProfileChanged`](crate::protocols::events::AccountEvent))
//! is the caller's.

use bytes::Bytes;

use super::{
    profile_image_store::{delete_replaced_files, detect_image_type, store_image},
    profile_images::FILE_TOO_LARGE,
};
use crate::{
    error::{AppError, AppResult},
    models::user::{self, User},
    services::media_processing::normalize_upload,
    state::AppState,
};

/// Stores `bytes` as the avatar of `user` and returns the updated account.
///
/// # Errors
///
/// [`AppError::Unprocessable`] with `File is too large` over `AVATAR_LIMIT_BYTES`,
/// with `Unsupported file type` for bytes that are no accepted image type, and
/// with `Invalid image` or `Image too large` from the normalization;
/// [`AppError::Internal`] when the storage or the write fails or the account is gone.
pub async fn replace_avatar(state: &AppState, user: &User, bytes: Bytes) -> AppResult<User> {
    if bytes.len() > state.config.avatar_limit_bytes {
        return Err(AppError::Unprocessable(FILE_TOO_LARGE.to_owned()));
    }
    detect_image_type(&bytes).map(drop)?;
    let image = normalize_upload(&state.config, bytes).await?;
    let url = store_image(
        state,
        user.id,
        Bytes::from(image.bytes),
        None,
        image.content_type,
    )
    .await?;
    let updated = user::update_avatar_url(&state.db, user, Some(&url))
        .await?
        .ok_or_else(|| AppError::Internal("avatar update matched no row".to_owned()))?;
    delete_replaced_files(state, user.avatar_url.iter().cloned().collect()).await;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};
    use tempfile::TempDir;

    use super::*;
    use crate::{test_fixtures::local_user, test_support::app_state_with};

    /// A small valid PNG whose red channel is `shade`.
    fn png(shade: u8) -> Bytes {
        let image = RgbaImage::from_pixel(2, 2, Rgba([shade, 0, 0, 255]));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("the fixture encodes");
        Bytes::from(out)
    }

    /// A state storing uploads in `dir`.
    fn state_in(pool: &sqlx::PgPool, dir: &TempDir) -> AppState {
        let path = dir.path().to_path_buf();
        app_state_with(pool, |config| config.uploads_dir = path)
    }

    /// An image becomes the avatar, and the next one replaces it and removes its file.
    #[tokio::test]
    async fn replaces_the_avatar_and_removes_the_old_file() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let dir = TempDir::new().expect("uploads directory");
        let state = state_in(db.pool(), &dir);
        let user = local_user(db.pool(), "avatar_replacer").await;

        let first = replace_avatar(&state, &user, png(10)).await.expect("first");
        let first_url = first.avatar_url.clone().expect("an avatar");
        let first_key = crate::uploads::key_for_public_url(&state.config, &first_url)
            .expect("one of our own files");
        assert!(state.uploader.read(&first_key).await.is_ok(), "stored");

        let second = replace_avatar(&state, &first, png(20))
            .await
            .expect("second");
        assert_ne!(second.avatar_url, first.avatar_url, "a new file");
        assert!(
            state.uploader.read(&first_key).await.is_err(),
            "the replaced file is gone"
        );
    }

    /// Bytes that are no image, and an image over the limit, are refused and change nothing.
    #[tokio::test]
    async fn refuses_bad_bytes_and_oversize_images() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let dir = TempDir::new().expect("uploads directory");
        let state = state_in(db.pool(), &dir);
        let user = local_user(db.pool(), "avatar_refused").await;

        let text = replace_avatar(&state, &user, Bytes::from_static(b"not an image")).await;
        assert!(
            matches!(&text, Err(AppError::Unprocessable(message)) if message == "Unsupported file type"),
            "text: {text:?}"
        );

        let tiny_limit = app_state_with(db.pool(), |config| config.avatar_limit_bytes = 4);
        let big = replace_avatar(&tiny_limit, &user, png(5)).await;
        assert!(
            matches!(&big, Err(AppError::Unprocessable(message)) if message == "File is too large"),
            "big: {big:?}"
        );
    }
}
