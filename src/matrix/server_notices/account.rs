//! The server-notices account: the internal `Application` account notices come from.
//!
//! Modelled on the instance actor ([`crate::services::instance_actor`]): an
//! `Application` named [`SERVER_NOTICES_NICKNAME`] (`internal.notices`),
//! a nickname no one can register, with no password and so no login, locked,
//! undiscoverable, and hidden from every listing by the shared
//! `NOT_INSTANCE_ACTOR` fragments. Unlike the instance actor it has no
//! `ActivityPub` identity row and no keys: it never federates over
//! `ActivityPub`. Its Matrix identity is a `matrix_accounts` row whose localpart is
//! `MATRIX_SERVER_NOTICES_LOCALPART`, and its display name is
//! `MATRIX_SERVER_NOTICES_DISPLAY_NAME`.
//!
//! [`ensure_server_notices_account`] is idempotent and creates the account on
//! first use; a lost creation race reads back the winner's row.

use sqlx::PgPool;

use crate::{
    config::{Config, ServerNoticesConfig},
    error::{AppError, AppResult},
    models::{
        matrix_account,
        user::{
            Flag, NewUser, SERVER_NOTICES_NICKNAME, User, get_by_nickname, insert_row, local_ap_id,
            update_display_name,
        },
    },
    services::instance_actor::is_unique_violation,
};

/// The `ActivityPub` `type` of the account: owned by the software, not a person.
const APPLICATION_ACTOR_TYPE: &str = "Application";

/// Returns the server-notices account, creating it on first use.
///
/// `None` while `MATRIX_SERVER_NOTICES_LOCALPART` is unset. An existing
/// account keeps its Matrix localpart (the one it was created with) and has
/// its display name brought in line with the configuration.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError); a
/// configured localpart that another account holds is [`AppError::Internal`](crate::error::AppError).
pub async fn ensure_server_notices_account(
    pool: &PgPool,
    config: &Config,
) -> AppResult<Option<User>> {
    let Some(notices) = config.matrix.server_notices.as_ref() else {
        return Ok(None);
    };
    let user = match get_by_nickname(pool, SERVER_NOTICES_NICKNAME).await? {
        Some(existing) => sync_name(pool, existing, notices).await?,
        None => create(pool, config, notices).await?,
    };
    Ok(Some(user))
}

/// Brings the display name of `existing` in line with the configuration.
async fn sync_name(
    pool: &PgPool,
    existing: User,
    notices: &ServerNoticesConfig,
) -> AppResult<User> {
    if existing.name == notices.display_name {
        return Ok(existing);
    }
    Ok(update_display_name(pool, &existing, &notices.display_name)
        .await?
        .unwrap_or(existing))
}

/// Inserts the account, or reads back the one a concurrent first use inserted.
async fn create(pool: &PgPool, config: &Config, notices: &ServerNoticesConfig) -> AppResult<User> {
    match insert_with_identity(pool, config, notices).await {
        Ok(user) => Ok(user),
        Err(err) if is_unique_violation(&err) => get_by_nickname(pool, SERVER_NOTICES_NICKNAME)
            .await?
            .ok_or(err),
        Err(err) => Err(err),
    }
}

