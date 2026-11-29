//! The homeserver's ed25519 server signing key.
//!
//! Every event and federation request this server sends is signed with it,
//! and other servers fetch its public half, so it is made once and kept: a
//! changed key silently breaks federation. [`ServerSigningKey::load_or_create`]
//! picks it in this order:
//!
//! 1. `MATRIX_SIGNING_KEY` ([`MatrixConfig::signing_key`](crate::config::MatrixConfig)),
//!    when set. A stored key it replaces is moved to `matrix_old_signing_keys`
//!    and the configured key is stored in its place.
//! 2. The key stored in [`instance_secrets`](crate::models::instance_secret)
//!    under [`SIGNING_KEY_SECRET`], as one Synapse `signing.key` line.
//! 3. A fresh key, whose id is `a_` and four random alphanumerics. It is
//!    stored, and one info line says so.
//!
//! The seed is secret: it is never logged, put in an error message or shown
//! by `Debug`. Reference: Synapse `synapse/config/key.py`; spec: Server-Server
//! API, "Retrieving server keys".

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use rand::{Rng as _, RngCore as _, distributions::Alphanumeric, rngs::OsRng};
use ruma::{
    CanonicalJsonObject,
    signatures::{self as ruma_signatures, Ed25519KeyPair},
};
use sqlx::PgPool;
use tracing::info;

use crate::{
    config::MatrixSigningKey,
    error::{AppError, AppResult},
    models::instance_secret,
};

/// The `instance_secrets` name holding the signing key's `signing.key` line.
pub const SIGNING_KEY_SECRET: &str = "matrix_signing_key";

/// The bytes of an ed25519 seed.
const SEED_LEN: usize = 32;

/// How many random alphanumerics follow `a_` in a generated key id.
const GENERATED_ID_CHARS: usize = 4;

/// The PKCS#8 (RFC 8410) header an ed25519 seed follows: version 0, the
/// ed25519 algorithm and a 32-byte private key.
const PKCS8_ED25519_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// [`retire`]: moves a key's public half to the old keys, once.
const RETIRE_SQL: &str = "INSERT INTO matrix_old_signing_keys (key_id, public_key, expired_ts)
 VALUES ($1, $2, (extract(epoch from now()) * 1000)::bigint)
 ON CONFLICT (key_id) DO NOTHING";

/// The key this server signs with.
pub struct ServerSigningKey {
    /// The key id as it appears in a signature: `ed25519:<id>`.
    pub key_id: String,
    /// The ed25519 key pair; its version is the id without `ed25519:`.
    pub keypair: Ed25519KeyPair,
    /// The server name signatures are made as, the key of `signatures`.
    pub server_name: String,
}

/// `Debug` shows the ids and the public key, never the seed.
impl fmt::Debug for ServerSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerSigningKey")
            .field("key_id", &self.key_id)
            .field("server_name", &self.server_name)
            .field("public_key", &self.public_key_base64())
            .finish_non_exhaustive()
    }
}

impl ServerSigningKey {
    /// Builds the signing key for `server_name` from a parsed seed.
    ///
    /// # Errors
    ///
    /// [`AppError::Internal`] when the seed does not make a key pair; the
    /// message never quotes the seed.
    pub fn from_seed(server_name: &str, key: &MatrixSigningKey) -> AppResult<Self> {
        let mut document = PKCS8_ED25519_PREFIX.to_vec();
        document.extend_from_slice(&key.seed);
        let keypair = Ed25519KeyPair::from_der(&document, key.key_id.clone()).map_err(|err| {
            AppError::Internal(format!("the Matrix signing key is not usable: {err}"))
        })?;
        Ok(Self {
            key_id: format!("ed25519:{}", key.key_id),
            keypair,
            server_name: server_name.to_owned(),
        })
    }

    /// Picks the server's signing key: the configured one, else the stored
    /// one, else a fresh one that is stored.
    ///
    /// # Errors
    ///
    /// [`AppError::Internal`] when the stored key is unreadable and nothing
    /// is configured to replace it; any database failure arrives as
    /// [`AppError::Database`].
    pub async fn load_or_create(
        pool: &PgPool,
        server_name: &str,
        configured: Option<&MatrixSigningKey>,
    ) -> AppResult<Self> {
        let stored_line = instance_secret::get(pool, SIGNING_KEY_SECRET).await?;
        let stored = stored_line.as_deref().map(MatrixSigningKey::parse);
        let key = match (configured, stored) {
            (Some(configured), stored) => {
                adopt_configured(pool, server_name, configured, stored).await?;
                configured.clone()
            }
            (None, Some(Ok(stored))) => stored,
            (None, Some(Err(reason))) => {
                return Err(AppError::Internal(format!(
                    "the stored Matrix signing key is unreadable: {reason}"
                )));
            }
            (None, None) => create(pool).await?,
        };
        Self::from_seed(server_name, &key)
    }

    /// The public key as unpadded standard base64, the spelling `verify_keys`
    /// advertises.
    #[must_use]
    pub fn public_key_base64(&self) -> String {
        STANDARD_NO_PAD.encode(self.keypair.public_key())
    }

