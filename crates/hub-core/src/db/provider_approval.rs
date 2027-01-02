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

    /// The proven fleet set for `node`, ignoring any canary override in [`Self::first`].
    #[must_use]
    pub fn fleet_of(&self, node: &super::Node) -> Option<ApprovedSet> {
        let set = self.clis.as_ref()?.clone();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use orbit_proto::role_settings::LinuxArchitecture;

    async fn upgrade() {
        db::sql(
            "DELETE FROM migrations WHERE migration = '2026_12_30_120000_provider_approval_arm64'",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        laravel::db::migrate().await.unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn arm_downloads_follow_the_proven_set_while_a_newer_canary_waits(
        _app: laravel::Application,
    ) {
        let full: ApprovedSet =
            serde_json::from_str(include_str!("../../database/provider-approval-arm64.json"))
                .unwrap();
        full.validate().unwrap();
        assert!(
            full.releases()
                .iter()
                .all(|(_, release)| release.linux_arm64.is_some())
        );
        let pair = full.clone().without_linux_arm64();
        assert_eq!(
            pair.digest(),
            "bbbf3d3f61812eaf3561887aba4538ab38fe0764da791d9c9af2029e4c77673c"
        );
        let mut other = pair.clone();
        other.grok.linux_x64.sha256 = "ab".repeat(32);
        let mut expected = Approval {
            clis: Some(pair.clone()),
            first: Some(First {
                node: "canary".into(),
                clis: other,
            }),
            previous: Some(Previous {
                clis: pair.clone(),
                routers: vec![],
                proven: false,
            }),
            rolled_out: true,
            ..Approval::default()
        };
        store(&expected).await.unwrap();
        upgrade().await;
        expected.clis = Some(full.clone());
        expected.previous.as_mut().unwrap().clis = full.clone();
        let upgraded = load().await.unwrap();
        assert_eq!(upgraded, expected);
        assert_eq!(upgraded.template_digest(), Some(pair.digest()));
        db::insert_node("web", "10.0.0.5", &[], chrono::Utc::now())
            .await
            .unwrap();
        let mut node = db::get_node("web").await.unwrap().unwrap();
        node.platform = "linux".into();
        assert_eq!(upgraded.of(&node), Some(pair.clone()));
        node.settings.linux_architecture = Some(LinuxArchitecture::Aarch64);
        assert_eq!(upgraded.of(&node), Some(full.clone()));

        expected.first.as_mut().unwrap().clis = pair;
        store(&expected).await.unwrap();
        upgrade().await;
        expected.first.as_mut().unwrap().clis = full;
        assert_eq!(load().await.unwrap(), expected);
        upgrade().await;
        assert_eq!(load().await.unwrap(), expected);
    }
}
