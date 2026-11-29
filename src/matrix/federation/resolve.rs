//! Resolving a Matrix server name to where federation connects.
//!
//! [`Resolver::resolve`] follows the spec's "Resolving server names", in
//! order: an IP literal; a hostname with an explicit port; the
//! `/.well-known/matrix/server` delegation (and the same sub-steps on the
//! delegated name); the `_matrix-fed._tcp` and deprecated `_matrix._tcp` SRV
//! records; and finally A/AAAA records on port 8448.
//!
//! The answer is a [`Destination`]: the host and port to connect to, the
//! `Host` header to send and the name the TLS certificate must be valid for.
//! Outbound HTTP goes through [`HttpClient`],
//! so its SSRF guard applies, and every address a name resolves to is vetted
//! against it too. DNS sits behind [`Dns`] and the well-known fetch behind
//! [`WellKnownFetcher`], so tests inject answers; the cache of well-known
//! outcomes takes an injected clock.

mod cache;
mod dns;
mod name;
mod well_known;

#[cfg(test)]
mod tests;

use std::{cmp::Reverse, error::Error, fmt, net::IpAddr, sync::Arc};

use url::Url;

use self::well_known::lookup;
use crate::{
    http_client::HttpClient,
    rate_limit::{Clock, SystemClock},
};

pub use self::{
    cache::{WellKnownCache, WellKnownEntry},
    dns::{Dns, HickoryDns, SrvRecord},
    name::{Host, ServerName},
    well_known::{HttpFetcher, WellKnownFetcher},
};

/// The port federation uses when nothing says otherwise.
const DEFAULT_PORT: u16 = 8448;
/// The SRV service name the spec defines.
const SRV_FEDERATION: &str = "_matrix-fed._tcp";
/// The deprecated SRV service name.
const SRV_LEGACY: &str = "_matrix._tcp";
/// How many well-known outcomes the cache holds.
const CACHE_CAPACITY: usize = 10_000;

/// Where to connect to reach a server, and how to present ourselves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    /// The host to connect to: an IP literal (unbracketed) or a DNS name.
    pub host: String,
    /// The port to connect to.
    pub port: u16,
    /// The `Host` header to send.
    pub host_header: String,
    /// The name the server's TLS certificate must be valid for (and the
    /// SNI to send).
    pub tls_server_name: String,
}

/// Why a server name could not be resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolveError {
    /// The text is not a valid server name.
    InvalidServerName(String),
    /// A local policy refused the target: the SSRF guard's reason.
    Blocked(String),
    /// The name has no A/AAAA records.
    NoAddress(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerName(name) => write!(f, "{name} is not a valid server name"),
            Self::Blocked(reason) => write!(f, "server is not a permitted target: {reason}"),
            Self::NoAddress(host) => write!(f, "{host} has no A or AAAA records"),
        }
    }
}

impl Error for ResolveError {}

/// Resolves server names for outbound federation.
#[derive(Clone, Debug)]
pub struct Resolver {
    /// Vets every address, through its SSRF guard.
    http: HttpClient,
    /// DNS answers.
    dns: Arc<dyn Dns>,
    /// Fetches well-known files.
    fetcher: Arc<dyn WellKnownFetcher>,
    /// Well-known outcomes.
    cache: Arc<WellKnownCache>,
}

impl Resolver {
    /// A resolver fetching well-known files over `http` and asking `dns`.
    #[must_use]
    pub fn new(http: HttpClient, dns: Arc<dyn Dns>) -> Self {
        let fetcher = Arc::new(HttpFetcher::new(http.clone()));
        Self::with_parts(http, dns, fetcher, Arc::new(SystemClock), CACHE_CAPACITY)
    }

    /// A resolver from its parts: `fetcher` replaces the HTTPS fetch,
    /// `clock` ages the cache, which holds at most `capacity` entries.
    #[must_use]
    pub fn with_parts(
        http: HttpClient,
        dns: Arc<dyn Dns>,
        fetcher: Arc<dyn WellKnownFetcher>,
        clock: Arc<dyn Clock>,
        capacity: usize,
    ) -> Self {
        Self {
            http,
            dns,
            fetcher,
            cache: Arc::new(WellKnownCache::new(clock, capacity)),
        }
    }

