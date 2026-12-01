//! URL previews: `GET /_matrix/client/v1/media/preview_url` and its deprecated twin.
//!
//! [`route`] is the one handler both paths share. It answers the `OpenGraph`
//! data of the page `url` names, the way the client-server spec's "Content
//! repository" module describes: the page is fetched and read by the same
//! rich media service that makes the fediverse link cards
//! ([`crate::services::rich_media`]), over the SSRF-guarded `HttpClient`
//! with its size and time caps, and its `og:image` is downloaded through the
//! same guarded client into the content repository (`picture`), so the
//! answer carries an `mxc://` URI with `og:image:type`, `og:image:width`,
//! `og:image:height` and `matrix:image:size` instead of the page's own image
//! URL.
//!
//! An answer is cached in `matrix_url_preview` ([`crate::models::matrix_url_preview`])
//! under the URL and the hour-long bucket of `ts` (now when absent) for an
//! hour, so repeated requests do not fetch the page again. A page that is
//! not HTML or names no title answers `{}` (and is cached too); a page that
//! cannot be fetched is 502 `M_UNKNOWN` and is not cached. With
//! `MATRIX_URL_PREVIEWS` off the endpoint is 403 `M_FORBIDDEN` and the
//! `m.preview_url` capability says so. Previews are counted per user in the
//! `matrix_preview_url` rate-limit bucket.

mod picture;

#[cfg(test)]
mod tests;

use axum::{
    Json,
    extract::{RawQuery, State},
    http::StatusCode,
    routing::{MethodRouter, get},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};
use tracing::warn;
use url::form_urlencoded;

use self::picture::PreviewImage;
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        error::MatrixError,
        rate_limit::{MATRIX_PREVIEW_URL, matrix_rate_limit},
    },
    models::matrix_url_preview,
    services::rich_media::{Card, RichMediaError, fetch_card, host_ignored},
    state::AppState,
    util::url::is_http_url,
};

/// How long a cached preview is served: an hour.
const CACHE_TTL: Duration = Duration::hours(1);
/// How long a cached preview is kept before the next write deletes it: a day.
const CACHE_RETENTION: Duration = Duration::days(1);
/// The width of a `ts` bucket in milliseconds: an hour.
const BUCKET_MILLIS: i64 = 3_600_000;
/// The query parameter that names the page.
const URL_PARAM: &str = "url";
/// The query parameter that names the preferred point in time.
const TS_PARAM: &str = "ts";
/// The message of the 403 for a server with previews switched off, Synapse's wording.
const DISABLED_MESSAGE: &str = "URL previews are disabled on this server.";
/// The message of the 400 for a request without a `url`.
const MISSING_URL_MESSAGE: &str = "Missing required query parameter 'url'";
/// The message of the 400 for a `url` that is not an `http(s)` URL.
const INVALID_URL_MESSAGE: &str = "The url must be an http or https URL";
/// The message of the 400 for a `ts` that is not an integer.
const INVALID_TS_MESSAGE: &str = "The ts must be an integer";

/// The route of a preview endpoint: authenticated, rate-limited per user.
pub fn route(state: &AppState) -> MethodRouter<AppState> {
    get(preview).layer(matrix_rate_limit(state, MATRIX_PREVIEW_URL))
}

/// What a request asks for: the page and the hour its `ts` falls in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewQuery {
    /// The page to preview.
    url: String,
    /// The `ts` of the request divided by an hour, rounded down.
    ts_bucket: i64,
}

impl PreviewQuery {
    /// Reads the `url` and `ts` of `query`; `now` stands in for a missing `ts`.
    ///
    /// # Errors
    ///
    /// 400 `M_MISSING_PARAM` without a `url`, 400 `M_INVALID_PARAM` for a
    /// `url` that is not an `http(s)` URL or a `ts` that is not an integer.
    fn parse(query: Option<&str>, now: DateTime<Utc>) -> Result<Self, MatrixError> {
        let mut url = None;
        let mut ts = None;
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                URL_PARAM if url.is_none() => url = Some(value.into_owned()),
                TS_PARAM if ts.is_none() => ts = Some(value.into_owned()),
                _ => {}
            }
        }
        let url = url
            .filter(|text| !text.is_empty())
            .ok_or_else(|| MatrixError::missing_param(MISSING_URL_MESSAGE))?;
        if !is_http_url(&url) {
            return Err(MatrixError::invalid_param(INVALID_URL_MESSAGE));
        }
        let millis = match ts {
            Some(text) => text
                .trim()
                .parse::<i64>()
                .map_err(|_err| MatrixError::invalid_param(INVALID_TS_MESSAGE))?,
            None => now.timestamp_millis(),
        };
        Ok(Self {
            url,
            ts_bucket: millis.div_euclid(BUCKET_MILLIS),
        })
    }
}

