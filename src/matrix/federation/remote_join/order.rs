//! Putting events in an order they can be stored in: each after its auth events.
//!
//! An event is checked against the auth events it names, so those must be
//! stored before it. [`auth_order`] sorts a set of events that way.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::matrix::events::builder::Pdu;

/// The events still to place, and what each waits for.
struct Graph {
    /// How many events of the set each event still waits for.
    waiting: HashMap<String, usize>,
    /// For each event, the events that name it as an auth event.
    dependents: HashMap<String, Vec<String>>,
    /// The events that wait for nothing, by depth and ID.
    ready: BTreeSet<(i64, String)>,
    /// The events not placed yet.
    by_id: HashMap<String, Pdu>,
}

impl Graph {
    /// The graph of `events`, whose auth events outside the set are ignored.
    fn new(events: Vec<Pdu>) -> Self {
        let ids: HashSet<String> = events.iter().map(|event| event.event_id.clone()).collect();
        let mut waiting = HashMap::new();
        let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
        for event in &events {
            let needs: HashSet<&String> = event
                .auth_events
                .iter()
                .filter(|id| ids.contains(*id) && **id != event.event_id)
                .collect();
            let _previous: Option<usize> = waiting.insert(event.event_id.clone(), needs.len());
            for need in needs {
                dependents
                    .entry(need.clone())
                    .or_default()
                    .push(event.event_id.clone());
            }
        }
        let ready = events
            .iter()
            .filter(|event| waiting.get(&event.event_id) == Some(&0))
            .map(|event| (event.depth, event.event_id.clone()))
            .collect();
        let by_id = events
            .into_iter()
            .map(|event| (event.event_id.clone(), event))
            .collect();
        Self {
            waiting,
            dependents,
            ready,
            by_id,
        }
    }

    /// Takes the next event that waits for nothing, and frees those that waited for it.
    fn next(&mut self) -> Option<Pdu> {
        loop {
            let (_, id) = self.ready.pop_first()?;
            let Some(event) = self.by_id.remove(&id) else {
                continue;
            };
            self.release(&id);
            return Some(event);
        }
    }

    /// Counts the event `id` as placed for every event that names it.
    fn release(&mut self, id: &str) {
        for dependent in self.dependents.get(id).into_iter().flatten() {
            let Some(count) = self.waiting.get_mut(dependent) else {
                continue;
            };
            *count = count.saturating_sub(1);
            if *count == 0
                && let Some(event) = self.by_id.get(dependent)
            {
                let _new: bool = self.ready.insert((event.depth, dependent.clone()));
            }
        }
    }

    /// The events that could not be placed, which only a cycle leaves, by depth and ID.
    fn leftovers(self) -> Vec<Pdu> {
        let mut rest: Vec<Pdu> = self.by_id.into_values().collect();
        rest.sort_by(|a, b| (a.depth, &a.event_id).cmp(&(b.depth, &b.event_id)));
        rest
    }
}

/// `events` ordered so each comes after the auth events of it that are in the set.
///
/// Events with no order between them go by depth, then ID. An auth event
/// outside the set is ignored: it is stored already or not there at all. A
/// cycle, which a valid room does not have, is cut by putting the events in
/// it last, by depth.
pub(in crate::matrix::federation) fn auth_order(events: Vec<Pdu>) -> Vec<Pdu> {
    let mut graph = Graph::new(events);
    let mut ordered = Vec::new();
    while let Some(event) = graph.next() {
        ordered.push(event);
    }
    ordered.extend(graph.leftovers());
    ordered
}

#[cfg(test)]
mod tests {
    use ruma::CanonicalJsonObject;

    use super::*;
    use crate::matrix::room_version::SupportedRoomVersion;

    /// An event called `id` at `depth` that names `auth` as its auth events.
    fn event(id: &str, depth: i64, auth: &[&str]) -> Pdu {
        Pdu {
            event_id: format!("${id}"),
            room_id: "!room:example.test".to_owned(),
            version: SupportedRoomVersion::V11,
            depth,
            prev_events: Vec::new(),
            auth_events: auth.iter().map(|name| format!("${name}")).collect(),
            json: CanonicalJsonObject::new(),
        }
    }

    /// The names of `events`, in order.
    fn names(events: &[Pdu]) -> Vec<&str> {
        events
            .iter()
            .map(|event| event.event_id.trim_start_matches('$'))
            .collect()
    }

    #[test]
    fn an_event_follows_its_auth_events_whatever_its_depth() {
        let ordered = auth_order(vec![
            event("member", 1, &["create", "levels"]),
            event("levels", 9, &["create"]),
            event("create", 5, &[]),
        ]);

        assert_eq!(
            names(&ordered),
            ["create", "levels", "member"],
            "each after what it names"
        );
    }

    #[test]
    fn events_with_no_order_between_them_go_by_depth_then_id() {
        let ordered = auth_order(vec![
            event("c", 2, &[]),
            event("b", 1, &[]),
            event("a", 2, &[]),
        ]);

        assert_eq!(names(&ordered), ["b", "a", "c"], "depth, then id");
    }

    #[test]
    fn auth_events_outside_the_set_and_self_references_are_ignored() {
        let ordered = auth_order(vec![
            event("second", 2, &["stored_already", "second"]),
            event("first", 1, &["stored_already"]),
        ]);

        assert_eq!(names(&ordered), ["first", "second"], "nothing waits");
    }

    #[test]
    fn a_cycle_is_cut_and_every_event_is_kept() {
        let ordered = auth_order(vec![
            event("tail", 3, &["a"]),
            event("b", 2, &["a"]),
            event("a", 1, &["b"]),
        ]);

        assert_eq!(ordered.len(), 3, "no event is lost");
        assert_eq!(names(&ordered), ["a", "b", "tail"], "cycle by depth");
    }

    #[test]
    fn nothing_in_gives_nothing_out() {
        assert!(auth_order(Vec::new()).is_empty(), "an empty set");
    }
}
