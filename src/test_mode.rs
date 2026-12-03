//! Whether this process is running GPUI tests.
//!
//! `test-support` and `leak-detection` are features, and cargo unifies features: a build that shares
//! one `gpui` library between an application and tests compiles them into the application too. So they
//! only add code. Whatever behaves differently in a test starts here, when a test dispatcher exists.

use std::sync::atomic::{AtomicBool, Ordering};

static TEST_DISPATCHER_CREATED: AtomicBool = AtomicBool::new(false);

/// Called by the test dispatcher as it is created.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn enter() {
    TEST_DISPATCHER_CREATED.store(true, Ordering::Release);
}

/// True in GPUI's own unit tests, and in any process that has created a test dispatcher.
pub(crate) fn active() -> bool {
    cfg!(test) || TEST_DISPATCHER_CREATED.load(Ordering::Acquire)
}
