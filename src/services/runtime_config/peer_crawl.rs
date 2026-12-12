//! The `:wired` `:peer_crawl` entry: the budgets and switches the Connected
//! feed's peer crawl reads at run time, and the check an admin's write must
//! pass.

use serde_json::{Map, Value};
use sqlx::PgPool;
use tracing::warn;

use super::{storage::stored, wire::to_storage};
use crate::{
    error::AppResult,
    services::config_registry::{GROUP_WIRED, KEY_PEER_CRAWL},
};

/// The peer crawl settings in force.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerCrawlSettings {
    /// Whether the peer crawl and engagement refresh run.
    pub enabled: bool,
    /// Peer instances polled per hour.
    pub hourly_budget: i64,
    /// Most peer instances remembered for crawling.
    pub frontier_cap: i64,
    /// Trending posts taken from each peer per pull.
    pub trend_fetch_top_n: i64,
    /// Remote posts re-read per hour.
    pub refresh_hourly_budget: i64,
    /// Share of a refresh batch picked at random among less successful posts.
    pub refresh_sample_ratio: f64,
}

impl PeerCrawlSettings {
    /// What applies while nothing is stored.
    pub const DEFAULT: Self = Self {
        enabled: true,
        hourly_budget: 120,
        frontier_cap: 5000,
        trend_fetch_top_n: 10,
        refresh_hourly_budget: 300,
        refresh_sample_ratio: 0.1,
    };

    /// The stored `fields` over [`Self::DEFAULT`].
    fn overlaid(fields: &Map<String, Value>) -> Self {
        let default = Self::DEFAULT;
        Self {
            enabled: field(fields, "enabled", Value::as_bool).unwrap_or(default.enabled),
            hourly_budget: field(fields, "hourly_budget", Value::as_i64)
                .unwrap_or(default.hourly_budget),
            frontier_cap: field(fields, "frontier_cap", Value::as_i64)
                .unwrap_or(default.frontier_cap),
            trend_fetch_top_n: field(fields, "trend_fetch_top_n", Value::as_i64)
                .unwrap_or(default.trend_fetch_top_n),
            refresh_hourly_budget: field(fields, "refresh_hourly_budget", Value::as_i64)
                .unwrap_or(default.refresh_hourly_budget),
            refresh_sample_ratio: field(fields, "refresh_sample_ratio", Value::as_f64)
                .unwrap_or(default.refresh_sample_ratio),
        }
    }
}

/// The stored subkey `name` as `read` types it.
///
/// `None` when it is absent, or (with a warning) when it is ill-typed.
fn field<T, F>(fields: &Map<String, Value>, name: &str, read: F) -> Option<T>
where
    F: FnOnce(&Value) -> Option<T>,
{
    let value = fields.get(name)?;
    let typed = read(value);
    if typed.is_none() {
        warn!(
            setting = name,
            value = %value,
            "a stored :peer_crawl setting is ill-typed; the default stands"
        );
    }
    typed
}

/// The stored `:wired` `:peer_crawl` value over the defaults.
///
/// A missing or ill-typed field keeps its default.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn peer_crawl_settings(db: &PgPool) -> AppResult<PeerCrawlSettings> {
    let row = stored(db, GROUP_WIRED, KEY_PEER_CRAWL).await?;
    Ok(row
        .as_ref()
        .and_then(Value::as_object)
        .map_or(PeerCrawlSettings::DEFAULT, PeerCrawlSettings::overlaid))
}

/// What one `:peer_crawl` subkey accepts.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// A boolean.
    Switch,
    /// An integer from zero to the carried maximum.
    Count(i64),
    /// A number from zero to one.
    Ratio,
}

impl Rule {
    /// The rule of the subkey `name`, `None` for an unknown one.
    fn of(name: &str) -> Option<Self> {
        match name {
            "enabled" => Some(Self::Switch),
            "hourly_budget" | "refresh_hourly_budget" => Some(Self::Count(10_000)),
            "frontier_cap" => Some(Self::Count(100_000)),
            "trend_fetch_top_n" => Some(Self::Count(40)),
            "refresh_sample_ratio" => Some(Self::Ratio),
            _ => None,
        }
    }

    /// Whether `value` has the type and range the rule asks for.
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Switch => value.is_boolean(),
            Self::Count(max) => value
                .as_i64()
                .is_some_and(|count| (0..=max).contains(&count)),
            Self::Ratio => value
                .as_f64()
                .is_some_and(|ratio| (0.0..=1.0).contains(&ratio)),
        }
    }

    /// The refusal of a value the rule does not accept for `name`.
    fn refusal(self, name: &str) -> String {
        match self {
            Self::Switch => format!("{name} must be a boolean"),
            Self::Count(max) => format!("{name} must be an integer between 0 and {max}"),
            Self::Ratio => format!("{name} must be a number between 0.0 and 1.0"),
        }
    }
}

