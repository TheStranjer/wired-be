//! Tests of `POST /v3/keys/signatures/upload`.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Session,
    cross_signing::{CrossKeys, Pair, answer_of, device_list_rows, query_as, upload_cross_keys},
    post_json, sign_in, upload_done,
};
use crate::{state::AppState, test_support::app_state};

/// Posts `body` to `POST /v3/keys/signatures/upload` as `who`.
async fn signatures(state: &AppState, who: &Session, body: &Value) -> (StatusCode, Value) {
    post_json(state, "/v3/keys/signatures/upload", Some(&who.token), body).await
}

/// Uploads device keys made with `device` for `who`'s device and returns them as sent.
async fn upload_device(state: &AppState, who: &Session, device: &Pair) -> Value {
    let keys = device.sign(
        &who.matrix_id,
        &json!({
            "user_id": who.matrix_id,
            "device_id": who.device,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
            "keys": {
                format!("curve25519:{}", who.device): "curve",
                format!("ed25519:{}", who.device): device.public.clone(),
            },
        }),
    );
    upload_done(state, who, &json!({"device_keys": keys})).await;
    keys
}

/// How many signatures are stored.
async fn stored_signatures(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM matrix_e2e_signatures")
        .fetch_one(pool)
        .await
        .expect("count signatures")
}

/// A user with cross-signing keys and one device whose keys are uploaded.
struct Account {
    /// The signed-in device.
    session: Session,
    /// The cross-signing keys.
    keys: CrossKeys,
    /// The device's key pair.
    device: Pair,
    /// The device keys as uploaded.
    device_keys: Value,
}

/// A new account `nickname` set up as described by [`Account`].
async fn account(pool: &PgPool, state: &AppState, nickname: &str) -> Account {
    let session = sign_in(pool, state, nickname).await;
    let keys = CrossKeys::new();
    upload_cross_keys(state, &session, &keys).await;
    let device = Pair::new(Some(&session.device));
    let device_keys = upload_device(state, &session, &device).await;
    Account {
        session,
        keys,
        device,
        device_keys,
    }
}

/// The self-signing key's signature over a device is stored and merged into the device keys.
#[tokio::test]
async fn a_device_is_signed_by_the_self_signing_key() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "sg_device").await;
    let id = alice.session.matrix_id.as_str();
    let signed = alice.keys.self_signing.sign(id, &alice.device_keys);
    let rows_before = device_list_rows(db.pool(), id).await;

    let (status, answer) =
        signatures(&state, &alice.session, &json!({id: {"DEVICE1": signed}})).await;

    assert_eq!(status, StatusCode::OK, "answer: {answer}");
    assert_eq!(answer, json!({"failures": {}}));
    let queried = query_as(&state, &alice.session, id).await;
    let made = &queried["device_keys"][id]["DEVICE1"]["signatures"][id];
    let key_id = alice.keys.self_signing.key_id();
    assert_eq!(made[&key_id], signed["signatures"][id][&key_id]);
    assert!(
        made["ed25519:DEVICE1"].is_string(),
        "the device's own signature stays"
    );
    assert_eq!(device_list_rows(db.pool(), id).await, rows_before + 1);
}

/// A device's signature over the user's own master key is stored.
#[tokio::test]
async fn the_master_key_is_signed_by_a_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "sg_master").await;
    let id = alice.session.matrix_id.as_str();
    let signed = alice.device.sign(id, &alice.keys.master_json(id));
    let body = json!({id: {alice.keys.master.public.clone(): signed}});

    let (status, answer) = signatures(&state, &alice.session, &body).await;

    assert_eq!(status, StatusCode::OK, "answer: {answer}");
    assert_eq!(answer, json!({"failures": {}}));
    let queried = query_as(&state, &alice.session, id).await;
    assert!(queried["master_keys"][id]["signatures"][id]["ed25519:DEVICE1"].is_string());
}

