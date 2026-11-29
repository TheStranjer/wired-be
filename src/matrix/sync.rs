//! Matrix `/sync` assembly.
//!
//! Will hold the filter application and the assembly of the room, account
//! data, to-device and device-list sections of a sync response. The stream
//! tokens that mark a client's position are in [`token`].

pub mod token;
