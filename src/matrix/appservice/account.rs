//! The accounts of application services: internal users with a Matrix identity only.
//!
//! Modelled on the instance actor ([`crate::services::instance_actor`]): an
//! `Application` account with no password and no email, locked and
//! undiscoverable. Its nickname, `as.<service>.<digest>`, holds a `.`, so
//! nobody can register it, and [`User::is_appservice_user`]
//! keeps it off every fedi surface. No protocol but Matrix claims an identity
//! for it: there is no `ActivityPub` row and no keys. Its `matrix_accounts`
//! row names the service in `appservice_id`.

use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::AppService;
use crate::{
    config::Config,
    error::{AppError, AppResult},
    models::{
        matrix_account::{self, MatrixAccount},
        user::{APPSERVICE_NICKNAME_PREFIX, Flag, NewUser, User, insert_row, local_ap_id},
    },
    services::instance_actor::is_unique_violation,
    util::token::to_hex,
};

/// The `ActivityPub` `type` of the account: owned by the software, not a person.
const APPLICATION_ACTOR_TYPE: &str = "Application";

/// The most characters of a service ID a nickname carries.
const NICKNAME_SERVICE_CHARS: usize = 16;

/// The bytes of the digest a nickname carries.
const NICKNAME_DIGEST_BYTES: usize = 10;

/// Creates the account `@localpart` of the service `service_id`.
///
/// `localpart` is stored as given: the caller has validated it. The display
/// name starts as the localpart. `None` when the localpart is already held,
/// in which case nothing is written.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn create_user(
    pool: &PgPool,
    config: &Config,
    service_id: &str,
    localpart: &str,
) -> AppResult<Option<User>> {
    match insert(pool, config, service_id, localpart).await {
        Err(err) if is_unique_violation(&err) => Ok(None),
        outcome => outcome,
    }
}

/// The Matrix account of `service`'s own user, created on first use.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError);
/// [`AppError::Internal`](crate::error::AppError) when the account can be neither
/// created nor read.
pub async fn ensure_sender(
    pool: &PgPool,
    config: &Config,
    service: &AppService,
) -> AppResult<MatrixAccount> {
    let localpart = service.sender_localpart.as_str();
    if let Some(existing) = matrix_account::get_by_localpart(pool, localpart).await? {
        return Ok(existing);
    }
    // `None` means a concurrent first use won; either way the row is read back.
    let _created = create_user(pool, config, &service.id, localpart).await?;
    matrix_account::get_by_localpart(pool, localpart)
        .await?
        .ok_or_else(|| {
            AppError::Internal(format!(
                "the user of application service {} could not be created",
                service.id
            ))
        })
}

/// Writes the `users` row and the `matrix_accounts` row in one transaction.
async fn insert(
    pool: &PgPool,
    config: &Config,
    service_id: &str,
    localpart: &str,
) -> AppResult<Option<User>> {
    let nickname = internal_nickname(service_id, localpart);
    let ap_id = local_ap_id(&config.base_url, &nickname);
    let new_user = NewUser {
        name: localpart.to_owned(),
        actor_type: APPLICATION_ACTOR_TYPE.to_owned(),
        locked: Flag::new(true),
        discoverable: Flag::new(false),
        ..NewUser::local(&nickname, &ap_id)
    };
    let mut tx = pool.begin().await?;
    let user = insert_row(&mut tx, &new_user).await?;
    if !matrix_account::insert_appservice(&mut *tx, user.id, localpart, service_id).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(user))
}

/// The nickname of the account `localpart` of the service `service_id`.
///
/// `as.<service>.<digest>`: the service ID cut short, with every character a
/// URL path could trip on as `_`, then a digest of the whole ID and the
/// localpart, so one pair always gives one nickname and two give two.
fn internal_nickname(service_id: &str, localpart: &str) -> String {
    let service: String = service_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(NICKNAME_SERVICE_CHARS)
        .collect();
    let digest = Sha256::new()
        .chain_update(service_id.as_bytes())
        .chain_update([0])
        .chain_update(localpart.as_bytes())
        .finalize();
    let short: Vec<u8> = digest.iter().take(NICKNAME_DIGEST_BYTES).copied().collect();
    format!("{APPSERVICE_NICKNAME_PREFIX}{service}.{}", to_hex(&short))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::{activitypub_actor, user::register::authenticate},
        test_db::test_db,
        test_fixtures::local_user,
    };

    #[test]
    fn the_nickname_is_unregistrable_and_stable() {
        let first = internal_nickname("my bridge/1", "_irc_a");
        assert!(first.starts_with("as.my_bridge_1."), "{first}");
        assert_eq!(first, internal_nickname("my bridge/1", "_irc_a"));
        assert_ne!(first, internal_nickname("my bridge/1", "_irc_b"));
        assert_ne!(first, internal_nickname("my bridge_1", "_irc_a"));
        let long = internal_nickname(&"x".repeat(80), "a");
        assert_eq!(long.len(), "as.".len() + 16 + 1 + 20, "{long}");
    }

    #[tokio::test]
    async fn the_account_is_an_internal_application_with_only_a_matrix_identity() {
        let db = test_db().await.expect("test database slot");
        let config = Config::for_tests();
        let user = create_user(db.pool(), &config, "irc", "_irc_alice")
            .await
            .unwrap()
            .expect("the localpart is free");
        assert!(user.is_appservice_user(), "{}", user.nickname);
        assert_eq!(user.actor_type, APPLICATION_ACTOR_TYPE);
        assert_eq!(user.name, "_irc_alice");
        assert!(user.password_hash.is_none() && user.email.is_none());
        assert!(user.locked.get() && !user.discoverable.get());
        let tag: Option<String> =
            sqlx::query_scalar("SELECT appservice_id FROM matrix_accounts WHERE user_id = $1")
                .bind(user.id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(tag.as_deref(), Some("irc"));
        let actor = activitypub_actor::get(db.pool(), user.id).await.unwrap();
        assert!(actor.is_none(), "no ActivityPub identity");
        assert!(
            authenticate(db.pool(), &user.nickname, "anything")
                .await
                .is_none(),
            "no password opens it"
        );
    }

    #[tokio::test]
    async fn a_held_localpart_creates_nothing() {
        let db = test_db().await.expect("test database slot");
        let config = Config::for_tests();
        let holder = local_user(db.pool(), "holder").await;
        let wrote = matrix_account::insert_new(db.pool(), holder.id, "held")
            .await
            .unwrap();
        assert!(wrote);
        let taken = create_user(db.pool(), &config, "irc", "held").await;
        assert!(taken.unwrap().is_none(), "another account holds it");
        let first = create_user(db.pool(), &config, "irc", "twice").await;
        assert!(first.unwrap().is_some());
        let again = create_user(db.pool(), &config, "irc", "twice").await;
        assert!(again.unwrap().is_none(), "the same account again");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 2, "the holder and one service account");
    }
}
