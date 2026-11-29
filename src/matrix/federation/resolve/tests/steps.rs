//! One test per step and sub-step of the spec's "Resolving server names".

use super::support::{FakeDns, FakeFetcher, OTHER_IP, PUBLIC_IP, Reply, dest, rig, srv};
use crate::http_client::HttpError;
use crate::matrix::federation::resolve::ResolveError;

#[tokio::test]
async fn invalid_names_are_rejected() {
    let rig = rig(FakeDns::default(), FakeFetcher::default());
    for bad in ["", "not a name", "example.org:99999", "[::1"] {
        assert_eq!(
            rig.resolver.resolve(bad).await,
            Err(ResolveError::InvalidServerName(bad.to_owned())),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn step_1_ip_literals_are_used_as_given() {
    let rig = rig(FakeDns::default(), FakeFetcher::default());

    assert_eq!(
        rig.resolver.resolve(PUBLIC_IP).await,
        Ok(dest(PUBLIC_IP, 8448, PUBLIC_IP, PUBLIC_IP)),
        "no port means 8448 and a portless Host"
    );
    assert_eq!(
        rig.resolver.resolve("93.184.216.34:8008").await,
        Ok(dest(PUBLIC_IP, 8008, "93.184.216.34:8008", PUBLIC_IP)),
        "the given port, kept in the Host header"
    );
    assert_eq!(
        rig.resolver.resolve("[2606:4700::1111]:9000").await,
        Ok(dest(
            "2606:4700::1111",
            9000,
            "[2606:4700::1111]:9000",
            "2606:4700::1111"
        )),
        "IPv6 keeps its brackets in the Host header only"
    );
    assert!(rig.dns.queries().is_empty(), "no DNS for a literal");
    assert!(
        rig.fetcher.fetched().is_empty(),
        "no well-known for a literal"
    );
}

#[tokio::test]
async fn step_2_hostname_with_a_port_skips_well_known_and_srv() {
    let dns = FakeDns::default().with_ips("example.org", &[PUBLIC_IP]);
    let rig = rig(dns, FakeFetcher::default());

    assert_eq!(
        rig.resolver.resolve("example.org:8449").await,
        Ok(dest("example.org", 8449, "example.org:8449", "example.org")),
        "the given port, Host with port, certificate for the hostname"
    );
    assert!(rig.fetcher.fetched().is_empty(), "no well-known");
    assert_eq!(
        rig.dns.queries(),
        ["ips example.org"],
        "only an address lookup"
    );
}

#[tokio::test]
async fn step_2_a_hostname_without_addresses_is_an_error() {
    let rig = rig(FakeDns::default(), FakeFetcher::default());
    assert_eq!(
        rig.resolver.resolve("example.org:8449").await,
        Err(ResolveError::NoAddress("example.org".to_owned())),
        "no A or AAAA records"
    );
}

#[tokio::test]
async fn step_3_1_delegation_to_an_ip_literal() {
    let portless_fetcher =
        FakeFetcher::default().with_reply("example.org", Reply::delegating(PUBLIC_IP));
    let portless = rig(FakeDns::default(), portless_fetcher);
    assert_eq!(
        portless.resolver.resolve("example.org").await,
        Ok(dest(PUBLIC_IP, 8448, PUBLIC_IP, PUBLIC_IP)),
        "IP without a port: 8448"
    );

    let ported_fetcher =
        FakeFetcher::default().with_reply("example.org", Reply::delegating("93.184.216.34:8008"));
    let ported = rig(FakeDns::default(), ported_fetcher);
    assert_eq!(
        ported.resolver.resolve("example.org").await,
        Ok(dest(PUBLIC_IP, 8008, "93.184.216.34:8008", PUBLIC_IP)),
        "IP with a port: Host includes it"
    );
}

#[tokio::test]
async fn step_3_2_delegation_to_a_hostname_and_port() {
    let fetcher = FakeFetcher::default()
        .with_reply("example.org", Reply::delegating("matrix.example.org:8449"));
    let dns = FakeDns::default().with_ips("matrix.example.org", &[PUBLIC_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest(
            "matrix.example.org",
            8449,
            "matrix.example.org:8449",
            "matrix.example.org"
        )),
        "delegated host and port; the certificate is for the delegated host"
    );
    assert_eq!(
        rig.dns.queries(),
        ["ips matrix.example.org"],
        "an explicit port skips SRV"
    );
}

#[tokio::test]
async fn step_3_3_delegation_to_a_hostname_uses_matrix_fed_srv() {
    let fetcher =
        FakeFetcher::default().with_reply("example.org", Reply::delegating("matrix.example.org"));
    let dns = FakeDns::default()
        .with_srv(
            "_matrix-fed._tcp.matrix.example.org",
            vec![srv(10, 0, 443, "synapse.example.net.")],
        )
        .with_ips("synapse.example.net", &[PUBLIC_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest(
            "synapse.example.net",
            443,
            "matrix.example.org",
            "matrix.example.org"
        )),
        "connect to the SRV target, present the delegated name"
    );
    assert_eq!(
        rig.fetcher.fetched(),
        ["example.org"],
        "the delegated name gets no second well-known lookup"
    );
}

#[tokio::test]
async fn step_3_4_delegation_falls_back_to_the_deprecated_srv() {
    let fetcher =
        FakeFetcher::default().with_reply("example.org", Reply::delegating("matrix.example.org"));
    let dns = FakeDns::default()
        .with_srv(
            "_matrix._tcp.matrix.example.org",
            vec![srv(0, 0, 8008, "old.example.net")],
        )
        .with_ips("old.example.net", &[OTHER_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest(
            "old.example.net",
            8008,
            "matrix.example.org",
            "matrix.example.org"
        )),
        "the legacy record is used"
    );
    assert_eq!(
        rig.dns.queries(),
        [
            "srv _matrix-fed._tcp.matrix.example.org",
            "srv _matrix._tcp.matrix.example.org",
            "ips old.example.net"
        ],
        "the new name is asked first"
    );
}

#[tokio::test]
async fn step_3_5_delegation_without_srv_uses_addresses_on_8448() {
    let fetcher =
        FakeFetcher::default().with_reply("example.org", Reply::delegating("matrix.example.org"));
    let dns = FakeDns::default().with_ips("matrix.example.org", &[PUBLIC_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest(
            "matrix.example.org",
            8448,
            "matrix.example.org",
            "matrix.example.org"
        )),
        "port 8448, Host without a port"
    );
}

#[tokio::test]
async fn step_4_matrix_fed_srv_after_a_failed_well_known() {
    let fetcher = FakeFetcher::default().with_reply("example.org", Reply::status(404, ""));
    let dns = FakeDns::default()
        .with_srv(
            "_matrix-fed._tcp.example.org",
            vec![srv(10, 0, 443, "synapse.example.net")],
        )
        .with_ips("synapse.example.net", &[PUBLIC_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest(
            "synapse.example.net",
            443,
            "example.org",
            "example.org"
        )),
        "SRV target and port, the original name in Host and certificate"
    );
}

#[tokio::test]
async fn step_5_deprecated_srv_after_a_failed_well_known() {
    let fetcher = FakeFetcher::default().with_reply("example.org", Reply::status(404, ""));
    let dns = FakeDns::default()
        .with_srv(
            "_matrix._tcp.example.org",
            vec![srv(10, 0, 8009, "old.example.net")],
        )
        .with_ips("old.example.net", &[PUBLIC_IP]);
    let rig = rig(dns, fetcher);

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest("old.example.net", 8009, "example.org", "example.org")),
        "the legacy record"
    );
}

#[tokio::test]
async fn step_6_addresses_on_8448_when_nothing_else_answers() {
    let dns = FakeDns::default().with_ips("example.org", &[PUBLIC_IP]);
    let rig = rig(dns, FakeFetcher::default());

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest("example.org", 8448, "example.org", "example.org")),
        "port 8448, Host without a port"
    );
    assert_eq!(
        rig.dns.queries(),
        [
            "srv _matrix-fed._tcp.example.org",
            "srv _matrix._tcp.example.org",
            "ips example.org"
        ],
        "SRV is tried before addresses"
    );
}

