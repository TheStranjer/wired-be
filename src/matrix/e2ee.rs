//! Matrix end-to-end encryption key storage.
//!
//! Holds device keys, one-time and fallback keys and the upload that fills
//! them; later cross-signing keys, key backups, to-device messages and
//! device-list change tracking join them. The server stores and relays these
//! and never decrypts.
//!
//! * [`keys`]: the queries over `matrix_device_keys`, `matrix_one_time_keys`
//!   and `matrix_fallback_keys`, including the counts `/sync` reports.
//! * [`upload`]: `POST /keys/upload`'s body, validation and transaction.
//! * [`device_list`]: the hook that records a device-list change.

pub mod device_list;
pub mod keys;
pub mod upload;
