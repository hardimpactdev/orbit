use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::Pending;

/// The Hub's per-request task guard, behind [`TaskGuardClient`] on a node.
pub trait TaskGuards: Send + Sync {
    /// The Hub's decision for one model request, or discovery when `model` is `None`.
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision>;
}

/// The Core NATS subject for a node's per-request task guard checks.
pub fn task_guard_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.ai_router_task_guard")
}

/// The model policy and optional lifetime request budget of an Instance.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskGuard {
    /// Exact model IDs. An empty set denies every model.
    pub allowed_models: BTreeSet<String>,
    /// Total admitted model requests over the lifetime of the guard.
    pub max_requests: Option<u64>,
}

/// Checks a model request, or reads the model allowlist for discovery.
#[derive(Debug, Serialize, Deserialize)]
pub struct TaskGuardRequest {
    /// The Instance authenticated by the node forwarder.
    pub instance_id: i64,
    /// None for discovery, which does not consume quota.
    pub model: Option<String>,
}

/// Hub decision sent to the node before it starts a model request.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskGuardDecision {
    /// The request can proceed.
    Allow,
    /// Limit discovery to these models.
    Filter {
        /// Exact IDs to show in the model catalog.
        models: BTreeSet<String>,
    },
    /// The model is outside the task's allowlist.
    ModelDenied,
    /// The task has reached its request limit.
    QuotaExceeded,
    /// The Instance does not belong to this node or has been removed.
    InstanceDenied,
    /// The Hub could not verify the guard or reserve quota.
    Unavailable,
}

/// The node's authenticated connection to the Hub's task guard responder.
#[derive(Debug)]
pub struct TaskGuardClient {
    client: async_nats::Client,
    subject: String,
}

impl TaskGuardClient {
    /// Uses the node's existing NATS connection and its own request subject.
    pub fn new(client: async_nats::Client, prefix: &str, node: &str) -> Self {
        Self {
            client,
            subject: task_guard_subject(prefix, node),
        }
    }

    async fn decide(&self, container: &str, model: Option<&str>) -> TaskGuardDecision {
        let Some(instance_id) = container
            .strip_prefix("instance-")
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0 && container == format!("instance-{id}"))
        else {
            return TaskGuardDecision::InstanceDenied;
        };
        let request = TaskGuardRequest {
            instance_id,
            model: model.map(str::to_owned),
        };
        let Ok(payload) = serde_json::to_vec(&request) else {
            return TaskGuardDecision::Unavailable;
        };
        match self
            .client
            .request(self.subject.clone(), payload.into())
            .await
        {
            Ok(reply) => {
                serde_json::from_slice(&reply.payload).unwrap_or(TaskGuardDecision::Unavailable)
            }
            Err(_) => TaskGuardDecision::Unavailable,
        }
    }
}

impl TaskGuards for TaskGuardClient {
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        Box::pin(self.decide(container, model))
    }
}
