//! The Gateway's required NATS listeners.
//!
//! Each listener subscribes during boot, before the Gateway opens the NATS auth callout: an agent admitted by the
//! callout must never get `NoResponders` from a subject the Gateway is still about to serve. [`ReadySubscribers`]
//! collects listeners whose subscriptions are already made, flushes them to the server once, and starts each under
//! [`supervise`].
//!
//! A required listener only ends when its subscription or consumer ends. A failed message is the listener's own to log
//! and settle. When a subscription ends, the Gateway would keep answering HTTP while that feature stays broken, so the
//! process exits and the service manager starts it again.

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures::FutureExt as _;
use futures::future::BoxFuture;

/// Listeners whose subscriptions are made, waiting to start together.
#[must_use = "listeners only serve once started"]
pub struct ReadySubscribers {
    nats: async_nats::Client,
    listeners: Vec<(&'static str, BoxFuture<'static, String>)>,
}

impl ReadySubscribers {
    pub fn new(nats: &async_nats::Client) -> Self {
        Self {
            nats: nats.clone(),
            listeners: Vec::new(),
        }
    }

    /// Adds the listener `name`. Its subscription must already be made; `serve` reads it.
    pub fn listen<F>(&mut self, name: &'static str, serve: F)
    where
        F: Future + Send + 'static,
        F::Output: Ended,
    {
        self.listeners
            .push((name, Box::pin(async move { serve.await.reason() })));
    }

    /// The names of the listeners added so far.
    pub fn names(&self) -> Vec<&'static str> {
        self.listeners.iter().map(|(name, _)| *name).collect()
    }

    /// Flushes the subscriptions to the NATS server, so it routes their subjects, and starts each listener under
    /// [`supervise`].
    ///
    /// # Errors
    ///
    /// Returns the NATS error when the flush fails. No listener starts then.
    pub async fn start(self) -> anyhow::Result<()> {
        self.nats.flush().await?;
        for (name, serve) in self.listeners {
            laravel::task::spawn(supervise(name, serve));
        }
        Ok(())
    }
}

/// What a required listener's future answers when it ends.
pub trait Ended {
    /// Why the listener ended.
    fn reason(self) -> String;
}

impl Ended for () {
    fn reason(self) -> String {
        "the subscription ended".into()
    }
}

impl Ended for anyhow::Result<()> {
    fn reason(self) -> String {
        match self {
            Ok(()) => ().reason(),
            Err(error) => format!("{error:#}"),
        }
    }
}

impl Ended for String {
    fn reason(self) -> String {
        self
    }
}

/// Runs the required listener `name` and reports why it ended to `on_end`. Catches unwind panics
/// so a panicking listener is logged and handled rather than silently swallowed inside a detached
/// task.
async fn supervise_with<F, R>(
    name: &'static str,
    serve: F,
    on_end: impl FnOnce(&str, &str) -> R,
) -> R
where
    F: Future,
    F::Output: Ended,
{
    let reason = match AssertUnwindSafe(serve).catch_unwind().await {
        Ok(ended) => ended.reason(),
        Err(payload) => format!("listener panicked: {}", panic_message(payload.as_ref())),
    };
    on_end(name, &reason)
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Runs the required listener `name` and exits the process when it ends or panics.
pub async fn supervise<F>(name: &'static str, serve: F)
where
    F: Future,
    F::Output: Ended,
{
    supervise_with(name, serve, |name, reason| fail(name, reason)).await
}

/// Logs that the required listener `name` ended and exits, so the service manager starts the Gateway again.
pub fn fail(name: &str, reason: &str) -> ! {
    tracing::error!(
        listener = name,
        reason,
        "required NATS listener ended; exiting so the Gateway restarts"
    );
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listener_reports_why_it_ended() {
        assert_eq!(().reason(), "the subscription ended");
        assert_eq!(Ok(()).reason(), "the subscription ended");
        let failed: anyhow::Result<()> =
            Err(anyhow::anyhow!("consumer deleted").context("Conn observations"));
        assert_eq!(failed.reason(), "Conn observations: consumer deleted");
    }

    #[tokio::test]
    async fn listeners_wait_until_started() {
        let state = crate::AppState::offline().await;
        let mut ready = ReadySubscribers::new(&state.nats);
        ready.listen("first", async {});
        ready.listen("second", async { anyhow::Ok(()) });
        assert_eq!(ready.names(), ["first", "second"]);
    }

    #[tokio::test]
    async fn supervise_surfaces_a_panicking_listener() {
        use std::sync::{Arc, Mutex};

        async fn panic_str(message: &'static str) {
            panic!("{message}");
        }

        async fn panic_string(detail: usize) {
            panic!("unexpected state {detail}");
        }

        let reported: Arc<Mutex<Vec<(String, String)>>> = Arc::default();

        let log = Arc::clone(&reported);
        tokio::spawn(supervise_with(
            "receipt consumer",
            panic_str("boom"),
            move |name, reason| {
                log.lock()
                    .unwrap()
                    .push((name.to_owned(), reason.to_owned()));
            },
        ))
        .await
        .expect("panic is caught by supervise instead of silently aborting the detached task");

        let log = Arc::clone(&reported);
        tokio::spawn(supervise_with(
            "auth callout",
            panic_string(42),
            move |name, reason| {
                log.lock()
                    .unwrap()
                    .push((name.to_owned(), reason.to_owned()));
            },
        ))
        .await
        .expect("formatted panic is caught by supervise");

        assert_eq!(
            *reported.lock().unwrap(),
            [
                ("receipt consumer".into(), "listener panicked: boom".into()),
                (
                    "auth callout".into(),
                    "listener panicked: unexpected state 42".into()
                ),
            ]
        );
    }
}
