//! Reads the `MATRIX_*` settings into [`MatrixConfig`].
//!
//! They are read only when `matrix` is in `PROTOCOLS`; otherwise they are
//! ignored, so a stray value is not an error and the config holds the
//! defaults.

use std::{fmt, path::PathBuf};

use crate::protocols::ProtocolId;

#[cfg(doc)]
use super::Config;

use super::{
    defaults::{
        DEFAULT_MATRIX_FEDERATION, DEFAULT_MATRIX_FEDERATION_CONCURRENCY,
        DEFAULT_MATRIX_MAX_JOIN_MEMBERS, DEFAULT_MATRIX_PRESENCE,
        DEFAULT_MATRIX_STATE_RES_CONCURRENCY, DEFAULT_MATRIX_URL_PREVIEWS,
        DEFAULT_MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS,
    },
    error::ConfigError,
    exposure::ExposureSettings,
    federation_types::Toggle,
    parse::{boolean, comma_list, number, trimmed},
    protocols::enabled_protocols,
    vars::{
        MATRIX_APP_SERVICE_CONFIG_FILES_VAR, MATRIX_FEDERATION_CONCURRENCY_VAR,
        MATRIX_FEDERATION_VAR, MATRIX_MAX_JOIN_MEMBERS_VAR, MATRIX_PRESENCE_VAR,
        MATRIX_REGISTRATION_SHARED_SECRET_VAR, MATRIX_REGISTRATION_VAR, MATRIX_SERVER_NAME_VAR,
        MATRIX_SIGNING_KEY_VAR, MATRIX_STATE_RES_CONCURRENCY_VAR, MATRIX_TRUSTED_KEY_SERVERS_VAR,
        MATRIX_URL_PREVIEWS_VAR, MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS_VAR,
    },
};

use self::server_name::parse_server_name;
pub use self::server_notices::ServerNoticesConfig;
pub use self::signing_key::MatrixSigningKey;
use self::signing_key::parse_signing_key;

mod server_name;
mod server_notices;
mod signing_key;

/// Who may register through the Matrix `/register` endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixRegistration {
    /// Anyone may register.
    Open,
    /// Registering needs a registration token.
    Token,
    /// Nobody may register through `/register`.
    Closed,
}

impl MatrixRegistration {
    /// The spelling `MATRIX_REGISTRATION` uses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Token => "token",
            Self::Closed => "closed",
        }
    }

    /// Reads a `MATRIX_REGISTRATION` value, ignoring case and whitespace.
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "token" => Some(Self::Token),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

/// The Matrix homeserver settings [`Config`] carries.
///
/// Every `MATRIX_*` variable lands here. `Debug` hides the signing key's
/// seed and the shared secret.
#[derive(Clone, PartialEq, Eq)]
pub struct MatrixConfig {
    /// The server name in every user and room ID, from `MATRIX_SERVER_NAME`;
    /// the instance's [`local_domain`](Config::local_domain) when unset.
    pub server_name: String,
    /// The federation signing key, from `MATRIX_SIGNING_KEY`; `None` when
    /// unset, and a key is then generated and stored once elsewhere.
    pub signing_key: Option<MatrixSigningKey>,
    /// The policy for `/register`, from `MATRIX_REGISTRATION`; it follows the
    /// instance's registration setting when unset.
    pub registration: MatrixRegistration,
    /// The secret that enables shared-secret admin registration, from
    /// `MATRIX_REGISTRATION_SHARED_SECRET`; `None` leaves it off.
    pub registration_shared_secret: Option<String>,
    /// Whether presence is on, from `MATRIX_PRESENCE`.
    pub presence: Toggle,
    /// Whether the URL preview endpoint fetches pages, from
    /// `MATRIX_URL_PREVIEWS`: while off `preview_url` is refused with 404.
    pub url_previews: Toggle,
    /// Whether the user directory searches every local user, from
    /// `MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS`: while off only users who
    /// share a room with the searcher or are in a public one are found.
    pub user_directory_search_all_users: Toggle,
    /// Whether the homeserver federates, from `MATRIX_FEDERATION`: while off
    /// nothing goes out and inbound federation is answered with 403.
    pub federation: Toggle,
    /// The member count above which a remote join is refused, from
    /// `MATRIX_MAX_JOIN_MEMBERS`.
    pub max_join_members: usize,
    /// The notary servers key lookups go through, from
    /// `MATRIX_TRUSTED_KEY_SERVERS`; empty when unset.
    pub trusted_key_servers: Vec<String>,
    /// How many outbound transactions run at once, from
    /// `MATRIX_FEDERATION_CONCURRENCY`.
    pub federation_concurrency: usize,
    /// How many state-resolution or backfill jobs run at once, from
    /// `MATRIX_STATE_RES_CONCURRENCY`.
    pub state_res_concurrency: usize,
    /// The server-notices account and rooms, from the
    /// `MATRIX_SERVER_NOTICES_*` variables; `None` leaves server notices off.
    pub server_notices: Option<ServerNoticesConfig>,
    /// The application service registration files, from
    /// `MATRIX_APP_SERVICE_CONFIG_FILES`; empty when unset. They are read at
    /// startup, not here.
    pub app_service_config_files: Vec<PathBuf>,
}

