//! The RFC 7591 client metadata stored beside an app: `client_uri`,
//! `logo_uri`, `tos_uri` and `policy_uri` (`POST /oauth/register`).
//!
//! The columns are optional, so apps registered through `POST /api/v1/apps`
//! carry none. They live apart from [`OauthApp`] so the many places that
//! build an app row by hand need not know them: [`register`] inserts an
//! app with them, [`get`] reads them back.

use sqlx::PgPool;
use uuid::Uuid;

use super::{NewOauthApp, OauthApp};
use crate::{
    error::AppResult,
    util::{
        id::new_id,
        token::{CREDENTIAL_BYTES, random_token},
    },
};

/// The client metadata of one app; every field may be absent.
#[derive(Clone, Debug, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct ClientMetadata {
    /// The client's homepage, the `client_uri` column.
    #[sqlx(rename = "client_uri")]
    pub homepage: Option<String>,
    /// A URL of the client's logo.
    pub logo_uri: Option<String>,
    /// A URL of the client's terms of service.
    pub tos_uri: Option<String>,
    /// A URL of the client's privacy policy.
    pub policy_uri: Option<String>,
}

/// The `INSERT` behind [`register`]: [`super::create`]'s columns plus the four metadata ones.
const INSERT_SQL: &str = "INSERT INTO oauth_apps (
     id, client_name, redirect_uris, scopes, website, client_id,
     client_secret, user_id, client_uri, logo_uri, tos_uri, policy_uri
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING *";

/// The `SELECT` behind [`get`].
const SELECT_SQL: &str =
    "SELECT client_uri, logo_uri, tos_uri, policy_uri FROM oauth_apps WHERE id = $1";

/// Inserts an app registration with its client metadata and returns the stored row.
///
/// Credentials are minted as [`super::create`] mints them. The secret is
/// never shown to a public client, which authenticates with PKCE alone.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn register(
    pool: &PgPool,
    new_app: &NewOauthApp,
    metadata: &ClientMetadata,
) -> AppResult<OauthApp> {
    let app = sqlx::query_as::<_, OauthApp>(INSERT_SQL)
        .bind(new_id())
        .bind(new_app.client_name.as_str())
        .bind(new_app.redirect_uris.as_str())
        .bind(new_app.scopes.as_str())
        .bind(new_app.website.as_deref())
        .bind(random_token(CREDENTIAL_BYTES))
        .bind(random_token(CREDENTIAL_BYTES))
        .bind(new_app.user_id)
        .bind(metadata.homepage.as_deref())
        .bind(metadata.logo_uri.as_deref())
        .bind(metadata.tos_uri.as_deref())
        .bind(metadata.policy_uri.as_deref())
        .fetch_one(pool)
        .await?;
    Ok(app)
}

/// The client metadata of the app `id`; `None` when no such app exists.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get(pool: &PgPool, id: Uuid) -> AppResult<Option<ClientMetadata>> {
    let metadata = sqlx::query_as::<_, ClientMetadata>(SELECT_SQL)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::oauth_app;

    /// A registration of an app named `name`.
    fn new_app(name: &str) -> NewOauthApp {
        NewOauthApp {
            client_name: name.to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        }
    }

    #[tokio::test]
    async fn registered_metadata_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let metadata = ClientMetadata {
            homepage: Some("https://client.example/".to_owned()),
            logo_uri: Some("https://client.example/logo.png".to_owned()),
            tos_uri: Some("https://client.example/tos".to_owned()),
            policy_uri: Some("https://client.example/policy".to_owned()),
        };
        let app = register(db.pool(), &new_app("Client"), &metadata)
            .await
            .unwrap();
        assert_eq!(app.client_name, "Client", "the app row comes back");
        let stored = get(db.pool(), app.id).await.unwrap();
        assert_eq!(stored, Some(metadata), "every column is stored");
        let found = oauth_app::get_by_client_id(db.pool(), &app.client_id)
            .await
            .unwrap();
        assert!(found.is_some(), "the app is an ordinary oauth app");
    }

    #[tokio::test]
    async fn an_app_without_metadata_reads_back_empty() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let app = oauth_app::create(db.pool(), &new_app("Plain"))
            .await
            .unwrap();
        let stored = get(db.pool(), app.id).await.unwrap();
        assert_eq!(stored, Some(ClientMetadata::default()), "all absent");
    }

    #[tokio::test]
    async fn an_unknown_app_has_no_metadata() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let stored = get(db.pool(), new_id()).await.unwrap();
        assert_eq!(stored, None, "no row, no metadata");
    }
}
