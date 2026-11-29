//! The `event_fields` projection of a filter.
//!
//! Each entry is a path of keys joined by dots (`content.body`). A literal dot
//! or backslash in a key is written `\.` or `\\`.

use serde_json::{Map, Value};

/// The keys of the dotted `path`, with the escapes resolved.
///
/// A backslash before a dot or a backslash makes that character part of the
/// key; before anything else it is itself part of the key.
pub(super) fn split_path(path: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut current = String::new();
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' => keys.push(std::mem::take(&mut current)),
            '\\' => {
                let escaped = chars.next_if(|next| matches!(next, '.' | '\\'));
                current.push(escaped.unwrap_or('\\'));
            }
            other => current.push(other),
        }
    }
    keys.push(current);
    keys
}

/// A copy of `event` holding only the fields named by `paths`.
///
/// Naming an object keeps all of it; a path that does not exist in the event,
/// or that goes through something that is not an object, adds nothing. An
/// `event` that is not an object comes back unchanged.
pub(super) fn project(event: &Value, paths: &[String]) -> Value {
    let Some(source) = event.as_object() else {
        return event.clone();
    };
    let mut kept = Map::new();
    for path in paths {
        let keys = split_path(path);
        if keys.iter().all(|key| !key.is_empty()) && exists(event, &keys) {
            copy_path(source, &mut kept, &keys);
        }
    }
    Value::Object(kept)
}

/// Copies the value at `keys` of `source` to the same place in `target`.
fn copy_path(source: &Map<String, Value>, target: &mut Map<String, Value>, keys: &[String]) {
    let Some((key, deeper)) = keys.split_first() else {
        return;
    };
    let Some(value) = source.get(key) else {
        return;
    };
    if deeper.is_empty() {
        let _previous: Option<Value> = target.insert(key.clone(), value.clone());
        return;
    }
    let Some(child) = value.as_object() else {
        return;
    };
    if let Value::Object(slot) = target
        .entry(key.clone())
        .or_insert_with(|| Value::Object(Map::new()))
    {
        copy_path(child, slot, deeper);
    }
}

/// Whether `value` has something at `keys`, each key an object member of the one before.
fn exists(value: &Value, keys: &[String]) -> bool {
    keys.split_first().is_none_or(|(key, deeper)| {
        value
            .as_object()
            .and_then(|object| object.get(key))
            .is_some_and(|child| exists(child, deeper))
    })
}
