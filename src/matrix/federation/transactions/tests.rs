//! Unit tests of the transaction body checks and the answer shapes.

use serde_json::json;

use super::*;

/// A transaction with `pdus` PDUs and `edus` EDUs.
fn transaction(pdus: usize, edus: usize) -> Transaction {
    Transaction {
        origin: "a.test".to_owned(),
        pdus: vec![json!({}); pdus],
        edus: vec![json!({}); edus],
    }
}

/// The limits are inclusive: 50 PDUs and 100 EDUs pass, one more does not.
#[test]
fn the_limits_are_inclusive() {
    assert!(
        check_limits(&transaction(MAX_PDUS, MAX_EDUS)).is_ok(),
        "at the limits"
    );
    let pdu_error = check_limits(&transaction(MAX_PDUS + 1, 0)).expect_err("51 PDUs");
    assert_eq!(pdu_error.status, StatusCode::BAD_REQUEST, "PDUs: 400");
    let limit_on_edus = check_limits(&transaction(0, MAX_EDUS + 1)).expect_err("101 EDUs");
    assert_eq!(limit_on_edus.status, StatusCode::BAD_REQUEST, "EDUs: 400");
}

/// A result is `{}` or `{"error": ...}`.
#[test]
fn a_result_is_an_empty_object_or_an_error() {
    assert_eq!(result_json(Ok(())), json!({}), "success");
    assert_eq!(
        result_json(Err("bad".to_owned())),
        json!({"error": "bad"}),
        "failure"
    );
}

/// Missing `pdus` and `edus` are empty.
#[test]
fn missing_lists_are_empty() {
    let parsed: Transaction =
        serde_json::from_value(json!({"origin": "a.test"})).expect("origin is enough");
    assert!(
        parsed.pdus.is_empty() && parsed.edus.is_empty(),
        "both empty"
    );
}

/// The router builds with its route.
#[test]
fn the_router_builds() {
    let _router: Router<AppState> = router();
}