impl MatrixConfig {
    /// The settings an unset environment gives, for `server_name` and
    /// `registration`.
    #[must_use]
    pub fn defaults(server_name: &str, registration: MatrixRegistration) -> Self {
        Self {
            server_name: server_name.to_owned(),
            signing_key: None,
            registration,
            registration_shared_secret: None,
            presence: Toggle::new(DEFAULT_MATRIX_PRESENCE),
            url_previews: Toggle::new(DEFAULT_MATRIX_URL_PREVIEWS),
            user_directory_search_all_users: Toggle::new(
                DEFAULT_MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS,
            ),
            federation: Toggle::new(DEFAULT_MATRIX_FEDERATION),
            max_join_members: DEFAULT_MATRIX_MAX_JOIN_MEMBERS,
            trusted_key_servers: Vec::new(),
            federation_concurrency: DEFAULT_MATRIX_FEDERATION_CONCURRENCY,
            state_res_concurrency: DEFAULT_MATRIX_STATE_RES_CONCURRENCY,
            server_notices: None,
            app_service_config_files: Vec::new(),
        }
    }
}

impl fmt::Debug for MatrixConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MatrixConfig")
            .field("server_name", &self.server_name)
            .field("signing_key", &self.signing_key)
            .field("registration", &self.registration)
            .field(
                "registration_shared_secret",
                &self
                    .registration_shared_secret
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field("presence", &self.presence)
            .field("url_previews", &self.url_previews)
            .field(
                "user_directory_search_all_users",
                &self.user_directory_search_all_users,
            )
            .field("federation", &self.federation)
            .field("max_join_members", &self.max_join_members)
            .field("trusted_key_servers", &self.trusted_key_servers)
            .field("federation_concurrency", &self.federation_concurrency)
            .field("state_res_concurrency", &self.state_res_concurrency)
            .field("server_notices", &self.server_notices)
            .field("app_service_config_files", &self.app_service_config_files)
            .finish()
    }
}

/// Reads the Matrix settings, or gives the defaults when `matrix` is not in
/// `PROTOCOLS`.
///
/// `local_domain` is the default server name and `exposure` decides the
/// default registration policy.
///
/// # Errors
///
/// Returns the error of `PROTOCOLS` when it is invalid, and
/// [`ConfigError::InvalidMatrixSetting`] or [`ConfigError::InvalidNumber`] /
/// [`ConfigError::InvalidBoolean`] for a bad `MATRIX_*` value, but only when
/// `matrix` is enabled.
pub(crate) fn matrix_config<F>(
    lookup: &F,
    local_domain: &str,
    exposure: &ExposureSettings,
) -> Result<MatrixConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let registration = default_registration(exposure);
    if enabled_protocols(lookup)?.contains(ProtocolId::Matrix) {
        read_matrix(lookup, local_domain, registration)
    } else {
        Ok(MatrixConfig::defaults(local_domain, registration))
    }
}

