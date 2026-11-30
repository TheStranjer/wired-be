//! Tests of `POST /v3/keys/device_signing/upload` and the cross-signing keys `/keys/query` reports.
//!
//! The signature uploads are tested in [`super::signatures`]; the helpers
//! here (real Ed25519 keys that sign) are shared with them.

use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use ruma::signatures::Ed25519KeyPair;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Session, add_device, post_json, sign_in};
use crate::{
    matrix::signing::{sign_json, to_canonical_object},
    models::{
        matrix_account,
        user::{self, NewUser},
    },
    state::AppState,
    test_fixtures::local_new,
    test_support::app_state,
    util::password::hash_password,
};

/// The password of the accounts [`sign_in_with_password`] creates.
const PASSWORD: &str = "correct horse battery";

/// An Ed25519 key pair that signs under the id `ed25519:{version}`.
pub(super) struct Pair {
    /// The signing key.
    pub(super) key: Ed25519KeyPair,
    /// The unpadded base64 of the public key.
    pub(super) public: String,
}

impl Pair {
    /// A fresh key whose version is `version`, or its own public key when `None`.
    pub(super) fn new(version: Option<&str>) -> Self {
        let der = Ed25519KeyPair::generate();
        let probe = Ed25519KeyPair::from_der(&der, String::new()).expect("a key");
        let public = STANDARD_NO_PAD.encode(probe.public_key());
        let version = version.map_or_else(|| public.clone(), str::to_owned);
        let key = Ed25519KeyPair::from_der(&der, version).expect("a key");
        Self { key, public }
    }

    /// `object` with this key's signature, as `signer`, added.
    pub(super) fn sign(&self, signer: &str, object: &Value) -> Value {
        let mut canonical = to_canonical_object(object).expect("canonical JSON");
        sign_json(signer, &self.key, &mut canonical).expect("the key signs");
        serde_json::to_value(canonical).expect("JSON")
    }

    /// The id `ed25519:{version}` the key signs under.
    pub(super) fn key_id(&self) -> String {
        format!("ed25519:{}", self.key.version())
    }
}

/// A user's three cross-signing keys.
pub(super) struct CrossKeys {
    /// The master key.
    pub(super) master: Pair,
    /// The self-signing key.
    pub(super) self_signing: Pair,
    /// The user-signing key.
    pub(super) user_signing: Pair,
}

impl CrossKeys {
    /// Three fresh keys, each signing under its own public key.
    pub(super) fn new() -> Self {
        Self {
            master: Pair::new(None),
            self_signing: Pair::new(None),
            user_signing: Pair::new(None),
        }
    }

    /// The public key object of `pair` as `user`'s key of kind `usage`, unsigned.
    pub(super) fn key_object(user: &str, usage: &str, pair: &Pair) -> Value {
        json!({
            "user_id": user,
            "usage": [usage],
            "keys": { pair.key_id(): pair.public.clone() },
        })
    }

    /// The master key object of `user`.
    pub(super) fn master_json(&self, user: &str) -> Value {
        Self::key_object(user, "master", &self.master)
    }

    /// The upload body for `user`: all three keys, the last two signed by the master key.
    pub(super) fn body(&self, user: &str) -> Value {
        let self_signing = Self::key_object(user, "self_signing", &self.self_signing);
        let user_signing = Self::key_object(user, "user_signing", &self.user_signing);
        json!({
            "master_key": self.master_json(user),
            "self_signing_key": self.master.sign(user, &self_signing),
            "user_signing_key": self.master.sign(user, &user_signing),
        })
    }
}

/// Posts `body` to `POST /v3/keys/device_signing/upload` as `who`.
pub(super) async fn device_signing(
    state: &AppState,
    who: &Session,
    body: &Value,
) -> (StatusCode, Value) {
    post_json(
        state,
        "/v3/keys/device_signing/upload",
        Some(&who.token),
        body,
    )
    .await
}

/// The body of `result` once its status is `status`.
pub(super) fn answer_of(result: (StatusCode, Value), status: StatusCode) -> Value {
    let (got, answer) = result;
    assert_eq!(got, status, "answer: {answer}");
    answer
}

/// Uploads `keys` for `who`, expecting success.
pub(super) async fn upload_cross_keys(state: &AppState, who: &Session, keys: &CrossKeys) {
    let (status, answer) = device_signing(state, who, &keys.body(&who.matrix_id)).await;
    assert_eq!(status, StatusCode::OK, "upload answers: {answer}");
    assert_eq!(answer, json!({}));
}

/// `/keys/query` as `viewer` for all of the devices of `target`, expecting success.
pub(super) async fn query_as(state: &AppState, viewer: &Session, target: &str) -> Value {
    let body = json!({"device_keys": {target: []}});
    let (status, answer) = post_json(state, "/v3/keys/query", Some(&viewer.token), &body).await;
    assert_eq!(status, StatusCode::OK, "query answers: {answer}");
    answer
}

