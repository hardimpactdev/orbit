//! The Tasks report on the node that runs Metrics ([`orbit_proto::task_insights`]).
//!
//! [`facts`] keeps the node's copy of the task facts that the Hub sends, and [`report`] computes the answer from it. The Hub
//! has the history and the access rules, and this node has all of the arithmetic.

mod facts;
mod report;

pub use facts::Store;
