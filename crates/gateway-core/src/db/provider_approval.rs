//! The provider CLIs the Hub approves for each machine: one record that only the provider rollout changes.
//!
//! Core YAML names what a merge approved. It reaches a machine when the rollout moves this record, one step at a time:
//! the first machine proves a new set while every other machine keeps the last proven one. Every converge, role install,
//! template refresh and task start reads the record, so none of them brings a machine ahead of the rollout or undoes a
//! restore.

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    /// The set of every machine but [`Self::first`]'s, and of every Mac template.
    pub clis: ApprovedSet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<First>,
    /// Kept from a rollout's start to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    /// A rollout has set [`Self::clis`]. From then on a Mac template needs evidence that it holds the set.
    #[serde(default)]
    pub rolled_out: bool,
    /// The digest of the versions a rollout stopped on. They are not tried again until Core YAML names others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl Approval {
    /// The record of a Hub no rollout ran on yet.
    #[must_use]
    pub fn first() -> Self {
        Self {
            clis: ApprovedSet::core(),
            first: None,
            previous: None,
            rolled_out: false,
            stopped: None,
        }
    }

    /// The set `node` should hold and run now.
    #[must_use]
    pub fn of(&self, node: &str) -> &ApprovedSet {
        self.first
            .as_ref()
            .filter(|first| first.node == node)
            .map_or(&self.clis, |first| &first.clis)
    }

    /// The set a new task VM's template must be verified for, once a rollout has reached the templates.
    #[must_use]
    pub fn templates(&self) -> Option<&ApprovedSet> {
        self.rolled_out.then_some(&self.clis)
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
pub async fn of(node: &str) -> Result<ApprovedSet> {
    Ok(load().await?.of(node).clone())
}
