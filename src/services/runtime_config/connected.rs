//! The `:wired` `:connected` entry: how much of the Connected feed runs, which
//! embeddings it uses, whether a learned model ranks it, and the check an
//! admin's write must pass.

use serde_json::Value;
use sqlx::PgPool;
use tracing::warn;

use super::{storage::stored, wire::to_storage};
use crate::{
    error::AppResult,
    services::config_registry::{GROUP_WIRED, KEY_CONNECTED},
};

/// How much of the Connected feed runs on this instance.
///
/// The order is `Off < Passive < Crawl`: each mode does all the one before does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConnectedMode {
    /// No ranking, no Connected timeline, no trends.
    Off,
    /// Ranks what federation delivers; never crawls.
    Passive,
    /// Passive plus the peer crawl.
    Crawl,
}

impl ConnectedMode {
    /// The mode named `name` (`"off"`, `"passive"`, `"crawl"`).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "passive" => Some(Self::Passive),
            "crawl" => Some(Self::Crawl),
            _ => None,
        }
    }

    /// The wire name of the mode.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Passive => "passive",
            Self::Crawl => "crawl",
        }
    }

    /// Whether ranking runs at all.
    #[must_use]
    pub const fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether the peer crawl runs.
    #[must_use]
    pub const fn crawls(self) -> bool {
        matches!(self, Self::Crawl)
    }
}

/// Which embedding models run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmbeddingSwitches {
    /// Whether post text is embedded.
    pub text: bool,
    /// Whether post images are embedded.
    pub image: bool,
}

/// The Connected settings in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectedSettings {
    /// The instance's mode.
    pub mode: ConnectedMode,
    /// Which embeddings Connected ranks by.
    pub embeddings: EmbeddingSwitches,
    /// Whether an activated learned model ranks the Connected timeline.
    pub learned_ranking: bool,
}

impl ConnectedSettings {
    /// What applies while nothing is stored.
    pub const DEFAULT: Self = Self {
        mode: ConnectedMode::Passive,
        embeddings: EmbeddingSwitches {
            text: false,
            image: false,
        },
        learned_ranking: false,
    };

    /// The defaults overlaid with the stored `row`.
    fn overlaid(row: &Value) -> Self {
        let default = Self::DEFAULT;
        let switch = |name, fallback| field(row, name, Value::as_bool).unwrap_or(fallback);
        Self {
            mode: field(row, "mode", |value| {
                value.as_str().and_then(ConnectedMode::parse)
            })
            .unwrap_or(default.mode),
            embeddings: EmbeddingSwitches {
                text: switch("text_embeddings", default.embeddings.text),
                image: switch("image_embeddings", default.embeddings.image),
            },
            learned_ranking: switch("learned_ranking", default.learned_ranking),
        }
    }
}

/// The stored subkey `name` as `read` types it.
///
/// `None` when it is absent, or (with a warning) when it is unusable.
fn field<T, F>(row: &Value, name: &str, read: F) -> Option<T>
where
    F: FnOnce(&Value) -> Option<T>,
{
    let value = row.get(name)?;
    let typed = read(value);
    if typed.is_none() {
        warn!(
            setting = name,
            value = %value,
            "a stored :connected setting is unusable; the default stands"
        );
    }
    typed
}

/// The stored `:wired` `:connected` value over the defaults.
///
/// A missing or ill-typed field keeps its default.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn connected_settings(db: &PgPool) -> AppResult<ConnectedSettings> {
    let row = stored(db, GROUP_WIRED, KEY_CONNECTED).await?;
    Ok(row
        .as_ref()
        .map_or(ConnectedSettings::DEFAULT, ConnectedSettings::overlaid))
}

/// Checks one stored-form subkey `name` of `:connected`.
///
/// # Errors
///
/// The message the admin API answers 422 with.
fn check_setting(name: &str, setting: &Value) -> Result<(), String> {
    match name {
        "mode" => setting
            .as_str()
            .and_then(ConnectedMode::parse)
            .map(drop)
            .ok_or_else(|| "mode must be off, passive or crawl".to_owned()),
        "text_embeddings" | "image_embeddings" | "learned_ranking" => setting
            .is_boolean()
            .then_some(())
            .ok_or_else(|| format!("{name} must be a boolean")),
        _ => Err(format!("unknown {KEY_CONNECTED} setting {name}")),
    }
}

