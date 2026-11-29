//! Well-known caching: lifetimes, expiry on the injected clock, the 48 h
//! cap and the size cap. Nothing sleeps: the manual clock is advanced.

use std::time::Duration;

use super::support::{FakeDns, FakeFetcher, PUBLIC_IP, Reply, Rig, rig, rig_with_capacity};
use crate::http_client::HttpError;

/// One hour.
const HOUR: Duration = Duration::from_hours(1);
/// Twenty-four hours.
const DAY: Duration = Duration::from_hours(24);
/// One second.
const SECOND: Duration = Duration::from_secs(1);

/// A rig where `example.org` answers `reply` and, failing that, has an address.
fn rig_for(reply: Reply) -> Rig {
    rig(
        FakeDns::default().with_ips("example.org", &[PUBLIC_IP]),
        FakeFetcher::default().with_reply("example.org", reply),
    )
}

/// Resolves `example.org`, which must succeed.
async fn resolve_example(rig: &Rig) {
    let resolved = rig.resolver.resolve("example.org").await;
    assert!(resolved.is_ok(), "example.org resolves");
}

/// Asserts the well-known outcome is cached for exactly `ttl`: one fetch
/// serves resolves up to a second before, and the next one refetches.
async fn assert_cached_for(rig: &Rig, ttl: Duration) {
    resolve_example(rig).await;
    rig.clock.advance(ttl.checked_sub(SECOND).unwrap());
    resolve_example(rig).await;
    assert_eq!(
        rig.fetcher.fetched().len(),
        1,
        "still cached a second early"
    );
    rig.clock.advance(SECOND);
    resolve_example(rig).await;
    assert_eq!(
        rig.fetcher.fetched().len(),
        2,
        "refetched once the ttl is up"
    );
}

#[tokio::test]
async fn a_success_is_cached_for_24_hours_by_default() {
    let rig = rig_for(Reply::delegating(PUBLIC_IP));
    assert_cached_for(&rig, DAY).await;
}

#[tokio::test]
async fn an_error_response_is_cached_for_an_hour() {
    let rig = rig_for(Reply::status(404, ""));
    assert_cached_for(&rig, HOUR).await;
}

#[tokio::test]
async fn a_transport_failure_is_cached_for_an_hour() {
    let rig = rig_for(Reply::Fail(HttpError::Timeout));
    assert_cached_for(&rig, HOUR).await;
}

#[tokio::test]
async fn max_age_sets_the_lifetime() {
    let rig = rig_for(Reply::delegating_with(
        PUBLIC_IP,
        Some("public, max-age=600"),
    ));
    assert_cached_for(&rig, Duration::from_mins(10)).await;
}

#[tokio::test]
async fn max_age_is_capped_at_48_hours() {
    let rig = rig_for(Reply::delegating_with(PUBLIC_IP, Some("max-age=99999999")));
    assert_cached_for(&rig, DAY * 2).await;
}

#[tokio::test]
async fn no_store_and_max_age_zero_are_not_cached() {
    for cache_control in ["no-store", "max-age=0"] {
        let rig = rig_for(Reply::delegating_with(PUBLIC_IP, Some(cache_control)));
        resolve_example(&rig).await;
        resolve_example(&rig).await;
        assert_eq!(
            rig.fetcher.fetched().len(),
            2,
            "{cache_control} fetches every time"
        );
    }
}

#[tokio::test]
async fn the_cache_is_bounded() {
    let fetcher = FakeFetcher::default()
        .with_reply("a.example", Reply::delegating(PUBLIC_IP))
        .with_reply("b.example", Reply::delegating(PUBLIC_IP));
    let rig = rig_with_capacity(FakeDns::default(), fetcher, 1);

    for name in ["a.example", "b.example", "a.example"] {
        let resolved = rig.resolver.resolve(name).await;
        assert!(resolved.is_ok(), "{name} resolves");
    }

    assert_eq!(
        rig.fetcher.fetched(),
        ["a.example", "b.example", "a.example"],
        "one slot: b evicted a, so a is fetched again"
    );
}
