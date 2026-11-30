//! At most one backfill per room, and a bound on how many run at once.
//!
//! A backfill claims its room first: while the claim is held, a second
//! request for the same room does not start another fetch but waits for the
//! first to finish. Across rooms, a backfill also holds a permit for as long
//! as it fetches and persists, so a busy server does not hammer the network
//! and the database with every room at once.

use std::{
    collections::HashSet,
    sync::{Mutex, MutexGuard, PoisonError},
};

use tokio::sync::{Notify, Semaphore, SemaphorePermit};

/// The rooms being backfilled, and the permits that bound how many run at once.
#[derive(Debug)]
pub struct Backfills {
    /// The rooms with a backfill running.
    running: Mutex<HashSet<String>>,
    /// Woken every time a backfill finishes.
    finished: Notify,
    /// One permit per backfill allowed to run at once.
    permits: Semaphore,
}

/// The right to backfill one room, until it is dropped.
#[derive(Debug)]
#[must_use = "the room is free for another backfill as soon as the claim is dropped"]
pub struct Claim<'a> {
    /// Where the claim was made.
    owner: &'a Backfills,
    /// The room it covers.
    room_id: String,
}

impl Backfills {
    /// A gate that lets `concurrency` backfills run at once (at least one).
    #[must_use]
    pub fn new(concurrency: usize) -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            finished: Notify::new(),
            permits: Semaphore::new(concurrency.max(1)),
        }
    }

    /// The set of running rooms, usable even if a holder panicked.
    fn running(&self) -> MutexGuard<'_, HashSet<String>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The claim on `room_id`, or `None` when a backfill of it is already running.
    #[must_use]
    pub fn try_claim(&self, room_id: &str) -> Option<Claim<'_>> {
        let claimed = self.running().insert(room_id.to_owned());
        claimed.then(|| Claim {
            owner: self,
            room_id: room_id.to_owned(),
        })
    }

    /// Whether a backfill of `room_id` is running.
    #[must_use]
    pub fn is_running(&self, room_id: &str) -> bool {
        self.running().contains(room_id)
    }

    /// Returns once no backfill of `room_id` is running; at once if none is.
    pub async fn wait_idle(&self, room_id: &str) {
        loop {
            let finished = self.finished.notified();
            if !self.is_running(room_id) {
                return;
            }
            finished.await;
        }
    }

    /// A permit to run one backfill; waits while the limit is reached.
    ///
    /// `None` only if the gate was closed, which never happens.
    pub async fn permit(&self) -> Option<SemaphorePermit<'_>> {
        self.permits.acquire().await.ok()
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let was_running: bool = self.owner.running().remove(&self.room_id);
        debug_assert!(was_running, "a claim is only made for a room not running");
        self.owner.finished.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::poll;
    use tokio::time::timeout;

    use super::*;

    /// The real-time ceiling on a wait: a failsafe, never a delay.
    const FAILSAFE: Duration = Duration::from_secs(30);

    /// A room is claimed once at a time and is free again when the claim drops.
    #[test]
    fn a_room_is_claimed_once_at_a_time() {
        let gate = Backfills::new(1);
        let claim = gate.try_claim("!a:example.test");
        assert!(claim.is_some(), "the first claim succeeds");
        assert!(gate.is_running("!a:example.test"), "the room is running");
        assert!(
            gate.try_claim("!a:example.test").is_none(),
            "a second claim of the same room is refused"
        );
        assert!(
            gate.try_claim("!b:example.test").is_some(),
            "another room is claimed independently"
        );
        drop(claim);
        assert!(
            !gate.is_running("!a:example.test"),
            "the room is free once the claim is dropped"
        );
        assert!(
            gate.try_claim("!a:example.test").is_some(),
            "and can be claimed again"
        );
    }

    /// Waiting on an idle room returns at once.
    #[tokio::test]
    async fn waiting_on_an_idle_room_returns_at_once() {
        let gate = Backfills::new(1);
        timeout(FAILSAFE, gate.wait_idle("!idle:example.test"))
            .await
            .expect("an idle room does not make a waiter wait");
    }

    /// A waiter is released when the running backfill drops its claim.
    #[tokio::test]
    async fn a_waiter_is_released_when_the_claim_drops() {
        let gate = Backfills::new(1);
        let claim = gate.try_claim("!busy:example.test");
        assert!(claim.is_some(), "the room is claimed");
        let mut waiting = Box::pin(gate.wait_idle("!busy:example.test"));
        assert!(
            poll!(waiting.as_mut()).is_pending(),
            "the waiter waits while the room is running"
        );
        drop(claim);
        timeout(FAILSAFE, waiting)
            .await
            .expect("the waiter is woken when the claim is dropped");
    }

    /// The gate hands out as many permits as it was sized for, and at least one.
    #[tokio::test]
    async fn permits_are_bounded() {
        let gate = Backfills::new(0);
        let first = gate.permit().await;
        assert!(first.is_some(), "a size of zero still allows one backfill");
        let mut second = Box::pin(gate.permit());
        assert!(
            poll!(second.as_mut()).is_pending(),
            "the second backfill waits for the first"
        );
        drop(first);
        let granted = timeout(FAILSAFE, second)
            .await
            .expect("the permit is granted when the first is released");
        assert!(granted.is_some(), "the waiting backfill gets its permit");
        drop(granted);
    }
}
