//! The DNS lookups server-name resolution needs, behind a small trait.
//!
//! [`Dns`] answers two questions: the SRV records of a name, and the A/AAAA
//! addresses of a host. Tests inject answers through it; production uses
//! [`HickoryDns`], a `hickory-resolver` client on the system resolver
//! configuration (`/etc/resolv.conf`, `/etc/hosts`), with Google Public DNS
//! as the fallback when that configuration cannot be read.

use std::{fmt, net::IpAddr};

use futures::future::BoxFuture;
use hickory_resolver::{
    TokioResolver,
    config::{GOOGLE, ResolverConfig},
    proto::rr::RData,
};
use tracing::{debug, warn};

/// One SRV record: where a service lives, and how much it is preferred.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SrvRecord {
    /// Lower is tried first.
    pub priority: u16,
    /// Among equal priorities, higher is preferred.
    pub weight: u16,
    /// The port the service listens on.
    pub port: u16,
    /// The host serving it, with or without a trailing dot.
    pub target: String,
}

/// The DNS lookups federation discovery makes.
///
/// A failed lookup and an empty answer are the same thing to discovery (it
/// moves on to the next step), so neither method returns an error.
pub trait Dns: fmt::Debug + Send + Sync {
    /// The SRV records of `name`, e.g. `_matrix-fed._tcp.example.org`.
    fn srv<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Vec<SrvRecord>>;

    /// The A and AAAA addresses of `host`, following CNAMEs.
    fn ips<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>>;
}

/// The production [`Dns`]: a `hickory-resolver` client on the system resolver.
///
/// It reads `/etc/resolv.conf` and honours the hosts file; if the system
/// configuration cannot be read it uses Google Public DNS instead.
pub struct HickoryDns {
    /// The shared resolver.
    resolver: TokioResolver,
}

impl fmt::Debug for HickoryDns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HickoryDns").finish_non_exhaustive()
    }
}

/// Turns what `ResolverBuilder::build` yields, a resolver or a `Result` of
/// one depending on the release, into an `Option`.
trait IntoResolver<R> {
    /// The resolver, or `None` if the build failed.
    fn into_resolver(self) -> Option<R>;
}

impl<R> IntoResolver<R> for R {
    fn into_resolver(self) -> Option<R> {
        Some(self)
    }
}

impl<R, E> IntoResolver<R> for Result<R, E> {
    fn into_resolver(self) -> Option<R> {
        self.ok()
    }
}

impl HickoryDns {
    /// Builds the client on the system resolver configuration, or `None` if
    /// `hickory-resolver` rejects its configuration.
    ///
    /// Google Public DNS is the fallback when the system configuration cannot
    /// be read.
    #[must_use]
    pub fn new() -> Option<Self> {
        let resolver: TokioResolver = match TokioResolver::builder_tokio() {
            Ok(builder) => builder.build().into_resolver()?,
            Err(err) => {
                warn!(%err, "system DNS configuration unreadable, using Google Public DNS");
                let config = ResolverConfig::udp_and_tcp(&GOOGLE);
                TokioResolver::builder_with_config(config, <_>::default())
                    .build()
                    .into_resolver()?
            }
        };
        Some(Self { resolver })
    }
}

/// The SRV record in `data`, or `None` for any other record type.
fn srv_record(data: &RData) -> Option<SrvRecord> {
    if let RData::SRV(srv) = data {
        Some(SrvRecord {
            priority: srv.priority,
            weight: srv.weight,
            port: srv.port,
            target: srv.target.to_string(),
        })
    } else {
        None
    }
}

impl Dns for HickoryDns {
    /// Queries `name` as an absolute name; any failure is no records.
    fn srv<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Vec<SrvRecord>> {
        Box::pin(async move {
            match self.resolver.srv_lookup(format!("{name}.")).await {
                Ok(lookup) => lookup
                    .answers()
                    .iter()
                    .filter_map(|record| srv_record(&record.data))
                    .collect(),
                Err(err) => {
                    debug!(%name, %err, "SRV lookup found nothing");
                    Vec::new()
                }
            }
        })
    }

    /// Queries `host` as an absolute name; any failure is no addresses.
    fn ips<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async move {
            match self.resolver.lookup_ip(format!("{host}.")).await {
                Ok(lookup) => lookup.iter().collect(),
                Err(err) => {
                    debug!(%host, %err, "address lookup found nothing");
                    Vec::new()
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_builds_a_client() {
        assert!(HickoryDns::new().is_some());
    }
}
