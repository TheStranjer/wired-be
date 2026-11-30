//! Tests of the key ring: one module per concern, sharing the fakes in `support`.
//! No real network: the transport is injected and the keys live in the test database.

mod fetching;
mod notary;
mod sharing;
mod support;