/// Writes the `users` row and the `matrix_accounts` row in one transaction.
///
/// One transaction, so a concurrent first use never reads back a user whose
/// Matrix identity is not there yet.
async fn insert_with_identity(
    pool: &PgPool,
    config: &Config,
    notices: &ServerNoticesConfig,
) -> AppResult<User> {
    let ap_id = local_ap_id(&config.base_url, SERVER_NOTICES_NICKNAME);
    let new_user = NewUser {
        name: notices.display_name.clone(),
        actor_type: APPLICATION_ACTOR_TYPE.to_owned(),
        locked: Flag::new(true),
        discoverable: Flag::new(false),
        ..NewUser::local(SERVER_NOTICES_NICKNAME, &ap_id)
    };
    let mut tx = pool.begin().await?;
    let user = insert_row(&mut tx, &new_user).await?;
    if !matrix_account::insert_new(&mut *tx, user.id, &notices.localpart).await? {
        return Err(AppError::Internal(format!(
            "the server-notices localpart {} is held by another account",
            notices.localpart
        )));
    }
    tx.commit().await?;
    Ok(user)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::user::{NOT_INSTANCE_ACTOR, register::authenticate},
        test_db::test_db,
        test_fixtures::local_user,
    };

    /// A config with server notices on under `localpart`.
    fn config_with_notices(localpart: &str, display_name: &str) -> Config {
        let mut config = Config::for_tests();
        config.matrix.server_notices = Some(ServerNoticesConfig {
            localpart: localpart.to_owned(),
            display_name: display_name.to_owned(),
            room_name: "Server Notices".to_owned(),
        });
        config
    }

    #[tokio::test]
    async fn nothing_is_created_while_notices_are_off() {
        let db = test_db().await.expect("test database slot");
        let config = Config::for_tests();
        assert!(
            ensure_server_notices_account(db.pool(), &config)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            get_by_nickname(db.pool(), SERVER_NOTICES_NICKNAME)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_account_is_an_internal_application_with_a_matrix_identity() {
        let db = test_db().await.expect("test database slot");
        let config = config_with_notices("_server", "Admins");
        let user = ensure_server_notices_account(db.pool(), &config)
            .await
            .unwrap()
            .expect("notices are on");
        assert_eq!(user.nickname, SERVER_NOTICES_NICKNAME);
        assert_eq!(user.actor_type, APPLICATION_ACTOR_TYPE);
        assert_eq!(user.name, "Admins");
        assert!(user.password_hash.is_none(), "it can never log in");
        let identity = matrix_account::get(db.pool(), user.id)
            .await
            .unwrap()
            .expect("it has a Matrix identity");
        assert_eq!(identity.localpart, "_server");
        assert!(
            authenticate(db.pool(), SERVER_NOTICES_NICKNAME, "anything")
                .await
                .is_none(),
            "no password opens it"
        );
    }

    #[tokio::test]
    async fn a_second_call_returns_the_same_account_and_renames_it() {
        let db = test_db().await.expect("test database slot");
        let first = ensure_server_notices_account(
            db.pool(),
            &config_with_notices("_server", "Server Notices"),
        )
        .await
        .unwrap()
        .expect("notices are on");
        let second =
            ensure_server_notices_account(db.pool(), &config_with_notices("_server", "Ops"))
                .await
                .unwrap()
                .expect("notices are on");
        assert_eq!(first.id, second.id);
        assert_eq!(second.name, "Ops");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE nickname = $1")
            .bind(SERVER_NOTICES_NICKNAME)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn a_localpart_held_by_another_account_is_an_error_and_leaves_nothing() {
        let db = test_db().await.expect("test database slot");
        let holder = local_user(db.pool(), "holder").await;
        assert!(
            matrix_account::insert_new(db.pool(), holder.id, "_server")
                .await
                .unwrap()
        );
        let result =
            ensure_server_notices_account(db.pool(), &config_with_notices("_server", "N")).await;
        assert!(matches!(result, Err(AppError::Internal(_))), "{result:?}");
        assert!(
            get_by_nickname(db.pool(), SERVER_NOTICES_NICKNAME)
                .await
                .unwrap()
                .is_none(),
            "the failed creation rolled back"
        );
    }

    #[tokio::test]
    async fn the_listing_fragment_hides_the_account() {
        let db = test_db().await.expect("test database slot");
        let _user = ensure_server_notices_account(
            db.pool(),
            &config_with_notices("_server", "Server Notices"),
        )
        .await
        .unwrap();
        let visible: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM users WHERE local = true{NOT_INSTANCE_ACTOR}"
        )))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(visible, 0);
    }
}
