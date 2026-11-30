//! Matrix `/sync` assembly.
//!
//! Will hold the filter application and the assembly of the room, account
//! data, to-device and device-list sections of a sync response. The stream
//! tokens that mark a client's position are in [`token`]; the [`notifier`]
//! wakes the long-polling requests that wait for news.

pub mod account_data;
pub mod notifier;
pub mod token;
