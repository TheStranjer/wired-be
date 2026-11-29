//! The well-known request over real HTTP: the redirect cap, and the SSRF
//! guard refusing targets. Only loopback listeners are touched.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use tokio::net::TcpListener;

use super::support::{FakeDns, FakeFetcher, PUBLIC_IP, UA, dest, srv};
use crate::{
    http_client::HttpClient,
    matrix::federation::resolve::{HttpFetcher, ResolveError, Resolver},
    rate_limit::SystemClock,
};

/// What the redirecting server counts and where it sends clients.
type Loop = (Arc<AtomicUsize>, String);

/// Counts the request and redirects to the URL in state, forever.
async fn redirect_forever(State((hits, location)): State<Loop>) -> Response {
    let _previous = hits.fetch_add(1, Ordering::SeqCst);
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap()
}

/// A resolver using `http` for both the well-known fetch (against
/// `url_template`) and the guard's vetting.
fn build(http: HttpClient, dns: FakeDns, url_template: &str) -> Resolver {
    let fetcher = HttpFetcher::with_url_template(http.clone(), url_template);
    Resolver::with_parts(
        http,
        Arc::new(dns),
        Arc::new(fetcher),
        Arc::new(SystemClock),
        10,
    )
}

#[tokio::test]
async fn a_redirect_loop_stops_after_five_redirects_and_counts_as_an_error() {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hop", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/hop", get(redirect_forever))
        .with_state((Arc::clone(&hits), url.clone()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let dns = FakeDns::default().with_ips("example.org", &[PUBLIC_IP]);
    let resolver = build(HttpClient::new_for_tests(UA), dns, &url);

    let answer = resolver.resolve("example.org").await;

    server.abort();
    assert_eq!(
        answer,
        Ok(dest("example.org", 8448, "example.org", "example.org")),
        "the failed well-known falls through to the address step"
    );
    let requests = hits.load(Ordering::SeqCst);
    assert!(
        (2..=6).contains(&requests),
        "the original request plus at most five redirects, got {requests}"
    );
}

#[tokio::test]
async fn a_well_known_target_the_guard_blocks_is_an_error_not_a_fallback() {
    let dns = Arc::new(FakeDns::default().with_ips("example.org", &[PUBLIC_IP]));
    let fetcher = HttpFetcher::with_url_template(
        HttpClient::new(UA),
        "http://127.0.0.1:9/.well-known/matrix/server",
    );
    let resolver = Resolver::with_parts(
        HttpClient::new(UA),
        Arc::<FakeDns>::clone(&dns),
        Arc::new(fetcher),
        Arc::new(SystemClock),
        10,
    );

    let answer = resolver.resolve("example.org").await;

    assert!(
        matches!(answer, Err(ResolveError::Blocked(_))),
        "a loopback well-known is refused"
    );
    assert!(
        dns.queries().is_empty(),
        "the SRV and address steps are not tried"
    );
}

#[tokio::test]
async fn ip_literals_in_blocked_ranges_are_refused() {
    let resolver = build(HttpClient::new(UA), FakeDns::default(), "unused");
    for name in ["10.0.0.1", "127.0.0.1:8448", "[::1]", "169.254.169.254:80"] {
        let answer = resolver.resolve(name).await;
        assert!(
            matches!(answer, Err(ResolveError::Blocked(_))),
            "{name} is blocked"
        );
    }
}

#[tokio::test]
async fn names_resolving_into_blocked_ranges_are_refused() {
    let dns = FakeDns::default()
        .with_ips("internal.example", &["192.168.1.5"])
        .with_ips("mixed.example", &[PUBLIC_IP, "10.1.2.3"]);
    let resolver = build(HttpClient::new(UA), dns, "unused");

    for name in ["internal.example:8448", "mixed.example:8448"] {
        let answer = resolver.resolve(name).await;
        assert!(
            matches!(answer, Err(ResolveError::Blocked(_))),
            "{name} resolves to a blocked address"
        );
    }
}

#[tokio::test]
async fn an_srv_target_resolving_into_a_blocked_range_is_refused() {
    let dns = FakeDns::default()
        .with_srv(
            "_matrix-fed._tcp.srv.example",
            vec![srv(10, 0, 443, "inside.example")],
        )
        .with_ips("inside.example", &["172.16.0.9"]);
    let resolver = Resolver::with_parts(
        HttpClient::new(UA),
        Arc::new(dns),
        Arc::new(FakeFetcher::default()),
        Arc::new(SystemClock),
        10,
    );

    let answer = resolver.resolve("srv.example").await;

    assert!(
        matches!(answer, Err(ResolveError::Blocked(_))),
        "the SRV target is private"
    );
}
