//! Matrix `/sync` assembly.
//!
//! [`request`] reads the query, [`long_poll`] runs one request (the
//! computation, and the wait for news when there is none) and [`response`]
//! calls one `build_*` function per section of the answer: [`joined_rooms`]
//! is built, and so are the encryption sections [`to_device_events`],
//! [`device_lists`] and [`key_counts`]; [`invited_rooms`], [`left_rooms`],
//! [`knocked_rooms`], [`presence_events`] and [`global_account_data`] are
//! empty until their own tickets fill them. Every
//! section reads the same [`context::SyncContext`]. The stream tokens that
//! mark a client's position are in [`token`]; the [`notifier`] wakes the
//! long-polling requests that wait for news.

pub mod account_data;
pub mod context;
pub mod device_lists;
pub mod global_account_data;
pub mod invited_rooms;
pub mod joined_rooms;
pub mod key_counts;
pub mod knocked_rooms;
pub mod left_rooms;
pub mod long_poll;
pub mod notifier;
pub mod presence_events;
pub mod request;
pub mod response;
#[cfg(test)]
mod tests;
pub mod to_device_events;
pub mod token;
