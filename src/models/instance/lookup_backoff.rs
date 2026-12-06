//! The search-lookup backoff of the `instances` table.
//!
//! A host that does not answer a search lookup (a connect error, a DNS or
//! TLS failure, a timeout or a 5xx) has its *lookup failures* counted
//! ([`record_lookup_failure`]). After failure *n* (n >= 1) it is backed off
//! until `now + 60 s x 2^(n-1)` ([`backoff_until`]), with no ceiling on the
//! wait: the only guard is on the arithmetic, which stops doubling the
//! multiplier at [`MAX_DOUBLINGS`] and adds with checked math so a large *n*
//! can never overflow or panic. While a host is backed off
//! ([`lookup_backed_off_until`]) a search against it answers at once, and at
//! most one background probe of the same lookup runs at a time
//! ([`claim_lookup_probe`]); the probe's outcome updates the backoff.
//!
//! Any sign of life ([`record_lookup_success`], or the
//! [`set_reachable`](super::set_reachable) every signed inbound request and
//! successful delivery already calls) clears the backoff.
//!
//! Every function takes the moment it works at as a parameter and never
//! reads the clock, so tests control time.

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgPool;

use crate::error::AppResult;

/// The wait after the first failure, in seconds; each further failure
/// doubles it.
pub const BACKOFF_BASE_SECS: i64 = 60;

/// The most doublings of [`BACKOFF_BASE_SECS`] the arithmetic applies.
///
/// Overflow protection, not a policy cap: `60 s x 2^30` is about two
/// thousand years, longer than any real outage, and still inside the range
/// of `timestamptz`.
pub const MAX_DOUBLINGS: u32 = 30;

/// The failure count the database column holds at most, so that counting one
/// more never overflows the `INTEGER` it lives in.
const MAX_STORED_FAILURES: i32 = i32::MAX - 1;

/// [`lookup_backed_off_until`]: the retry time, when it is still ahead of
/// `$2`.
const BACKED_OFF_SQL: &str =
    "SELECT lookup_retry_at FROM instances WHERE host = $1 AND lookup_retry_at > $2";

/// [`record_lookup_failure`], first step: upserts the row, counts the failure
/// (saturating below the column's limit) and frees the probe claim. Answers
/// the new count.
const FAILURE_COUNT_SQL: &str = "INSERT INTO instances (host, lookup_failures) VALUES ($1, 1) \
     ON CONFLICT (host) DO UPDATE SET \
     lookup_failures = LEAST(instances.lookup_failures, $2) + 1, \
     lookup_probing_since = NULL, updated_at = now() \
     RETURNING lookup_failures";

/// [`record_lookup_failure`], second step: the retry time for the count the
/// first step answered. A success that cleared the count in between wins.
const FAILURE_RETRY_SQL: &str = "UPDATE instances SET lookup_retry_at = $2 \
     WHERE host = $1 AND lookup_failures = $3";

/// [`record_lookup_success`]: zeroes the three columns, touching nothing for
/// a host that carries no backoff, so a healthy host costs no write.
const SUCCESS_SQL: &str = "UPDATE instances SET lookup_failures = 0, lookup_retry_at = NULL, \
     lookup_probing_since = NULL, updated_at = now() \
     WHERE host = $1 AND (lookup_failures <> 0 OR lookup_retry_at IS NOT NULL \
     OR lookup_probing_since IS NOT NULL)";

/// [`claim_lookup_probe`]: stamps the claim unless a probe younger than five
/// minutes holds it, so a probe that died frees the claim.
const CLAIM_SQL: &str = "UPDATE instances SET lookup_probing_since = $2 \
     WHERE host = $1 AND (lookup_probing_since IS NULL \
     OR lookup_probing_since < $2::timestamptz - interval '5 minutes') \
     RETURNING host";

/// How long a host waits after its `failures`-th lookup failure.
///
/// 60 s after the first, 120 s after the second, doubling each time; a count
/// below one reads as the first failure, and the doubling stops at
/// [`MAX_DOUBLINGS`].
#[must_use]
pub fn backoff_delay(failures: i32) -> TimeDelta {
    let doublings = u32::try_from(failures.saturating_sub(1)).map_or(0, |n| n.min(MAX_DOUBLINGS));
    let secs = BACKOFF_BASE_SECS.saturating_mul(2_i64.saturating_pow(doublings));
    TimeDelta::try_seconds(secs).unwrap_or(TimeDelta::MAX)
}

