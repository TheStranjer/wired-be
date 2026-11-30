//! Reading what other servers answer, without trusting it.
//!
//! A server may only speak for its own users, and what it says of a user's
//! device must name that user and device. Anything that does not is dropped,
//! never stored or relayed.

use std::collections::BTreeMap;

use ruma::{OwnedDeviceId, OwnedUserId};
use serde_json::Value;

use crate::{
    matrix::{
        e2ee::remote::{ClaimRequest, KeysByDevice},
        error::MatrixError,
    },
    models::matrix_remote_device::CachedDevice,
};

/// What a server told us about one user's keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserKeys {
    /// The user's devices.
    pub devices: Vec<CachedDevice>,
    /// The user's master key.
    pub master: Option<Value>,
    /// The user's self-signing key.
    pub self_signing: Option<Value>,
}

/// `keys` as a device of `user`, or `None` when it is not one.
///
/// The keys must be an object naming `user` and `device_id`. `unsigned` is
/// removed: the display name it carries is kept separately, from `name` or
/// failing that from `unsigned.device_display_name`.
#[must_use]
pub fn cached_device(
    user: &str,
    device_id: &str,
    keys: &Value,
    name: Option<&str>,
) -> Option<CachedDevice> {
    let mut keys = keys.as_object()?.clone();
    if keys.get("user_id").and_then(Value::as_str) != Some(user)
        || keys.get("device_id").and_then(Value::as_str) != Some(device_id)
    {
        return None;
    }
    let unsigned_name = keys
        .remove("unsigned")
        .and_then(|unsigned| {
            unsigned
                .get("device_display_name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|unsigned_name| !unsigned_name.is_empty());
    let display_name = name.map(str::to_owned).or(unsigned_name);
    Some(CachedDevice {
        device_id: device_id.to_owned(),
        keys: Value::Object(keys),
        display_name,
    })
}

/// `key` as the `usage` cross-signing key of `user`, or `None` when it is not one.
fn cross_signing_key(user: &str, usage: &str, key: Option<&Value>) -> Option<Value> {
    let key = key?;
    let names_user = key.get("user_id").and_then(Value::as_str) == Some(user);
    let has_usage = key
        .get("usage")
        .and_then(Value::as_array)
        .is_some_and(|usages| usages.iter().any(|found| found.as_str() == Some(usage)));
    let has_key = key
        .get("keys")
        .and_then(Value::as_object)
        .is_some_and(|keys| !keys.is_empty());
    (names_user && has_usage && has_key).then(|| key.clone())
}

/// The object at `map[user]` of the field `field` of `body`.
fn entry<'v>(body: &'v Value, field: &str, user: &str) -> Option<&'v Value> {
    body.get(field)?.get(user)
}

/// What a `/user/keys/query` answer `body` says of `user`.
#[must_use]
pub fn from_query(user: &OwnedUserId, body: &Value) -> UserKeys {
    let name = user.as_str();
    let devices = entry(body, "device_keys", name)
        .and_then(Value::as_object)
        .map_or_default(|devices| {
            devices
                .iter()
                .filter_map(|(device_id, keys)| cached_device(name, device_id, keys, None))
                .collect()
        });
    UserKeys {
        devices,
        master: cross_signing_key(name, "master", entry(body, "master_keys", name)),
        self_signing: cross_signing_key(
            name,
            "self_signing",
            entry(body, "self_signing_keys", name),
        ),
    }
}

/// A device list that is not what the server was asked for, as an error.
fn bad_answer(why: &str) -> MatrixError {
    MatrixError::unknown(&format!(
        "Invalid device list from the remote server: {why}"
    ))
}

/// The stream id and keys a `/user/devices/{user}` answer `body` gives for `user`.
///
/// # Errors
///
/// An answer for another user, or without a `stream_id` or a `devices` list,
/// is a 500 `M_UNKNOWN`.
pub fn from_devices(user: &OwnedUserId, body: &Value) -> Result<(i64, UserKeys), MatrixError> {
    let name = user.as_str();
    if body.get("user_id").and_then(Value::as_str) != Some(name) {
        return Err(bad_answer("it is about another user"));
    }
    let stream_id = body
        .get("stream_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| bad_answer("it has no stream_id"))?;
    let listed = body
        .get("devices")
        .and_then(Value::as_array)
        .ok_or_else(|| bad_answer("it has no devices list"))?;
    let devices = listed
        .iter()
        .filter_map(|device| {
            let device_id = device.get("device_id")?.as_str()?;
            let keys = device.get("keys")?;
            let name_of = device.get("device_display_name").and_then(Value::as_str);
            cached_device(name, device_id, keys, name_of)
        })
        .collect();
    let keys = UserKeys {
        devices,
        master: cross_signing_key(name, "master", body.get("master_key")),
        self_signing: cross_signing_key(name, "self_signing", body.get("self_signing_key")),
    };
    Ok((stream_id, keys))
}

/// The keys a `/user/keys/claim` answer `body` hands out of those in `request`.
///
/// A key for a user or device that was not asked for is dropped.
#[must_use]
pub fn claimed_keys(request: &ClaimRequest, body: &Value) -> KeysByDevice {
    let mut claimed = KeysByDevice::new();
    for (user, devices) in request {
        let Some(by_device) =
            entry(body, "one_time_keys", user.as_str()).and_then(Value::as_object)
        else {
            continue;
        };
        let found: BTreeMap<OwnedDeviceId, Value> = devices
            .keys()
            .filter_map(|device| {
                let key = by_device.get(device.as_str())?;
                key.is_object().then(|| (device.clone(), key.clone()))
            })
            .collect();
        if !found.is_empty() {
            let _previous = claimed.insert(user.clone(), found);
        }
    }
    claimed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The user `@bob:remote.example`.
    fn bob() -> OwnedUserId {
        OwnedUserId::try_from("@bob:remote.example").expect("a user ID")
    }

    /// Device keys of `user` and `device`.
    fn keys(user: &str, device: &str) -> Value {
        json!({"user_id": user, "device_id": device, "keys": {}})
    }

    #[test]
    fn a_device_must_name_its_user_and_id() {
        let good = cached_device("@bob:x", "D1", &keys("@bob:x", "D1"), None);
        assert!(good.is_some(), "matching keys are kept");
        let other_user = cached_device("@bob:x", "D1", &keys("@eve:x", "D1"), None);
        assert!(other_user.is_none(), "another user's keys are refused");
        let other_device = cached_device("@bob:x", "D1", &keys("@bob:x", "D2"), None);
        assert!(other_device.is_none(), "another device's keys are refused");
        let not_an_object = cached_device("@bob:x", "D1", &json!("keys"), None);
        assert!(not_an_object.is_none(), "keys are an object");
    }

    #[test]
    fn the_display_name_comes_out_of_unsigned() {
        let mut with_unsigned = keys("@bob:x", "D1");
        with_unsigned["unsigned"] = json!({"device_display_name": "Phone"});

        let device = cached_device("@bob:x", "D1", &with_unsigned, None).expect("a device");
        assert_eq!(device.display_name.as_deref(), Some("Phone"), "its name");
        assert!(device.keys.get("unsigned").is_none(), "not stored");

        let named =
            cached_device("@bob:x", "D1", &with_unsigned, Some("Laptop")).expect("a device");
        assert_eq!(
            named.display_name.as_deref(),
            Some("Laptop"),
            "a given name wins"
        );
    }

    #[test]
    fn a_cross_signing_key_needs_its_user_and_usage() {
        let key = json!({"user_id": "@bob:x", "usage": ["master"], "keys": {"ed25519:A": "A"}});
        assert!(
            cross_signing_key("@bob:x", "master", Some(&key)).is_some(),
            "a master key"
        );
        assert!(
            cross_signing_key("@bob:x", "self_signing", Some(&key)).is_none(),
            "not a self-signing key"
        );
        assert!(
            cross_signing_key("@eve:x", "master", Some(&key)).is_none(),
            "another user's key"
        );
        assert!(
            cross_signing_key("@bob:x", "master", None).is_none(),
            "no key"
        );
    }

    #[test]
    fn a_device_list_for_another_user_is_refused() {
        let body = json!({"user_id": "@eve:remote.example", "stream_id": 1, "devices": []});
        assert!(from_devices(&bob(), &body).is_err(), "the wrong user");
        let no_stream = json!({"user_id": "@bob:remote.example", "devices": []});
        assert!(from_devices(&bob(), &no_stream).is_err(), "no stream_id");
        let no_devices = json!({"user_id": "@bob:remote.example", "stream_id": 1});
        assert!(from_devices(&bob(), &no_devices).is_err(), "no devices");
        let empty = json!({"user_id": "@bob:remote.example", "stream_id": 4, "devices": []});
        let (stream_id, found) = from_devices(&bob(), &empty).expect("an empty list is fine");
        assert_eq!(stream_id, 4, "the stream id");
        assert_eq!(found, UserKeys::default(), "no devices and no keys");
    }

    #[test]
    fn claimed_keys_are_limited_to_the_request() {
        let request: ClaimRequest = BTreeMap::from([(
            bob(),
            BTreeMap::from([("D1".into(), "signed_curve25519".to_owned())]),
        )]);
        let body = json!({"one_time_keys": {
            "@bob:remote.example": {
                "D1": {"signed_curve25519:K": {"key": "k"}},
                "D2": {"signed_curve25519:L": {"key": "l"}},
            },
            "@eve:remote.example": {"D1": {"signed_curve25519:M": {"key": "m"}}},
        }});

        let claimed = claimed_keys(&request, &body);

        assert_eq!(claimed.len(), 1, "only the asked user");
        let devices = claimed.get(&bob()).expect("bob's keys");
        assert_eq!(devices.len(), 1, "only the asked device");
        assert!(devices.contains_key(&OwnedDeviceId::from("D1")), "D1");
    }
}
