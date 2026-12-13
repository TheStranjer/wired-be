//! The `connected_preferences` table: a local user's Connected choices.
//!
//! A user without a row has [`ConnectedPreferences::DEFAULT`]. An empty
//! language list stands for the user's own language, which
//! [`effective_languages`] resolves.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{error::AppResult, models::user::User};

/// [`get`]: one user's row.
const GET_SQL: &str = "SELECT consent, language_filter, languages \
     FROM connected_preferences WHERE user_id = $1";

/// [`put`]: one user's choices, written over any earlier row.
const PUT_SQL: &str = "INSERT INTO connected_preferences \
     (user_id, consent, language_filter, languages) VALUES ($1, $2, $3, $4) \
     ON CONFLICT (user_id) DO UPDATE SET consent = EXCLUDED.consent, \
     language_filter = EXCLUDED.language_filter, languages = EXCLUDED.languages, \
     updated_at = now()";

/// The language of last resort.
const FALLBACK_LANGUAGE: &str = "en";

/// How far a user opts in to Connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consent {
    /// Connected is hidden for this user.
    Off,
    /// Ranked, nothing logged.
    Connected,
    /// Also logs what Connected served the user.
    Learning,
    /// The user's phone ranks locally.
    Device,
}

impl Consent {
    /// The choice named `name`, `None` for any other string.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "connected" => Some(Self::Connected),
            "learning" => Some(Self::Learning),
            "device" => Some(Self::Device),
            _ => None,
        }
    }

    /// The wire and column name of the choice.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Connected => "connected",
            Self::Learning => "learning",
            Self::Device => "device",
        }
    }
}

/// A user's stored Connected preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedPreferences {
    /// The user's choice, `None` until they make one.
    pub consent: Option<Consent>,
    /// Whether Connected drops posts in other languages.
    pub language_filter: bool,
    /// The languages kept; empty means the posting language.
    pub languages: Vec<String>,
}

impl ConnectedPreferences {
    /// What a user without a row has.
    pub const DEFAULT: Self = Self {
        consent: None,
        language_filter: true,
        languages: Vec::new(),
    };
}

/// `user_id`'s preferences, or [`ConnectedPreferences::DEFAULT`].
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the query fails.
pub async fn get(pool: &PgPool, user_id: Uuid) -> AppResult<ConnectedPreferences> {
    let stored = sqlx::query_as::<_, (Option<String>, bool, Vec<String>)>(GET_SQL)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(stored.map_or(
        ConnectedPreferences::DEFAULT,
        |(consent, language_filter, languages)| ConnectedPreferences {
            consent: consent.as_deref().and_then(Consent::parse),
            language_filter,
            languages,
        },
    ))
}

/// Whether `user_id` has opted out of Connected, read in the caller's connection.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn has_opted_out(conn: &mut PgConnection, user_id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM connected_preferences WHERE user_id = $1 AND consent = 'off')",
    )
    .bind(user_id)
    .fetch_one(conn)
    .await?)
}

/// Stores `prefs` for `user_id`.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the write
/// fails, including for a `user_id` that names no user.
pub async fn put(pool: &PgPool, user_id: Uuid, prefs: &ConnectedPreferences) -> AppResult<()> {
    sqlx::query(PUT_SQL)
        .bind(user_id)
        .bind(prefs.consent.map(Consent::name))
        .bind(prefs.language_filter)
        .bind(&prefs.languages)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The languages Connected keeps for `user`.
///
/// The stored list; when it is empty, the primary subtag of the posting
/// language, else the first two letters of the interface locale, else `en`.
#[must_use]
pub fn effective_languages(prefs: &ConnectedPreferences, user: &User) -> Vec<String> {
    if !prefs.languages.is_empty() {
        return prefs.languages.clone();
    }
    let fallback = user
        .language
        .as_deref()
        .and_then(primary_subtag)
        .unwrap_or_else(|| locale_language(&user.locale));
    vec![fallback]
}

/// Whether `code` has the shape of an ISO 639 code: two or three lowercase letters.
#[must_use]
pub fn is_language_code(code: &str) -> bool {
    (2..=3).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_lowercase())
}

/// The language of the BCP 47 `tag` (`pt` of `pt-BR`), when it is a code.
fn primary_subtag(tag: &str) -> Option<String> {
    let primary = tag.split(['-', '_']).next()?.to_ascii_lowercase();
    is_language_code(&primary).then_some(primary)
}

