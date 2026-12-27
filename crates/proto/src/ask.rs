//! What a node tells or asks the Hub over the message bus. Each is a call on `hub.<name>.<node>`
//! ([`orbit_bus_proto::fleet::to_hub`]), answered once the Hub took it. The bus checks who the node is.
//!
//! Every report holds the whole state and replaces the one before, and every answer holds the whole setting. So nothing is
//! queued or kept in between: a node reports and asks again when it connects, when the Hub came back, and on a change.

/// The node's whole [`crate::state::NodeState`].
pub const STATE: &str = "state";
/// One [`crate::Progress`] of a running order. The result repeats it, so nothing depends on this one.
pub const PROGRESS: &str = "progress";
/// The newest [`crate::conn::Observation`] of one chat.
pub const CHAT: &str = "chat";
/// One ended [`crate::ScheduleRun`]. The node keeps it until the Hub answered.
pub const SCHEDULE_RUN: &str = "schedule-run";
/// One [`crate::PowerNotice`], or the question whether an Instance may sleep.
pub const POWER: &str = "power";
/// One [`crate::bulk::Request`].
pub const BULK: &str = "bulk";
/// One [`crate::github_credentials::Request`].
pub const GITHUB_CREDENTIAL: &str = "github-credential";
/// The [`crate::egress::Policy`] of the node.
pub const EGRESS: &str = "egress";
/// The [`crate::websocket_apps::Registry`].
pub const WEBSOCKET_APPS: &str = "websocket-apps";
/// The Instances whose chats the node follows ([`crate::conn::Inventory`]).
pub const CONN_INVENTORY: &str = "conn-inventory";
/// Every Instance the Hub records on the node ([`crate::instance_inventory`]).
pub const INSTANCES: &str = "instances";
/// What a Mac's settings should be ([`crate::managed`]).
pub const MANAGED: &str = "managed";
/// Who may use the AI router on the node, and its key.
pub const MODEL_ACCESS: &str = "model-access";
/// The credential of one Instance for the AI router.
pub const MODEL_CREDENTIAL: &str = "model-credential";