/// A new account `nickname` with the password [`PASSWORD`], a Matrix identity and `DEVICE1`.
pub(super) async fn sign_in_with_password(
    pool: &PgPool,
    state: &AppState,
    nickname: &str,
) -> Session {
    let user = user::insert(
        pool,
        &NewUser {
            password_hash: Some(hash_password(PASSWORD).expect("hash")),
            ..local_new(nickname)
        },
    )
    .await
    .expect("the user inserts");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let matrix_id = format!("@{nickname}:{}", state.config.matrix.server_name);
    add_device(pool, user.id, &matrix_id, "DEVICE1").await
}

/// How many device-list changes of `user_id` are recorded.
pub(super) async fn device_list_rows(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM matrix_device_list_stream WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("count device list changes")
}

/// The public key of the stored key `kind` of `user_id`, if it has one.
async fn stored_public(pool: &PgPool, user_id: &str, kind: &str) -> Option<String> {
    let key: Option<Value> = sqlx::query_scalar(
        "SELECT key_json FROM matrix_cross_signing_keys WHERE user_id = $1 AND key_type = $2",
    )
    .bind(user_id)
    .bind(kind)
    .fetch_optional(pool)
    .await
    .expect("read the key");
    key.and_then(|key| {
        let public = key["keys"].as_object()?.values().next()?.as_str()?;
        Some(public.to_owned())
    })
}

/// Approves a reset for `user_id` that ends `offset` from now (a Postgres interval).
async fn approve_reset(pool: &PgPool, user_id: &str, offset: &str) {
    let _approved = sqlx::query(
        "INSERT INTO matrix_cross_signing_reset_approvals (user_id, expires_at)
         VALUES ($1, now() + ($2::text)::interval)",
    )
    .bind(user_id)
    .bind(offset)
    .execute(pool)
    .await
    .expect("approve the reset");
}

/// How many reset approvals `user_id` has.
async fn approvals(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM matrix_cross_signing_reset_approvals WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("count approvals")
}

/// A user's first keys are stored without authentication and then reported.
#[tokio::test]
async fn a_first_upload_needs_no_auth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "cs_first").await;
    let keys = CrossKeys::new();

    upload_cross_keys(&state, &alice, &keys).await;

    let answer = query_as(&state, &alice, &alice.matrix_id).await;
    let master = &answer["master_keys"][&alice.matrix_id];
    assert_eq!(
        master["keys"],
        json!({keys.master.key_id(): keys.master.public})
    );
    let self_signing = &answer["self_signing_keys"][&alice.matrix_id];
    assert!(
        self_signing["signatures"][&alice.matrix_id][keys.master.key_id()].is_string(),
        "the master key's signature is kept"
    );
    assert_eq!(
        answer["user_signing_keys"][&alice.matrix_id]["usage"],
        json!(["user_signing"])
    );
    assert_eq!(device_list_rows(db.pool(), &alice.matrix_id).await, 1);
}

/// Replacing keys is challenged, refuses a wrong password and succeeds with the right one.
#[tokio::test]
async fn replacing_keys_needs_auth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in_with_password(db.pool(), &state, "cs_replace").await;
    let first = CrossKeys::new();
    upload_cross_keys(&state, &alice, &first).await;
    let next = CrossKeys::new();
    let mut body = next.body(&alice.matrix_id);

    let challenge = answer_of(
        device_signing(&state, &alice, &body).await,
        StatusCode::UNAUTHORIZED,
    );
    assert_eq!(
        challenge["flows"],
        json!([{"stages": ["m.login.password"]}])
    );
    let session = challenge["session"].as_str().expect("a session").to_owned();
    body["auth"] = json!({"type": "m.login.password", "session": session, "password": "wrong"});
    let refused = answer_of(
        device_signing(&state, &alice, &body).await,
        StatusCode::UNAUTHORIZED,
    );
    assert_eq!(refused["errcode"], "M_FORBIDDEN");
    let kept = stored_public(db.pool(), &alice.matrix_id, "master").await;
    assert_eq!(kept.as_ref(), Some(&first.master.public), "still the first");

    body["auth"] = json!({"type": "m.login.password", "session": session, "password": PASSWORD});
    let replaced = answer_of(device_signing(&state, &alice, &body).await, StatusCode::OK);
    assert_eq!(replaced, json!({}));
    let stored = stored_public(db.pool(), &alice.matrix_id, "master").await;
    assert_eq!(
        stored.as_ref(),
        Some(&next.master.public),
        "now the new one"
    );
    assert_eq!(device_list_rows(db.pool(), &alice.matrix_id).await, 2);
}

/// Uploading the keys already stored changes nothing and needs no auth.
#[tokio::test]
async fn unchanged_keys_need_no_auth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in_with_password(db.pool(), &state, "cs_same").await;
    let keys = CrossKeys::new();
    upload_cross_keys(&state, &alice, &keys).await;

    upload_cross_keys(&state, &alice, &keys).await;

    assert_eq!(device_list_rows(db.pool(), &alice.matrix_id).await, 1);
}

