//! Dropping the `Delete`/`Update` an unknown actor sends about itself.
//!
//! Mastodon's `skip_unknown_actor_activity` and Pleroma's
//! `InboxGuardPlug.filter_from_strangers` do the same: an actor this
//! instance has never stored has no row to delete or update, so the activity
//! can have no effect, and fetching the signer's key just to refuse it costs
//! an outbound request (up to the 20 s timeout) per delivery.

use serde_json::Value;
use tracing::debug;

use super::{DELETE_TYPE, InboxAuthError};
use crate::{
    federation::json::{as_array, value_or_id},
    models::user::get_by_ap_id,
    state::AppState,
};

/// The `ActivityStreams` type of an actor's own profile change.
const UPDATE_TYPE: &str = "Update";

/// The actor URL when `json` is a `Delete` or `Update` whose `actor` and
/// `object` name the same thing: an actor acting on itself.
///
/// The type may be a string or an array containing one of the two.
fn names_itself(json: &Value) -> Option<String> {
    let is_self_activity_type = json.get("type").is_some_and(|types| {
        as_array(types)
            .iter()
            .any(|entry| matches!(entry.as_str(), Some(DELETE_TYPE | UPDATE_TYPE)))
    });
    if !is_self_activity_type {
        return None;
    }
    let actor = json.get("actor").and_then(value_or_id)?;
    let object = json.get("object").and_then(value_or_id)?;
    (actor == object).then_some(actor)
}

