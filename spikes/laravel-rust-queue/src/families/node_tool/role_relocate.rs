//! Caddy steps of the frozen dedicated Ingress relocation intent.
use std::collections::BTreeSet;

use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use crate::{
    families::core_ops::route_caddy,
    route_engine::{CADDYFILE, Outputs, Step, invalid, observation},
};

pub(super) struct CaddyManifest {
    pub(super) prepare: Vec<Publication>,
    pub(super) withdraw: Vec<Publication>,
}

pub(super) struct Publication {
    node: i64,
    prefix: String,
    content: String,
    digest: String,
}

impl CaddyManifest {
    pub(super) fn freeze(intent: &Value) -> laravel::Result<Self> {
        let target = node_id(&intent["target_node_id"])?;
        let source = node_id(&intent["source_node_id"])?;
        if intent["role"] != "ingress" || target == source {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        let prepare = &intent["ingress"];
        let withdraw = &intent["source"];
        let assignment = node_id(&intent["assignment_id"])?;
        for (child, node) in [(prepare, target), (withdraw, source)] {
            if child["node_id"] != node
                || child["role"] != "ingress"
                || child["assignment_id"] != assignment
            {
                return Err(invalid("node.relocation_manifest_invalid"));
            }
        }
        Ok(Self {
            prepare: publications(prepare, "prepare", Some(source), target)?,
            withdraw: publications(withdraw, "withdraw", None, source)?,
        })
    }
}

fn node_id(value: &Value) -> laravel::Result<i64> {
    value
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("node.relocation_manifest_invalid"))
}