/// The moment a host is next looked up after its `failures`-th failure at
/// `now`.
///
/// A sum the calendar cannot hold reads as the end of time rather than
/// panicking.
#[must_use]
pub fn backoff_until(now: DateTime<Utc>, failures: i32) -> DateTime<Utc> {
    now.checked_add_signed(backoff_delay(failures))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// When `host` may next be looked up, if it is backed off at `now`.
///
/// `None` for a host with no row, no backoff, or a retry time that has
/// passed.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn lookup_backed_off_until(
    pool: &PgPool,
    host: &str,
    now: DateTime<Utc>,
) -> AppResult<Option<DateTime<Utc>>> {
    let until = sqlx::query_scalar::<_, DateTime<Utc>>(BACKED_OFF_SQL)
        .bind(host)
        .bind(now)
        .fetch_optional(pool)
        .await?;
    Ok(until)
}

/// Counts one more lookup failure of `host` at `now` and backs it off.
///
/// Creates the row for a host not seen before, sets `lookup_retry_at` to
/// [`backoff_until`] the new count, and frees the probe claim, since the
/// probe that held it has just failed or a plain lookup has.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record_lookup_failure(pool: &PgPool, host: &str, now: DateTime<Utc>) -> AppResult<()> {
    let failures = sqlx::query_scalar::<_, i32>(FAILURE_COUNT_SQL)
        .bind(host)
        .bind(MAX_STORED_FAILURES)
        .fetch_one(pool)
        .await?;
    let retried = sqlx::query(FAILURE_RETRY_SQL)
        .bind(host)
        .bind(backoff_until(now, failures))
        .bind(failures)
        .execute(pool)
        .await?
        .rows_affected();
    tracing::debug!(host, failures, retried, "a lookup failure was recorded");
    Ok(())
}

/// Clears `host`'s lookup backoff: the failure count, the retry time and the
/// probe claim.
///
/// A host with no row, and a host with no backoff, are no-ops.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record_lookup_success(pool: &PgPool, host: &str) -> AppResult<()> {
    let cleared = sqlx::query(SUCCESS_SQL)
        .bind(host)
        .execute(pool)
        .await?
        .rows_affected();
    tracing::debug!(host, cleared, "a lookup success was recorded");
    Ok(())
}

