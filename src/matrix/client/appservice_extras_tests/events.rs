//! Timestamp massaging, the rate-limit exemption and the application service
//! room directory.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Rig, SERVICE, Setup, rig};
use crate::{
    config::Toggle,
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
};

/// Turns the limiter of `state` on, with one join, message and report a minute.
pub(super) fn limit(state: &mut AppState) {
    let one = RateLimit {
        max: 1,
        window: Duration::from_mins(1),
    };
    let limits: BTreeMap<String, RateLimit> = ["matrix_join", "matrix_message", "matrix_report"]
        .into_iter()
        .map(|name| (name.to_owned(), one))
        .collect();
    let mut config = (*state.config).clone();
    config.rate_limit.limits = limits;
    config.rate_limit.enabled = Toggle::new(true);
    state.rate_limiter = Arc::new(RateLimiter::from_config(&config));
    state.config = Arc::new(config);
}

/// A service's `ts` stamps what it sends and the state it sets.
#[tokio::test]
async fn a_service_sets_the_timestamp() {
    let rig = rig(Setup::Usual).await;
    let room = rig.room(SERVICE, &json!({})).await;
    let text = json!({"msgtype": "m.text", "body": "old news"});
    for (path, body, ts) in [
        ("send/m.room.message/t1?ts=1000", text, 1000),
        ("state/m.room.topic?ts=2000", json!({"topic": "t"}), 2000),
        ("state/m.room.name/?ts=2500", json!({"name": "n"}), 2500),
    ] {
        let path = format!("/v3/rooms/{room}/{path}");
        let answer = rig.ok("PUT", &path, SERVICE, &body).await;
        assert_eq!(rig.stamp(&room, &answer).await, ts, "{path}");
    }
}

/// Every membership change through the state endpoint takes the `ts`.
#[tokio::test]
async fn a_service_sets_the_timestamp_of_memberships() {
    let rig = rig(Setup::Usual).await;
    let room = rig.room(SERVICE, &json!({})).await;
    let ghost = rig.id("_bridge_ghost");
    let member = format!("/v3/rooms/{room}/state/m.room.member/{ghost}");
    let rules = format!("/v3/rooms/{room}/state/m.room.join_rules");
    for (by_ghost, membership, ts) in [
        (false, "invite", 3000),
        (true, "join", 4000),
        (true, "leave", 5000),
        (false, "ban", 6000),
        (false, "leave", 7000),
        (true, "knock", 8000),
        (false, "leave", 9000),
    ] {
        if membership == "knock" {
            let _rules = rig
                .ok("PUT", &rules, SERVICE, &json!({"join_rule": "knock"}))
                .await;
        }
        let acting = if by_ghost {
            format!("user_id={ghost}&")
        } else {
            String::new()
        };
        let path = format!("{member}?{acting}ts={ts}");
        let body = json!({"membership": membership});
        let answer = rig.ok("PUT", &path, SERVICE, &body).await;
        assert_eq!(rig.stamp(&room, &answer).await, ts, "{membership}");
    }
}

/// A user's `ts` is ignored, even a malformed one; a service's bad one is refused.
#[tokio::test]
async fn only_a_service_sets_the_timestamp() {
    let rig = rig(Setup::Usual).await;
    let room = rig
        .room(&rig.alice.bearer, &json!({"preset": "public_chat"}))
        .await;
    let text = json!({"msgtype": "m.text", "body": "now"});
    for (txn, ts) in [("a", "5"), ("b", "junk")] {
        let path = format!("/v3/rooms/{room}/send/m.room.message/{txn}?ts={ts}");
        let sent = rig.ok("PUT", &path, &rig.alice.bearer, &text).await;
        let id = sent["event_id"].as_str().expect("an event");
        let (_, event) = rig.read(&format!("/v3/rooms/{room}/event/{id}")).await;
        let stamped = event["origin_server_ts"].as_i64().expect("a time");
        assert!(stamped > 1_700_000_000_000, "{ts}: {stamped}");
    }
    let topic = format!("/v3/rooms/{room}/state/m.room.topic?ts=5");
    let set = rig
        .ok("PUT", &topic, &rig.alice.bearer, &json!({"topic": "t"}))
        .await;
    let id = set["event_id"].as_str().expect("an event");
    let (_, event) = rig.read(&format!("/v3/rooms/{room}/event/{id}")).await;
    assert!(event["origin_server_ts"].as_i64() > Some(5), "{event}");
    let own = rig.room(SERVICE, &json!({})).await;
    for ts in ["junk", "-1", "9007199254740992"] {
        let path = format!("/v3/rooms/{own}/send/m.room.message/{ts}?ts={ts}");
        let (status, answer) = rig.call("PUT", &path, SERVICE, &text).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ts}: {answer}");
        assert_eq!(answer["errcode"], "M_INVALID_PARAM", "{answer}");
    }
}

