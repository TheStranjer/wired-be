//! [`AppServiceRegistry`]: every registered application service.

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use subtle::ConstantTimeEq as _;
use tracing::info;

use super::{AppService, parse::parse};

/// A registration file that cannot be loaded.
#[derive(Debug, PartialEq, Eq)]
pub struct AppServiceError {
    /// The file at fault.
    pub path: PathBuf,
    /// What is wrong with it, never quoting a token.
    pub reason: String,
}

impl fmt::Display for AppServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid application service registration {}: {}",
            self.path.display(),
            self.reason
        )
    }
}

impl Error for AppServiceError {}

/// The application services loaded at startup; empty by default.
#[derive(Clone, Debug, Default)]
pub struct AppServiceRegistry {
    /// The services, in the order their files were named.
    services: Vec<AppService>,
}

impl AppServiceRegistry {
    /// Reads and checks the registration files at `paths`, for a server named `server_name`.
    ///
    /// # Errors
    ///
    /// [`AppServiceError`] for the first file that cannot be read, is not a
    /// valid registration, or reuses the `id`, `as_token` or `hs_token` of an
    /// earlier one.
    pub async fn load(paths: &[PathBuf], server_name: &str) -> Result<Self, AppServiceError> {
        let mut services: Vec<AppService> = Vec::with_capacity(paths.len());
        for path in paths {
            let service = read(path, server_name).await?;
            // `services[i]` came from `paths[i]`.
            let loaded = paths.iter().zip(&services);
            check_unique(&service, loaded).map_err(|reason| refusal(path, reason))?;
            log_loaded(&service, path);
            services.push(service);
        }
        Ok(Self { services })
    }

    /// Every service, in the order their files were named.
    #[must_use]
    pub fn services(&self) -> &[AppService] {
        &self.services
    }

    /// The service that authenticates with `as_token`.
    ///
    /// Tokens are compared in constant time.
    #[must_use]
    pub fn by_as_token(&self, as_token: &str) -> Option<&AppService> {
        self.services
            .iter()
            .find(|service| bool::from(service.as_token.as_bytes().ct_eq(as_token.as_bytes())))
    }

    /// The service registered as `id`.
    #[must_use]
    pub fn by_id(&self, id: &str) -> Option<&AppService> {
        self.services.iter().find(|service| service.id == id)
    }

    /// Whether the service registered as `id` has `io.element.msc4190`.
    ///
    /// `id` is `None` for a request no service made.
    #[must_use]
    pub fn manages_devices(&self, id: Option<&str>) -> bool {
        id.and_then(|id| self.by_id(id))
            .is_some_and(|service| service.msc4190.get())
    }

    /// Whether `user_id` is any service's own user.
    #[must_use]
    pub fn is_sender(&self, user_id: &str) -> bool {
        self.any(|service| service.is_sender(user_id))
    }

    /// Whether any service is interested in the user `user_id`.
    #[must_use]
    pub fn is_interested_in_user(&self, user_id: &str) -> bool {
        self.any(|service| service.is_interested_in_user(user_id))
    }

    /// Whether any service is interested in the room alias `alias`.
    #[must_use]
    pub fn is_interested_in_alias(&self, alias: &str) -> bool {
        self.any(|service| service.is_interested_in_alias(alias))
    }

    /// Whether any service is interested in the room ID `room_id`.
    #[must_use]
    pub fn is_interested_in_room(&self, room_id: &str) -> bool {
        self.any(|service| service.is_interested_in_room(room_id))
    }

    /// Whether some service claims the user `user_id` exclusively.
    #[must_use]
    pub fn is_exclusive_user(&self, user_id: &str) -> bool {
        self.any(|service| service.is_exclusive_user(user_id))
    }

    /// Whether some service claims the room alias `alias` exclusively.
    #[must_use]
    pub fn is_exclusive_alias(&self, alias: &str) -> bool {
        self.any(|service| service.is_exclusive_alias(alias))
    }

    /// Whether a service other than `own` claims the user `user_id` exclusively.
    ///
    /// `own` is the ID of the service asking, `None` for anybody else.
    #[must_use]
    pub fn reserves_user(&self, user_id: &str, own: Option<&str>) -> bool {
        self.any(|service| own != Some(service.id.as_str()) && service.is_exclusive_user(user_id))
    }