/// Checks an upsert's wire value for `:connected`; `Ok` for any other key.
///
/// # Errors
///
/// The message the admin API answers 422 with.
pub(super) fn check_value(key: &str, value: &Value) -> Result<(), String> {
    if key != KEY_CONNECTED {
        return Ok(());
    }
    let decoded = to_storage(value);
    let fields = match &decoded {
        Value::Object(fields) => fields,
        Value::Array(items) if items.is_empty() => return Ok(()),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            return Err(format!("{key} takes a keyword list"));
        }
    };
    fields
        .iter()
        .try_for_each(|(name, setting)| check_setting(name, setting))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{config::Config, services::config_registry, services::runtime_config::write};

    /// Every mode, weakest first.
    const MODES: [ConnectedMode; 3] = [
        ConnectedMode::Off,
        ConnectedMode::Passive,
        ConnectedMode::Crawl,
    ];

    /// The mode read back after `value` is stored.
    async fn read_back(value: &Value) -> ConnectedMode {
        settings_from(value).await.mode
    }

    /// An empty store reads as passive.
    #[tokio::test]
    async fn no_row_answers_passive() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let settings = connected_settings(&pool).await.expect("read");
        assert_eq!(settings, ConnectedSettings::DEFAULT, "nothing stored");
        assert_eq!(settings.mode, ConnectedMode::Passive, "passive by default");
    }

    /// Each stored mode is answered.
    #[tokio::test]
    async fn stored_modes_are_answered() {
        for mode in MODES {
            assert_eq!(read_back(&json!({"mode": mode.name()})).await, mode);
        }
    }

    /// An unusable stored value leaves passive standing.
    #[tokio::test]
    async fn unusable_stored_modes_keep_passive() {
        for value in [
            json!({"mode": "sometimes"}),
            json!({"mode": 2}),
            json!({"mode": null}),
            json!({}),
            json!(7),
        ] {
            assert_eq!(read_back(&value).await, ConnectedMode::Passive, "{value}");
        }
    }

    /// The settings read back after `value` is stored.
    async fn settings_from(value: &Value) -> ConnectedSettings {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        write(&pool, GROUP_WIRED, KEY_CONNECTED, value)
            .await
            .expect("the row writes");
        connected_settings(&pool).await.expect("read")
    }

    /// Each embedding switch is off until stored, and stored values are read.
    #[tokio::test]
    async fn stored_switches_are_answered() {
        for (value, text, image) in [
            (json!({"mode": "crawl"}), false, false),
            (json!({"text_embeddings": true}), true, false),
            (json!({"image_embeddings": true}), false, true),
            (
                json!({"text_embeddings": true, "image_embeddings": true}),
                true,
                true,
            ),
        ] {
            let settings = settings_from(&value).await;
            assert_eq!(settings.embeddings.text, text, "{value}");
            assert_eq!(settings.embeddings.image, image, "{value}");
            assert!(!settings.learned_ranking, "{value}");
        }
    }

    /// Learned ranking is off until stored, and a stored value is read.
    #[tokio::test]
    async fn stored_learned_ranking_is_answered() {
        for (value, expected) in [
            (json!({}), false),
            (json!({"learned_ranking": true}), true),
            (json!({"learned_ranking": false}), false),
            (json!({"learned_ranking": "yes"}), false),
        ] {
            let settings = settings_from(&value).await;
            assert_eq!(settings.learned_ranking, expected, "{value}");
        }
    }

    /// An ill-typed field keeps its own default without spoiling the others.
    #[tokio::test]
    async fn ill_typed_switches_are_ignored() {
        let settings = settings_from(
            &json!({"mode": "crawl", "text_embeddings": "yes", "image_embeddings": true}),
        )
        .await;
        assert_eq!(
            settings,
            ConnectedSettings {
                mode: ConnectedMode::Crawl,
                embeddings: EmbeddingSwitches {
                    text: false,
                    image: true,
                },
                learned_ranking: false,
            }
        );
        let other = settings_from(&json!({"mode": 2, "text_embeddings": true})).await;
        assert_eq!(other.mode, ConnectedMode::Passive, "the default mode");
        assert!(other.embeddings.text, "the good switch stands");
    }

    /// Every switch takes either boolean in wire form, and nothing else.
    #[test]
    fn check_value_judges_the_switches() {
        for name in ["text_embeddings", "image_embeddings", "learned_ranking"] {
            let keyword = format!(":{name}");
            for flag in [true, false] {
                let value = json!([{"tuple": [keyword, flag]}]);
                check_value(KEY_CONNECTED, &value).expect("a boolean");
            }
            for wrong in [json!("yes"), json!(1), json!(null)] {
                let value = json!([{"tuple": [keyword, wrong]}]);
                assert_eq!(
                    check_value(KEY_CONNECTED, &value),
                    Err(format!("{name} must be a boolean")),
                    "{value}"
                );
            }
        }
    }

    /// Each mode is acceptable in wire form, as are the registry's defaults.
    #[test]
    fn check_value_accepts_every_mode() {
        for mode in MODES {
            let value = json!([{"tuple": [":mode", mode.name()]}]);
            check_value(KEY_CONNECTED, &value).expect("an acceptable mode");
        }
        check_value(KEY_CONNECTED, &json!([])).expect("nothing to set");
        let entry = config_registry::find(GROUP_WIRED, KEY_CONNECTED).expect("registered");
        let defaults = (entry.defaults)(&Config::for_tests());
        check_value(KEY_CONNECTED, &defaults).expect("the defaults are acceptable");
        let fallback = ConnectedSettings::DEFAULT;
        assert_eq!(
            defaults,
            json!({
                "mode": fallback.mode.name(),
                "text_embeddings": fallback.embeddings.text,
                "image_embeddings": fallback.embeddings.image,
                "learned_ranking": fallback.learned_ranking,
            }),
            "the registry and the reader agree"
        );
    }

    /// Unknown modes, unknown subkeys and non-keyword values are refused.
    #[test]
    fn check_value_refuses_the_rest() {
        for (value, message) in [
            (
                json!([{"tuple": [":mode", "sometimes"]}]),
                "mode must be off, passive or crawl",
            ),
            (
                json!([{"tuple": [":mode", 1]}]),
                "mode must be off, passive or crawl",
            ),
            (
                json!([{"tuple": [":speed", 1]}]),
                "unknown :connected setting speed",
            ),
            (json!("crawl"), ":connected takes a keyword list"),
            (json!(["crawl"]), ":connected takes a keyword list"),
        ] {
            assert_eq!(
                check_value(KEY_CONNECTED, &value),
                Err(message.to_owned()),
                "{value}"
            );
        }
    }

    /// Another key's value is not this module's to judge.
    #[test]
    fn other_keys_pass() {
        check_value(":instance", &json!("anything")).expect("only :connected is checked here");
    }

    /// Names round-trip through parsing, and nothing else parses.
    #[test]
    fn names_round_trip() {
        for mode in MODES {
            assert_eq!(ConnectedMode::parse(mode.name()), Some(mode));
        }
        assert_eq!(ConnectedMode::parse("Crawl"), None, "case matters");
        assert_eq!(ConnectedMode::parse(""), None, "no empty mode");
    }

    /// Only off stops ranking, only crawl crawls, and the modes are ordered.
    #[test]
    fn modes_switch_and_order() {
        let [off, passive, crawl] = MODES;
        assert!(!off.is_on() && passive.is_on() && crawl.is_on(), "is_on");
        assert!(
            !off.crawls() && !passive.crawls() && crawl.crawls(),
            "crawls"
        );
        assert!(off < passive && passive < crawl, "weakest first");
    }
}
