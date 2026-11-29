//! Matrix end-to-end encryption key storage.
//!
//! Will hold device keys, one-time and fallback keys, cross-signing keys, key
//! backups and device-list change tracking; [`to_device`] already holds the
//! to-device inbox. The server stores and relays these and never decrypts.

pub mod to_device;