/// The user-signing key's signature over another user's master key is stored, and only its maker sees it.
#[tokio::test]
async fn another_users_master_key_is_signed_by_the_user_signing_key() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "sg_alice").await;
    let bob = account(db.pool(), &state, "sg_bob").await;
    let carol = sign_in(db.pool(), &state, "sg_carol").await;
    let (alice_id, bob_id) = (
        alice.session.matrix_id.as_str(),
        bob.session.matrix_id.as_str(),
    );
    let signed = alice
        .keys
        .user_signing
        .sign(alice_id, &bob.keys.master_json(bob_id));
    let body = json!({bob_id: {bob.keys.master.public.clone(): signed}});
    let rows_before = device_list_rows(db.pool(), bob_id).await;

    let (status, answer) = signatures(&state, &alice.session, &body).await;

    assert_eq!(status, StatusCode::OK, "answer: {answer}");
    assert_eq!(answer, json!({"failures": {}}));
    let key_id = alice.keys.user_signing.key_id();
    let by_alice = query_as(&state, &alice.session, bob_id).await;
    assert!(by_alice["master_keys"][bob_id]["signatures"][alice_id][&key_id].is_string());
    for viewer in [&carol, &bob.session] {
        let seen = query_as(&state, viewer, bob_id).await;
        assert!(
            seen["master_keys"][bob_id]["signatures"][alice_id].is_null(),
            "{} does not see alice's signature",
            viewer.matrix_id
        );
    }
    assert_eq!(device_list_rows(db.pool(), bob_id).await, rows_before + 1);
}

/// A bad signature is reported under `failures`, and the good ones in the same request are stored.
#[tokio::test]
async fn an_invalid_signature_is_a_failure() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "sg_invalid").await;
    let id = alice.session.matrix_id.as_str();
    let good = alice.keys.self_signing.sign(id, &alice.device_keys);
    let impostor = Pair::new(Some("DEVICE1"));
    let forged = impostor.sign(id, &alice.keys.master_json(id));
    let master = alice.keys.master.public.clone();
    let body = json!({id: {"DEVICE1": good, master.clone(): forged}});

    let (status, answer) = signatures(&state, &alice.session, &body).await;

    assert_eq!(status, StatusCode::OK, "answer: {answer}");
    let refused = &answer["failures"][id];
    assert_eq!(refused.as_object().map(serde_json::Map::len), Some(1));
    assert_eq!(refused[&master]["errcode"], "M_INVALID_SIGNATURE");
    assert!(refused[&master]["error"].is_string());
    assert_eq!(stored_signatures(db.pool()).await, 1, "only the good one");
}

/// Keys that cannot be signed this way, or are not what is stored, are failures.
#[tokio::test]
async fn unsuitable_targets_are_failures() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "sg_unfit").await;
    let bob = account(db.pool(), &state, "sg_unfit_bob").await;
    let (alice_id, bob_id) = (
        alice.session.matrix_id.as_str(),
        bob.session.matrix_id.as_str(),
    );
    let wrong_signer = alice.device.sign(alice_id, &alice.device_keys);
    let mut altered = alice.device_keys.clone();
    altered["algorithms"] = json!(["m.megolm.v1.aes-sha2"]);
    let altered = alice.keys.self_signing.sign(alice_id, &altered);
    let bobs_device = alice.keys.user_signing.sign(alice_id, &bob.device_keys);
    let body = json!({
        alice_id: {"DEVICE1": wrong_signer, "NOSUCH": altered.clone()},
        bob_id: {"DEVICE1": bobs_device},
    });

    let first = answer_of(
        signatures(&state, &alice.session, &body).await,
        StatusCode::OK,
    );
    let failures = &first["failures"];
    assert_eq!(
        failures[alice_id]["DEVICE1"]["errcode"],
        "M_INVALID_SIGNATURE"
    );
    assert_eq!(failures[alice_id]["NOSUCH"]["errcode"], "M_NOT_FOUND");
    assert_eq!(failures[bob_id]["DEVICE1"]["errcode"], "M_NOT_FOUND");

    let mismatch = json!({alice_id: {"DEVICE1": altered}});
    let second = answer_of(
        signatures(&state, &alice.session, &mismatch).await,
        StatusCode::OK,
    );
    assert_eq!(
        second["failures"][alice_id]["DEVICE1"]["errcode"], "M_INVALID_SIGNATURE",
        "a key that differs from the stored one"
    );
    assert_eq!(stored_signatures(db.pool()).await, 0, "nothing stored");
}