/// An approved reset skips auth once, and an expired approval does not count.
#[tokio::test]
async fn an_approved_reset_skips_auth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in_with_password(db.pool(), &state, "cs_reset").await;
    upload_cross_keys(&state, &alice, &CrossKeys::new()).await;
    approve_reset(db.pool(), &alice.matrix_id, "-1 minute").await;
    let next = CrossKeys::new();

    let expired = device_signing(&state, &alice, &next.body(&alice.matrix_id)).await;
    let _challenge = answer_of(expired, StatusCode::UNAUTHORIZED);

    let _cleared = sqlx::query("DELETE FROM matrix_cross_signing_reset_approvals")
        .execute(db.pool())
        .await
        .expect("clear");
    approve_reset(db.pool(), &alice.matrix_id, "1 hour").await;
    let approved = device_signing(&state, &alice, &next.body(&alice.matrix_id)).await;
    let _done = answer_of(approved, StatusCode::OK);
    let stored = stored_public(db.pool(), &alice.matrix_id, "master").await;
    assert_eq!(stored.as_ref(), Some(&next.master.public));
    assert_eq!(approvals(db.pool(), &alice.matrix_id).await, 0, "used up");
}

/// A self-signing or user-signing key the master key did not sign is refused, whole.
#[tokio::test]
async fn bad_master_signatures_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "cs_bad").await;
    let keys = CrossKeys::new();
    let id = alice.matrix_id.as_str();
    let unsigned = CrossKeys::key_object(id, "self_signing", &keys.self_signing);
    let impostor = Pair::new(Some(&keys.master.public));
    let forged = impostor.sign(id, &unsigned);
    let stranger = Pair::new(None).sign(
        id,
        &CrossKeys::key_object(id, "user_signing", &keys.user_signing),
    );
    let good = keys.body(id);

    for (member, signed) in [("self_signing_key", unsigned), ("self_signing_key", forged)] {
        let mut body = good.clone();
        body[member] = signed;
        let (status, answer) = device_signing(&state, &alice, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {answer}");
        assert_eq!(answer["errcode"], "M_INVALID_SIGNATURE");
    }
    let mut body = good;
    body["user_signing_key"] = stranger;
    let (status, answer) = device_signing(&state, &alice, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {answer}");
    assert_eq!(answer["errcode"], "M_INVALID_SIGNATURE");
    assert_eq!(
        stored_public(db.pool(), id, "master").await,
        None,
        "nothing stored"
    );
}

/// A body with no key, or a key that is someone else's or malformed, is a 400.
#[tokio::test]
async fn malformed_uploads_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "cs_shape").await;
    let keys = CrossKeys::new();
    let other = format!("@someone:{}", state.config.matrix.server_name);

    let mut wrong_usage = keys.master_json(&alice.matrix_id);
    wrong_usage["usage"] = json!(["self_signing"]);
    let mut short = keys.master_json(&alice.matrix_id);
    short["keys"] = json!({"ed25519:abc": "abc"});
    let cases = [
        (json!({}), "M_MISSING_PARAM"),
        (
            json!({"master_key": keys.master_json(&other)}),
            "M_INVALID_PARAM",
        ),
        (json!({"master_key": wrong_usage}), "M_INVALID_PARAM"),
        (json!({"master_key": short}), "M_INVALID_PARAM"),
    ];

    for (body, errcode) in cases {
        let refused = answer_of(
            device_signing(&state, &alice, &body).await,
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(refused["errcode"], errcode, "for {body}");
    }
}

/// A user-signing key is shown to its owner only; master and self-signing keys to everyone.
#[tokio::test]
async fn user_signing_keys_are_private() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "cs_vis_alice").await;
    let bob = sign_in(db.pool(), &state, "cs_vis_bob").await;
    upload_cross_keys(&state, &alice, &CrossKeys::new()).await;
    upload_cross_keys(&state, &bob, &CrossKeys::new()).await;
    let both = json!({"device_keys": {alice.matrix_id.clone(): [], bob.matrix_id.clone(): []}});

    let bob_asks = post_json(&state, "/v3/keys/query", Some(&bob.token), &both).await;
    let as_bob = answer_of(bob_asks, StatusCode::OK);
    let alice_asks = post_json(&state, "/v3/keys/query", Some(&alice.token), &both).await;
    let as_alice = answer_of(alice_asks, StatusCode::OK);

    for answer in [&as_bob, &as_alice] {
        for map in ["master_keys", "self_signing_keys"] {
            assert_eq!(answer[map].as_object().map(serde_json::Map::len), Some(2));
        }
    }
    let seen_by_bob = as_bob["user_signing_keys"].as_object().expect("a map");
    assert_eq!(seen_by_bob.keys().collect::<Vec<_>>(), [&bob.matrix_id]);
    let seen_by_alice = as_alice["user_signing_keys"].as_object().expect("a map");
    assert_eq!(seen_by_alice.keys().collect::<Vec<_>>(), [&alice.matrix_id]);
}
