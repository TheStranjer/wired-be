//! A `tracing` subscriber for tests that records every event it sees.
//!
//! [`capture()`] runs a closure under a thread-local subscriber and returns the
//! events the closure logged; [`Capture::start`] does the same around an async
//! test, which stays on one thread under the default current-thread runtime.

use std::{
    collections::BTreeMap,
    fmt::Debug,
    sync::{Arc, Mutex, OnceLock},
};

use tracing::{
    Dispatch, Event, Level, Subscriber,
    field::{Field, Visit},
    subscriber::{DefaultGuard, NoSubscriber},
};
use tracing_subscriber::{
    Registry,
    layer::{Context, Layer, SubscriberExt as _},
};

/// One captured `tracing` event.
#[derive(Clone, Debug)]
pub struct Captured {
    /// The event's level.
    pub level: Level,
    /// The event's target.
    pub target: String,
    /// The event's fields by name, values as text; the message is under `message`.
    pub fields: BTreeMap<String, String>,
}

impl Captured {
    /// The value of the field `name`, if the event has it.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }

    /// The field names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.fields.keys().map(String::as_str).collect()
    }
}

/// Collects the fields of one event as text.
struct Fields(
    /// The values by field name.
    BTreeMap<String, String>,
);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let _old: Option<String> = self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let _old: Option<String> = self.0.insert(field.name().to_owned(), value.to_owned());
    }
}

/// A layer that appends every event to a shared list.
struct Recorder(
    /// The list the events go to.
    Arc<Mutex<Vec<Captured>>>,
);

impl<S: Subscriber> Layer<S> for Recorder {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        let captured = Captured {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields: fields.0,
        };
        if let Ok(mut events) = self.0.lock() {
            events.push(captured);
        }
    }
}

/// Two dispatchers that stay registered for the life of the process.
///
/// `tracing` computes a call site's interest from the current thread's
/// dispatcher alone while at most one dispatcher is live. A thread with no
/// recorder that reached a call site first, during another test's capture,
/// then cached it as disabled for every thread. With two permanent
/// dispatchers that shortcut is never taken and every live recorder is asked.
static KEEPALIVE: OnceLock<Vec<Dispatch>> = OnceLock::new();

/// A recording subscriber installed on the current thread until dropped.
#[derive(Debug)]
pub struct Capture {
    /// The events recorded so far, shared with the layer.
    events: Arc<Mutex<Vec<Captured>>>,
    /// Keeps the subscriber installed.
    _guard: DefaultGuard,
}

impl Capture {
    /// Installs the recorder on this thread.
    ///
    /// `tracing` caches whether a call site is enabled, process-wide, from the
    /// subscribers that exist when the call site is first reached. A call site
    /// that another test reached with no subscriber is cached as disabled, so
    /// the cache is rebuilt once this thread's recorder is in place.
    #[must_use]
    pub fn start() -> Self {
        let _kept: &[Dispatch] = KEEPALIVE.get_or_init(|| {
            vec![
                Dispatch::new(NoSubscriber::default()),
                Dispatch::new(NoSubscriber::default()),
            ]
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(Recorder(Arc::clone(&events)));
        let guard = tracing::subscriber::set_default(subscriber);
        tracing_core::callsite::rebuild_interest_cache();
        Self {
            events,
            _guard: guard,
        }
    }

    /// The events recorded so far, oldest first.
    #[must_use]
    pub fn events(&self) -> Vec<Captured> {
        self.events
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |events| events.to_vec())
    }

    /// Uninstalls the recorder and returns every event it recorded, oldest first.
    #[must_use]
    pub fn finish(self) -> Vec<Captured> {
        let events = self.events();
        drop(self);
        events
    }
}

/// Runs `emit` under a recorder and returns what it logged.
#[must_use]
pub fn capture<F: FnOnce()>(emit: F) -> Vec<Captured> {
    let recorder = Capture::start();
    emit();
    recorder.finish()
}
