//! The Matrix client-server API, mounted under `/_matrix/client`.
//!
//! One submodule per API area, each with its own `router()`; this file merges
//! them all into the one [`router`] the Matrix root nests.

pub mod account;
pub mod account_data;
pub mod admin;
pub mod appservice;
pub mod auth;
pub(in crate::matrix) mod content;
pub mod devices;
pub mod directory;
pub mod ephemeral;
pub mod filter;
pub mod keys;
pub mod media;
pub mod membership;
pub mod messages;
pub mod notifications;
pub mod profile;
pub mod push_rules;
pub mod pushers;
pub mod register;
pub mod relations;
pub mod reports;
pub mod room_keys;
pub mod rooms;
pub mod search;
pub mod send;
pub mod state;
pub mod sync;
pub mod to_device;
pub mod upgrade_state;
pub mod user_directory;
pub mod versions;

#[cfg(test)]
mod appservice_extras_tests;
#[cfg(test)]
mod appservice_push_tests;
#[cfg(test)]
mod appservice_tests;
#[cfg(test)]
mod suspension_tests;
#[cfg(test)]
mod test_accounts;

use axum::Router;

use crate::state::AppState;

/// The client-server API: every area's router, merged.
///
/// `state` is handed to the areas whose routes carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .merge(auth::router(state))
        .merge(register::router(state))
        .merge(account::router())
        .merge(rooms::router(state))
        .merge(membership::router(state))
        .merge(send::router(state))
        .merge(state::router())
        .merge(messages::router())
        .merge(search::router())
        .merge(notifications::router())
        .merge(sync::router())
        .merge(profile::router())
        .merge(directory::router())
        .merge(user_directory::router(state))
        .merge(account_data::router())
        .merge(ephemeral::router())
        .merge(filter::router())
        .merge(keys::router())
        .merge(devices::router())
        .merge(to_device::router())
        .merge(room_keys::router())
        .merge(push_rules::router())
        .merge(pushers::router())
        .merge(relations::router())
        .merge(media::router(state))
        .merge(reports::router())
        .merge(admin::router())
        .merge(appservice::router())
        .merge(versions::router())
}
