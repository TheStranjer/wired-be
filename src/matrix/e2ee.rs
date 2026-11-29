//! Matrix end-to-end encryption key storage.
//!
//! Will hold device keys, one-time and fallback keys, cross-signing keys, key
//! backups, to-device messages and device-list change tracking. The server
//! stores and relays these and never decrypts.
