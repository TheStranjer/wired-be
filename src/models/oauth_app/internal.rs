//! Applications the server owns itself, created the first time they are needed.
//!
//! `POST /_matrix/client/v3/login` issues its tokens to one such application,
//! so that its refresh tokens can be told apart from every other client's.
//! Nobody is handed its credentials.

use sqlx::PgPool;

use super::{NewOauthApp, OauthApp, create};
use crate::error::AppResult;

/// [`find_by_name`]: the oldest unowned app of that name.
const FIND_BY_NAME_SQL: &str = "SELECT * FROM oauth_apps
  WHERE client_name = $1 AND user_id IS NULL
  ORDER BY inserted_at, id LIMIT 1";

/// [`get_or_create`]: serializes the creators of one name.
const LOCK_NAME_SQL: &str = "SELECT pg_advisory_xact_lock(hashtext($1))";

/// The unowned app called `name`, or `None` when none exists yet.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn find_by_name(pool: &PgPool, name: &str) -> AppResult<Option<OauthApp>> {
    let app = sqlx::query_as::<_, OauthApp>(FIND_BY_NAME_SQL)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(app)
}

/// The unowned app named like `new_app`, created from it when missing.
///
/// Two concurrent first calls create one app between them: the creators queue
/// on an advisory lock named after the app.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get_or_create(pool: &PgPool, new_app: &NewOauthApp) -> AppResult<OauthApp> {
    if let Some(app) = find_by_name(pool, &new_app.client_name).await? {
        return Ok(app);
    }
    let mut tx = pool.begin().await?;
    sqlx::query(LOCK_NAME_SQL)
        .bind(new_app.client_name.as_str())
        .execute(&mut *tx)
        .await
        .map(drop)?;
    let app = match find_by_name(pool, &new_app.client_name).await? {
        Some(app) => app,
        None => create(pool, new_app).await?,
    };
    tx.commit().await?;
    Ok(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A [`NewOauthApp`] named `name`.
    fn new_app(name: &str, user_id: Option<uuid::Uuid>) -> NewOauthApp {
        NewOauthApp {
            client_name: name.to_owned(),
            redirect_uris: "urn:ietf:wg:oauth:2.0:oob".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id,
        }
    }

    /// The app is created once and found afterwards.
    #[tokio::test]
    async fn the_app_is_created_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(
            find_by_name(pool, "Internal").await.unwrap().is_none(),
            "nothing before the first call"
        );
        let first = get_or_create(pool, &new_app("Internal", None))
            .await
            .unwrap();
        let second = get_or_create(pool, &new_app("Internal", None))
            .await
            .unwrap();
        assert_eq!(first.id, second.id, "the second call finds the first app");
        let found = find_by_name(pool, "Internal").await.unwrap();
        assert_eq!(found.map(|app| app.id), Some(first.id), "and so does find");
    }

    /// An app that has an owner is not the server's own.
    #[tokio::test]
    async fn an_owned_app_of_that_name_is_not_taken() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let owned = create(pool, &new_app("Shared", Some(crate::util::id::new_id())))
            .await
            .unwrap();
        let own = get_or_create(pool, &new_app("Shared", None)).await.unwrap();
        assert_ne!(owned.id, own.id, "a fresh unowned app is made");
    }
}
