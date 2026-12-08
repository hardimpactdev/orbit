use std::cell::RefCell;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use orbit_proto::{ActionError, rpc};

thread_local! {
    static SIGNAL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

pub(super) fn scope(signal: Arc<AtomicBool>) -> Scope {
    SIGNAL.replace(Some(signal));
    Scope
}

pub(super) struct Scope;

impl Drop for Scope {
    fn drop(&mut self) {
        SIGNAL.replace(None);
    }
}

/// Check only between steps that leave the node in a recoverable state.
pub(super) fn checkpoint() -> Result<(), ActionError> {
    let cancelled = SIGNAL.with(|signal| {
        signal
            .borrow()
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire))
    });
    if cancelled {
        Err(rpc::cancelled())
    } else {
        Ok(())
    }
}
