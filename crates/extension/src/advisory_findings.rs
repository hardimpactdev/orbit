//! What Tasks knows of the public advisories that affect a package which a node's Tool Manager told of.

use futures::future::BoxFuture;
use serde_json::Value;

use crate::{Host, HostResult};

/// Reads the findings that Tasks keeps. It asks no node and starts nothing.
pub trait AdvisoryFindings: Send + Sync + 'static {
    /// The findings on its node that name the Tool or package `tool_id`, as `tool:show` has them. `None` while Tasks is disabled.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the findings cannot be read.
    fn of_tool<'a>(
        &'a self,
        host: &'a dyn Host,
        tool_id: i64,
    ) -> BoxFuture<'a, HostResult<Option<Value>>>;
}