/// The registration policy that follows the instance's own: open while
/// registrations are open, token while invites stand in for them, closed
/// otherwise.
const fn default_registration(exposure: &ExposureSettings) -> MatrixRegistration {
    if exposure.registrations_open.get() {
        MatrixRegistration::Open
    } else if exposure.invites_enabled.get() {
        MatrixRegistration::Token
    } else {
        MatrixRegistration::Closed
    }
}

/// Reads every `MATRIX_*` variable.
///
/// # Errors
///
/// Returns the error of the first variable with an invalid value.
fn read_matrix<F>(
    lookup: &F,
    local_domain: &str,
    default_registration: MatrixRegistration,
) -> Result<MatrixConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    Ok(MatrixConfig {
        server_name: server_name(lookup, local_domain)?,
        signing_key: signing_key(lookup)?,
        registration: registration(lookup, default_registration)?,
        registration_shared_secret: trimmed(lookup, MATRIX_REGISTRATION_SHARED_SECRET_VAR),
        presence: boolean(lookup, MATRIX_PRESENCE_VAR, DEFAULT_MATRIX_PRESENCE)?.into(),
        url_previews: boolean(lookup, MATRIX_URL_PREVIEWS_VAR, DEFAULT_MATRIX_URL_PREVIEWS)?.into(),
        user_directory_search_all_users: boolean(
            lookup,
            MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS_VAR,
            DEFAULT_MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS,
        )?
        .into(),
        federation: boolean(lookup, MATRIX_FEDERATION_VAR, DEFAULT_MATRIX_FEDERATION)?.into(),
        max_join_members: positive(
            lookup,
            MATRIX_MAX_JOIN_MEMBERS_VAR,
            DEFAULT_MATRIX_MAX_JOIN_MEMBERS,
        )?,
        trusted_key_servers: trusted_key_servers(lookup)?,
        federation_concurrency: positive(
            lookup,
            MATRIX_FEDERATION_CONCURRENCY_VAR,
            DEFAULT_MATRIX_FEDERATION_CONCURRENCY,
        )?,
        state_res_concurrency: positive(
            lookup,
            MATRIX_STATE_RES_CONCURRENCY_VAR,
            DEFAULT_MATRIX_STATE_RES_CONCURRENCY,
        )?,
        server_notices: server_notices::read(lookup)?,
        app_service_config_files: app_service_config_files(lookup),
    })
}

/// Reads `MATRIX_APP_SERVICE_CONFIG_FILES`, a comma list of file paths.
fn app_service_config_files<F>(lookup: &F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = lookup(MATRIX_APP_SERVICE_CONFIG_FILES_VAR).unwrap_or_default();
    comma_list(&raw).into_iter().map(PathBuf::from).collect()
}

/// The error for a bad value of `var`.
fn invalid(var: &'static str, reason: &str) -> ConfigError {
    ConfigError::InvalidMatrixSetting {
        var,
        reason: reason.to_owned(),
    }
}

/// Reads `MATRIX_SERVER_NAME`, `local_domain` when unset, and validates it.
fn server_name<F>(lookup: &F, local_domain: &str) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    trimmed(lookup, MATRIX_SERVER_NAME_VAR).map_or_else(
        || {
            parse_server_name(local_domain).map_err(|reason| {
                invalid(
                    MATRIX_SERVER_NAME_VAR,
                    &format!("the instance domain is not usable as the default: {reason}"),
                )
            })
        },
        |raw| parse_server_name(&raw).map_err(|reason| invalid(MATRIX_SERVER_NAME_VAR, &reason)),
    )
}

/// Reads `MATRIX_SIGNING_KEY`, `None` when unset or blank.
fn signing_key<F>(lookup: &F) -> Result<Option<MatrixSigningKey>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    trimmed(lookup, MATRIX_SIGNING_KEY_VAR)
        .map(|raw| {
            parse_signing_key(&raw).map_err(|reason| invalid(MATRIX_SIGNING_KEY_VAR, &reason))
        })
        .transpose()
}

