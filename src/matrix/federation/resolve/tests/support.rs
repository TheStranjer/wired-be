//! The fakes the resolution tests share: DNS, the well-known fetch and a
//! manual clock, wired into a [`Resolver`].

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use futures::future::BoxFuture;
use reqwest::header::{CACHE_CONTROL, HeaderMap, HeaderValue};
use url::Url;

use crate::{
    http_client::{HttpClient, HttpError, HttpResponse},
    matrix::federation::resolve::{Destination, Dns, Resolver, SrvRecord, WellKnownFetcher},
    rate_limit::ManualClock,
};

/// `User-Agent` of the test clients.
pub(super) const UA: &str = "Wired (https://wired.test)";
/// A public address no guard blocks.
pub(super) const PUBLIC_IP: &str = "93.184.216.34";
/// Another public address.
pub(super) const OTHER_IP: &str = "1.1.1.1";

/// A DNS that answers from tables and records every question.
#[derive(Debug, Default)]
pub(super) struct FakeDns {
    /// SRV answers by query name.
    srv: HashMap<String, Vec<SrvRecord>>,
    /// Address answers by host.
    ips: HashMap<String, Vec<IpAddr>>,
    /// Every question asked, as `srv <name>` or `ips <host>`.
    queries: Mutex<Vec<String>>,
}

impl FakeDns {
    /// Adds the addresses `host` resolves to.
    pub(super) fn with_ips(mut self, host: &str, ips: &[&str]) -> Self {
        let parsed: Vec<IpAddr> = ips.iter().map(|ip| ip.parse().unwrap()).collect();
        drop(self.ips.insert(host.to_owned(), parsed));
        self
    }

    /// Adds the SRV records of `name`.
    pub(super) fn with_srv(mut self, name: &str, records: Vec<SrvRecord>) -> Self {
        drop(self.srv.insert(name.to_owned(), records));
        self
    }

    /// Every question asked so far.
    pub(super) fn queries(&self) -> Vec<String> {
        self.queries.lock().unwrap().clone()
    }

    /// Notes a question.
    fn note(&self, query: String) {
        self.queries.lock().unwrap().push(query);
    }
}

impl Dns for FakeDns {
    fn srv<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Vec<SrvRecord>> {
        Box::pin(async move {
            self.note(format!("srv {name}"));
            self.srv.get(name).cloned().unwrap_or_default()
        })
    }

    fn ips<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async move {
            self.note(format!("ips {host}"));
            self.ips.get(host).cloned().unwrap_or_default()
        })
    }
}

/// A canned well-known answer.
#[derive(Clone, Debug)]
pub(super) enum Reply {
    /// An HTTP response.
    Response {
        /// Status code.
        status: u16,
        /// `Cache-Control` value, if any.
        cache_control: Option<&'static str>,
        /// Body text.
        body: String,
    },
    /// A transport failure.
    Fail(HttpError),
}

impl Reply {
    /// A 200 delegating to `target`, with no cache headers.
    pub(super) fn delegating(target: &str) -> Self {
        Self::delegating_with(target, None)
    }

    /// A 200 delegating to `target`, with `cache_control`.
    pub(super) fn delegating_with(target: &str, cache_control: Option<&'static str>) -> Self {
        Self::Response {
            status: 200,
            cache_control,
            body: format!(r#"{{"m.server":"{target}"}}"#),
        }
    }

    /// A response with `status` and `body`.
    pub(super) fn status(status: u16, body: &str) -> Self {
        Self::Response {
            status,
            cache_control: None,
            body: body.to_owned(),
        }
    }
}

/// A well-known fetcher that answers from a table and records every host.
#[derive(Debug, Default)]
pub(super) struct FakeFetcher {
    /// Answers by host; a host with none fails to connect.
    replies: HashMap<String, Reply>,
    /// Every host fetched, in order.
    fetched: Mutex<Vec<String>>,
}

impl FakeFetcher {
    /// Answers `host` with `reply`.
    pub(super) fn with_reply(mut self, host: &str, reply: Reply) -> Self {
        drop(self.replies.insert(host.to_owned(), reply));
        self
    }

    /// Every host fetched so far.
    pub(super) fn fetched(&self) -> Vec<String> {
        self.fetched.lock().unwrap().clone()
    }
}

impl WellKnownFetcher for FakeFetcher {
    fn fetch<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            self.fetched.lock().unwrap().push(host.to_owned());
            match self.replies.get(host) {
                Some(Reply::Response {
                    status,
                    cache_control,
                    body,
                }) => Ok(HttpResponse {
                    status: *status,
                    headers: cache_control
                        .map(|value| (CACHE_CONTROL, HeaderValue::from_static(value)))
                        .into_iter()
                        .collect::<HeaderMap>(),
                    url: Url::parse("https://well-known.test/").unwrap(),
                    body: Bytes::from(body.clone()),
                }),
                Some(Reply::Fail(err)) => Err(err.clone()),
                None => Err(HttpError::Connect("no route to host".to_owned())),
            }
        })
    }
}

/// A resolver over the fakes, and handles to inspect them.
pub(super) struct Rig {
    /// The resolver under test.
    pub(super) resolver: Resolver,
    /// Its DNS.
    pub(super) dns: Arc<FakeDns>,
    /// Its well-known fetcher.
    pub(super) fetcher: Arc<FakeFetcher>,
    /// Its clock.
    pub(super) clock: Arc<ManualClock>,
}

/// A rig with the SSRF guard on and room for `capacity` cache entries.
pub(super) fn rig_with_capacity(dns: FakeDns, fetcher: FakeFetcher, capacity: usize) -> Rig {
    let dns = Arc::new(dns);
    let fetcher = Arc::new(fetcher);
    let clock = Arc::new(ManualClock::new());
    let resolver = Resolver::with_parts(
        HttpClient::new(UA),
        Arc::<FakeDns>::clone(&dns),
        Arc::<FakeFetcher>::clone(&fetcher),
        Arc::<ManualClock>::clone(&clock),
        capacity,
    );
    Rig {
        resolver,
        dns,
        fetcher,
        clock,
    }
}

/// A rig with the SSRF guard on.
pub(super) fn rig(dns: FakeDns, fetcher: FakeFetcher) -> Rig {
    rig_with_capacity(dns, fetcher, 100)
}

/// An SRV record.
pub(super) fn srv(priority: u16, weight: u16, port: u16, target: &str) -> SrvRecord {
    SrvRecord {
        priority,
        weight,
        port,
        target: target.to_owned(),
    }
}

/// The [`Destination`] with these four fields.
pub(super) fn dest(host: &str, port: u16, host_header: &str, tls_server_name: &str) -> Destination {
    Destination {
        host: host.to_owned(),
        port,
        host_header: host_header.to_owned(),
        tls_server_name: tls_server_name.to_owned(),
    }
}
