//! Device-list change tracking.
//!
//! The streams that tell other users a device list changed are another
//! ticket's work; until they land [`mark_device_list_changed`] is the hook
//! the key upload calls.

use uuid::Uuid;

/// Records that `user_id`'s device list, or one of its devices' keys, changed.
///
/// A no-op until device-list streams are implemented.
pub const fn mark_device_list_changed(_user_id: Uuid) {}
