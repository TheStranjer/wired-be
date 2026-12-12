//! Recording the engagement totals an object document states about a stored
//! remote post.

use serde_json::Value;
use tracing::{debug, warn};

use crate::{
    federation::note_parser::parse_engagement,
    models::{
        status::{Status, record_remote_engagement},
        user::User,
    },
    state::AppState,
};

/// Stores what `object` says about `row`'s engagement, when `author` wrote `row`.
///
/// Failures are logged at `warn` and swallowed: counts never fail an ingest.
pub(crate) async fn record_object_engagement(
    state: &AppState,
    row: &Status,
    author: &User,
    object: &Value,
) {
    if row.local || row.user_id != author.id {
        return;
    }
    let counts = parse_engagement(object).counts;
    match record_remote_engagement(&state.db, row.id, &counts).await {
        Ok(changed) => debug!(status = %row.id, changed, "remote engagement recorded"),
        Err(err) => warn!(%err, status = %row.id, "remote engagement could not be stored"),
    }
}