    /// Signs `object` as this server, adding to its `signatures`.
    ///
    /// # Errors
    ///
    /// [`AppError::Internal`] when `object` has a `signatures` field that is
    /// not an object.
    pub fn sign_json(&self, object: &mut CanonicalJsonObject) -> AppResult<()> {
        ruma_signatures::sign_json(&self.server_name, &self.keypair, object)
            .map_err(|err| AppError::Internal(format!("could not sign JSON: {err}")))
    }
}

/// Makes `configured` the stored key, retiring a different stored one.
async fn adopt_configured(
    pool: &PgPool,
    server_name: &str,
    configured: &MatrixSigningKey,
    stored: Option<Result<MatrixSigningKey, String>>,
) -> AppResult<()> {
    let stored = stored.and_then(Result::ok);
    if stored.as_ref() == Some(configured) {
        return Ok(());
    }
    if let Some(old) = stored {
        retire(pool, server_name, &old).await?;
    }
    instance_secret::set(pool, SIGNING_KEY_SECRET, &configured.to_line()).await
}

/// Moves `old`'s public half to `matrix_old_signing_keys`, expired now.
async fn retire(pool: &PgPool, server_name: &str, old: &MatrixSigningKey) -> AppResult<()> {
    let old = ServerSigningKey::from_seed(server_name, old)?;
    sqlx::query(RETIRE_SQL)
        .bind(&old.key_id)
        .bind(old.public_key_base64())
        .execute(pool)
        .await
        .map(drop)?;
    info!(key_id = %old.key_id, "Matrix signing key replaced; the old public key is kept");
    Ok(())
}

/// Generates a key and stores it unless another process stored one first;
/// the key that ends up stored is the one returned.
async fn create(pool: &PgPool) -> AppResult<MatrixSigningKey> {
    let fresh = generate();
    let won = instance_secret::insert_if_absent(pool, SIGNING_KEY_SECRET, &fresh.to_line()).await?;
    if won {
        info!(key_id = %fresh.key_id, "created a new Matrix server signing key");
        return Ok(fresh);
    }
    let line = instance_secret::get(pool, SIGNING_KEY_SECRET)
        .await?
        .ok_or_else(|| {
            AppError::Internal("the Matrix signing key is missing after seeding".to_owned())
        })?;
    MatrixSigningKey::parse(&line).map_err(|reason| {
        AppError::Internal(format!(
            "the stored Matrix signing key is unreadable: {reason}"
        ))
    })
}