#[tokio::test]
async fn an_unusable_well_known_skips_to_step_4_and_beyond() {
    let unusable = [
        Reply::status(404, "not found"),
        Reply::status(500, r#"{"m.server":"matrix.example.org"}"#),
        Reply::status(200, "{oops"),
        Reply::status(200, "{}"),
        Reply::status(200, r#"{"m.server":"not a name"}"#),
        Reply::Fail(HttpError::Timeout),
    ];
    for (index, reply) in unusable.into_iter().enumerate() {
        let fetcher = FakeFetcher::default().with_reply("example.org", reply);
        let dns = FakeDns::default().with_ips("example.org", &[PUBLIC_IP]);
        let rig = rig(dns, fetcher);
        assert_eq!(
            rig.resolver.resolve("example.org").await,
            Ok(dest("example.org", 8448, "example.org", "example.org")),
            "unusable reply #{index} is skipped"
        );
    }
}

#[tokio::test]
async fn srv_records_are_tried_by_priority_then_weight_and_unresolvable_ones_skipped() {
    let dns = FakeDns::default()
        .with_srv(
            "_matrix-fed._tcp.example.org",
            vec![
                srv(20, 100, 1, "late.example.net"),
                srv(10, 1, 2, "light.example.net"),
                srv(10, 9, 3, "ghost.example.net"),
                srv(5, 0, 4, "."),
            ],
        )
        .with_ips("late.example.net", &[PUBLIC_IP])
        .with_ips("light.example.net", &[OTHER_IP]);
    let rig = rig(dns, FakeFetcher::default());

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Ok(dest("light.example.net", 2, "example.org", "example.org")),
        "the root target and the address-less heavy one are skipped"
    );
}

#[tokio::test]
async fn srv_records_without_any_addressable_target_are_an_error() {
    let dns = FakeDns::default().with_srv(
        "_matrix-fed._tcp.example.org",
        vec![srv(10, 0, 443, "ghost.example.net")],
    );
    let rig = rig(dns, FakeFetcher::default());

    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Err(ResolveError::NoAddress("example.org".to_owned())),
        "no target resolves"
    );
}

#[tokio::test]
async fn step_6_without_addresses_is_an_error() {
    let rig = rig(FakeDns::default(), FakeFetcher::default());
    assert_eq!(
        rig.resolver.resolve("example.org").await,
        Err(ResolveError::NoAddress("example.org".to_owned())),
        "nothing answers at all"
    );
}