fn publications(
    child: &Value,
    phase: &str,
    excluded: Option<i64>,
    required: i64,
) -> laravel::Result<Vec<Publication>> {
    let rows = child["publications"]
        .as_array()
        .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?;
    let mut seen = BTreeSet::new();
    let mut publications = Vec::new();
    for row in rows {
        let node = node_id(&row["node_id"])?;
        let after = &row["after"];
        let caddy = after
            .get("caddy")
            .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?;
        if !seen.insert(node)
            || (excluded.is_some()
                && (Some(node) == excluded || after.get("dns") != Some(&Value::Null)))
        {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        if !caddy.is_null() {
            let (content, digest) = route_caddy::captured(caddy)?;
            publications.push(Publication {
                node,
                prefix: format!("{phase}-caddy-{node}"),
                content: content.to_owned(),
                digest,
            });
        }
    }
    if !publications
        .iter()
        .any(|publication| publication.node == required)
    {
        return Err(invalid("node.relocation_manifest_invalid"));
    }
    Ok(publications)
}

impl Publication {
    fn name(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.prefix)
    }

    pub(super) fn steps(&self, after: Vec<String>) -> [Step; 4] {
        let guard = self.name("guard");
        let account = self.name("account");
        let apply = self.name("apply");
        [
            Step::host(
                &guard,
                self.node,
                Action::FileRead,
                after.clone(),
                30_000,
                15_000,
            ),
            Step::host(
                &account,
                self.node,
                Action::AccountRead,
                after,
                30_000,
                15_000,
            ),
            Step::host(
                &apply,
                self.node,
                Action::ConfigApply,
                vec![guard, account],
                210_000,
                195_000,
            ),
            Step::host(
                &self.name("verify"),
                self.node,
                Action::FileRead,
                vec![apply],
                30_000,
                15_000,
            ),
        ]
    }

    pub(super) fn input(&self, step: &Step, outputs: &Outputs) -> laravel::Result<Value> {
        if step.node_id != self.node {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        if step.name == self.name("guard") {
            Ok(route_caddy::read_input())
        } else if step.name == self.name("account") {
            Ok(json!({"user": "caddy"}))
        } else if step.name == self.name("apply") {
            self.account_gid(outputs)?;
            route_caddy::publish_input(
                &self.content,
                &observation(outputs, &self.name("guard"))?,
                route_caddy::Replace::Always,
            )
        } else if step.name == self.name("verify") {
            Ok(json!({"path": CADDYFILE}))
        } else {
            Err(invalid("node.relocation_manifest_invalid"))
        }
    }

    pub(super) fn verify(&self, outputs: &Outputs, observed: &Value) -> laravel::Result<()> {
        route_caddy::verify_file(&self.digest, self.account_gid(outputs)?, observed)
    }

    fn account_gid(&self, outputs: &Outputs) -> laravel::Result<u64> {
        route_caddy::account_gid(&observation(outputs, &self.name("account"))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_engine::{StepOutput, validate};
    use sha2::{Digest, Sha256};

    fn intent() -> Value {
        let publication = |node: i64, unserved: bool| {
            let content = format!("# Managed by Orbit: Node Caddy build\n# fixture {node}\n");
            let hash = hex::encode(Sha256::digest(content.as_bytes()));
            json!({"node_id": node, "after": {
                "dns": null,
                "caddy": {"content": content, "version": &hash[..32], "unserved": unserved, "listen_addresses": []}
            }})
        };
        json!({"role":"ingress", "assignment_id": 60, "source_node_id": 1, "target_node_id": 2,
            "ingress":{"node_id": 2, "role":"ingress", "assignment_id": 60, "publications":[publication(2, false), publication(3, false)]},
            "source":{"node_id": 1, "role":"ingress", "assignment_id": 60, "publications":[publication(1, true), publication(3, false)]}})
    }

    #[test]
    fn role_relocate_freezes_separate_publications_and_binds_the_readback() {
        let mut intent = intent();
        let manifest = CaddyManifest::freeze(&intent).unwrap();
        intent["ingress"]["publications"][0]["after"]["caddy"]["content"] = json!("changed");
        let target = &manifest.prepare[0];
        let mut graph: Vec<_> = manifest
            .prepare
            .iter()
            .flat_map(|entry| entry.steps(vec![]))
            .collect();
        let prepare_checks = manifest
            .prepare
            .iter()
            .map(|entry| entry.name("verify"))
            .collect();
        graph.push(Step::local(
            "dns-grace",
            "test.grace",
            prepare_checks,
            30_000,
        ));
        graph.extend(
            manifest
                .withdraw
                .iter()
                .flat_map(|entry| entry.steps(vec!["dns-grace".into()])),
        );
        validate(&graph).unwrap();
        assert_eq!(graph.len(), 17);
        assert_eq!(
            graph
                .iter()
                .filter(|step| step.action == "config.apply")
                .count(),
            4
        );
        assert_eq!(graph[9].node_id, 1);
        assert_eq!(graph[9].after, ["dns-grace"]);
        let output = |value: Value| StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        };
        let mut outputs = Outputs::from([
            (
                target.name("account"),
                output(json!({"state":"present","user":"caddy","group":"caddy","gid":42})),
            ),
            (target.name("guard"), output(json!({"state":"absent"}))),
        ]);
        assert_eq!(
            target.input(&graph[2], &outputs).unwrap(),
            route_caddy::publish_input(
                &target.content,
                &json!({"state":"absent"}),
                route_caddy::Replace::Always
            )
            .unwrap()
        );
        let mut observed = json!({"state":"present","type":"file","sha256":target.digest,"uid":0,"gid":42,"mode":"0640"});
        target.verify(&outputs, &observed).unwrap();
        observed["sha256"] = json!(manifest.withdraw[0].digest);
        assert!(target.verify(&outputs, &observed).is_err());
        outputs.remove(&target.name("account"));
        assert!(target.input(&graph[2], &outputs).is_err());
    }

    #[test]
    fn role_relocate_rejects_stale_or_misplaced_publications() {
        let mut bad = intent();
        bad["ingress"]["publications"][0]["node_id"] = json!(1);
        assert!(CaddyManifest::freeze(&bad).is_err());
        let mut bad = intent();
        bad["source"]["publications"][0]["after"]["caddy"]["content"] = json!("different");
        assert!(CaddyManifest::freeze(&bad).is_err());
        let mut bad = intent();
        bad["ingress"]["publications"][0]["after"]["dns"] = json!({});
        assert!(CaddyManifest::freeze(&bad).is_err());
    }
}
