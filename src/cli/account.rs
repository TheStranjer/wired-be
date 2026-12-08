//! The account-creation step `create-admin` and `create-user` share.

use std::collections::BTreeMap;

use crate::{
    error::AppResult,
    models::user::{
        User,
        admin::set_approved,
        register::{RegisterParams, create_local_user},
    },
    state::AppState,
};

/// Creates a confirmed, approved local account with no staff role.
///
/// The account goes through [`create_local_user`], so every nickname,
/// email and password rule of `POST /api/v1/accounts` applies.
/// [`RegisterParams::provider_email_verified`] stands for the address
/// proof, so `ACCOUNT_ACTIVATION_REQUIRED` leaves the row confirmed and
/// queues no letter (whoever runs the command holds database access), and
/// [`set_approved`] lifts the flag `REGISTRATIONS_APPROVAL_REQUIRED`
/// stored.
///
/// # Errors
///
/// The registration refusal (the 422-shaped field map a
/// [`RegisterError`](crate::models::user::register::RegisterError::Invalid)
/// becomes) or a hashing, key-generation or database failure, each as an
/// [`AppError`](crate::error::AppError).
pub(super) async fn create_local_account(
    state: &AppState,
    nickname: &str,
    email: &str,
    password: &str,
) -> AppResult<User> {
    let params = RegisterParams {
        nickname: nickname.to_owned(),
        email: Some(email.to_owned()),
        password: password.to_owned(),
        name: None,
        bio: None,
        reason: None,
        provider_email_verified: true,
        identifiers: BTreeMap::new(),
    };
    let created = create_local_user(state, params, None).await?;
    if created.approval_pending.get() {
        Ok(set_approved(&state.db, created.id)
            .await?
            .unwrap_or(created))
    } else {
        Ok(created)
    }
}
