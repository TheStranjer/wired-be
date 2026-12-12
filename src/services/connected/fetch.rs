//! The permit-gated fetches Connected background jobs make of peers.
//!
//! Both fetches hold one of [`BACKGROUND_FETCH_PERMITS`] permits of
//! [`AppState::background_fetches`] while they run and never wait for one,
//! so a crawl cannot pile up requests. User-triggered fetches take no permit.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    federation::fetch_object::{FetchError, fetch_object_json},
    state::AppState,
};

/// How many background fetches may be in flight at once.
pub const BACKGROUND_FETCH_PERMITS: usize = 2;
/// The body cap of a background JSON GET (`/api/v1/instance/peers` lists can be long).
pub const MAX_BACKGROUND_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Why a background fetch did not answer a document.
#[derive(Debug)]
pub enum BackgroundFetchError {
    /// Every permit is taken: the caller skips this step.
    Busy,
    /// The signed object fetch failed (the object fetcher's own error).
    Object(FetchError),
    /// A plain GET was answered with a status outside 200..=299.
    Status(u16),
    /// A plain GET failed in transport, or its body is not the JSON asked for.
    Http(String),
}

/// A background permit if one is free right now; never waits.
#[must_use]
pub fn try_permit(state: &AppState) -> Option<OwnedSemaphorePermit> {
    Arc::clone(&state.background_fetches)
        .try_acquire_owned()
        .ok()
}

/// The signed, contained object fetch of `url`, run under a background permit.
///
/// # Errors
///
/// [`BackgroundFetchError::Busy`] when no permit is free, and
/// [`BackgroundFetchError::Object`] for any failure of
/// [`fetch_object_json`].
pub async fn background_object(state: &AppState, url: &str) -> Result<Value, BackgroundFetchError> {
    let Some(_permit) = try_permit(state) else {
        return Err(BackgroundFetchError::Busy);
    };
    fetch_object_json(state, url)
        .await
        .map_err(BackgroundFetchError::Object)
}

/// An unsigned JSON GET of `url` under a background permit, decoded as `T`.
///
/// # Errors
///
/// [`BackgroundFetchError::Busy`] when no permit is free,
/// [`BackgroundFetchError::Status`] for an answer outside 200..=299, and
/// [`BackgroundFetchError::Http`] for a transport failure, a body over
/// [`MAX_BACKGROUND_BODY_BYTES`] or one that does not decode as `T`.
pub async fn background_get_json<T: DeserializeOwned>(
    state: &AppState,
    url: &str,
) -> Result<T, BackgroundFetchError> {
    let Some(_permit) = try_permit(state) else {
        return Err(BackgroundFetchError::Busy);
    };
    let response = state
        .http_client
        .get_limited(url, &[], MAX_BACKGROUND_BODY_BYTES)
        .await
        .map_err(|err| BackgroundFetchError::Http(err.to_string()))?;
    if !(200..=299).contains(&response.status) {
        return Err(BackgroundFetchError::Status(response.status));
    }
    response
        .json::<T>()
        .map_err(|err| BackgroundFetchError::Http(err.to_string()))
}

#[cfg(test)]
mod tests;
