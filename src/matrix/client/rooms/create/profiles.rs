//! The profile fields of the member events `POST /createRoom` sends.
//!
//! The room upgrade's join takes them from here too ([`join_content`]).
//!
//! The creator's join carries the creator's `displayname` and `avatar_url`,
//! and an invite carries the invitee's, as Synapse does, so clients show names
//! instead of raw user IDs. A local user's profile is the one `POST /join`
//! uses. A remote invitee's is the one cached in `matrix_remote_profiles`,
//! when there is one: createRoom never waits on a fetch. A field that is not
//! set is left out.

use ruma::OwnedUserId;
use serde_json::{Map, Value, json};

use super::plan::{Role, Step};
use crate::{
    matrix::{
        client::{membership, profile::local_profile},
        error::MatrixError,
    },
    models::matrix_remote_profile,
    state::AppState,
};

/// The `errcode` of a user this server has no profile for.
const NOT_FOUND: &str = "M_NOT_FOUND";

/// The profile fields of `user_id`: `(displayname, avatar_url)`, each when set.
///
/// A local user with no account here, or a remote user not in the cache, has
/// none.
async fn fields_of(
    state: &AppState,
    user_id: &str,
) -> Result<(Option<String>, Option<String>), MatrixError> {
    let Ok(parsed) = OwnedUserId::try_from(user_id) else {
        return Ok((None, None));
    };
    if membership::is_local(state, &parsed) {
        return match local_profile(state, user_id).await {
            Ok(profile) => Ok((Some(profile.displayname), profile.avatar_url)),
            Err(error) if error.errcode == NOT_FOUND => Ok((None, None)),
            Err(error) => Err(error),
        };
    }
    let cached = matrix_remote_profile::get(&state.db, user_id).await?;
    Ok(cached.map_or((None, None), |row| (row.displayname, row.avatar_url)))
}

/// Puts `displayname` and `avatar_url` that are set into the object `content`.
fn insert_fields(
    content: &mut Map<String, Value>,
    displayname: Option<String>,
    avatar: Option<String>,
) {
    if let Some(name) = displayname {
        let _previous = content.insert("displayname".to_owned(), json!(name));
    }
    if let Some(url) = avatar {
        let _previous = content.insert("avatar_url".to_owned(), json!(url));
    }
}

/// The content of a join by `user_id`, with the profile fields that are set.
///
/// For joins made outside createRoom's steps, such as the room upgrade's.
///
/// # Errors
///
/// A database failure reading the profile.
pub(in crate::matrix::client::rooms) async fn join_content(
    state: &AppState,
    user_id: &str,
) -> Result<Value, MatrixError> {
    let (displayname, avatar) = fields_of(state, user_id).await?;
    let mut content = Map::new();
    let _previous = content.insert("membership".to_owned(), json!("join"));
    insert_fields(&mut content, displayname, avatar);
    Ok(Value::Object(content))
}

/// The content to send for `step`: its own, plus the member's profile for the
/// creator's join and for an invite.
///
/// # Errors
///
/// A database failure reading a profile.
pub(super) async fn content_with_profile(
    state: &AppState,
    step: &Step,
) -> Result<Value, MatrixError> {
    let mut content = step.content.clone();
    if !(step.role == Role::CreatorJoin || step.is_invite) {
        return Ok(content);
    }
    let (displayname, avatar) = fields_of(state, &step.state_key).await?;
    if let Some(object) = content.as_object_mut() {
        insert_fields(object, displayname, avatar);
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_fields_are_left_out() {
        let mut content = Map::new();
        insert_fields(&mut content, Some("Wanda".to_owned()), None);

        assert_eq!(
            Value::Object(content),
            json!({"displayname": "Wanda"}),
            "only the set field is added"
        );
    }

    #[test]
    fn both_fields_are_added_when_set() {
        let mut content = Map::new();
        let _previous = content.insert("membership".to_owned(), json!("join"));
        insert_fields(
            &mut content,
            Some("Wanda".to_owned()),
            Some("mxc://a/b".to_owned()),
        );

        assert_eq!(
            Value::Object(content),
            json!({"membership": "join", "displayname": "Wanda", "avatar_url": "mxc://a/b"}),
            "the profile joins the membership"
        );
    }
}
