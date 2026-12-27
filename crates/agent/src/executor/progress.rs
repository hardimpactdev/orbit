//! Phase progress of a running whole action. The bus sets a reporter on the blocking thread that runs an order; an
//! action reports each phase through [`report`]. Without a reporter (a test, a direct dispatch) a report goes nowhere.

use std::cell::RefCell;

use orbit_proto::Progress;

/// Where one order's phase reports go.
pub type Sink = Box<dyn Fn(Progress) + Send>;

thread_local! {
    static SINK: RefCell<Option<(String, Sink)>> = const { RefCell::new(None) };
}

/// Sets the reporter of `order` on this thread until the guard drops.
pub fn scope(order: &str, sink: Sink) -> Scope {
    SINK.with(|s| *s.borrow_mut() = Some((order.to_owned(), sink)));
    Scope(())
}

/// Clears this thread's reporter when dropped.
pub struct Scope(());

impl Drop for Scope {
    fn drop(&mut self) {
        SINK.with(|s| *s.borrow_mut() = None);
    }
}

/// The id of the order this thread runs, `None` without a reporter.
pub fn order() -> Option<String> {
    SINK.with(|s| s.borrow().as_ref().map(|(order, _)| order.clone()))
}

/// Reports one phase of the order this thread runs. `detail` never holds a secret.
pub fn report(phase: &str, state: &str, seconds: Option<f64>, detail: Option<&str>) {
    SINK.with(|s| {
        if let Some((order, sink)) = s.borrow().as_ref() {
            sink(Progress {
                order: order.clone(),
                phase: phase.to_owned(),
                state: state.to_owned(),
                seconds,
                detail: detail.map(str::to_owned),
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn reports_reach_the_scoped_sink_only() {
        report("lost", "running", None, None);
        let seen = Arc::new(Mutex::new(Vec::new()));
        {
            let seen = Arc::clone(&seen);
            let _scope = scope(
                "op.0",
                Box::new(move |p| seen.lock().expect("seen").push(p)),
            );
            report("container", "done", Some(1.5), None);
            assert_eq!(order().as_deref(), Some("op.0"));
        }
        assert_eq!(order(), None);
        report("after", "running", None, None);
        let seen = seen.lock().expect("seen");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].order, "op.0");
        assert_eq!(seen[0].phase, "container");
        assert_eq!(seen[0].seconds, Some(1.5));
    }
}
