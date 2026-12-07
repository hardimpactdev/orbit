//! Who calls: the node a request acts as.

use std::future::Future;

tokio::task_local! {
    static CALLER: Caller;
}

/// The node a request acts as: the node whose private address the connection comes from. The Gateway's admission
/// puts it in the extensions of every `/api/v1` request, where an extension's route reads it as an
/// `axum::Extension<Caller>`, and sets it around every MCP tool call, where the tool reads it with
/// [`Caller::current`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller(pub String);

impl Caller {
    /// The node's name.
    pub fn node(&self) -> &str {
        &self.0
    }

    /// Runs `work` with `caller` as the caller [`Caller::current`] answers; without one, it runs `work` as it is.
    pub async fn scope<F: Future>(caller: Option<Self>, work: F) -> F::Output {
        match caller {
            Some(caller) => CALLER.scope(caller, work).await,
            None => work.await,
        }
    }

    /// The caller of the MCP tool call that runs now, if the Gateway knows one.
    pub fn current() -> Option<Self> {
        CALLER.try_with(Clone::clone).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::Caller;

    #[tokio::test]
    async fn a_scope_sets_the_caller_only_inside_it() {
        assert_eq!(Caller::current(), None);
        let inside = Caller::scope(Some(Caller("mac".into())), async { Caller::current() }).await;
        assert_eq!(inside, Some(Caller("mac".into())));
        assert_eq!(Caller::scope(None, async { Caller::current() }).await, None);
        assert_eq!(Caller::current(), None);
    }
}
