//! The `:wired` `:connected` entry: how much of the Connected feed runs, and
//! the check an admin's write must pass.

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

/// The Connected settings in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectedSettings {
    /// The instance's mode.
    pub mode: ConnectedMode,
}

impl ConnectedSettings {
    /// What applies while nothing is stored.
    pub const DEFAULT: Self = Self {
        mode: ConnectedMode::Passive,
    };

    /// The settings with the stored mode `value`.
    ///
    /// An unknown or ill-typed one keeps the default, with a warning.
    fn with_stored_mode(value: &Value) -> Self {
        let Some(mode) = value.as_str().and_then(ConnectedMode::parse) else {
            warn!(
                setting = "mode",
                value = %value,
                "a stored :connected setting is unusable; the default stands"
            );
            return Self::DEFAULT;
        };
        Self { mode }
    }
}

/// The stored `:wired` `:connected` value over the defaults.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn connected_settings(db: &PgPool) -> AppResult<ConnectedSettings> {
    let row = stored(db, GROUP_WIRED, KEY_CONNECTED).await?;
    Ok(row.as_ref().and_then(|value| value.get("mode")).map_or(
        ConnectedSettings::DEFAULT,
        ConnectedSettings::with_stored_mode,
    ))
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
    for (name, setting) in fields {
        if name != "mode" {
            return Err(format!("unknown {key} setting {name}"));
        }
        if setting.as_str().and_then(ConnectedMode::parse).is_none() {
            return Err("mode must be off, passive or crawl".to_owned());
        }
    }
    Ok(())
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
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        write(&pool, GROUP_WIRED, KEY_CONNECTED, value)
            .await
            .expect("the row writes");
        connected_settings(&pool).await.expect("read").mode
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
        assert_eq!(
            defaults,
            json!({"mode": ConnectedSettings::DEFAULT.mode.name()}),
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
