//! The caller's Connected preferences (`/wired/timelines/connected/preferences`).

use axum::{Json, extract::State};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tracing::debug;

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    extract::{ApiBody, flex},
    models::{
        connected_preferences::{self, ConnectedPreferences, Consent},
        connected_served,
        user::User,
    },
    oauth::scopes::{READ_ACCOUNTS, WRITE_ACCOUNTS},
    state::AppState,
};

/// The refusal of a `consent` that is not one of the four choices.
const BAD_CONSENT: &str = "consent must be off, connected, learning or device";

/// The refusal of a language list with a bad code or too many of them.
const BAD_LANGUAGES: &str = "languages must be up to 20 two- or three-letter language codes";

/// The most languages a user may keep.
const MAX_LANGUAGES: usize = 20;

/// The preferences as both verbs answer them.
#[derive(Debug, Serialize)]
pub(super) struct PreferencesEntity {
    /// The user's choice, `null` until they make one.
    consent: Option<&'static str>,
    /// The language filter.
    language_filter: LanguageFilterEntity,
}

/// The language filter of a [`PreferencesEntity`].
#[derive(Debug, Serialize)]
struct LanguageFilterEntity {
    /// Whether Connected drops posts in other languages.
    enabled: bool,
    /// The languages kept.
    languages: Vec<String>,
}

/// A PUT body: any subset of the preferences.
#[derive(Debug, Deserialize)]
pub(super) struct PreferencesPatch {
    /// The new choice; an explicit `null` is `Some(Value::Null)`, not absent.
    #[serde(default, deserialize_with = "present")]
    consent: Option<Value>,
    /// The changes to the language filter.
    language_filter: Option<LanguageFilterPatch>,
}

/// The language filter part of a [`PreferencesPatch`].
#[derive(Debug, Deserialize)]
struct LanguageFilterPatch {
    /// Whether the filter is on, if that changes.
    #[serde(default, deserialize_with = "flex::opt_bool")]
    enabled: Option<bool>,
    /// The new language list, if it changes.
    languages: Option<Vec<String>>,
}

/// Keeps a key that is present, `null` included, apart from an absent one.
fn present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// `GET /api/v1/wired/timelines/connected/preferences` — the caller's preferences.
pub(super) async fn show(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<PreferencesEntity>> {
    auth.require(READ_ACCOUNTS)?;
    let prefs = connected_preferences::get(&state.db, auth.0.id).await?;
    Ok(Json(entity(&prefs, &auth.0)))
}

/// `PUT /api/v1/wired/timelines/connected/preferences` — changes any subset, answers them all.
///
/// Leaving the learning tier deletes what was logged about the caller.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiBody(patch): ApiBody<PreferencesPatch>,
) -> AppResult<Json<PreferencesEntity>> {
    auth.require(WRITE_ACCOUNTS)?;
    let current = connected_preferences::get(&state.db, auth.0.id).await?;
    let patched = apply_patch(current.clone(), patch)?;
    // Before the write, so a failed delete leaves a PUT that can be retried.
    if current.consent == Some(Consent::Learning) && patched.consent != current.consent {
        let deleted = connected_served::delete_for_user(&state.db, auth.0.id).await?;
        debug!(user = %auth.0.id, deleted, "connected served log deleted");
    }
    if patched != current {
        connected_preferences::put(&state.db, auth.0.id, &patched).await?;
    }
    Ok(Json(entity(&patched, &auth.0)))
}

/// `prefs` as the API answers them for `user`.
fn entity(prefs: &ConnectedPreferences, user: &User) -> PreferencesEntity {
    PreferencesEntity {
        consent: prefs.consent.map(Consent::name),
        language_filter: LanguageFilterEntity {
            enabled: prefs.language_filter,
            languages: connected_preferences::effective_languages(prefs, user),
        },
    }
}

/// `current` with `patch` applied, or the 422 of the first invalid value.
fn apply_patch(
    current: ConnectedPreferences,
    patch: PreferencesPatch,
) -> AppResult<ConnectedPreferences> {
    let mut patched = current;
    if let Some(requested) = patch.consent {
        let consent = requested
            .as_str()
            .and_then(Consent::parse)
            .ok_or_else(|| AppError::Unprocessable(BAD_CONSENT.to_owned()))?;
        patched.consent = Some(consent);
    }
    if let Some(filter) = patch.language_filter {
        if let Some(enabled) = filter.enabled {
            patched.language_filter = enabled;
        }
        if let Some(languages) = filter.languages {
            patched.languages = checked_languages(languages)?;
        }
    }
    Ok(patched)
}

/// `requested` without duplicates, in order, or the 422 of an invalid list.
fn checked_languages(requested: Vec<String>) -> AppResult<Vec<String>> {
    let mut languages: Vec<String> = Vec::new();
    for code in requested {
        if !connected_preferences::is_language_code(&code) {
            return Err(AppError::Unprocessable(BAD_LANGUAGES.to_owned()));
        }
        if !languages.contains(&code) {
            languages.push(code);
        }
    }
    if languages.len() > MAX_LANGUAGES {
        return Err(AppError::Unprocessable(BAD_LANGUAGES.to_owned()));
    }
    Ok(languages)
}
