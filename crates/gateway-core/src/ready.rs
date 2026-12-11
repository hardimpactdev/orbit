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

use std::future::Future;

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

/// Runs the required listener `name` and exits the process when it ends.
pub async fn supervise<F>(name: &'static str, serve: F)
where
    F: Future,
    F::Output: Ended,
{
    let reason = serve.await.reason();
    fail(name, &reason);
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
}