    /// Whether a service other than `own` claims the alias `alias` exclusively.
    #[must_use]
    pub fn reserves_alias(&self, alias: &str, own: Option<&str>) -> bool {
        self.any(|service| own != Some(service.id.as_str()) && service.is_exclusive_alias(alias))
    }

    /// Whether some service claims the room ID `room_id` exclusively.
    #[must_use]
    pub fn is_exclusive_room(&self, room_id: &str) -> bool {
        self.any(|service| service.is_exclusive_room(room_id))
    }

    /// Whether `predicate` holds for some service.
    fn any<P: Fn(&AppService) -> bool>(&self, predicate: P) -> bool {
        self.services.iter().any(predicate)
    }
}

/// The error that the file at `path` is refused for `reason`.
fn refusal(path: &Path, reason: String) -> AppServiceError {
    AppServiceError {
        path: path.to_path_buf(),
        reason,
    }
}

/// Reads and parses the one file at `path`.
async fn read(path: &Path, server_name: &str) -> Result<AppService, AppServiceError> {
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|err| refusal(path, format!("cannot read it: {err}")))?;
    parse(&text, server_name).map_err(|reason| refusal(path, reason))
}

/// Logs that `service` was loaded from `path`, never its tokens.
fn log_loaded(service: &AppService, path: &Path) {
    info!(
        id = %service.id,
        path = %path.display(),
        "application service registration loaded"
    );
}

