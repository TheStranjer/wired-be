//! A thread-local catalog override for unit tests.

use std::{cell::RefCell, rc::Rc};

use super::{Catalog, Locale};

thread_local! {
    /// The catalog `t` consults before the embedded one, while a guard lives.
    static OVERRIDE: RefCell<Option<Rc<Catalog>>> = const { RefCell::new(None) };
}

/// The installed override on this thread, if any.
pub(super) fn current() -> Option<Rc<Catalog>> {
    OVERRIDE.with(|cell| cell.borrow().clone())
}

/// Restores the previous override when dropped.
#[derive(Debug)]
#[must_use = "dropping the guard removes the test catalog at once"]
pub struct TestCatalogGuard {
    /// The override that was installed before this guard, if any.
    previous: Option<Rc<Catalog>>,
}

impl Drop for TestCatalogGuard {
    /// Puts the earlier override back.
    fn drop(&mut self) {
        let previous = self.previous.take();
        let _installed = OVERRIDE.try_with(|cell| cell.replace(previous));
    }
}

/// Makes `t` read `sources` instead of the embedded catalog on this thread.
///
/// Unit tests use it to check translated output, because the real target
/// files may be empty. The override ends when the returned guard drops.
pub fn install_test_catalog(sources: &[(Locale, &str)]) -> TestCatalogGuard {
    let catalog = Rc::new(Catalog::new(sources));
    let previous = OVERRIDE.with(|cell| cell.replace(Some(catalog)));
    TestCatalogGuard { previous }
}