/// Claims the one background probe of `host` at `now`.
///
/// True when the caller now holds the claim and should start the probe;
/// false when a probe claimed it less than five minutes ago, or the host has
/// no row. A probe that died without recording an outcome frees the claim by
/// growing five minutes old.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn claim_lookup_probe(pool: &PgPool, host: &str, now: DateTime<Utc>) -> AppResult<bool> {
    let claimed = sqlx::query_scalar::<_, String>(CLAIM_SQL)
        .bind(host)
        .bind(now)
        .fetch_optional(pool)
        .await?;
    Ok(claimed.is_some())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone as _};

    use super::*;
    use crate::models::instance::{set_reachable, touch};

    /// The host every test here is about.
    const HOST: &str = "dead.example";

    /// A fixed moment, a whole minute so the column round-trips it exactly.
    fn noon() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 6, 12, 0, 0)
            .single()
            .expect("a real minute")
    }

    /// One host's `(failures, retry_at, probing_since)`.
    async fn state_of(
        pool: &PgPool,
        host: &str,
    ) -> (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        sqlx::query_as::<_, (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT lookup_failures, lookup_retry_at, lookup_probing_since \
             FROM instances WHERE host = $1",
        )
        .bind(host)
        .fetch_one(pool)
        .await
        .expect("the host has a row")
    }

    #[test]
    fn the_wait_doubles_from_sixty_seconds() {
        for (failures, secs) in [(1, 60), (2, 120), (3, 240), (4, 480), (5, 960)] {
            assert_eq!(
                backoff_delay(failures),
                Duration::seconds(secs),
                "failure {failures}"
            );
            assert_eq!(
                backoff_until(noon(), failures),
                noon() + Duration::seconds(secs),
                "the retry time after failure {failures}"
            );
        }
    }

    #[test]
    fn a_count_below_one_reads_as_the_first_failure() {
        for failures in [0, -1, i32::MIN] {
            assert_eq!(
                backoff_delay(failures),
                Duration::seconds(60),
                "count {failures}"
            );
        }
    }

    #[test]
    fn a_huge_count_never_overflows() {
        let at_cap = backoff_delay(i32::try_from(MAX_DOUBLINGS).expect("small") + 1);
        for failures in [200, i32::MAX] {
            assert_eq!(backoff_delay(failures), at_cap, "count {failures}");
            let until = backoff_until(noon(), failures);
            assert!(
                until > noon() + Duration::days(365 * 1000),
                "failure {failures} backs off into the far future"
            );
        }
        assert_eq!(
            backoff_until(DateTime::<Utc>::MAX_UTC, 5),
            DateTime::<Utc>::MAX_UTC,
            "a sum past the calendar saturates"
        );
    }

    #[tokio::test]
    async fn failures_back_a_host_off_with_doubling_waits() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let now = noon();
        assert_eq!(
            lookup_backed_off_until(&pool, HOST, now).await.unwrap(),
            None,
            "an unseen host is not backed off"
        );

        for (failures, secs) in [(1, 60), (2, 120), (3, 240)] {
            record_lookup_failure(&pool, HOST, now).await.unwrap();
            let until = now + Duration::seconds(secs);
            assert_eq!(state_of(&pool, HOST).await.0, failures, "the count");
            assert_eq!(
                lookup_backed_off_until(&pool, HOST, now).await.unwrap(),
                Some(until),
                "backed off until failure {failures}'s retry time"
            );
            assert_eq!(
                lookup_backed_off_until(&pool, HOST, until).await.unwrap(),
                None,
                "the backoff is over at the retry time"
            );
        }
    }

    #[tokio::test]
    async fn a_failure_frees_the_probe_claim() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        record_lookup_failure(&pool, HOST, noon()).await.unwrap();
        assert!(
            claim_lookup_probe(&pool, HOST, noon()).await.unwrap(),
            "the probe is claimed"
        );
        assert!(state_of(&pool, HOST).await.2.is_some(), "claimed");

        record_lookup_failure(&pool, HOST, noon()).await.unwrap();
        assert!(state_of(&pool, HOST).await.2.is_none(), "freed");
    }

    #[tokio::test]
    async fn a_success_zeroes_everything() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        record_lookup_failure(&pool, HOST, noon()).await.unwrap();
        record_lookup_failure(&pool, HOST, noon()).await.unwrap();
        assert!(
            claim_lookup_probe(&pool, HOST, noon()).await.unwrap(),
            "the probe is claimed"
        );

        record_lookup_success(&pool, HOST).await.unwrap();
        assert_eq!(
            state_of(&pool, HOST).await,
            (0, None, None),
            "everything is zeroed"
        );
        assert_eq!(
            lookup_backed_off_until(&pool, HOST, noon()).await.unwrap(),
            None,
            "and the host is not backed off"
        );

        record_lookup_success(&pool, "stranger.example")
            .await
            .expect("an unknown host is a no-op");
        touch(&pool, "clean.example").await.unwrap();
        record_lookup_success(&pool, "clean.example")
            .await
            .expect("a host with no backoff is a no-op");
        assert_eq!(
            state_of(&pool, "clean.example").await,
            (0, None, None),
            "the clean host is unchanged"
        );
    }

    #[tokio::test]
    async fn set_reachable_clears_the_backoff() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        record_lookup_failure(&pool, HOST, noon()).await.unwrap();
        assert!(
            claim_lookup_probe(&pool, HOST, noon()).await.unwrap(),
            "the probe is claimed"
        );

        set_reachable(&pool, HOST).await.unwrap();
        assert_eq!(
            state_of(&pool, HOST).await,
            (0, None, None),
            "all three columns are reset"
        );
        assert_eq!(
            lookup_backed_off_until(&pool, HOST, noon()).await.unwrap(),
            None,
            "a sign of life from elsewhere ends the lookup backoff"
        );
    }

    #[tokio::test]
    async fn a_probe_is_claimed_once_until_it_goes_stale() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let now = noon();
        assert!(
            !claim_lookup_probe(&pool, HOST, now).await.unwrap(),
            "a host with no row has nothing to probe"
        );
        record_lookup_failure(&pool, HOST, now).await.unwrap();

        assert!(
            claim_lookup_probe(&pool, HOST, now).await.unwrap(),
            "the first search claims the probe"
        );
        assert!(
            !claim_lookup_probe(&pool, HOST, now).await.unwrap(),
            "a second search starts no second probe"
        );
        assert!(
            !claim_lookup_probe(&pool, HOST, now + Duration::minutes(5))
                .await
                .unwrap(),
            "a claim exactly five minutes old still holds"
        );
        assert!(
            claim_lookup_probe(&pool, HOST, now + Duration::minutes(6))
                .await
                .unwrap(),
            "a probe that died frees the claim"
        );
        assert_eq!(
            state_of(&pool, HOST).await.2,
            Some(now + Duration::minutes(6)),
            "and the new claim carries the new time"
        );
    }
}