/// A random seed under the id `a_` plus four random alphanumerics.
fn generate() -> MatrixSigningKey {
    let mut seed = [0_u8; SEED_LEN];
    OsRng.fill_bytes(&mut seed);
    let suffix: String = OsRng
        .sample_iter(&Alphanumeric)
        .take(GENERATED_ID_CHARS)
        .map(char::from)
        .collect();
    MatrixSigningKey {
        key_id: format!("a_{suffix}"),
        seed,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ruma::{CanonicalJsonValue, serde::Base64};
    use serde_json::json;

    use super::*;

    /// A configured key with every seed byte `byte`.
    fn configured(key_id: &str, byte: u8) -> MatrixSigningKey {
        MatrixSigningKey {
            key_id: key_id.to_owned(),
            seed: [byte; SEED_LEN],
        }
    }

    /// The JSON object the signing tests sign.
    fn event() -> CanonicalJsonObject {
        serde_json::from_value(json!({"type": "m.room.message", "content": {"body": "hi"}}))
            .expect("the object is canonical JSON")
    }

    /// A configured key line is parsed into a key with the `ed25519:` id.
    #[test]
    fn configured_key_is_parsed_and_used() {
        let parsed = MatrixSigningKey::parse(&configured("a_Cfg1", 7).to_line())
            .expect("a Synapse signing.key line parses");
        let key = ServerSigningKey::from_seed("example.org", &parsed).expect("the seed is usable");
        assert_eq!(key.key_id, "ed25519:a_Cfg1");
        assert_eq!(key.keypair.version(), "a_Cfg1");
        assert_eq!(key.server_name, "example.org");
        assert_eq!(key.public_key_base64().len(), 43, "32 bytes, unpadded");
    }

    /// A bad configured line is refused at parse time, which is where
    /// `Config` turns it into a config error.
    #[test]
    fn bad_configured_key_is_refused() {
        let reason = MatrixSigningKey::parse("ed25519 a_x not*base64").unwrap_err();
        assert!(reason.contains("base64"), "reason: {reason}");
    }

    /// The same seed always gives the same public key.
    #[test]
    fn public_key_follows_the_seed() {
        let a = ServerSigningKey::from_seed("a.org", &configured("a_x", 1)).expect("usable");
        let b = ServerSigningKey::from_seed("b.org", &configured("a_x", 1)).expect("usable");
        let c = ServerSigningKey::from_seed("a.org", &configured("a_x", 2)).expect("usable");
        assert_eq!(a.public_key_base64(), b.public_key_base64());
        assert_ne!(a.public_key_base64(), c.public_key_base64());
    }

    /// A generated key id is `a_` and four alphanumerics.
    #[test]
    fn generated_id_has_the_synapse_shape() {
        let key = generate();
        let suffix = key.key_id.strip_prefix("a_").expect("the id starts a_");
        assert_eq!(suffix.len(), GENERATED_ID_CHARS);
        assert!(suffix.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    /// `Debug` shows the ids and the public key, and nothing of the seed.
    #[test]
    fn debug_hides_the_seed() {
        let seed = configured("a_Dbg1", 0xAB);
        let key = ServerSigningKey::from_seed("example.org", &seed).expect("usable");
        let debug = format!("{key:?}");
        assert!(debug.contains("ed25519:a_Dbg1"), "key id shown: {debug}");
        assert!(debug.contains(&key.public_key_base64()), "public key shown");
        assert!(
            !debug.contains(&STANDARD_NO_PAD.encode(seed.seed)),
            "seed hidden: {debug}"
        );
    }

    /// A signature verifies with the public key, and fails once the signed
    /// object changes.
    #[test]
    fn signature_verifies_with_the_public_key() {
        let key =
            ServerSigningKey::from_seed("example.org", &configured("a_Sig1", 9)).expect("usable");
        let mut object = event();
        key.sign_json(&mut object).expect("the object signs");

        let public = Base64::new(key.keypair.public_key().to_vec());
        let keys = BTreeMap::from([(key.key_id.clone(), public)]);
        let map = BTreeMap::from([("example.org".to_owned(), keys)]);
        ruma_signatures::verify_json(&map, &object).expect("the signature verifies");

        let _replaced = object.insert(
            "extra".to_owned(),
            CanonicalJsonValue::String("tampered".to_owned()),
        );
        assert!(
            ruma_signatures::verify_json(&map, &object).is_err(),
            "a changed object no longer verifies"
        );
    }

    /// A first load generates and stores a key; a second load, with nothing
    /// configured, gives the same one.
    #[tokio::test]
    async fn generate_then_reload_gives_the_same_key() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let first = ServerSigningKey::load_or_create(pool, "example.org", None)
            .await
            .expect("a key is generated");
        let second = ServerSigningKey::load_or_create(pool, "example.org", None)
            .await
            .expect("the stored key loads");
        assert_eq!(first.key_id, second.key_id);
        assert_eq!(first.public_key_base64(), second.public_key_base64());
        assert!(
            instance_secret::get(pool, SIGNING_KEY_SECRET)
                .await
                .expect("the lookup runs")
                .is_some(),
            "the key is stored"
        );
    }

    /// A configured key is used, stored and kept after the config is gone.
    #[tokio::test]
    async fn configured_key_wins_and_is_stored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let cfg = configured("a_Cfg2", 4);
        let loaded = ServerSigningKey::load_or_create(pool, "example.org", Some(&cfg))
            .await
            .expect("the configured key loads");
        assert_eq!(loaded.key_id, "ed25519:a_Cfg2");
        let later = ServerSigningKey::load_or_create(pool, "example.org", None)
            .await
            .expect("the stored key loads");
        assert_eq!(later.public_key_base64(), loaded.public_key_base64());
    }

    /// A different configured key replaces the stored one, which moves to
    /// `matrix_old_signing_keys`; the same key twice retires nothing.
    #[tokio::test]
    async fn replaced_key_moves_to_the_old_keys() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let old =
            ServerSigningKey::load_or_create(pool, "example.org", Some(&configured("a_Old1", 1)))
                .await
                .expect("the first key loads");
        let _same =
            ServerSigningKey::load_or_create(pool, "example.org", Some(&configured("a_Old1", 1)))
                .await
                .expect("the same key loads again");
        let retired: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_old_signing_keys")
            .fetch_one(pool)
            .await
            .expect("the count runs");
        assert_eq!(retired, 0, "an unchanged key retires nothing");

        let new =
            ServerSigningKey::load_or_create(pool, "example.org", Some(&configured("a_New1", 2)))
                .await
                .expect("the new key loads");
        assert_eq!(new.key_id, "ed25519:a_New1");
        let row: (String, String, i64) =
            sqlx::query_as("SELECT key_id, public_key, expired_ts FROM matrix_old_signing_keys")
                .fetch_one(pool)
                .await
                .expect("the old key is kept");
        assert_eq!(row.0, "ed25519:a_Old1");
        assert_eq!(row.1, old.public_key_base64());
        assert!(row.2 > 0, "expired_ts is milliseconds since the epoch");
    }

    /// An unreadable stored key is an error, not a silent new key.
    #[tokio::test]
    async fn unreadable_stored_key_is_an_error() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        instance_secret::set(pool, SIGNING_KEY_SECRET, "garbage")
            .await
            .expect("the write runs");
        let result = ServerSigningKey::load_or_create(pool, "example.org", None).await;
        assert!(matches!(result, Err(AppError::Internal(_))));
    }
}