/// Whether `json` is a `Delete`/`Update` of an actor this instance has never
/// stored, to be accepted and dropped before any signature or key is read.
///
/// # Errors
///
/// A database failure on the actor lookup, as [`InboxAuthError::Rejected`].
pub(super) async fn is_unknown_self_activity(
    state: &AppState,
    json: &Value,
) -> Result<bool, InboxAuthError> {
    let Some(actor) = names_itself(json) else {
        return Ok(false);
    };
    if get_by_ap_id(&state.db, &actor).await?.is_some() {
        return Ok(false);
    }
    debug!(actor = %actor, "inbox self-Delete/Update of an unknown actor: accepted and dropped");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};

    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::{
        federation::inbox_auth::{
            INVALID_SIGNATURE, UNKNOWN_KEY,
            test_support::{
                ROTATED_PRIVATE_PEM, bind, deliver, drop_header, inbox_app, origin, peer, peer_app,
                seed_remote_user, self_delete, send, spawn, test_state,
            },
        },
        models::user::get_by_ap_id,
        util::keys::{FIXTURE_PRIVATE_PKCS1_PEM, FIXTURE_PUBLIC_PKCS1_PEM},
    };

    /// The actor every fixture activity is about.
    const ACTOR: &str = "https://p.example/users/a";

    /// A self-`Update` of `actor` with an embedded `Person` object.
    fn self_update(actor: &str) -> Vec<u8> {
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{actor}#update-1"),
            "type": "Update",
            "actor": actor,
            "object": {"id": actor, "type": "Person", "preferredUsername": "ghost"},
        })
        .to_string()
        .into_bytes()
    }

    /// An unknown actor's signed self-`Delete` is accepted without a fetch.
    #[tokio::test]
    async fn an_unknown_actors_self_delete_is_dropped_without_a_fetch() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let listener = bind().await;
        let base = origin(&listener);
        let ghost = format!("{base}/ghost");
        let peer = peer(base.clone(), FIXTURE_PUBLIC_PKCS1_PEM.to_owned());
        let hits = Arc::clone(&peer.hits);
        let server = spawn(listener, peer_app(peer));
        let app = inbox_app(test_state(pool.clone()));

        let answer = send(
            &app,
            &deliver(
                &format!("{ghost}#main-key"),
                FIXTURE_PRIVATE_PKCS1_PEM,
                &self_delete(&ghost),
            ),
        )
        .await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "dropped with 202");
        assert!(answer.json.is_null(), "without a body");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was fetched");
        assert!(
            get_by_ap_id(&pool, &ghost).await.unwrap().is_none(),
            "nothing was stored"
        );
        server.abort();
    }

    /// An unknown actor's signed self-`Update` is dropped the same way.
    #[tokio::test]
    async fn an_unknown_actors_self_update_is_dropped_without_a_fetch() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let listener = bind().await;
        let base = origin(&listener);
        let ghost = format!("{base}/ghost");
        let peer = peer(base.clone(), FIXTURE_PUBLIC_PKCS1_PEM.to_owned());
        let hits = Arc::clone(&peer.hits);
        let server = spawn(listener, peer_app(peer));
        let app = inbox_app(test_state(pool.clone()));

        let answer = send(
            &app,
            &deliver(
                &format!("{ghost}#main-key"),
                FIXTURE_PRIVATE_PKCS1_PEM,
                &self_update(&ghost),
            ),
        )
        .await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "dropped with 202");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was fetched");
        assert!(
            get_by_ap_id(&pool, &ghost).await.unwrap().is_none(),
            "nothing was stored"
        );
        server.abort();
    }

    /// The skip comes before the signature is read: no header is needed.
    #[tokio::test]
    async fn an_unsigned_self_delete_of_an_unknown_actor_is_dropped() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let app = inbox_app(test_state(pool.clone()));
        let ghost = "https://unsigned.example/users/ghost";

        let mut unsigned = deliver(
            &format!("{ghost}#main-key"),
            FIXTURE_PRIVATE_PKCS1_PEM,
            &self_delete(ghost),
        );
        drop_header(&mut unsigned, "signature");
        let answer = send(&app, &unsigned).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "dropped with 202");
    }

    /// A stored actor's self-`Update` still authenticates, and a bad
    /// signature on it is still refused: the skip never covers a known actor.
    #[tokio::test]
    async fn a_known_actors_self_update_is_still_authenticated() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let listener = bind().await;
        let base = origin(&listener);
        let ap_id = format!("{base}/users/alice");
        let server = spawn(
            listener,
            peer_app(peer(base.clone(), FIXTURE_PUBLIC_PKCS1_PEM.to_owned())),
        );
        seed_remote_user(&pool, &ap_id, FIXTURE_PUBLIC_PKCS1_PEM).await;
        let app = inbox_app(test_state(pool.clone()));
        let key_id = format!("{ap_id}#main-key");

        let valid = send(
            &app,
            &deliver(&key_id, FIXTURE_PRIVATE_PKCS1_PEM, &self_update(&ap_id)),
        )
        .await;
        assert_eq!(
            valid.status,
            StatusCode::OK,
            "authenticated: {}",
            valid.error
        );

        let forged = send(
            &app,
            &deliver(&key_id, ROTATED_PRIVATE_PEM, &self_update(&ap_id)),
        )
        .await;
        assert_eq!(forged.status, StatusCode::UNAUTHORIZED, "a bad signature");
        assert_eq!(forged.error, INVALID_SIGNATURE, "is still refused");
        server.abort();
    }

    /// A `Delete` of something else is no self-`Delete`: the unknown actor
    /// is still fetched and its key still unknown.
    #[tokio::test]
    async fn an_unknown_actors_delete_of_a_note_still_fetches() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let listener = bind().await;
        let base = origin(&listener);
        let ghost = format!("{base}/ghost");
        let peer = peer(base.clone(), FIXTURE_PUBLIC_PKCS1_PEM.to_owned());
        let hits = Arc::clone(&peer.hits);
        let server = spawn(listener, peer_app(peer));
        let app = inbox_app(test_state(pool.clone()));
        let note = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "type": "Delete",
            "actor": ghost,
            "object": format!("{ghost}/objects/1"),
        })
        .to_string()
        .into_bytes();

        let answer = send(
            &app,
            &deliver(
                &format!("{ghost}#main-key"),
                FIXTURE_PRIVATE_PKCS1_PEM,
                &note,
            ),
        )
        .await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "still refused");
        assert_eq!(answer.error, UNKNOWN_KEY, "as an unknown key");
        assert!(hits.load(Ordering::SeqCst) >= 1, "after fetching the actor");
        server.abort();
    }

    /// A `Delete` whose `object` is the actor string names the actor.
    #[test]
    fn a_delete_of_the_actor_string_names_itself() {
        let delete = json!({"type": "Delete", "actor": ACTOR, "object": ACTOR});
        assert_eq!(names_itself(&delete).as_deref(), Some(ACTOR));
    }

    /// An `Update` with an embedded Person object whose id is the actor names it.
    #[test]
    fn an_update_with_an_embedded_person_names_itself() {
        let update = json!({
            "type": "Update",
            "actor": ACTOR,
            "object": {"id": ACTOR, "type": "Person"},
        });
        assert_eq!(names_itself(&update).as_deref(), Some(ACTOR));
    }

    /// A `type` array holding `Delete` counts like the plain string.
    #[test]
    fn an_array_type_names_itself() {
        let delete = json!({"type": ["Delete"], "actor": ACTOR, "object": ACTOR});
        assert_eq!(names_itself(&delete).as_deref(), Some(ACTOR));
    }

    /// A `Delete` of a Note is not an actor acting on itself.
    #[test]
    fn a_delete_of_a_note_names_nobody() {
        let delete = json!({
            "type": "Delete",
            "actor": ACTOR,
            "object": "https://p.example/objects/note",
        });
        assert_eq!(names_itself(&delete), None);
    }

    /// A `Create` naming the actor is not a self-`Delete`/`Update`.
    #[test]
    fn a_create_naming_the_actor_names_nobody() {
        let create = json!({"type": "Create", "actor": ACTOR, "object": ACTOR});
        assert_eq!(names_itself(&create), None);
    }

    /// An activity with no `actor` names nobody.
    #[test]
    fn a_missing_actor_names_nobody() {
        let delete = json!({"type": "Delete", "object": ACTOR});
        assert_eq!(names_itself(&delete), None);
    }

    /// An `Update` whose embedded object is another id names nobody.
    #[test]
    fn an_actor_differing_from_the_object_id_names_nobody() {
        let update = json!({
            "type": "Update",
            "actor": ACTOR,
            "object": {"id": "https://p.example/users/b", "type": "Person"},
        });
        assert_eq!(names_itself(&update), None);
    }
}
