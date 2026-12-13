//! What the text and image embedding jobs share.
//!
//! Both jobs give vectors to the same posts ([`wanted_posts`]), run their
//! model off the async runtime ([`blocking`]) and leave one
//! [`EmbeddingRun`] behind ([`record`]).

use std::time::Instant;

use chrono::Utc;
use tokio::task::spawn_blocking;
use tracing::info;

use crate::{
    error::AppResult,
    models::{
        embedding_run::{self, EmbeddingRun},
        status_embedding::EmbeddingKind,
    },
    services::embeddings::{error::EmbedError, memory::peak_rss_kb},
    state::AppState,
};

/// The `wanted (id)` table expression: the posts that should have a vector.
///
/// Those are the ones Connected can show (`post_rank_base`) and the ones local
/// users favourited, boosted or replied to in the last thirty days. A macro,
/// so that each job's query stays one literal.
macro_rules! wanted_posts {
    () => {
        "WITH wanted AS (
    SELECT status_id AS id FROM post_rank_base
    UNION
    SELECT f.status_id FROM favourites f JOIN users u ON u.id = f.user_id
     WHERE u.domain IS NULL AND f.inserted_at > now() - interval '30 days'
    UNION
    SELECT s.reblog_of_id FROM statuses s JOIN users u ON u.id = s.user_id
     WHERE u.domain IS NULL AND s.reblog_of_id IS NOT NULL
       AND s.inserted_at > now() - interval '30 days'
    UNION
    SELECT s.in_reply_to_id FROM statuses s JOIN users u ON u.id = s.user_id
     WHERE u.domain IS NULL AND s.in_reply_to_id IS NOT NULL
       AND s.inserted_at > now() - interval '30 days'
)"
    };
}
pub(super) use wanted_posts;

/// What one run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Tally {
    /// Vectors stored.
    pub(super) embedded: i32,
    /// Why the run stopped, when the model failed.
    pub(super) error: Option<String>,
}

impl Tally {
    /// A run that failed with `error` before storing anything.
    pub(super) const fn failed(error: String) -> Self {
        Self {
            embedded: 0,
            error: Some(error),
        }
    }

    /// Counts `written` more stored vectors.
    pub(super) fn add(&mut self, written: u64) {
        self.embedded = self
            .embedded
            .saturating_add(i32::try_from(written).unwrap_or(i32::MAX));
    }
}

/// Runs `work` off the async runtime, its failure or panic told as text.
pub(super) async fn blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, EmbedError> + Send + 'static,
{
    match spawn_blocking(work).await {
        Ok(done) => done.map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    }
}

/// Stores `tally` as the last run of `kind`, timed from `started`.
pub(super) async fn record(
    state: &AppState,
    kind: EmbeddingKind,
    started: Instant,
    tally: Tally,
) -> AppResult<()> {
    let run = EmbeddingRun {
        kind: kind.name().to_owned(),
        ran_at: Utc::now(),
        embedded: tally.embedded,
        millis: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        peak_rss_kb: peak_rss_kb(),
        error: tally.error,
    };
    embedding_run::record(&state.db, &run).await?;
    info!(
        kind = run.kind,
        embedded = run.embedded,
        millis = run.millis,
        peak_rss_kb = run.peak_rss_kb,
        error = run.error,
        "embeddings"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic off the runtime comes back as an error text.
    #[tokio::test]
    async fn a_panicking_model_run_is_an_error() {
        let done = blocking(|| -> Result<(), EmbedError> { panic!("the model blew up") }).await;

        assert!(done.is_err(), "the panic does not spread");
    }

    /// Stored vectors add up, and the count stops at its ceiling.
    #[test]
    fn a_tally_counts_what_was_written() {
        let mut tally = Tally::default();
        tally.add(2);
        tally.add(3);
        assert_eq!(tally.embedded, 5, "both writes");

        tally.add(u64::MAX);
        assert_eq!(tally.embedded, i32::MAX, "saturated");
    }
}