/// Refuses a `service` that reuses an identifier of one already `loaded`.
fn check_unique<'a, I>(service: &AppService, loaded: I) -> Result<(), String>
where
    I: Iterator<Item = (&'a PathBuf, &'a AppService)>,
{
    for (path, other) in loaded {
        let reused = [
            ("id", service.id == other.id),
            ("as_token", service.as_token == other.as_token),
            ("hs_token", service.hs_token == other.hs_token),
        ]
        .into_iter()
        .find_map(|(field, same)| same.then_some(field));
        if let Some(field) = reused {
            return Err(format!(
                "its `{field}` is already used by {}",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    /// A JSON registration for the bridge `name`, with its own tokens and namespaces.
    fn registration(name: &str) -> serde_json::Value {
        json!({
            "id": name,
            "url": null,
            "as_token": format!("{name}-as-secret"),
            "hs_token": format!("{name}-hs-secret"),
            "sender_localpart": format!("{name}bot"),
            "namespaces": {
                "users": [{"exclusive": true, "regex": format!("@_{name}_.*:example\\.org")}],
                "aliases": [{"exclusive": false, "regex": format!("#_{name}_.*:example\\.org")}],
                "rooms": [{"exclusive": true, "regex": format!("!{name}:example\\.org")}],
            },
        })
    }

    /// Writes `text` to the file `name` in `dir`.
    fn write(dir: &TempDir, name: &str, text: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Loads `paths` on `example.org`.
    async fn load(paths: &[PathBuf]) -> Result<AppServiceRegistry, AppServiceError> {
        AppServiceRegistry::load(paths, "example.org").await
    }

    #[tokio::test]
    async fn no_files_give_an_empty_registry() {
        let registry = load(&[]).await.unwrap();
        assert!(registry.services().is_empty());
        assert!(registry.by_id("irc").is_none());
        assert!(!registry.is_interested_in_user("@a:example.org"));
    }

    #[tokio::test]
    async fn yaml_and_json_files_load_and_are_looked_up() {
        let dir = TempDir::new().unwrap();
        let yaml = write(
            &dir,
            "irc.yaml",
            "id: irc\nurl: http://localhost:9999\nas_token: irc-as\nhs_token: irc-hs\n\
             sender_localpart: ircbot\nnamespaces:\n  users: []\n",
        );
        let json = write(&dir, "tg.json", &registration("tg").to_string());
        let registry = load(&[yaml, json]).await.unwrap();
        let ids: Vec<&str> = registry.services().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["irc", "tg"]);
        assert_eq!(registry.by_id("tg").unwrap().as_token, "tg-as-secret");
        assert_eq!(registry.by_as_token("irc-as").unwrap().id, "irc");
        assert!(registry.by_as_token("irc-hs").is_none(), "not the hs_token");
        assert!(registry.by_as_token("").is_none());
        assert!(registry.by_id("nope").is_none());
    }

    #[tokio::test]
    async fn the_registry_asks_every_service() {
        let dir = TempDir::new().unwrap();
        let paths = ["a", "b"].map(|name| write(&dir, name, &registration(name).to_string()));
        let registry = load(&paths).await.unwrap();
        assert!(registry.is_sender("@bbot:example.org"));
        assert!(!registry.is_sender("@_b_x:example.org"));
        assert!(registry.is_interested_in_user("@_b_x:example.org"));
        assert!(registry.is_exclusive_user("@_b_x:example.org"));
        assert!(registry.is_interested_in_alias("#_b_x:example.org"));
        assert!(!registry.is_exclusive_alias("#_b_x:example.org"));
        assert!(registry.is_interested_in_room("!b:example.org"));
        assert!(registry.is_exclusive_room("!b:example.org"));
        assert!(!registry.is_interested_in_user("@c:example.org"));
        assert!(!registry.is_interested_in_alias("#c:example.org"));
        assert!(!registry.is_interested_in_room("!c:example.org"));
        assert!(!registry.is_exclusive_user("@c:example.org"));
        assert!(!registry.is_exclusive_room("!c:example.org"));
        let debug = format!("{registry:?}");
        assert!(!debug.contains("-secret"), "tokens leaked: {debug}");
    }

    #[tokio::test]
    async fn a_service_is_not_reserved_out_of_its_own_namespace() {
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "a", &registration("a").to_string());
        let registry = load(&[path]).await.unwrap();
        assert!(registry.reserves_user("@_a_x:example.org", None));
        assert!(registry.reserves_user("@_a_x:example.org", Some("b")));
        assert!(!registry.reserves_user("@_a_x:example.org", Some("a")));
        assert!(!registry.reserves_user("@x:example.org", None));
        assert!(
            !registry.reserves_alias("#_a_x:example.org", None),
            "the alias namespace is not exclusive"
        );
    }

    #[tokio::test]
    async fn reused_identifiers_are_refused_naming_both_files() {
        let dir = TempDir::new().unwrap();
        let first = write(&dir, "first.yaml", &registration("one").to_string());
        let middle = write(&dir, "middle.yaml", &registration("two").to_string());
        for field in ["id", "as_token", "hs_token"] {
            let mut copy = registration("three");
            copy[field] = registration("one")[field].clone();
            let second = write(&dir, "second.yaml", &copy.to_string());
            let err = load(&[middle.clone(), first.clone(), second.clone()])
                .await
                .expect_err(field);
            assert_eq!(err.path, second, "{field}");
            let message = err.to_string();
            assert!(message.contains(&format!("`{field}`")), "{message}");
            assert!(message.contains("first.yaml"), "{message}");
            assert!(message.contains("second.yaml"), "{message}");
            assert!(!message.contains("-secret"), "leaked: {message}");
        }
    }

    #[tokio::test]
    async fn the_same_file_twice_is_refused() {
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "one.yaml", &registration("one").to_string());
        let err = load(&[path.clone(), path]).await.unwrap_err();
        assert!(err.reason.contains("`id`"), "{err}");
    }

    #[tokio::test]
    async fn an_invalid_file_is_refused_by_name() {
        let dir = TempDir::new().unwrap();
        let mut bad = registration("one");
        bad["url"] = json!("ftp://example.org");
        let path = write(&dir, "bad.yaml", &bad.to_string());
        let err = load(std::slice::from_ref(&path)).await.unwrap_err();
        assert_eq!(err.path, path);
        assert!(err.to_string().contains("bad.yaml"), "{err}");
        assert!(err.reason.contains("`url`"), "{err}");
    }

    #[tokio::test]
    async fn a_missing_file_is_refused_by_name() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("absent.yaml");
        let err = load(std::slice::from_ref(&path)).await.unwrap_err();
        assert_eq!(err.path, path);
        assert!(err.reason.starts_with("cannot read it"), "{err}");
    }
}