/// `GET /_matrix/client/v1/media/preview_url` and `GET /_matrix/media/v3/preview_url`.
async fn preview(
    State(state): State<AppState>,
    caller: MatrixUser,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, MatrixError> {
    if !state.config.matrix.url_previews.get() {
        return Err(MatrixError::forbidden(DISABLED_MESSAGE));
    }
    deny_if_suspended(&caller)?;
    let now = Utc::now();
    let request = PreviewQuery::parse(query.as_deref(), now)?;
    let cached =
        matrix_url_preview::get_fresh(&state.db, &request.url, request.ts_bucket, now - CACHE_TTL)
            .await?;
    if let Some(answer) = cached {
        return Ok(Json(answer));
    }
    let answer = build(&state, &caller, &request.url).await?;
    matrix_url_preview::store(&state.db, &request.url, request.ts_bucket, &answer).await?;
    if let Err(err) = matrix_url_preview::purge_before(&state.db, now - CACHE_RETENTION).await {
        warn!(error = %err, "could not delete the old URL previews");
    }
    Ok(Json(answer))
}

/// Fetches `url` and builds the answer for it.
///
/// # Errors
///
/// 502 `M_UNKNOWN` when the page cannot be fetched.
async fn build(state: &AppState, caller: &MatrixUser, url: &str) -> Result<Value, MatrixError> {
    if host_ignored(&state.config, url) {
        return Ok(Value::Object(Map::new()));
    }
    let card = match fetch_card(&state.http_client, url).await {
        Ok(card) => card,
        Err(RichMediaError::NotHtml | RichMediaError::Empty) => {
            return Ok(Value::Object(Map::new()));
        }
        Err(err) => return Err(fetch_failed(&err)),
    };
    let image = match card.image.as_deref() {
        Some(image_url) => picture::fetch(state, caller, image_url).await,
        None => None,
    };
    Ok(render(&card, image.as_ref()))
}

/// The 502 `M_UNKNOWN` for a page that could not be fetched.
fn fetch_failed(err: &RichMediaError) -> MatrixError {
    let message = match err {
        RichMediaError::Blocked => "The server refused to fetch that URL",
        RichMediaError::HttpStatus(_) => "The page answered with an error",
        RichMediaError::TooLarge => "The page is too large to preview",
        RichMediaError::Timeout => "The page took too long to answer",
        RichMediaError::NotHtml | RichMediaError::Empty => "The page cannot be previewed",
    };
    MatrixError::new(StatusCode::BAD_GATEWAY, "M_UNKNOWN", message)
}

/// Sets `key` of `map` to `value`.
fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    let _previous = map.insert(key.to_owned(), value);
}

/// The answer for `card`: its `og:*` pairs, with the image of `image` if there is one.
///
/// The page's own `og:image*` pairs are dropped: the image is the copy in
/// the content repository, described by what was measured of it.
fn render(card: &Card, image: Option<&PreviewImage>) -> Value {
    let mut answer = Map::new();
    for (key, value) in &card.opengraph {
        if key.starts_with("og:") && !key.starts_with("og:image") {
            put(&mut answer, key, value.clone());
        }
    }
    put(&mut answer, "og:title", Value::String(card.title.clone()));
    if !card.description.is_empty() {
        put(
            &mut answer,
            "og:description",
            Value::String(card.description.clone()),
        );
    }
    if let Some(image) = image {
        put(&mut answer, "og:image", Value::String(image.mxc.clone()));
        put(
            &mut answer,
            "og:image:type",
            Value::String(image.content_type.clone()),
        );
        if let Some((width, height)) = image.dimensions {
            put(&mut answer, "og:image:width", Value::from(width));
            put(&mut answer, "og:image:height", Value::from(height));
        }
        put(&mut answer, "matrix:image:size", Value::from(image.size));
    }
    Value::Object(answer)
}
