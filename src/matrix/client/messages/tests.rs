//! Tests of the history endpoints, through the real router and database.

mod aggregations;
mod backfill;
mod context;
mod context_tokens;
mod event;
mod history_shape;
mod ignored;
mod paging;
mod paging_support;
pub(in crate::matrix::client) mod support;
mod timestamp;
mod timestamp_remote;
mod unsigned;
