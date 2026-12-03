use std::net::Ipv4Addr;

use serde_json::{Value, json};

use super::*;
use crate::{
    families::node_tool::role_relocate_dns::{self, Publisher},
    route_engine::validate,
};

pub(super) struct Graph {
    pub(super) steps: Vec<Step>,
    package: TargetPackage,
    runtime: TargetRuntime,
    firewall: Vec<FirewallRule>,
    caddy: Vec<Publication>,
    probes: Vec<TargetProbe>,
    dns: Vec<Publisher>,
}

impl Graph {
    pub(super) fn freeze(intent: &Value, address: Ipv4Addr) -> laravel::Result<Self> {
        let package = TargetPackage::freeze(intent)?;
        let runtime = TargetRuntime::freeze(intent)?;
        let target_rules = target_firewall(intent, address)?;
        let source_rules = SourceFirewall::freeze(intent)?;
        let caddy = CaddyManifest::freeze(intent)?;
        let probes = target_probes(intent)?;
        let dns = role_relocate_dns::freeze(intent)?;
        // The source is retired with the stock dedicated Ingress removal's resource set.
        for key in [
            "stop_units",
            "files",
            "directories",
            "commands",
            "reload_units",
            "remove_units",
            "stop_containers",
            "remove_containers",
            "certificates",
            "ci_host",
            "seed_listener",
        ] {
            if intent["source"][key] != json!([]) {
                return Err(invalid("node.relocation_manifest_invalid"));
            }
        }
        let mut steps = Vec::new();
        for probe in probes
            .iter()
            .filter(|probe| probe.name.starts_with("target-backend-"))
        {
            steps.push(probe.step(last(&steps)));
        }
        let after = last(&steps);
        steps.extend(package.steps(after));
        let after = last(&steps);
        steps.extend(runtime.steps(after));
        let service = target_service(
            intent,
            vec!["target-drop-in-check".into(), "target-trust-check".into()],
        )?;
        steps.extend(service);
        for publication in &caddy.prepare {
            steps.extend(publication.steps(last(&steps)));
        }
        for rule in &target_rules {
            steps.extend(rule.steps(last(&steps)));
        }
        for probe in probes
            .iter()
            .filter(|probe| !probe.name.starts_with("target-backend-"))
        {
            steps.push(probe.step(last(&steps)));
        }

        let ready = last(&steps);
        let mut dns_checks = Vec::new();
        for publisher in &dns {
            let publication = publisher.steps(ready.clone());
            dns_checks.push(publication.last().expect("verification step").name.clone());
            steps.extend(publication);
        }
        if let Some(grace) = dns_grace_step(dns_checks) {
            steps.push(grace);
        }
        if let Some(rule) = &source_rules.recovery {
            steps.extend(rule.steps(last(&steps)));
        }
        for publication in &caddy.withdraw {
            steps.extend(publication.steps(last(&steps)));
        }
        for rule in &source_rules.retire {
            steps.extend(rule.steps(last(&steps)));
        }
        validate(&steps)?;
        Ok(Self {
            steps,
            package,
            runtime,
            probes,
            dns,
            firewall: target_rules
                .into_iter()
                .chain(source_rules.recovery)
                .chain(source_rules.retire)
                .collect(),
            caddy: caddy.prepare.into_iter().chain(caddy.withdraw).collect(),
        })
    }

    pub(super) fn input(&self, step: &Step, outputs: &Outputs) -> laravel::Result<Option<Value>> {
        let name = &step.name;
        if name.starts_with("target-package-") {
            return self.package.input(step, outputs);
        }
        if let Some(probe) = self.probes.iter().find(|probe| probe.name == *name) {
            return probe.input(step).map(Some);
        }
        if let Some(rule) = self
            .firewall
            .iter()
            .find(|rule| *name == rule.name() || *name == format!("{}-check", rule.name()))
        {
            return rule.input(step).map(Some);
        }
        if let Some(publisher) = self.publisher(step) {
            return publisher.input(step, outputs).map(Some);
        }
        if let Some(publication) = self.caddy.iter().find(|publication| {
            name.starts_with(&publication.prefix)
                && name.as_bytes().get(publication.prefix.len()) == Some(&b'-')
        }) {
            return publication.input(step, outputs).map(Some);
        }
        if name == "target-caddy-start" || name == "target-caddy-active" {
            return target_service_input(step).map(Some);
        }
        self.runtime.input(step).map(Some)
    }

    pub(super) fn verify_read(
        &self,
        step: &Step,
        outputs: &Outputs,
        evidence: &Value,
    ) -> laravel::Result<()> {
        let name = &step.name;
        if name == "target-package-check" {
            return self.package.verify(evidence);
        }
        if name == "target-caddy-active" {
            return verify_target_service(evidence);
        }
        if let Some(rule) = self
            .firewall
            .iter()
            .find(|rule| *name == format!("{}-check", rule.name()))
        {
            return rule.verify(evidence);
        }
        if let Some(publication) = self
            .caddy
            .iter()
            .find(|publication| *name == publication.name("verify"))
        {
            return publication.verify(outputs, evidence);
        }
        if matches!(name.as_str(), "target-drop-in-check" | "target-trust-check") {
            return self.runtime.verify(step, evidence);
        }
        Ok(())
    }

    pub(super) fn publisher(&self, step: &Step) -> Option<&Publisher> {
        self.dns
            .iter()
            .find(|publisher| step.name.starts_with(&format!("dns-{}-", publisher.node)))
    }
}

fn last(steps: &[Step]) -> Vec<String> {
    steps
        .last()
        .map(|step| step.name.clone())
        .into_iter()
        .collect()
}

pub(super) fn features(step: &Step) -> &'static [&'static str] {
    match step.action.as_str() {
        "http.probe" => &[
            "http.probe.expect",
            "http.probe.status_mode",
            "http.probe.request",
        ],
        "ufw.ensure_rule" if step.name == "target-wireguard-members" => &[
            "ufw.ensure_rule_tuple",
            "ufw.ensure_rule_fenced",
            "ufw.ensure_rule_interface_ipv4_any",
        ],
        "ufw.ensure_rule" => &["ufw.ensure_rule_tuple", "ufw.ensure_rule_fenced"],
        "file.read" if step.name.ends_with("-guard") => &["file.read_content"],
        "file.download.ensure" => &["file.download.ensure_expected_digest"],
        "apt.apply" => &["apt.apply_local_archive"],
        "systemd.unit.ensure" if step.name == "target-caddy-start" => &["systemd.unit.strict"],
        "systemd.unit.read" if step.name.starts_with("dns-") => &["systemd.unit.read_runtime"],
        "systemd.manager.ensure" => &["systemd.manager.ensure_force"],
        "config.apply" if step.name.contains("-caddy-") => &["config.caddy_staged_publication"],
        _ => &[],
    }
}
