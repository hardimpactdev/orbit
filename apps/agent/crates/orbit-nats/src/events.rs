//! Record broadcasts and authority changes.
use crate::ids::EnvironmentId;
use serde::{Deserialize, Serialize};

macro_rules! record_events {
    ($($(#[$attr:meta])* $name:ident => $wire:literal),+ $(,)?) => {
        /// Broadcast names shared with the Gateway.
        #[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[non_exhaustive]
        pub enum RecordEventType {
            $( $(#[$attr])* #[doc = concat!("`", $wire, "`")] #[serde(rename = $wire)] $name,)+
        }
        impl RecordEventType {
            /// Gateway wire name.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$name => $wire,)+ }
            }
        }
    };
}
record_events! {
    NodeCreated => "node.created",
    NodeUpdated => "node.updated",
    NodeDeleted => "node.deleted",
    ProjectCreated => "project.created",
    ProjectUpdated => "project.updated",
    ProjectDeleted => "project.deleted",
    InstanceCreated => "instance.created",
    InstanceUpdated => "instance.updated",
    InstanceDeleted => "instance.deleted",
    ProcessCreated => "process.created",
    ProcessStatus => "process.status",
    ProcessDeleted => "process.deleted",
    ScheduleCreated => "schedule.created",
    ScheduleUpdated => "schedule.updated",
    ScheduleDeleted => "schedule.deleted",
    DatabaseCreated => "database.created",
    DatabaseUpdated => "database.updated",
    DatabaseDeleted => "database.deleted",
    FirewallCreated => "firewall.created",
    FirewallDeleted => "firewall.deleted",
    RouteCreated => "route.created",
    RouteUpdated => "route.updated",
    RouteDeleted => "route.deleted",
    DeployStepCreated => "deploy_step.created",
    DeployStepUpdated => "deploy_step.updated",
    DeployStepDeleted => "deploy_step.deleted",
    DeploymentCreated => "deployment.created",
    DeploymentUpdated => "deployment.updated",
    ProcessUsage => "process.usage",
    TaskGroupCreated => "task_group.created",
    TaskGroupUpdated => "task_group.updated",
    TaskCommentCreated => "task_comment.created",
    AgentThreadUpdated => "agent_thread.updated",
    TasksUpdated => "tasks.updated",
    ActivityCreated => "activity.created",
    ActivityUpdated => "activity.updated",
    OperationCreated => "operation.created",
    OperationUpdated => "operation.updated",
    /// Conn environment invalidation reserved for named realtime broadcasts in slice 2.
    ConnEnvironmentUpdated => "conn.environment.updated",
    /// Conn profile invalidation emitted by the Gateway on NATS `PROFILE_NOTICES`.
    ConnProfileUpdated => "conn.profile.updated",
}

/// Record key as emitted by `RecordBroadcast`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum RecordId {
    /// Database identifier.
    Integer(i64),
    /// String identifier.
    String(String),
}

/// `RecordBroadcast` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Broadcast name.
    #[serde(rename = "type")]
    pub event_type: RecordEventType,
    /// Changed record.
    pub id: RecordId,
    /// Gateway timestamp in ATOM format.
    pub at: String,
    /// Record or change notice.
    pub data: serde_json::Value,
}
/// Environment whose cached Conn data needs refreshing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnInvalidation {
    /// Affected environment.
    pub environment_id: EnvironmentId,
}
/// Record with its `JetStream` replay position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequencedEvent {
    /// Stream sequence supplied by `JetStream`.
    pub sequence: u64,
    /// Original broadcast.
    pub event: EventEnvelope,
}
/// Notice that a target's authority has ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityRevokedNotice {
    /// Managed environment whose access changed.
    pub environment_id: EnvironmentId,
    /// Enrolment generation.
    pub generation: u64,
    /// Committed authority revision.
    pub revision: u64,
    /// Removed access edges.
    pub edge_ids: Vec<u64>,
}
/// Notice that a Conn profile's synced settings changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileUpdatedNotice {
    /// Conn profile database identifier.
    pub profile_id: i64,
    /// Monotonic profile version after the change.
    pub version: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_revocation_wire_contract() {
        let wire = serde_json::json!({"environment_id": "lab", "generation": 2, "revision": 7, "edge_ids": [11, 12]});
        let notice: AuthorityRevokedNotice = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(notice).unwrap(), wire);
    }

    #[test]
    fn profile_updated_wire_contract() {
        let wire = serde_json::json!({"profile_id": 1, "version": 2});
        let notice: ProfileUpdatedNotice = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(notice).unwrap(), wire);
    }

    #[test]
    fn gateway_record_names_round_trip() {
        let php = include_str!("../../../../gateway/app/Domain/Broadcasting/RecordEventType.php");
        for wire in php
            .lines()
            .filter(|line| line.trim_start().starts_with("case "))
            .map(|line| {
                line.split_once('\'')
                    .expect("backed enum")
                    .1
                    .strip_suffix("';")
                    .expect("wire string")
            })
        {
            let kind: RecordEventType = serde_json::from_value(wire.into()).expect("event type");
            assert_eq!(serde_json::to_value(kind).expect("wire"), wire);
        }
    }

    #[test]
    fn conn_named_broadcasts_have_their_own_wire_names() {
        for (kind, wire) in [
            (RecordEventType::ConnProfileUpdated, "conn.profile.updated"),
            (
                RecordEventType::ConnEnvironmentUpdated,
                "conn.environment.updated",
            ),
        ] {
            assert_eq!(serde_json::to_value(kind).expect("wire"), wire);
            assert_eq!(
                serde_json::from_value::<RecordEventType>(wire.into()).expect("event"),
                kind
            );
        }
    }
}
