//! The provider CLIs the Hub approves for each machine: one record that only the provider rollout changes.
//!
//! Core YAML names what a merge approved. It reaches a machine when the rollout moves this record, one step at a time:
//! the first machine proves a new set while every other machine keeps the last proven one. Every converge, role install,
//! template refresh and task start reads the record, so none of them brings a machine ahead of the rollout or undoes a
//! restore.
//!
//! Until the Hub knows what the fleet ran before it kept this record, the set is unknown ([`Approval::clis`] is `None`)
//! and no order carries one: every machine keeps the CLIs it has.

use orbit_proto::provider_cli::ApprovedSet;
use serde::{Deserialize, Serialize};

use super::{Result, sql, tools::Release};

/// The machine that proves a set before the rest of the fleet gets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct First {
    pub node: String,
    pub clis: ApprovedSet,
}

/// An AI Router Tool's version and pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Router {
    pub tool: i64,
    pub version: Option<String>,
    pub release: Release,
}

/// What a stopped rollout puts back: the versions the fleet ran before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previous {
    pub clis: ApprovedSet,
    /// Each AI Router Tool as it was.
    pub routers: Vec<Router>,
    /// The rollout's messages came back, so the versions it brought are good ones for a later rollout to go back to.
    #[serde(default)]
    pub proven: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    /// The set of every machine but [`Self::first`]'s, and of every Mac template. `None` until the fleet's baseline is
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clis: Option<ApprovedSet>,
    /// A person was asked about a baseline the machines' reports cannot tell.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<First>,
    /// Kept from a rollout's start to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    /// A rollout has reached the whole fleet. From then on a Mac template needs evidence that it holds
    /// [`Self::clis`].
    #[serde(default)]
    pub rolled_out: bool,
    /// The digest of the versions a rollout stopped on. They are not tried again until Core YAML names others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl Approval {
    /// The record of a Hub that no machine ran under before: its own Core YAML is the baseline.
    #[must_use]
    pub fn new_fleet() -> Self {
        Self {
            clis: Some(ApprovedSet::core()),
            ..Self::default()
        }
    }

    /// The set `node` should hold and run now.
    #[must_use]
    pub fn of(&self, node: &super::Node) -> Option<ApprovedSet> {
        let set = self
            .first
            .as_ref()
            .filter(|first| first.node == node.name)
            .map(|first| &first.clis)
            .or(self.clis.as_ref())?
            .clone();
        Some(if node.is_linux_arm64() {
            set
        } else {
            set.without_linux_arm64()
        })
    }

    /// Mac templates always follow the fleet, even during a canary.
    #[must_use]
    pub fn mac_clis(&self) -> Option<ApprovedSet> {
        self.clis.clone().map(ApprovedSet::without_linux_arm64)
    }

    /// The set a new task VM's template must be verified for, once a rollout has reached the templates.
    #[must_use]
    pub fn template_digest(&self) -> Option<String> {
        self.mac_clis()
            .filter(|_| self.rolled_out)
            .map(|set| set.digest())
    }
}

/// The record. The migration that made the table also wrote it.
pub async fn load() -> Result<Approval> {
    let record: String = sql("SELECT record FROM provider_approval WHERE id = 1")?
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("the approved provider CLIs are not recorded"))?;
    serde_json::from_str(&record)
        .map_err(|e| laravel::Error::msg(format!("the approved provider CLIs: {e}")))
}

pub async fn store(approval: &Approval) -> Result<()> {
    let record = serde_json::to_string(approval)
        .map_err(|e| laravel::Error::msg(format!("the approved provider CLIs: {e}")))?;
    sql("UPDATE provider_approval SET record = ?1 WHERE id = 1")?
        .bind(record)
        .statement()
        .await?;
    Ok(())
}

/// The set `node` should hold and run now ([`Approval::of`]).
pub async fn of(node: &str) -> Result<Option<ApprovedSet>> {
    let Some(record) = super::get_node(node).await? else {
        return Ok(None);
    };
    Ok(load().await?.of(&record))
}

/// The step an Operation records before it sends `node` provider CLIs outside a `node.converge`, with the node's name.
const SENT: &str = "provider-clis-sent";
const SETTLED: &str = "provider-clis-settled";

/// Records that the current Operation sends `node` its provider CLIs, until [`settled`].
pub async fn sent(node: &str) -> std::result::Result<(), String> {
    crate::operations::record_step(SENT, &serde_json::json!(node)).await
}

/// Records that the order [`sent`] announced has its answer.
pub async fn settled(node: &str) -> std::result::Result<(), String> {
    crate::operations::record_step(SETTLED, &serde_json::json!(node)).await
}

/// Whether an open Operation may still change `node`'s provider CLIs, whatever the node reported last.
pub async fn changing(node: &str) -> Result<bool> {
    if super::has_running_node_operation(node).await? {
        return Ok(true);
    }
    Ok(sql("SELECT 1 FROM operations o JOIN operation_steps s ON s.operation = o.id
         WHERE o.status IN ('queued', 'running') AND s.step LIKE '%' || ?2 AND json_extract(s.result, '$') = ?1
           AND NOT EXISTS (SELECT 1 FROM operation_steps d WHERE d.operation = o.id
                 AND d.step = replace(s.step, ?2, ?3))
         LIMIT 1")?
    .bind(node)
    .bind(SENT)
    .bind(SETTLED)
    .scalar::<i64>()
    .await?
    .is_some())
}
