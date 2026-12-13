//! The Connected feed's ranking, crawling and refresh code.
//!
//! Its jobs run on [`QUEUE_CONNECTED`](crate::jobs::QUEUE_CONNECTED), stand
//! aside while the process is busy ([`load`]) and fetch from peers under
//! permits of their own ([`fetch`]). The posts a viewer's feed may hold come
//! from [`candidates`], with their likeness to the viewer's interests from
//! [`similarity`]; their order is decided by the pure ranking in
//! [`score`], and [`timeline`] stores it for paging, with each placed post's
//! [`features`], from which [`learning`] trains ranking models on the examples
//! [`dataset`] builds. The peer graph is walked by
//! [`connected_crawl`](crate::jobs::connected_crawl), and its trending posts are
//! pulled by [`connected_pull`](crate::jobs::connected_pull). What an admin's
//! change of the mode queues is in [`mode_change`].

pub mod candidates;
pub mod dataset;
pub mod features;
pub mod fetch;
pub mod learning;
pub mod load;
pub mod mode_change;
pub mod peer_fetch;
pub mod peer_hosts;
pub mod peer_priority;
pub mod score;
pub mod similarity;
pub mod timeline;