/// The first two letters of `locale`, or `en` for an empty one.
fn locale_language(locale: &str) -> String {
    let language = locale.chars().take(2).collect::<String>().to_lowercase();
    if language.is_empty() {
        FALLBACK_LANGUAGE.to_owned()
    } else {
        language
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

    /// The effective languages of `stored` for a user with `language` and `locale`.
    async fn resolved(stored: &[&str], language: Option<&str>, locale: &str) -> Vec<String> {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut user = local_user(db.pool(), "alice").await;
        user.language = language.map(ToOwned::to_owned);
        locale.clone_into(&mut user.locale);
        let prefs = ConnectedPreferences {
            languages: stored.iter().map(|&code| code.to_owned()).collect(),
            ..ConnectedPreferences::DEFAULT
        };
        effective_languages(&prefs, &user)
    }

    #[tokio::test]
    async fn the_stored_list_wins() {
        let languages = resolved(&["ja", "fr"], Some("de"), "es").await;

        assert_eq!(languages, ["ja", "fr"], "stored order is kept");
    }

    #[tokio::test]
    async fn an_empty_list_takes_the_posting_language() {
        assert_eq!(resolved(&[], Some("de"), "es").await, ["de"], "plain code");
        assert_eq!(
            resolved(&[], Some("pt-BR"), "es").await,
            ["pt"],
            "a tag is reduced to its language"
        );
    }

    #[tokio::test]
    async fn without_a_posting_language_the_locale_decides() {
        assert_eq!(resolved(&[], None, "zh-Hans").await, ["zh"], "two letters");
        assert_eq!(resolved(&[], Some(""), "de").await, ["de"], "empty tag");
        assert_eq!(
            resolved(&[], Some("klingon"), "de").await,
            ["de"],
            "a tag that is no code"
        );
    }

    #[tokio::test]
    async fn with_neither_it_is_english() {
        assert_eq!(resolved(&[], None, "").await, ["en"], "the last resort");
    }

    #[test]
    fn consent_names_round_trip() {
        for consent in [
            Consent::Off,
            Consent::Connected,
            Consent::Learning,
            Consent::Device,
        ] {
            assert_eq!(Consent::parse(consent.name()), Some(consent), "round trip");
        }
        assert_eq!(Consent::parse("maybe"), None, "an unknown name");
        assert_eq!(Consent::parse("Off"), None, "names are lowercase");
    }

    #[tokio::test]
    async fn no_row_answers_the_defaults() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;

        let prefs = get(&pool, alice.id).await.expect("the read works");

        assert_eq!(prefs, ConnectedPreferences::DEFAULT, "no row");
    }

    #[tokio::test]
    async fn only_off_has_opted_out() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let mut conn = pool.acquire().await.expect("a connection");

        let without_row = has_opted_out(&mut conn, alice.id).await.expect("read");
        assert!(!without_row, "no row");

        for (consent, expected) in [
            (None, false),
            (Some(Consent::Off), true),
            (Some(Consent::Connected), false),
            (Some(Consent::Learning), false),
            (Some(Consent::Device), false),
        ] {
            let chosen = ConnectedPreferences {
                consent,
                ..ConnectedPreferences::DEFAULT
            };
            put(&pool, alice.id, &chosen).await.expect("the row stores");

            let opted_out = has_opted_out(&mut conn, alice.id).await.expect("read");

            assert_eq!(opted_out, expected, "{consent:?}");
        }
    }

    #[tokio::test]
    async fn put_then_get_round_trips_and_replaces() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let chosen = ConnectedPreferences {
            consent: Some(Consent::Device),
            language_filter: false,
            languages: vec!["ja".to_owned(), "en".to_owned()],
        };

        put(&pool, alice.id, &chosen).await.expect("the insert");
        let read = get(&pool, alice.id).await.expect("the read works");
        assert_eq!(read, chosen, "every column round-trips");

        put(&pool, alice.id, &ConnectedPreferences::DEFAULT)
            .await
            .expect("the second put updates the row");
        let reread = get(&pool, alice.id).await.expect("the read works");
        assert_eq!(
            reread,
            ConnectedPreferences::DEFAULT,
            "the row was replaced"
        );
    }
}
