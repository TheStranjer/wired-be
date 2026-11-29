//! Tests of the registration metadata rules.

use serde_json::{Value, json};

use super::*;

/// Metadata of a web client at `https://example.com/`, with `overrides` applied.
fn registration(overrides: &Value) -> Registration {
    let mut base = json!({
        "client_name": "My App",
        "client_uri": "https://example.com/",
        "redirect_uris": ["https://app.example.com/callback"],
        "token_endpoint_auth_method": "none",
        "response_types": ["code"],
        "grant_types": ["authorization_code", "refresh_token"],
        "application_type": "web",
    });
    if let (Some(fields), Some(extra)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in extra {
            drop(fields.insert(key.clone(), value.clone()));
        }
    }
    serde_json::from_value(base).unwrap()
}

/// The refusal of `overrides`, which must be one.
fn refusal(overrides: &Value) -> Invalid {
    validate(&registration(overrides)).unwrap_err()
}

/// Whether `refused` is an `invalid_client_metadata` refusal.
fn is_metadata(refused: &Invalid) -> bool {
    matches!(refused, Invalid::Metadata(_))
}

/// Whether a web client at `https://example.com/` may use `uri`.
fn web_ok(uri: &str) -> bool {
    validate(&registration(&json!({ "redirect_uris": [uri] }))).is_ok()
}

/// Whether a native client at `https://example.com/` may use `uri`.
fn native_ok(uri: &str) -> bool {
    let overrides = json!({ "redirect_uris": [uri], "application_type": "native" });
    validate(&registration(&overrides)).is_ok()
}

#[test]
fn a_valid_web_registration_is_accepted() {
    let accepted = validate(&registration(&json!({}))).unwrap();
    assert_eq!(accepted.client_name, "My App", "name");
    assert_eq!(accepted.application_type, ApplicationType::Web, "type");
    assert_eq!(
        accepted.grant_types,
        ["authorization_code", "refresh_token"],
        "grants"
    );
}

#[test]
fn defaults_are_a_web_authorization_code_client() {
    let raw: Registration = serde_json::from_value(json!({
        "client_name": "A",
        "client_uri": "https://example.com",
        "redirect_uris": ["https://example.com/cb"],
    }))
    .unwrap();
    let accepted = validate(&raw).unwrap();
    assert_eq!(accepted.application_type, ApplicationType::Web, "web");
    assert_eq!(accepted.grant_types, ["authorization_code"], "grants");
    assert_eq!(accepted.response_types, ["code"], "response types");
}

#[test]
fn web_redirects_stay_on_the_client_domain_over_https() {
    assert!(web_ok("https://example.com/callback"), "the host itself");
    assert!(web_ok("https://app.example.com/callback"), "a subdomain");
    assert!(
        web_ok("https://example.com:5173/?query=value"),
        "port, query"
    );
    for refused in [
        "https://example.com/callback#fragment",
        "http://example.com/callback",
        "http://localhost/",
        "https://notexample.com/cb",
        "https://example.com.evil.test/cb",
        "https://user:pw@example.com/cb",
        "com.example.app:/callback",
        "not a uri",
    ] {
        assert!(!web_ok(refused), "{refused} is refused");
    }
}

#[test]
fn redirect_refusals_are_invalid_redirect_uri() {
    let refused = refusal(&json!({ "redirect_uris": ["http://example.com/cb"] }));
    assert!(
        matches!(refused, Invalid::RedirectUri(_)),
        "a bad redirect URI has its own error code"
    );
}

