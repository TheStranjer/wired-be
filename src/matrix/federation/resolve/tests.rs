//! Tests of server-name resolution: one module per concern, sharing the
//! fakes in `support`. No real network: DNS and the well-known fetch are
//! injected, and the HTTP tests talk only to loopback.

mod caching;
mod http;
mod steps;
mod support;
