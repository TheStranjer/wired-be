//! The engagement totals an object document states: its `likes`, `shares`
//! and `replies` collections.
//!
//! Mastodon inlines `likes` and `shares` with their sizes and a `replies`
//! collection without one. Pleroma and Akkoma strip the first two and state
//! the size of `replies`, unless they write it as a bare URL.

use serde_json::Value;

use crate::models::status::RemoteEngagement;

/// The engagement an object document states, plus where its replies total lives when not inline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedEngagement {
    /// The totals read off the document itself.
    pub counts: RemoteEngagement,
    /// The replies collection's id when `replies` is a bare URL or an object without `totalItems`.
    pub replies_collection: Option<String>,
}

/// Reads `likes`, `shares` and `replies` totals off an object document.
#[must_use]
pub fn parse_engagement(object: &Value) -> ParsedEngagement {
    let replies = object.get("replies");
    let counts = RemoteEngagement {
        favourites: total_items(object.get("likes")),
        reblogs: total_items(object.get("shares")),
        replies: total_items(replies),
    };
    let replies_collection = replies
        .filter(|_| counts.replies.is_none())
        .and_then(|value| value.as_str().or_else(|| value.get("id")?.as_str()))
        .map(str::to_owned);
    ParsedEngagement {
        counts,
        replies_collection,
    }
}

/// The `totalItems` of a collection value: a non-negative integer, clamped to `i32::MAX`.
#[must_use]
pub fn total_items(value: Option<&Value>) -> Option<i32> {
    value?
        .get("totalItems")?
        .as_u64()
        .map(|total| i32::try_from(total).unwrap_or(i32::MAX))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Mastodon 4.2+ inlines `likes` and `shares`, and a `replies` without a total.
    #[test]
    fn mastodon_objects_report_likes_and_shares() {
        let object = json!({
            "likes": {
                "id": "https://m.example/users/a/statuses/1/likes",
                "type": "Collection",
                "totalItems": 12,
            },
            "shares": {
                "id": "https://m.example/users/a/statuses/1/shares",
                "type": "Collection",
                "totalItems": 3,
            },
            "replies": {
                "id": "https://m.example/users/a/statuses/1/replies",
                "type": "Collection",
                "first": {
                    "type": "CollectionPage",
                    "next": "https://m.example/users/a/statuses/1/replies?only_other_accounts=true&page=true",
                    "partOf": "https://m.example/users/a/statuses/1/replies",
                    "items": [],
                },
            },
        });

        let parsed = parse_engagement(&object);

        assert_eq!(parsed.counts.favourites, Some(12), "likes");
        assert_eq!(parsed.counts.reblogs, Some(3), "shares");
        assert_eq!(parsed.counts.replies, None, "no replies total");
        assert_eq!(
            parsed.replies_collection.as_deref(),
            Some("https://m.example/users/a/statuses/1/replies"),
            "the collection that holds it"
        );
    }

    /// Pleroma's default reply limit states the replies total inline.
    #[test]
    fn pleroma_objects_report_replies_only() {
        let object = json!({
            "replies": {
                "id": "https://p.example/objects/abc/replies",
                "type": "OrderedCollection",
                "totalItems": 4,
                "first": {"type": "OrderedCollectionPage", "orderedItems": []},
            },
        });

        let parsed = parse_engagement(&object);

        assert_eq!(parsed.counts.favourites, None, "likes are stripped");
        assert_eq!(parsed.counts.reblogs, None, "shares are stripped");
        assert_eq!(parsed.counts.replies, Some(4), "replies");
        assert_eq!(parsed.replies_collection, None, "nothing left to fetch");
    }

    /// Pleroma with a reply limit of 0 writes the collection's URL alone.
    #[test]
    fn a_bare_replies_url_is_a_collection_to_fetch() {
        let object = json!({"replies": "https://p.example/objects/abc/replies"});

        let parsed = parse_engagement(&object);

        assert_eq!(parsed.counts, RemoteEngagement::default(), "no totals");
        assert_eq!(
            parsed.replies_collection.as_deref(),
            Some("https://p.example/objects/abc/replies"),
            "the bare URL"
        );
    }

    /// `WiredBE` inlines its replies collection without a total.
    #[test]
    fn wired_objects_name_their_replies_collection() {
        let object = json!({
            "replies": {
                "id": "https://w.example/objects/abc/replies",
                "type": "Collection",
                "first": {
                    "type": "CollectionPage",
                    "next": "https://w.example/objects/abc/replies?only_other_accounts=true&page=true",
                    "partOf": "https://w.example/objects/abc/replies",
                    "items": [],
                },
            },
        });

        let parsed = parse_engagement(&object);

        assert_eq!(parsed.counts, RemoteEngagement::default(), "no totals");
        assert_eq!(
            parsed.replies_collection.as_deref(),
            Some("https://w.example/objects/abc/replies"),
            "the object's id"
        );
    }

    /// Anything that is not a non-negative integer is no total.
    #[test]
    fn junk_totals_are_ignored() {
        for junk in [json!("12"), json!(-1), json!(1.5), Value::Null] {
            let object = json!({
                "likes": {"totalItems": junk},
                "shares": {"totalItems": junk},
                "replies": {"totalItems": junk},
            });

            let parsed = parse_engagement(&object);

            assert_eq!(parsed.counts, RemoteEngagement::default(), "{junk}");
            assert_eq!(parsed.replies_collection, None, "no id to fetch: {junk}");
        }
    }

    /// A total past the column's range saturates.
    #[test]
    fn huge_totals_clamp() {
        let collection = json!({"totalItems": 3_000_000_000_u64});

        assert_eq!(total_items(Some(&collection)), Some(i32::MAX), "clamped");
    }
}
