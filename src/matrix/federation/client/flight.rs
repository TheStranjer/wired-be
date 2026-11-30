//! Single-flight: concurrent callers of one job share one run of it.
//!
//! Remote media is fetched through this, so a hundred clients asking for the
//! same file at once cost one federation request.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, PoisonError},
};

use tokio::sync::OnceCell;

/// The cells of the jobs running now, by key.
type Cells<T> = HashMap<String, Arc<OnceCell<T>>>;

/// The jobs running now, by key.
#[derive(Debug)]
pub struct Flights<T> {
    /// The cell each running job's outcome is put in.
    cells: Mutex<Cells<T>>,
}

impl<T> Default for Flights<T> {
    fn default() -> Self {
        Self {
            cells: Mutex::default(),
        }
    }
}

impl<T: Clone + Send + Sync> Flights<T> {
    /// Runs `work` unless a job with `key` is already running, and returns its outcome.
    ///
    /// Callers that arrive while one runs wait for it and get a clone of its
    /// outcome; their own `work` is dropped unrun. The job is forgotten once
    /// it ends, so a later call runs again. If the caller running the job
    /// goes away, a waiting caller runs its own `work` in its place.
    pub async fn share<F>(&self, key: &str, work: F) -> T
    where
        F: Future<Output = T> + Send,
    {
        let cell = {
            let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(cells.entry(key.to_owned()).or_default())
        };
        let outcome = cell.get_or_init(|| work).await.clone();
        let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
        if cells
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            let ended = cells.remove(key);
            drop(ended);
        }
        drop(cells);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A job that counts its runs, yields once so the others can join it, and answers `value`.
    async fn counted(runs: &AtomicUsize, value: u32) -> u32 {
        let _earlier = runs.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        value
    }

    /// Callers of one key at once share one run, and a later call runs again.
    #[tokio::test]
    async fn concurrent_callers_share_one_run() {
        let flights = Flights::<u32>::default();
        let runs = AtomicUsize::new(0);

        let (first, second, third) = tokio::join!(
            flights.share("k", counted(&runs, 1)),
            flights.share("k", counted(&runs, 2)),
            flights.share("k", counted(&runs, 3)),
        );
        let after = flights.share("k", counted(&runs, 4)).await;

        assert_eq!(
            (first, second, third),
            (1, 1, 1),
            "all get the first job's outcome"
        );
        assert_eq!(after, 4, "a finished job is not reused");
        assert_eq!(runs.load(Ordering::SeqCst), 2, "one run, then one more");
    }

    /// Different keys do not wait for each other.
    #[tokio::test]
    async fn different_keys_run_separately() {
        let flights = Flights::<u32>::default();
        let runs = AtomicUsize::new(0);

        let (one, two) = tokio::join!(
            flights.share("a", counted(&runs, 1)),
            flights.share("b", counted(&runs, 2)),
        );

        assert_eq!((one, two), (1, 2), "each its own outcome");
        assert_eq!(runs.load(Ordering::SeqCst), 2, "two runs");
    }
}