/// Reads `MATRIX_REGISTRATION`, `default` when unset or blank.
fn registration<F>(
    lookup: &F,
    default: MatrixRegistration,
) -> Result<MatrixRegistration, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    trimmed(lookup, MATRIX_REGISTRATION_VAR).map_or(Ok(default), |raw| {
        MatrixRegistration::parse(&raw).ok_or_else(|| {
            invalid(
                MATRIX_REGISTRATION_VAR,
                "expected one of open, token or closed",
            )
        })
    })
}

/// Reads `MATRIX_TRUSTED_KEY_SERVERS`, a comma list of server names.
fn trusted_key_servers<F>(lookup: &F) -> Result<Vec<String>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = lookup(MATRIX_TRUSTED_KEY_SERVERS_VAR).unwrap_or_default();
    comma_list(&raw)
        .into_iter()
        .map(|entry| {
            parse_server_name(&entry).map_err(|reason| {
                invalid(
                    MATRIX_TRUSTED_KEY_SERVERS_VAR,
                    &format!("`{entry}` is not a server name: {reason}"),
                )
            })
        })
        .collect()
}

/// Reads a whole-number setting that must be at least 1.
fn positive<F>(lookup: &F, var: &'static str, default: usize) -> Result<usize, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match number(lookup, var, default)? {
        0 => Err(invalid(var, "expected a whole number of at least 1")),
        value => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};

    use super::*;

    use crate::config::{
        MatrixRegistration as Registration,
        test_support::{config_with, lookup_from, try_config_with},
        vars::{INVITES_ENABLED_VAR, PROTOCOLS_VAR, REGISTRATIONS_OPEN_VAR},
    };

    /// The instance domain the fixture configs have.
    const DOMAIN: &str = "social.example";

    /// Reads the Matrix variables in `vars` as an instance that follows
    /// `registration` by default, whether or not this build compiles
    /// `matrix` in.
    fn read(
        vars: &[(&str, &str)],
        registration: Registration,
    ) -> Result<MatrixConfig, ConfigError> {
        read_matrix(&lookup_from(vars), DOMAIN, registration)
    }

    /// The error `vars` gives, as `(variable, reason)`.
    fn rejected(vars: &[(&str, &str)]) -> (&'static str, String) {
        let err = read(vars, Registration::Open).unwrap_err();
        let ConfigError::InvalidMatrixSetting { var, reason } = err else {
            panic!("expected InvalidMatrixSetting, got {err}");
        };
        (var, reason)
    }

    /// A config that runs Matrix, for a build that compiles it in.
    #[cfg(feature = "matrix")]
    fn matrix_config_with(extra: &[(&str, &str)]) -> crate::config::Config {
        let mut vars = vec![(PROTOCOLS_VAR, "activitypub,matrix")];
        vars.extend_from_slice(extra);
        config_with(&vars)
    }

    #[test]
    fn unset_gives_the_defaults() {
        let config = read(&[], Registration::Closed).unwrap();
        assert_eq!(config, MatrixConfig::defaults(DOMAIN, Registration::Closed));
        assert_eq!(config.server_name, DOMAIN);
        assert_eq!(config.signing_key, None);
        assert_eq!(config.registration_shared_secret, None);
        assert!(config.presence.get());
        assert!(config.url_previews.get(), "previews are on by default");
        assert!(
            !config.user_directory_search_all_users.get(),
            "the directory is limited to visible users by default"
        );
        assert!(config.federation.get());
        assert_eq!(config.max_join_members, 20_000);
        assert_eq!(config.trusted_key_servers, Vec::<String>::new());
        assert_eq!(config.federation_concurrency, 8);
        assert_eq!(config.state_res_concurrency, 2);
    }

    #[test]
    fn blank_values_count_as_unset() {
        let config = read(
            &[
                (MATRIX_SERVER_NAME_VAR, " "),
                (MATRIX_SIGNING_KEY_VAR, ""),
                (MATRIX_REGISTRATION_VAR, "  "),
                (MATRIX_REGISTRATION_SHARED_SECRET_VAR, " "),
                (MATRIX_TRUSTED_KEY_SERVERS_VAR, " , "),
            ],
            Registration::Token,
        )
        .unwrap();
        assert_eq!(config, MatrixConfig::defaults(DOMAIN, Registration::Token));
    }

    #[test]
    fn server_name_is_read_and_validated() {
        let config = read(
            &[(MATRIX_SERVER_NAME_VAR, " matrix.example:8448 ")],
            Registration::Open,
        )
        .unwrap();
        assert_eq!(config.server_name, "matrix.example:8448");
        for bad in ["a b", "example.org:0", "https://example.org", "[::1"] {
            let (var, reason) = rejected(&[(MATRIX_SERVER_NAME_VAR, bad)]);
            assert_eq!(var, MATRIX_SERVER_NAME_VAR, "value {bad:?}");
            assert!(!reason.is_empty(), "value {bad:?}");
        }
    }

    #[test]
    fn an_unusable_instance_domain_is_an_error_for_the_default() {
        let err =
            read_matrix(&lookup_from(&[]), "under_score.example", Registration::Open).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidMatrixSetting {
                    var: MATRIX_SERVER_NAME_VAR,
                    ..
                }
            ),
            "error {err}"
        );
        let config = read_matrix(
            &lookup_from(&[(MATRIX_SERVER_NAME_VAR, "matrix.example")]),
            "under_score.example",
            Registration::Open,
        )
        .unwrap();
        assert_eq!(
            config.server_name, "matrix.example",
            "an explicit name wins"
        );
    }

    #[test]
    fn signing_key_is_read_and_validated() {
        let key = format!("ed25519 a_x {}", "A".repeat(43));
        let config = read(&[(MATRIX_SIGNING_KEY_VAR, &key)], Registration::Open).unwrap();
        let parsed = config.signing_key.unwrap();
        assert_eq!(parsed.key_id, "a_x");
        assert_eq!(parsed.seed, [0; 32]);
        for bad in ["ed25519 a_x", "rsa a_x AAAA", "ed25519 a_x AAAA"] {
            let (var, _) = rejected(&[(MATRIX_SIGNING_KEY_VAR, bad)]);
            assert_eq!(var, MATRIX_SIGNING_KEY_VAR, "value {bad:?}");
        }
    }

    #[test]
    fn registration_is_read_and_validated() {
        for (value, want) in [
            ("open", Registration::Open),
            ("TOKEN", Registration::Token),
            (" Closed ", Registration::Closed),
        ] {
            let config = read(&[(MATRIX_REGISTRATION_VAR, value)], Registration::Open).unwrap();
            assert_eq!(config.registration, want, "value {value:?}");
            assert_eq!(Registration::parse(want.as_str()), Some(want));
        }
        let (var, reason) = rejected(&[(MATRIX_REGISTRATION_VAR, "invite")]);
        assert_eq!(var, MATRIX_REGISTRATION_VAR);
        assert!(reason.contains("open, token or closed"), "reason {reason}");
    }

    #[test]
    fn registration_default_follows_the_instance() {
        let open = config_with(&[(REGISTRATIONS_OPEN_VAR, "true")]);
        assert_eq!(open.matrix.registration, Registration::Open);
        let token = config_with(&[(INVITES_ENABLED_VAR, "true")]);
        assert_eq!(token.matrix.registration, Registration::Token);
        let closed = config_with(&[]);
        assert_eq!(closed.matrix.registration, Registration::Closed);
    }

    #[test]
    fn shared_secret_is_read_trimmed() {
        let config = read(
            &[(MATRIX_REGISTRATION_SHARED_SECRET_VAR, " hunter2 ")],
            Registration::Open,
        )
        .unwrap();
        assert_eq!(
            config.registration_shared_secret.as_deref(),
            Some("hunter2")
        );
    }

    #[test]
    fn presence_and_federation_are_booleans() {
        type Pick = fn(&MatrixConfig) -> Toggle;
        let toggles: [(&'static str, Pick); 4] = [
            (MATRIX_PRESENCE_VAR, |c| c.presence),
            (MATRIX_URL_PREVIEWS_VAR, |c| c.url_previews),
            (MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS_VAR, |c| {
                c.user_directory_search_all_users
            }),
            (MATRIX_FEDERATION_VAR, |c| c.federation),
        ];
        for (var, pick) in toggles {
            for (value, want) in [("false", false), ("0", false), ("TRUE", true), ("1", true)] {
                let config = read(&[(var, value)], Registration::Open).unwrap();
                assert_eq!(pick(&config).get(), want, "{var}={value}");
            }
            let err = read(&[(var, "maybe")], Registration::Open).unwrap_err();
            assert_eq!(err, ConfigError::InvalidBoolean(var));
        }
    }

    #[test]
    fn numbers_are_read_and_must_be_positive_whole_numbers() {
        type Pick = fn(&MatrixConfig) -> usize;
        let numbers: [(&'static str, Pick); 3] = [
            (MATRIX_MAX_JOIN_MEMBERS_VAR, |c| c.max_join_members),
            (MATRIX_FEDERATION_CONCURRENCY_VAR, |c| {
                c.federation_concurrency
            }),
            (MATRIX_STATE_RES_CONCURRENCY_VAR, |c| {
                c.state_res_concurrency
            }),
        ];
        for (var, pick) in numbers {
            let config = read(&[(var, "17")], Registration::Open).unwrap();
            assert_eq!(pick(&config), 17, "{var}");
            for bad in ["many", "-1", "1.5"] {
                let err = read(&[(var, bad)], Registration::Open).unwrap_err();
                assert_eq!(err, ConfigError::InvalidNumber(var), "{var}={bad}");
            }
            let (bad_var, _) = rejected(&[(var, "0")]);
            assert_eq!(bad_var, var, "zero is refused");
        }
    }

    #[test]
    fn trusted_key_servers_are_a_validated_comma_list() {
        let config = read(
            &[(
                MATRIX_TRUSTED_KEY_SERVERS_VAR,
                "matrix.org, example.org:8448 ,,",
            )],
            Registration::Open,
        )
        .unwrap();
        assert_eq!(
            config.trusted_key_servers,
            ["matrix.org", "example.org:8448"]
        );
        let (var, reason) = rejected(&[(MATRIX_TRUSTED_KEY_SERVERS_VAR, "matrix.org,bad host")]);
        assert_eq!(var, MATRIX_TRUSTED_KEY_SERVERS_VAR);
        assert!(reason.contains("bad host"), "reason {reason}");
    }

    #[test]
    fn app_service_config_files_are_a_comma_list_of_paths() {
        let files = |value: &str| {
            read(
                &[(MATRIX_APP_SERVICE_CONFIG_FILES_VAR, value)],
                Registration::Open,
            )
            .unwrap()
            .app_service_config_files
        };
        let unset = read(&[], Registration::Open).unwrap();
        assert!(unset.app_service_config_files.is_empty(), "unset");
        assert!(files("").is_empty(), "empty");
        assert!(files(" , ").is_empty(), "only separators");
        assert_eq!(
            files("/etc/wired/irc.yaml"),
            [PathBuf::from("/etc/wired/irc.yaml")]
        );
        assert_eq!(
            files(" /etc/wired/irc.yaml, telegram.yaml ,,hooks.json "),
            ["/etc/wired/irc.yaml", "telegram.yaml", "hooks.json"].map(PathBuf::from)
        );
    }

    #[test]
    fn debug_hides_the_secrets() {
        let seed = STANDARD_NO_PAD.encode([7_u8; 32]);
        let key = format!("ed25519 a_x {seed}");
        let config = read(
            &[
                (MATRIX_SIGNING_KEY_VAR, &key),
                (MATRIX_REGISTRATION_SHARED_SECRET_VAR, "hunter2"),
            ],
            Registration::Open,
        )
        .unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"), "shared secret leaked: {debug}");
        assert!(!debug.contains(&seed), "seed leaked: {debug}");
        assert!(debug.contains("a_x"), "key id is shown: {debug}");
        assert!(debug.contains("<redacted>"), "redaction marker: {debug}");
        let unset = format!("{:?}", MatrixConfig::defaults(DOMAIN, Registration::Open));
        assert!(
            unset.contains("registration_shared_secret: None"),
            "unset: {unset}"
        );
    }

    #[test]
    fn stray_values_are_ignored_without_matrix_in_protocols() {
        let config = config_with(&[
            (MATRIX_SERVER_NAME_VAR, "not a server name"),
            (MATRIX_SIGNING_KEY_VAR, "garbage"),
            (MATRIX_REGISTRATION_VAR, "invite"),
            (MATRIX_PRESENCE_VAR, "maybe"),
            (MATRIX_URL_PREVIEWS_VAR, "maybe"),
            (MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS_VAR, "maybe"),
            (MATRIX_FEDERATION_VAR, "maybe"),
            (MATRIX_MAX_JOIN_MEMBERS_VAR, "many"),
            (MATRIX_TRUSTED_KEY_SERVERS_VAR, "bad host"),
            (MATRIX_FEDERATION_CONCURRENCY_VAR, "0"),
            (MATRIX_STATE_RES_CONCURRENCY_VAR, "0"),
            (MATRIX_REGISTRATION_SHARED_SECRET_VAR, "hunter2"),
            (MATRIX_APP_SERVICE_CONFIG_FILES_VAR, "bridge.yaml"),
        ]);
        assert_eq!(
            config.matrix,
            MatrixConfig::defaults("social.example", Registration::Closed)
        );
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn values_are_read_when_matrix_is_enabled() {
        let config = matrix_config_with(&[
            (MATRIX_SERVER_NAME_VAR, "matrix.example"),
            (MATRIX_REGISTRATION_VAR, "token"),
        ]);
        assert_eq!(config.matrix.server_name, "matrix.example");
        assert_eq!(config.matrix.registration, Registration::Token);
        assert_eq!(matrix_config_with(&[]).matrix.server_name, "social.example");
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn server_notices_are_off_unless_a_localpart_is_set() {
        assert_eq!(matrix_config_with(&[]).matrix.server_notices, None);
        let on = matrix_config_with(&[
            (
                crate::config::vars::MATRIX_SERVER_NOTICES_LOCALPART_VAR,
                "_server",
            ),
            (
                crate::config::vars::MATRIX_SERVER_NOTICES_DISPLAY_NAME_VAR,
                "Admins",
            ),
        ]);
        let notices = on.matrix.server_notices.expect("notices are on");
        assert_eq!(notices.localpart, "_server");
        assert_eq!(notices.display_name, "Admins");
        assert_eq!(notices.room_name, "Server Notices");
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn a_bad_server_notices_localpart_is_a_config_error() {
        let err = try_config_with(&[
            (PROTOCOLS_VAR, "activitypub,matrix"),
            (
                crate::config::vars::MATRIX_SERVER_NOTICES_LOCALPART_VAR,
                "Not Valid",
            ),
        ])
        .unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidMatrixSetting {
                    var: crate::config::vars::MATRIX_SERVER_NOTICES_LOCALPART_VAR,
                    ..
                }
            ),
            "error {err}"
        );
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn a_bad_value_is_a_config_error_when_matrix_is_enabled() {
        let err = try_config_with(&[
            (PROTOCOLS_VAR, "activitypub,matrix"),
            (MATRIX_FEDERATION_VAR, "maybe"),
        ])
        .unwrap_err();
        assert_eq!(err, ConfigError::InvalidBoolean(MATRIX_FEDERATION_VAR));
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn config_debug_hides_the_matrix_secrets() {
        let config = matrix_config_with(&[(MATRIX_REGISTRATION_SHARED_SECRET_VAR, "hunter2")]);
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"), "shared secret leaked: {debug}");
        assert!(
            debug.contains("MatrixConfig"),
            "matrix is in Debug: {debug}"
        );
    }

    #[test]
    fn matrix_in_protocols_needs_the_cargo_feature() {
        let result = try_config_with(&[(PROTOCOLS_VAR, "activitypub,matrix")]);
        if ProtocolId::Matrix.is_compiled() {
            assert!(result.is_ok(), "matrix is compiled in: {result:?}");
        } else {
            assert_eq!(
                result.unwrap_err(),
                ConfigError::ProtocolNotCompiled(ProtocolId::Matrix)
            );
        }
    }
}