/// Only `rate_limited: false` lifts the per-user limits; users keep theirs.
#[tokio::test]
async fn only_an_unlimited_service_skips_the_limits() {
    for (flag, exempt) in [(Some(false), true), (Some(true), false), (None, false)] {
        let rig = rig(Setup::Limited(flag)).await;
        let want = if exempt {
            StatusCode::OK
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        let _room = rig.room(SERVICE, &json!({})).await;
        let (status, answer) = rig
            .call("POST", "/v3/createRoom", SERVICE, &json!({}))
            .await;
        assert_eq!(status, want, "{flag:?}: {answer}");

        let report = "/v3/rooms/!none:example.test/report";
        let reason = json!({"reason": "spam"});
        let (first, missing) = rig.call("POST", report, SERVICE, &reason).await;
        assert_eq!(first, StatusCode::NOT_FOUND, "{missing}");
        let (second, repeated) = rig.call("POST", report, SERVICE, &reason).await;
        let reported = if exempt { StatusCode::NOT_FOUND } else { want };
        assert_eq!(second, reported, "{flag:?}: {repeated}");

        let _own = rig.room(&rig.alice.bearer, &json!({})).await;
        let (limited, refusal) = rig
            .call("POST", "/v3/createRoom", &rig.alice.bearer, &json!({}))
            .await;
        assert_eq!(limited, StatusCode::TOO_MANY_REQUESTS, "user: {refusal}");
    }
}

/// The room IDs `/publicRooms` lists for `body`, sorted.
async fn listed(rig: &Rig, body: &Value) -> Vec<String> {
    let answer = rig
        .ok("POST", "/v3/publicRooms", &rig.alice.bearer, body)
        .await;
    let mut ids: Vec<String> = answer["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .filter_map(|room| room["room_id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids
}

/// A service lists rooms under its networks, and `publicRooms` filters by them.
#[tokio::test]
async fn a_service_publishes_rooms_under_its_networks() {
    let rig = rig(Setup::Usual).await;
    let main = rig.room(SERVICE, &json!({"visibility": "public"})).await;
    let bridged = rig.room(SERVICE, &json!({})).await;
    let path = format!("/v3/directory/list/appservice/irc/{bridged}");
    let _published = rig
        .ok("PUT", &path, SERVICE, &json!({"visibility": "public"}))
        .await;

    let irc = json!({"third_party_instance_id": "bridge|irc"});
    let mut both = [main.clone(), bridged.clone()];
    both.sort();
    assert_eq!(listed(&rig, &json!({})).await, [main]);
    assert_eq!(listed(&rig, &irc).await, [bridged]);
    assert_eq!(
        listed(&rig, &json!({"include_all_networks": true})).await,
        both
    );
    let other = json!({"third_party_instance_id": "bridge|xmpp"});
    assert!(listed(&rig, &other).await.is_empty(), "another network");
    let clash = json!({"include_all_networks": true, "third_party_instance_id": "bridge|irc"});
    let (status, answer) = rig
        .call("POST", "/v3/publicRooms", &rig.alice.bearer, &clash)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

    let _removed = rig
        .ok("PUT", &path, SERVICE, &json!({"visibility": "private"}))
        .await;
    assert!(listed(&rig, &irc).await.is_empty(), "taken off");
}

/// The list is for services, known rooms and the two visibilities.
#[tokio::test]
async fn the_network_list_refuses_the_rest() {
    let rig = rig(Setup::Usual).await;
    let room = rig.room(SERVICE, &json!({})).await;
    let known = format!("/v3/directory/list/appservice/irc/{room}");
    let unknown = "/v3/directory/list/appservice/irc/!none:example.test";
    let public = json!({"visibility": "public"});
    for (path, bearer, body, want) in [
        (
            known.as_str(),
            rig.alice.bearer.as_str(),
            public.clone(),
            StatusCode::FORBIDDEN,
        ),
        (unknown, SERVICE, public, StatusCode::NOT_FOUND),
        (
            known.as_str(),
            SERVICE,
            json!({"visibility": "hidden"}),
            StatusCode::BAD_REQUEST,
        ),
        (known.as_str(), SERVICE, json!({}), StatusCode::BAD_REQUEST),
    ] {
        let (status, answer) = rig.call("PUT", path, bearer, &body).await;
        assert_eq!(status, want, "{path} {body}: {answer}");
    }
}