    /// Resolves the server name `name` (`host[:port]`).
    ///
    /// # Errors
    ///
    /// [`ResolveError::InvalidServerName`] for malformed `name`,
    /// [`ResolveError::Blocked`] when the SSRF guard refuses the target or
    /// an address it resolves to, [`ResolveError::NoAddress`] when the
    /// chosen host has no address.
    pub async fn resolve(&self, name: &str) -> Result<Destination, ResolveError> {
        let parsed = ServerName::parse(name)
            .ok_or_else(|| ResolveError::InvalidServerName(name.to_owned()))?;
        let (Host::Name(hostname), None) = (parsed.host(), parsed.port()) else {
            return self.destination(&parsed).await;
        };
        match lookup(self.fetcher.as_ref(), &self.cache, hostname).await? {
            WellKnownEntry::Delegated(delegated) => self.destination(&delegated).await,
            WellKnownEntry::Absent => self.srv_or_default(hostname).await,
        }
    }

    /// Steps 1 and 2, which are also sub-steps 3.1 to 3.5 for a delegated
    /// name: no well-known lookup is made.
    async fn destination(&self, name: &ServerName) -> Result<Destination, ResolveError> {
        match (name.host(), name.port()) {
            (Host::Ip(ip), port) => {
                self.vet(&[*ip]).await?;
                Ok(Destination {
                    host: ip.to_string(),
                    port: port.unwrap_or(DEFAULT_PORT),
                    host_header: name.authority(port),
                    tls_server_name: ip.to_string(),
                })
            }
            (Host::Name(host), Some(port)) => {
                self.address_destination(host, port, name.authority(Some(port)))
                    .await
            }
            (Host::Name(host), None) => self.srv_or_default(host).await,
        }
    }

    /// The `_matrix-fed._tcp` SRV records of `host`, else the deprecated
    /// `_matrix._tcp` ones, else its A/AAAA records on port 8448.
    async fn srv_or_default(&self, host: &str) -> Result<Destination, ResolveError> {
        for service in [SRV_FEDERATION, SRV_LEGACY] {
            let records = self.dns.srv(&format!("{service}.{host}")).await;
            if !records.is_empty() {
                return self.srv_destination(host, records).await;
            }
        }
        self.address_destination(host, DEFAULT_PORT, host.to_owned())
            .await
    }

    /// Connects to the best SRV target of `host` that has an address. The
    /// `Host` header and certificate name stay `host`, not the target.
    async fn srv_destination(
        &self,
        host: &str,
        mut records: Vec<SrvRecord>,
    ) -> Result<Destination, ResolveError> {
        records.sort_by_key(|record| (record.priority, Reverse(record.weight)));
        for record in records {
            let target = record.target.trim_end_matches('.');
            if target.is_empty() {
                continue;
            }
            let ips = self.dns.ips(target).await;
            if ips.is_empty() {
                continue;
            }
            self.vet(&ips).await?;
            return Ok(Destination {
                host: target.to_owned(),
                port: record.port,
                host_header: host.to_owned(),
                tls_server_name: host.to_owned(),
            });
        }
        Err(ResolveError::NoAddress(host.to_owned()))
    }

    /// Connects to `host` itself, on `port`, once its addresses check out.
    async fn address_destination(
        &self,
        host: &str,
        port: u16,
        host_header: String,
    ) -> Result<Destination, ResolveError> {
        let ips = self.dns.ips(host).await;
        if ips.is_empty() {
            return Err(ResolveError::NoAddress(host.to_owned()));
        }
        self.vet(&ips).await?;
        Ok(Destination {
            host: host.to_owned(),
            port,
            host_header,
            tls_server_name: host.to_owned(),
        })
    }

    /// Refuses the connection if the SSRF guard blocks any of `ips`.
    async fn vet(&self, ips: &[IpAddr]) -> Result<(), ResolveError> {
        for ip in ips {
            let mut url = Url::parse("https://placeholder.invalid/")
                .map_err(|err| ResolveError::Blocked(err.to_string()))?;
            url.set_ip_host(*ip)
                .map_err(|()| ResolveError::Blocked(format!("{ip} is not a valid host")))?;
            self.http
                .check_target(url.as_str())
                .await
                .map_err(|err| ResolveError::Blocked(err.to_string()))?;
        }
        Ok(())
    }
}
