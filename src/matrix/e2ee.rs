//! Matrix end-to-end encryption key storage.
//!
//! Holds device keys, one-time and fallback keys, the upload that fills them,
//! the query and claim that hand them out, the device-list change stream and
//! the to-device inbox and the cross-signing keys; later key backups join them.
//! The server stores and relays these and never decrypts.
//!
//! * [`keys`]: the queries over `matrix_device_keys`, `matrix_one_time_keys`
//!   and `matrix_fallback_keys`, including the counts `/sync` reports.
//! * [`upload`]: `POST /keys/upload`'s body, validation and transaction.
//! * [`query`]: `POST /keys/query`, the device keys of other users.
//! * [`claim`]: `POST /keys/claim`, one one-time key per device.
//! * [`remote`]: the hooks for users of other servers.
//! * [`remote_devices`]: those hooks over federation, with a cache of the
//!   device lists of remote users that share a room with a local user.
//! * [`device_list`]: the stream of device-list changes, whom it wakes, and
//!   what changed for a user between two sync tokens. Its `federation`
//!   module sends a local user's device and signing-key changes to other
//!   servers as EDUs.
//! * [`devices`]: deleting a device with its token, keys, inbox and pushers.
//! * [`to_device`]: the per-device to-device message inbox.
//! * [`user_devices`]: a local user's devices and signing keys, for
//!   `GET /user/devices/{userId}` over federation.
//! * [`cross_signing`]: the master, self-signing and user-signing keys, and
//!   the signatures over keys.

pub mod claim;
pub mod cross_signing;
pub mod device_list;
pub mod devices;
pub mod keys;
pub mod query;
pub mod remote;
pub mod remote_devices;
pub mod to_device;
pub mod upload;
pub mod user_devices;