/// Checks an upsert's wire value for `:peer_crawl`; `Ok` for any other key.
///
/// # Errors
///
/// The message the admin API answers 422 with.
pub(super) fn check_value(key: &str, value: &Value) -> Result<(), String> {
    if key != KEY_PEER_CRAWL {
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
        let Some(rule) = Rule::of(name) else {
            return Err(format!("unknown {key} setting {name}"));
        };
        if !rule.accepts(setting) {
            return Err(rule.refusal(name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{config::Config, services::config_registry, services::runtime_config::write};

    /// The message `check_value` refuses `value` with.
    fn refusal(value: &Value) -> String {
        check_value(KEY_PEER_CRAWL, value).expect_err("the value is not acceptable")
    }

    /// The settings read back after `value` is stored.
    async fn read_back(value: &Value) -> PeerCrawlSettings {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        write(&pool, GROUP_WIRED, KEY_PEER_CRAWL, value)
            .await
            .expect("the row writes");
        peer_crawl_settings(&pool).await.expect("read")
    }

    /// An empty store reads as [`PeerCrawlSettings::DEFAULT`].
    #[tokio::test]
    async fn no_row_answers_the_defaults() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        assert_eq!(
            peer_crawl_settings(&pool).await.expect("read"),
            PeerCrawlSettings::DEFAULT,
            "nothing stored"
        );
    }

    /// Each stored field wins over its default.
    #[tokio::test]
    async fn stored_values_override_defaults() {
        let settings = read_back(&json!({"hourly_budget": 60, "refresh_sample_ratio": 0.25})).await;
        assert_eq!(settings.hourly_budget, 60, "the stored budget");
        assert!(
            (settings.refresh_sample_ratio - 0.25).abs() < 1e-9,
            "the stored ratio"
        );
        assert_eq!(
            settings.frontier_cap,
            PeerCrawlSettings::DEFAULT.frontier_cap,
            "an absent field keeps its default"
        );

        let every = read_back(&json!({
            "enabled": false,
            "hourly_budget": 1,
            "frontier_cap": 2,
            "trend_fetch_top_n": 3,
            "refresh_hourly_budget": 4,
            "refresh_sample_ratio": 1,
        }))
        .await;
        assert_eq!(
            every,
            PeerCrawlSettings {
                enabled: false,
                hourly_budget: 1,
                frontier_cap: 2,
                trend_fetch_top_n: 3,
                refresh_hourly_budget: 4,
                refresh_sample_ratio: 1.0,
            },
            "each stored field wins, and a whole ratio reads as a number"
        );
    }

    /// A stored field of the wrong type leaves its default standing.
    #[tokio::test]
    async fn ill_typed_stored_fields_keep_defaults() {
        let settings = read_back(&json!({
            "enabled": "no",
            "hourly_budget": 1.5,
            "frontier_cap": "many",
            "trend_fetch_top_n": null,
            "refresh_hourly_budget": [1],
            "refresh_sample_ratio": "half",
        }))
        .await;
        assert_eq!(settings, PeerCrawlSettings::DEFAULT, "nothing usable");
        assert_eq!(
            read_back(&json!(7)).await,
            PeerCrawlSettings::DEFAULT,
            "a row that is no keyword list stands aside"
        );
    }

    /// The registry's defaults and the range ends are all acceptable.
    #[test]
    fn check_value_accepts_the_defaults() {
        let entry = config_registry::find(GROUP_WIRED, KEY_PEER_CRAWL).expect("registered");
        let defaults = (entry.defaults)(&Config::for_tests());
        check_value(KEY_PEER_CRAWL, &defaults).expect("the defaults are acceptable");
        assert_eq!(
            defaults.as_object().map(PeerCrawlSettings::overlaid),
            Some(PeerCrawlSettings::DEFAULT),
            "the registry and the reader agree"
        );
        for value in [
            json!([]),
            json!([{"tuple": [":hourly_budget", 0]}, {"tuple": [":frontier_cap", 100_000]}]),
            json!({"trend_fetch_top_n": 40, "refresh_sample_ratio": 0}),
        ] {
            check_value(KEY_PEER_CRAWL, &value).expect("an acceptable value");
        }
    }

    /// A value that is no keyword list is refused.
    #[test]
    fn non_keyword_values_are_refused() {
        for value in [json!(1), json!("on"), json!(null), json!(["enabled"])] {
            assert_eq!(
                refusal(&value),
                ":peer_crawl takes a keyword list",
                "{value}"
            );
        }
    }

    /// A subkey outside the six is refused by name.
    #[test]
    fn unknown_subkeys_are_refused() {
        assert_eq!(
            refusal(&json!([{"tuple": [":per_host_spacing", 1]}])),
            "unknown :peer_crawl setting per_host_spacing",
            "a code constant is no setting"
        );
    }

    /// Every integer subkey refuses values outside its range.
    #[test]
    fn out_of_range_integers_are_refused() {
        for (name, value, max) in [
            ("hourly_budget", json!(10_001), 10_000),
            ("hourly_budget", json!(-1), 10_000),
            ("frontier_cap", json!(100_001), 100_000),
            ("trend_fetch_top_n", json!(41), 40),
            ("refresh_hourly_budget", json!(2.5), 10_000),
            ("refresh_hourly_budget", json!("9"), 10_000),
        ] {
            assert_eq!(
                refusal(&json!([{"tuple": [name, value]}])),
                format!("{name} must be an integer between 0 and {max}"),
                "{name} {value}"
            );
        }
    }

    /// The ratio stays between zero and one.
    #[test]
    fn a_ratio_above_one_is_refused() {
        for value in [json!(1.01), json!(-0.1), json!("0.5")] {
            assert_eq!(
                refusal(&json!({"refresh_sample_ratio": value})),
                "refresh_sample_ratio must be a number between 0.0 and 1.0",
                "{value}"
            );
        }
    }

    /// `enabled` takes a boolean only.
    #[test]
    fn a_non_boolean_enabled_is_refused() {
        assert_eq!(
            refusal(&json!({"enabled": "true"})),
            "enabled must be a boolean",
            "a string is no switch"
        );
    }

    /// Another key's value is not this module's to judge.
    #[test]
    fn other_keys_pass() {
        check_value(":instance", &json!("anything")).expect("only :peer_crawl is checked here");
    }
}
