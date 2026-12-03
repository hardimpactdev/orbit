//! Frozen resource steps for dedicated Ingress relocation.
use std::collections::BTreeSet;

use orbit_executor_core::action::Action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    families::core_ops::route_caddy,
    route_engine::{
        CADDYFILE, Outputs, Step, TRUST_FILE, TRUST_NAME, blob, invalid, observation, owner, text,
    },
};

const CADDY_DROP_IN_DIR: &str = "/etc/systemd/system/caddy.service.d";
const CADDY_DROP_IN: &str = "/etc/systemd/system/caddy.service.d/orbit-vpn.conf";
const DNS_GRACE_MS: i64 = 31_000;

pub(super) struct TargetRuntime {
    node: i64,
    drop_in: String,
    root: String,
}

impl TargetRuntime {
    pub(super) fn freeze(intent: &Value) -> laravel::Result<Self> {
        let node = node_id(&intent["target_node_id"])?;
        let child = &intent["ingress"];
        if intent["role"] != "ingress"
            || child["role"] != "ingress"
            || child["node_id"] != node
            || child["assignment_id"] != node_id(&intent["assignment_id"])?
        {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        let directory =
            json!({"path":CADDY_DROP_IN_DIR,"owner":"root","group":"root","mode":"0755"});
        if child["directories"] != json!([directory]) {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        let [first, second] = child["files"]
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?
        else {
            return Err(invalid("node.relocation_manifest_invalid"));
        };
        let captured = |path| -> laravel::Result<String> {
            let item = [first, second]
                .into_iter()
                .find(|item| item["path"] == path)
                .filter(|item| {
                    item["owner"] == "root" && item["group"] == "root" && item["mode"] == "0644"
                })
                .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?;
            Ok(text(item, "content")?.to_owned())
        };
        Ok(Self {
            node,
            drop_in: captured(CADDY_DROP_IN)?,
            root: captured(TRUST_FILE)?,
        })
    }

    pub(super) fn steps(&self, after: Vec<String>) -> [Step; 6] {
        let host =
            |name, action, after| Step::host(name, self.node, action, after, 120_000, 15_000);
        [
            host("target-drop-in-dir", Action::FileEnsure, after.clone()),
            host(
                "target-drop-in",
                Action::FileEnsure,
                vec!["target-drop-in-dir".into()],
            ),
            host(
                "target-reload-manager",
                Action::SystemdManagerEnsure,
                vec!["target-drop-in".into()],
            ),
            host("target-trust", Action::CaTrustEnsure, after),
            host(
                "target-drop-in-check",
                Action::FileRead,
                vec!["target-reload-manager".into()],
            ),
            host(
                "target-trust-check",
                Action::FileRead,
                vec!["target-trust".into()],
            ),
        ]
    }

    pub(super) fn input(&self, step: &Step) -> laravel::Result<Value> {
        if step.node_id != self.node {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        Ok(match step.name.as_str() {
            "target-drop-in-dir" => {
                json!({"path":CADDY_DROP_IN_DIR,"state":"directory","owner":owner("root","root","0755")})
            }
            "target-drop-in" => {
                json!({"path":CADDY_DROP_IN,"state":"file","content":blob(&self.drop_in),"owner":owner("root","root","0644")})
            }
            "target-reload-manager" => json!({"reloaded":true,"force":true,"budget_ms":60_000}),
            "target-trust" => {
                json!({"state":"present","name":TRUST_NAME,"certificate":blob(&self.root),"owner":owner("root","root","0644")})
            }
            "target-drop-in-check" => json!({"path":CADDY_DROP_IN}),
            "target-trust-check" => json!({"path":TRUST_FILE}),
            _ => return Err(invalid("node.relocation_manifest_invalid")),
        })
    }

    pub(super) fn verify(&self, step: &Step, observed: &Value) -> laravel::Result<()> {
        let content = match step.name.as_str() {
            "target-drop-in-check" => &self.drop_in,
            "target-trust-check" => &self.root,
            _ => return Err(invalid("node.relocation_manifest_invalid")),
        };
        if step.node_id != self.node
            || observed["state"] != "present"
            || observed["type"] != "file"
            || observed["uid"] != 0
            || observed["gid"] != 0
            || observed["mode"] != "0644"
            || observed["sha256"] != hex::encode(Sha256::digest(content.as_bytes()))
        {
            return Err(invalid("node.relocation_runtime_mismatch"));
        }
        Ok(())
    }
}

/// Source SSH recovery precedes Caddy withdrawal. Ingress port retirement follows it.
pub(super) struct SourceFirewall {
    pub(super) recovery: Option<SourceRule>,
    pub(super) retire: Vec<SourceRule>,
}

pub(super) struct SourceRule {
    node: i64,
    comment: String,
    port: String,
    present: bool,
}

impl SourceFirewall {
    pub(super) fn freeze(intent: &Value) -> laravel::Result<Self> {
        let malformed = || invalid("node.relocation_manifest_invalid");
        let node = node_id(&intent["source_node_id"])?;
        let child = &intent["source"];
        if intent["role"] != "ingress"
            || child["role"] != "ingress"
            || child["node_id"] != node
            || child["assignment_id"] != node_id(&intent["assignment_id"])?
            || !child["ssh"].is_object()
        {
            return Err(malformed());
        }
        let rules = |field: &str, present: bool| -> laravel::Result<Vec<SourceRule>> {
            let mut seen = BTreeSet::new();
            child[field]
                .as_array()
                .ok_or_else(malformed)?
                .iter()
                .map(|entry| {
                    if entry["ssh"] != child["ssh"] {
                        return Err(malformed());
                    }
                    let args = entry["input"]["argv"].as_array().ok_or_else(malformed)?;
                    let args = args
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(malformed)?;
                    let (port, comment) = match args.as_slice() {
                        [
                            "ufw",
                            "allow",
                            "in",
                            "proto",
                            "tcp",
                            "to",
                            "any",
                            "port",
                            port,
                            "comment",
                            "orbit:public-ssh-recovery",
                        ] if present => (*port, "orbit:public-ssh-recovery"),
                        [
                            "ufw",
                            "--force",
                            "delete",
                            "allow",
                            "in",
                            "proto",
                            "tcp",
                            "to",
                            "any",
                            "port",
                            "80",
                            "comment",
                            "orbit:ingress-http",
                        ] if !present => ("80", "orbit:ingress-http"),
                        [
                            "ufw",
                            "--force",
                            "delete",
                            "allow",
                            "in",
                            "proto",
                            "tcp",
                            "to",
                            "any",
                            "port",
                            "443",
                            "comment",
                            "orbit:ingress-https",
                        ] if !present => ("443", "orbit:ingress-https"),
                        _ => return Err(malformed()),
                    };
                    if !port
                        .parse::<u16>()
                        .is_ok_and(|number| number > 0 && number.to_string() == port)
                        || !seen.insert(comment)
                    {
                        return Err(malformed());
                    }
                    Ok(SourceRule {
                        node,
                        comment: comment.to_owned(),
                        port: port.to_owned(),
                        present,
                    })
                })
                .collect()
        };
        Ok(Self {
            recovery: rules("public_ssh", true)?.pop(),
            retire: rules("firewall", false)?,
        })
    }
}

impl SourceRule {
    pub(super) fn steps(&self, after: Vec<String>) -> [Step; 2] {
        let name = self.name();
        [
            Step::host(
                &name,
                self.node,
                Action::UfwEnsureRule,
                after,
                90_000,
                15_000,
            ),
            Step::host(
                &format!("{name}-check"),
                self.node,
                Action::UfwRuleList,
                vec![name],
                30_000,
                10_000,
            ),
        ]
    }

    fn name(&self) -> String {
        format!("source-{}", self.comment.trim_start_matches("orbit:"))
    }

    fn tuple(&self) -> Value {
        json!({"route":false,"action":"allow","source":"any","destination":"any",
            "port":self.port,"protocol":"tcp","comment":self.comment})
    }

    pub(super) fn input(&self, step: &Step) -> laravel::Result<Value> {
        if step.node_id == self.node {
            if step.name == self.name() {
                let mut input = self.tuple();
                input["ensure"] = json!(if self.present { "present" } else { "absent" });
                return Ok(input);
            }
            if step.name == format!("{}-check", self.name()) {
                return Ok(json!({"comment_prefix":self.comment}));
            }
        }
        Err(invalid("node.relocation_manifest_invalid"))
    }

    pub(super) fn verify(&self, observed: &Value) -> laravel::Result<()> {
        let rules = observed["rules"]
            .as_array()
            .ok_or_else(|| invalid("node.relocation_firewall_mismatch"))?;
        let mut owned = rules.iter().filter(|rule| rule["comment"] == self.comment);
        let matches = if self.present {
            owned.next() == Some(&self.tuple()) && owned.next().is_none()
        } else {
            owned.next().is_none()
        };
        if !matches {
            return Err(invalid("node.relocation_firewall_mismatch"));
        }
        Ok(())
    }
}

/// A Gateway timer starts after the last successful DNS verification.
/// Its deadline can be reconstructed from the stored step completion times.
pub(super) fn dns_grace_step(after: Vec<String>) -> Option<Step> {
    (!after.is_empty())
        .then(|| Step::local("dns-grace", "node.relocation_dns_grace", after, 60_000))
}

pub(super) fn dns_grace_deadline(step: &Step, outputs: &Outputs) -> laravel::Result<i64> {
    let bad_grace = || invalid("node.relocation_dns_grace_unverified");
    if step.action != "node.relocation_dns_grace" || step.node_id != 0 || step.after.is_empty() {
        return Err(bad_grace());
    }
    let latest = step
        .after
        .iter()
        .try_fold(0_i64, |latest, name| -> laravel::Result<i64> {
            let verified = outputs
                .get(name)
                .and_then(|row| row.done_ms)
                .filter(|time| *time > 0)
                .ok_or_else(bad_grace)?;
            Ok(latest.max(verified))
        })?;
    latest.checked_add(DNS_GRACE_MS).ok_or_else(bad_grace)
}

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
    fn role_relocate_freezes_source_firewall_rules_and_checks_owned_tuples() {
        let mut input = intent();
        let source = &mut input["source"];
        source["ssh"] = json!({"target":{"host":"old-edge"}});
        source["public_ssh"] = json!([{"ssh":source["ssh"],"input":{"argv":
            ["ufw","allow","in","proto","tcp","to","any","port","2222","comment","orbit:public-ssh-recovery"]
        }}]);
        source["firewall"] = json!([{"ssh":source["ssh"],"input":{"argv":
            ["ufw","--force","delete","allow","in","proto","tcp","to","any","port","80","comment","orbit:ingress-http"]
        }}]);
        let firewall = SourceFirewall::freeze(&input).unwrap();
        let recovery = firewall.recovery.unwrap();
        let retire = &firewall.retire[0];
        let steps = recovery.steps(vec![]);
        assert_eq!(steps[0].node_id, 1);
        assert_eq!(recovery.input(&steps[0]).unwrap()["port"], "2222");
        assert_eq!(
            retire.input(&retire.steps(vec![])[0]).unwrap()["ensure"],
            "absent"
        );
        recovery
            .verify(&json!({"rules":[recovery.tuple()]}))
            .unwrap();
        assert!(recovery.verify(&json!({"rules":[]})).is_err());
        retire.verify(&json!({"rules":[]})).unwrap();
        assert!(
            retire
                .verify(&json!({"rules":[{"comment":"orbit:ingress-http","unaddressable":true}]}))
                .is_err()
        );
        input["source"]["firewall"][0]["ssh"]["target"]["host"] = json!("foreign-edge");
        assert!(SourceFirewall::freeze(&input).is_err());
    }

    #[test]
    fn role_relocate_freezes_target_drop_in_and_root_before_publication() {
        let mut input = intent();
        input["ingress"]["directories"] = json!([
            {"path":CADDY_DROP_IN_DIR,"owner":"root","group":"root","mode":"0755"}
        ]);
        input["ingress"]["files"] = json!([
            {"path":CADDY_DROP_IN,"content":"captured drop-in","owner":"root","group":"root","mode":"0644"},
            {"path":TRUST_FILE,"content":"captured root","owner":"root","group":"root","mode":"0644"}
        ]);
        let runtime = TargetRuntime::freeze(&input).unwrap();
        input["ingress"]["files"][0]["content"] = json!("changed");
        let steps = runtime.steps(vec![]);
        validate(&steps).unwrap();
        assert!(steps.iter().all(|step| step.node_id == 2));
        assert_eq!(
            runtime.input(&steps[1]).unwrap()["content"],
            blob("captured drop-in")
        );
        assert_eq!(
            runtime.input(&steps[3]).unwrap()["certificate"],
            blob("captured root")
        );
        let mut observed = json!({"state":"present","type":"file","uid":0,"gid":0,"mode":"0644",
            "sha256":hex::encode(Sha256::digest(b"captured root"))});
        runtime.verify(&steps[5], &observed).unwrap();
        observed["gid"] = json!(1);
        assert!(runtime.verify(&steps[5], &observed).is_err());
        input["ingress"]["files"][1]["path"] = json!("/tmp/unowned");
        assert!(TargetRuntime::freeze(&input).is_err());
    }

    #[test]
    fn role_relocate_grace_uses_the_last_verified_dns_publisher() {
        assert!(dns_grace_step(vec![]).is_none());
        let step = dns_grace_step(vec!["dns-check-8".into(), "dns-check-4".into()]).unwrap();
        let mut outputs = Outputs::from([
            (
                "dns-check-4".into(),
                StepOutput {
                    output: None,
                    done_ms: Some(12_000),
                },
            ),
            (
                "dns-check-8".into(),
                StepOutput {
                    output: None,
                    done_ms: Some(17_000),
                },
            ),
        ]);
        assert_eq!(dns_grace_deadline(&step, &outputs).unwrap(), 48_000);
        outputs.remove("dns-check-4");
        assert!(dns_grace_deadline(&step, &outputs).is_err());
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
        graph.push(dns_grace_step(prepare_checks).unwrap());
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
