//! Tests of the depth-first order of the walk, and of its pages.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{
    Signed, enc, hierarchy, ids, link, link_ordered, public_room, public_space, quiet_state, signed,
};
use crate::{state::AppState, test_db::TestDb};

/// The root links R1, SS1 and R2; SS1 links SS2, which links R3 and R4.
struct Tree {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The state.
    state: AppState,
    /// Who made the rooms.
    alice: Signed,
    /// The root space.
    root: String,
    /// The root's first child.
    r1: String,
    /// The root's second child, a space.
    ss1: String,
    /// The root's last child.
    r2: String,
    /// The space below `ss1`.
    ss2: String,
    /// The first child of `ss2`.
    r3: String,
    /// The last child of `ss2`.
    r4: String,
}

/// Builds the [`Tree`] for a user named `name`.
async fn tree(name: &str) -> Tree {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, name).await;
    let root = public_space(&state, &alice, "Root").await;
    let r1 = public_room(&state, &alice, "R1").await;
    let ss1 = public_space(&state, &alice, "SS1").await;
    let r2 = public_room(&state, &alice, "R2").await;
    let ss2 = public_space(&state, &alice, "SS2").await;
    let r3 = public_room(&state, &alice, "R3").await;
    let r4 = public_room(&state, &alice, "R4").await;
    for (space, child, order) in [
        (&root, &r1, "1"),
        (&root, &ss1, "2"),
        (&root, &r2, "3"),
        (&ss1, &ss2, "1"),
        (&ss2, &r3, "1"),
        (&ss2, &r4, "2"),
    ] {
        link_ordered(&state, &alice, space, child, order).await;
    }
    Tree {
        _db: db,
        state,
        alice,
        root,
        r1,
        ss1,
        r2,
        ss2,
        r3,
        r4,
    }
}

impl Tree {
    /// The answer for the root with `query` (including its `?`).
    async fn ask(&self, query: &str) -> Value {
        hierarchy(&self.state, &self.alice, &self.root, query, StatusCode::OK).await
    }

    /// The room IDs of every page of the walk with `params`, page by page.
    async fn pages(&self, params: &str) -> Vec<Vec<String>> {
        let mut answer = self.ask(&format!("?{params}")).await;
        let mut pages = vec![ids(&answer)];
        while let Some(token) = answer["next_batch"].as_str().map(str::to_owned) {
            assert!(pages.len() < 10, "the walk ends: {pages:?}");
            answer = self.ask(&format!("?{params}&from={}", enc(&token))).await;
            pages.push(ids(&answer));
        }
        pages
    }
}

#[tokio::test]
async fn a_subspace_is_walked_before_its_next_sibling() {
    let t = tree("hd_order").await;

    let pages = t.pages("limit=50").await;

    assert_eq!(
        pages,
        [[&t.root, &t.r1, &t.ss1, &t.ss2, &t.r3, &t.r4, &t.r2].map(String::clone)]
    );
}

#[tokio::test]
async fn pages_continue_the_depth_first_walk() {
    let t = tree("hd_pages").await;

    let fours = t.pages("limit=4").await;
    let twos = t.pages("limit=2").await;

    assert_eq!(
        fours,
        [
            vec![t.root.clone(), t.r1.clone(), t.ss1.clone(), t.ss2.clone()],
            vec![t.r3.clone(), t.r4.clone(), t.r2.clone()],
        ]
    );
    assert_eq!(
        twos,
        [
            vec![t.root.clone(), t.r1.clone()],
            vec![t.ss1.clone(), t.ss2.clone()],
            vec![t.r3.clone(), t.r4.clone()],
            vec![t.r2.clone()],
        ]
    );
}

#[tokio::test]
async fn max_depth_holds_across_depth_first_pages() {
    let t = tree("hd_depth").await;

    let one = t.pages("max_depth=1&limit=3").await;
    let two = t.pages("max_depth=2&limit=3").await;

    assert_eq!(
        one,
        [
            vec![t.root.clone(), t.r1.clone(), t.ss1.clone()],
            vec![t.r2.clone()],
        ]
    );
    assert_eq!(
        two,
        [
            vec![t.root.clone(), t.r1.clone(), t.ss1.clone()],
            vec![t.ss2.clone(), t.r2.clone()],
        ]
    );
}

#[tokio::test]
async fn suggested_only_walks_the_suggested_links_depth_first() {
    let t = tree("hd_sugg").await;
    let server = &t.state.config.matrix.server_name;
    for (space, child, order) in [
        (&t.root, &t.ss1, "2"),
        (&t.root, &t.r2, "3"),
        (&t.ss1, &t.ss2, "1"),
        (&t.ss2, &t.r4, "2"),
    ] {
        let content = json!({"via": [server], "order": order, "suggested": true});
        link(&t.state, &t.alice, space, child, &content).await;
    }

    let pages = t.pages("suggested_only=true&limit=3").await;

    assert_eq!(
        pages,
        [
            vec![t.root.clone(), t.ss1.clone(), t.ss2.clone()],
            vec![t.r4.clone(), t.r2.clone()],
        ]
    );
}
