//! `GET /_matrix/federation/v1/version`: the server's software name and version.

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

use crate::state::AppState;

/// The software name this server reports.
pub const SERVER_NAME: &str = "WiredBE";

/// The version area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/version", get(version))
}

/// The body of the version answer.
fn document() -> Value {
    json!({
        "server": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

/// `GET /v1/version`: needs no authentication and cannot fail.
async fn version() -> Json<Value> {
    Json(document())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The document names `WiredBE` and the crate's version.
    #[test]
    fn the_document_names_the_software() {
        assert_eq!(
            document(),
            json!({"server": {"name": "WiredBE", "version": env!("CARGO_PKG_VERSION")}})
        );
    }

    /// The router builds with its route.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