#[test]
fn native_redirects_are_loopback_private_use_or_claimed() {
    for good in [
        "com.example.app:/callback",
        "com.example:/",
        "com.example:callback",
        "http://localhost/callback",
        "http://127.0.0.1/callback",
        "http://127.0.0.1:8123/callback",
        "http://[::1]:9/callback",
        "https://app.example.com/callback",
    ] {
        assert!(native_ok(good), "{good} is accepted");
    }
    for refused in [
        "example:/callback",
        "com.example.app://callback",
        "com.exampleapp:/callback",
        "https://localhost/callback",
        "http://example.com/callback",
        "http://127.0.0.1/callback#frag",
        "com.example.app:/callback#frag",
        "http://user@127.0.0.1/callback",
    ] {
        assert!(!native_ok(refused), "{refused} is refused");
    }
}

#[test]
fn redirect_uris_are_required() {
    assert!(
        is_metadata(&refusal(&json!({ "redirect_uris": [] }))),
        "an empty list"
    );
    let raw: Registration = serde_json::from_value(json!({
        "client_name": "A", "client_uri": "https://example.com/"
    }))
    .unwrap();
    assert!(is_metadata(&validate(&raw).unwrap_err()), "an absent list");
}

#[test]
fn redirect_uris_are_bounded() {
    let long = format!("https://example.com/{}", "a".repeat(2_000));
    let refused = refusal(&json!({ "redirect_uris": [long] }));
    assert!(
        matches!(refused, Invalid::RedirectUri(_)),
        "over the stored limit"
    );
}

#[test]
fn client_uri_is_required_and_https() {
    let raw: Registration = serde_json::from_value(json!({
        "client_name": "A", "redirect_uris": ["https://example.com/cb"]
    }))
    .unwrap();
    assert_eq!(
        validate(&raw).unwrap_err(),
        bad("client_uri is required"),
        "absent"
    );
    for bad_uri in [
        "http://example.com/",
        "example.com",
        "https://u:p@example.com/",
    ] {
        assert!(
            is_metadata(&refusal(&json!({ "client_uri": bad_uri }))),
            "{bad_uri} is refused"
        );
    }
}

#[test]
fn a_confidential_auth_method_is_refused() {
    for method in [
        "client_secret_basic",
        "client_secret_post",
        "private_key_jwt",
    ] {
        assert!(
            is_metadata(&refusal(&json!({ "token_endpoint_auth_method": method }))),
            "{method} is refused"
        );
    }
}

#[test]
fn names_logos_and_links_are_checked() {
    assert!(
        is_metadata(&refusal(&json!({ "client_name": " " }))),
        "a blank name"
    );
    for field in ["logo_uri", "tos_uri", "policy_uri"] {
        assert!(
            is_metadata(&refusal(&json!({ field: "http://example.com/x" }))),
            "{field} must be https"
        );
    }
    let accepted = validate(&registration(&json!({
        "logo_uri": "https://example.com/logo.png",
        "tos_uri": "https://example.com/tos",
        "policy_uri": "https://example.com/policy",
    })))
    .unwrap();
    assert_eq!(
        accepted.logo_uri.as_deref(),
        Some("https://example.com/logo.png"),
        "logo"
    );
    assert_eq!(
        accepted.tos_uri.as_deref(),
        Some("https://example.com/tos"),
        "terms"
    );
    assert_eq!(
        accepted.policy_uri.as_deref(),
        Some("https://example.com/policy"),
        "policy"
    );
}

#[test]
fn types_grants_and_responses_are_checked() {
    assert!(
        is_metadata(&refusal(&json!({ "application_type": "desktop" }))),
        "unknown application type"
    );
    assert!(
        is_metadata(&refusal(&json!({ "response_types": ["token"] }))),
        "implicit flow"
    );
    assert!(
        is_metadata(&refusal(&json!({ "grant_types": ["refresh_token"] }))),
        "no authorization_code"
    );
    let accepted = validate(&registration(&json!({
        "grant_types": [
            "authorization_code",
            "urn:ietf:params:oauth:grant-type:token-exchange",
            "authorization_code",
        ],
    })))
    .unwrap();
    assert_eq!(
        accepted.grant_types,
        ["authorization_code"],
        "unsupported and repeated grants are dropped"
    );
}
