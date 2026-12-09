use std::cell::RefCell;
use std::sync::Arc;

use orbit_incus::OutputCancel;
use orbit_proto::{ActionError, rpc};

thread_local! {
    static SIGNAL: RefCell<Option<Arc<OutputCancel>>> = const { RefCell::new(None) };
}

pub(super) fn scope(signal: Arc<OutputCancel>) -> Scope {
    SIGNAL.replace(Some(signal));
    Scope
}

pub(super) struct Scope;

pub(super) fn signal() -> Option<Arc<OutputCancel>> {
    SIGNAL.with(|signal| signal.borrow().clone())
}

impl Drop for Scope {
    fn drop(&mut self) {
        SIGNAL.replace(None);
    }
}

/// Check only between steps that leave the node in a recoverable state.
pub(super) fn checkpoint() -> Result<(), ActionError> {
    let cancelled =
        SIGNAL.with(|signal| signal.borrow().as_ref().is_some_and(|s| s.is_cancelled()));
    if cancelled {
        Err(rpc::cancelled())
    } else {
        Ok(())
    }
}
