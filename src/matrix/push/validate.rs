//! Checks on the push rule actions a client sends.
//!
//! The spec's actions are `notify` and `set_tweak`; `dont_notify` and
//! `coalesce` are deprecated but still accepted, as Synapse does
//! (`synapse/rest/client/push_rule.py`, `check_actions`).

use serde_json::Value;

use crate::matrix::error::MatrixError;

/// The string actions the server accepts.
const STRING_ACTIONS: [&str; 3] = ["notify", "dont_notify", "coalesce"];

/// Checks that every one of `actions` is a valid push rule action.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` naming the first action that is not valid.
pub fn validate_actions(actions: &[Value]) -> Result<(), MatrixError> {
    actions.iter().try_for_each(validate_action)
}

/// Checks one action.
fn validate_action(action: &Value) -> Result<(), MatrixError> {
    match action {
        Value::String(name) if STRING_ACTIONS.contains(&name.as_str()) => Ok(()),
        Value::Object(object) => validate_tweak(object.get("set_tweak"), object.get("value")),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::String(_) => {
            Err(MatrixError::invalid_param(&format!(
                "Unrecognised push rule action: {action}"
            )))
        }
    }
}

/// Checks a `set_tweak` action named `tweak` with the given `value`.
fn validate_tweak(tweak: Option<&Value>, value: Option<&Value>) -> Result<(), MatrixError> {
    let Some(name) = tweak.and_then(Value::as_str) else {
        return Err(MatrixError::invalid_param(
            "A push rule action object needs a string `set_tweak`",
        ));
    };
    let fits = match name {
        "sound" => value.is_some_and(Value::is_string),
        "highlight" => value.is_none_or(Value::is_boolean),
        _ => true,
    };
    if fits {
        Ok(())
    } else {
        Err(MatrixError::invalid_param(&format!(
            "Invalid value for the `{name}` tweak"
        )))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The spec's actions and the deprecated ones pass.
    #[test]
    fn valid_actions_pass() {
        let actions = [
            json!("notify"),
            json!("dont_notify"),
            json!("coalesce"),
            json!({"set_tweak": "sound", "value": "default"}),
            json!({"set_tweak": "highlight"}),
            json!({"set_tweak": "highlight", "value": false}),
            json!({"set_tweak": "custom", "value": 3}),
        ];
        validate_actions(&actions).unwrap();
        validate_actions(&[]).unwrap();
    }

    /// Unknown names, wrong shapes and bad tweak values are 400 `M_INVALID_PARAM`.
    #[test]
    fn invalid_actions_are_refused() {
        let bad = [
            json!("explode"),
            json!(3),
            json!({"value": "default"}),
            json!({"set_tweak": 1}),
            json!({"set_tweak": "sound"}),
            json!({"set_tweak": "sound", "value": 1}),
            json!({"set_tweak": "highlight", "value": "yes"}),
        ];
        for action in bad {
            let err = validate_actions(std::slice::from_ref(&action)).unwrap_err();
            assert_eq!(err.errcode, "M_INVALID_PARAM", "{action}");
        }
    }

    /// One bad action among good ones fails the lot.
    #[test]
    fn one_bad_action_fails_the_list() {
        let actions = [json!("notify"), json!("explode")];
        let err = validate_actions(&actions).unwrap_err();
        assert_eq!(err.errcode, "M_INVALID_PARAM");
    }
}
