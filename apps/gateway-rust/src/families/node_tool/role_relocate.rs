//! Frozen resource steps for dedicated Ingress relocation.
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddrV4},
};

use orbit_executor_core::action::Action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    families::core_ops::route_caddy,
    route_engine::{
        CADDYFILE, Outputs, Step, TRUST_FILE, TRUST_NAME, blob, invalid, observation, owner, text,
    },
};

mod graph;
pub(crate) mod worker;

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
    pub(super) recovery: Option<FirewallRule>,
    pub(super) retire: Vec<FirewallRule>,
}

pub(super) struct FirewallRule {
    node: i64,
    side: &'static str,
    comment: String,
    port: String,
    interface: Option<&'static str>,
    destination: String,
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
        let rules = |field: &str, present: bool| -> laravel::Result<Vec<FirewallRule>> {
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
                    Ok(FirewallRule {
                        node,
                        side: "source",
                        comment: comment.to_owned(),
                        port: port.to_owned(),
                        interface: None,
                        destination: "any".into(),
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

/// Parse only the stock Ingress target's managed rule shapes. WireGuard trust must precede public SSH retirement.
pub(super) fn target_firewall(
    intent: &Value,
    address: Ipv4Addr,
) -> laravel::Result<Vec<FirewallRule>> {
    let bad = || invalid("node.relocation_manifest_invalid");
    let node = node_id(&intent["target_node_id"])?;
    let child = &intent["ingress"];
    if intent["role"] != "ingress"
        || child["role"] != "ingress"
        || child["node_id"] != node
        || child["assignment_id"] != node_id(&intent["assignment_id"])?
    {
        return Err(bad());
    }

    let address = address.to_string();
    let mut rules = Vec::new();
    let mut seen = BTreeSet::new();
    for (field, present) in [("desired", true), ("remove", false)] {
        for entry in child["firewall"][field].as_array().ok_or_else(bad)? {
            let args = entry
                .as_array()
                .ok_or_else(bad)?
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(bad)?;
            let args = match args.as_slice() {
                ["ufw", args @ ..] if present => args,
                ["ufw", "--force", "delete", args @ ..] if !present => args,
                _ => return Err(bad()),
            };
            let (port, comment, interface, destination) = match args {
                [
                    "allow",
                    "in",
                    "on",
                    "orbit",
                    "to",
                    destination,
                    "comment",
                    "orbit:wireguard-members",
                ] if present && *destination == address => (
                    "any",
                    "orbit:wireguard-members",
                    Some("orbit"),
                    *destination,
                ),
                [
                    "allow",
                    "in",
                    "on",
                    "orbit",
                    "proto",
                    "tcp",
                    "to",
                    destination,
                    "port",
                    "22",
                    "comment",
                    "orbit:vpn-ssh",
                ] if !present && *destination == address => {
                    ("22", "orbit:vpn-ssh", Some("orbit"), *destination)
                }
                [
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
                ] if !present
                    && port
                        .parse::<u16>()
                        .is_ok_and(|n| n > 0 && n.to_string() == *port) =>
                {
                    (*port, "orbit:public-ssh-recovery", None, "any")
                }
                [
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
                ] => ("80", "orbit:ingress-http", None, "any"),
                [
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
                ] => ("443", "orbit:ingress-https", None, "any"),
                _ => return Err(bad()),
            };
            if !seen.insert(comment) {
                return Err(bad());
            }
            rules.push(FirewallRule {
                node,
                side: "target",
                comment: comment.into(),
                port: port.into(),
                interface,
                destination: destination.into(),
                present,
            });
        }
    }
    if rules
        .first()
        .is_none_or(|rule| rule.comment != "orbit:wireguard-members")
        || ![
            "orbit:public-ssh-recovery",
            "orbit:vpn-ssh",
            "orbit:ingress-http",
            "orbit:ingress-https",
        ]
        .iter()
        .all(|comment| seen.contains(comment))
    {
        return Err(bad());
    }
    let http = rules
        .iter()
        .find(|rule| rule.comment == "orbit:ingress-http");
    let https = rules
        .iter()
        .find(|rule| rule.comment == "orbit:ingress-https");
    if http.map(|rule| rule.present) != https.map(|rule| rule.present) {
        return Err(bad());
    }
    Ok(rules)
}

pub(super) struct TargetPackage {
    node: i64,
    path: String,
    version: String,
    minimum: String,
    digest: String,
    urls: Vec<String>,
}

impl TargetPackage {
    pub(super) fn freeze(intent: &Value) -> laravel::Result<Self> {
        let bad = || invalid("node.relocation_manifest_invalid");
        let node = node_id(&intent["target_node_id"])?;
        let child = &intent["ingress"];
        if intent["role"] != "ingress"
            || child["role"] != "ingress"
            || child["node_id"] != node
            || child["assignment_id"] != node_id(&intent["assignment_id"])?
            || child["packages"] != json!([])
        {
            return Err(bad());
        }
        let archive = &child["caddy_package"];
        let path = text(archive, "path")?;
        let version = path
            .strip_prefix("/var/cache/apt/archives/caddy_")
            .and_then(|path| path.strip_suffix("_linux_amd64.deb"))
            .ok_or_else(bad)?;
        let minimum = text(archive, "minimum_version")?;
        if release(version)
            .zip(release(minimum))
            .is_none_or(|(wanted, floor)| wanted < floor)
        {
            return Err(bad());
        }
        let digest = text(archive, "sha256")?;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(bad());
        }
        let urls: Vec<String> = archive["urls"]
            .as_array()
            .filter(|urls| (1..=2).contains(&urls.len()))
            .ok_or_else(bad)?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|url| {
                        url.starts_with("https://")
                            && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                    })
                    .map(str::to_owned)
                    .ok_or_else(bad)
            })
            .collect::<laravel::Result<_>>()?;
        Ok(Self {
            node,
            path: path.into(),
            version: version.into(),
            minimum: minimum.into(),
            digest: digest.into(),
            urls,
        })
    }

    pub(super) fn steps(&self, after: Vec<String>) -> Vec<Step> {
        let host = |name: &str, action, depends| {
            Step::host(name, self.node, action, depends, 180_000, 15_000)
        };
        let mut steps = vec![host("target-package-cache", Action::FileRead, after)];
        for index in 0..self.urls.len() {
            let name = format!("target-package-download-{index}");
            steps.push(host(
                &name,
                Action::FileDownloadEnsure,
                vec![steps.last().unwrap().name.clone()],
            ));
        }
        steps.push(host(
            "target-package-prior",
            Action::PackageRead,
            vec![steps.last().unwrap().name.clone()],
        ));
        steps.push(host(
            "target-package-install",
            Action::AptApply,
            vec!["target-package-prior".into()],
        ));
        steps.push(host(
            "target-package-check",
            Action::PackageRead,
            vec!["target-package-install".into()],
        ));
        steps
    }

    pub(super) fn input(&self, step: &Step, outputs: &Outputs) -> laravel::Result<Option<Value>> {
        let bad = || invalid("node.relocation_manifest_invalid");
        if step.node_id != self.node {
            return Err(bad());
        }
        Ok(Some(match step.name.as_str() {
            "target-package-cache" => json!({"path":self.path}),
            "target-package-prior" | "target-package-check" => json!({"package":"caddy"}),
            "target-package-install" => {
                let prior = observation(outputs, "target-package-prior")?;
                if self.verify(&prior).is_ok() {
                    return Ok(None);
                }
                if !prior["held"].is_boolean()
                    || !prior["present"].is_boolean()
                    || prior["present"] != prior["coordinate"].is_string()
                {
                    return Err(bad());
                }
                json!({"package":"caddy","expected":{"coordinate":prior["coordinate"],"held":prior["held"]},
                    "desired":{"state":"present","version":self.version,"archive":{"path":self.path,"sha256":self.digest}}})
            }
            name => {
                let index = name
                    .strip_prefix("target-package-download-")
                    .and_then(|suffix| suffix.parse::<usize>().ok())
                    .ok_or_else(bad)?;
                let url = self.urls.get(index).ok_or_else(bad)?;
                let live = observation(outputs, "target-package-cache")?;
                let expected = match (live["state"].as_str(), live["type"].as_str()) {
                    (Some("absent"), _) => json!("absent"),
                    (Some("present"), Some("file")) => json!({"sha256":text(&live, "sha256")?}),
                    _ => return Err(bad()),
                };
                json!({"path":self.path,"url":url,"sha256":self.digest,"max_bytes":67_108_864,
                    "budget_ms":90_000,"expected":expected,"owner":owner("root","root","0644"),
                    "redirect_hosts":["release-assets.githubusercontent.com","objects.githubusercontent.com"]})
            }
        }))
    }

    pub(super) fn verify(&self, observed: &Value) -> laravel::Result<()> {
        if observed["present"] == true
            && observed["coordinate"]
                .as_str()
                .and_then(release)
                .zip(release(&self.minimum))
                .is_some_and(|(installed, floor)| installed >= floor)
        {
            return Ok(());
        }
        Err(invalid("node.relocation_package_mismatch"))
    }
}

fn release(version: &str) -> Option<(u32, u32, u32)> {
    let core = version.split(['-', '+', '~']).next()?;
    let core = core.split_once(':').map_or(core, |(_, upstream)| upstream);
    let mut parts = core.split('.');
    let parsed = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(parsed)
}

/// The target service starts after installing prerequisites and reloading the manager.
pub(super) fn target_service(intent: &Value, after: Vec<String>) -> laravel::Result<[Step; 2]> {
    let node = node_id(&intent["target_node_id"])?;
    let child = &intent["ingress"];
    if intent["role"] != "ingress"
        || child["role"] != "ingress"
        || child["node_id"] != node
        || child["assignment_id"] != node_id(&intent["assignment_id"])?
        || child["services"] != json!([{"name":"caddy.service","index":0}])
    {
        return Err(invalid("node.relocation_manifest_invalid"));
    }
    Ok([
        Step::host(
            "target-caddy-start",
            node,
            Action::SystemdUnitEnsure,
            after,
            90_000,
            15_000,
        ),
        Step::host(
            "target-caddy-active",
            node,
            Action::SystemdUnitRead,
            vec!["target-caddy-start".into()],
            30_000,
            10_000,
        ),
    ])
}

pub(super) fn target_service_input(step: &Step) -> laravel::Result<Value> {
    match step.name.as_str() {
        "target-caddy-start" => {
            // Match stock's blocking systemd start. A queued job may still report inactive while a dependency starts.
            Ok(
                json!({"unit":"caddy.service","enabled":true,"state":"running","strict":true,"budget_ms":60_000}),
            )
        }
        "target-caddy-active" => Ok(json!({"unit":"caddy.service","budget_ms":10_000})),
        _ => Err(invalid("node.relocation_manifest_invalid")),
    }
}

pub(super) fn verify_target_service(evidence: &Value) -> laravel::Result<()> {
    if evidence["load_state"] != "loaded"
        || evidence["active_state"] != "active"
        || evidence["unit_file_state"] != "enabled"
    {
        return Err(invalid("node.relocation_service_mismatch"));
    }
    Ok(())
}

pub(super) struct TargetProbe {
    node: i64,
    name: String,
    input: Value,
    budget_ms: i64,
}

pub(super) fn target_probes(intent: &Value) -> laravel::Result<Vec<TargetProbe>> {
    let bad = || invalid("node.relocation_manifest_invalid");
    let node = node_id(&intent["target_node_id"])?;
    let domain = |value: &Value| {
        value
            .as_str()
            .filter(|domain| {
                domain.len() <= 253
                    && domain.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && label.as_bytes()[0].is_ascii_alphanumeric()
                            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                            && label
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    })
            })
            .map(str::to_owned)
            .ok_or_else(bad)
    };

    let mut plan = Vec::new();
    for (field, name, budget_ms) in [
        ("process_probes", "backend", 20_000),
        ("router_probes", "router", 20_000),
        ("public_certificates", "public-tls", 330_000),
    ] {
        for (index, record) in intent[field].as_array().ok_or_else(bad)?.iter().enumerate() {
            let input = match field {
                "process_probes" => {
                    let host = text(record, "host")?
                        .parse::<Ipv4Addr>()
                        .map_err(|_| bad())?;
                    let port = record["port"]
                        .as_u64()
                        .and_then(|n| u16::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(bad)?;
                    let authority = SocketAddrV4::new(host, port);
                    json!({"url":format!("http://{authority}/"),"method":"HEAD","status":"any","budget_ms":10_000,
                        "headers":[{"name":"Host","value":domain(&record["domain"])?}]})
                }
                "router_probes" => {
                    let host = text(record, "host")?
                        .parse::<Ipv4Addr>()
                        .map_err(|_| bad())?;
                    let domain = domain(&record["domain"])?;
                    json!({"url":format!("https://{domain}/"),"method":"HEAD","status":"any","budget_ms":10_000,
                        "ca":"/etc/ssl/certs/ca-certificates.crt","resolve":format!("{domain}:443:{host}")})
                }
                _ => {
                    let domain = domain(record)?;
                    json!({"url":format!("https://{domain}/"),"status":"non5xx","budget_ms":10_000,
                        "resolve":format!("{domain}:443:127.0.0.1")})
                }
            };
            plan.push(TargetProbe {
                node,
                name: format!("target-{name}-{index}"),
                input,
                budget_ms,
            });
        }
    }
    Ok(plan)
}

impl TargetProbe {
    pub(super) fn step(&self, after: Vec<String>) -> Step {
        Step::host(
            &self.name,
            self.node,
            Action::HttpProbe,
            after,
            self.budget_ms,
            15_000,
        )
    }

    pub(super) fn input(&self, step: &Step) -> laravel::Result<Value> {
        if step.node_id != self.node
            || step.name != self.name
            || step.action != Action::HttpProbe.name()
        {
            return Err(invalid("node.relocation_manifest_invalid"));
        }
        Ok(self.input.clone())
    }
}

impl FirewallRule {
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
        format!(
            "{}-{}",
            self.side,
            self.comment.trim_start_matches("orbit:")
        )
    }

    fn tuple(&self) -> Value {
        let protocol = if self.port == "any" { "any" } else { "tcp" };
        let mut tuple = json!({"route":false,"action":"allow","source":"any","destination":self.destination,
            "port":self.port,"protocol":protocol,"comment":self.comment});
        if let Some(interface) = self.interface {
            tuple["interface_in"] = json!(interface);
        }
        tuple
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
            let (content, digest) = crate::route_publication::validate_caddy_snapshot(caddy)?;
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
    fn role_relocate_graph_orders_target_and_dns_before_source_and_binds_each_node() {
        let mut input = intent();
        let ingress = &mut input["ingress"];
        ingress["packages"] = json!([]);
        ingress["caddy_package"] = json!({
            "path":"/var/cache/apt/archives/caddy_2.11.7_linux_amd64.deb",
            "minimum_version":"2.9.0","sha256":"f".repeat(64),"urls":["https://packages.example/caddy.deb"]
        });
        ingress["services"] = json!([{"name":"caddy.service","index":0}]);
        ingress["directories"] =
            json!([{"path":CADDY_DROP_IN_DIR,"owner":"root","group":"root","mode":"0755"}]);
        ingress["files"] = json!([
            {"path":CADDY_DROP_IN,"content":"drop-in","owner":"root","group":"root","mode":"0644"},
            {"path":TRUST_FILE,"content":"root","owner":"root","group":"root","mode":"0644"}
        ]);
        ingress["firewall"] = json!({"desired":[["ufw","allow","in","on","orbit","to","10.44.0.2","comment","orbit:wireguard-members"]],
        "remove":[
            ["ufw","--force","delete","allow","in","proto","tcp","to","any","port","22","comment","orbit:public-ssh-recovery"],
            ["ufw","--force","delete","allow","in","on","orbit","proto","tcp","to","10.44.0.2","port","22","comment","orbit:vpn-ssh"],
            ["ufw","--force","delete","allow","in","proto","tcp","to","any","port","80","comment","orbit:ingress-http"],
            ["ufw","--force","delete","allow","in","proto","tcp","to","any","port","443","comment","orbit:ingress-https"]
        ]});
        input["process_probes"] = json!([]);
        input["router_probes"] = json!([]);
        input["public_certificates"] = json!(["public.example"]);
        input["source"]["ssh"] = json!({"node_id":1});
        for key in [
            "public_ssh",
            "firewall",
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
            input["source"][key] = json!([]);
        }
        let catalog = "{}
";
        let dns = json!({"node_id":3,"records":"# Managed by Orbit.
",
            "catalog":catalog,"digest":hex::encode(Sha256::digest(catalog))});
        input["publications"] = json!([{"node_id":3,"before":{"dns":dns},"after":{"dns":dns}}]);
        let graph = graph::Graph::freeze(&input, "10.44.0.2".parse().unwrap()).unwrap();
        let get = |name| graph.steps.iter().find(|step| step.name == name).unwrap();
        assert_eq!(get("target-package-install").node_id, 2);
        assert_eq!(get("dns-3-compose").after, ["target-public-tls-0"]);
        assert_eq!(get("dns-3-apply").node_id, 3);
        assert_eq!(get("dns-grace").after, ["dns-3-verified"]);
        assert_eq!(get("withdraw-caddy-1-guard").after, ["dns-grace"]);
        assert_eq!(get("withdraw-caddy-1-apply").node_id, 1);
    }

    #[test]
    fn role_relocate_pins_caddy_archive_and_keeps_an_installed_version_above_the_floor() {
        let mut input = intent();
        let digest = "f".repeat(64);
        input["ingress"]["packages"] = json!([]);
        input["ingress"]["caddy_package"] = json!({
            "path":"/var/cache/apt/archives/caddy_2.11.7_linux_amd64.deb",
            "minimum_version":"2.9.0","sha256":digest,"urls":["https://packages.example/caddy.deb"]
        });
        let package = TargetPackage::freeze(&input).unwrap();
        let steps = package.steps(vec![]);
        let mut outputs = Outputs::from([
            (
                "target-package-cache".into(),
                StepOutput {
                    output: Some(r#"{"state":"absent"}"#.into()),
                    done_ms: Some(1),
                },
            ),
            (
                "target-package-prior".into(),
                StepOutput {
                    output: Some(
                        r#"{"present":true,"coordinate":"2.6.2-5ubuntu1","held":false}"#.into(),
                    ),
                    done_ms: Some(2),
                },
            ),
        ]);
        assert_eq!(
            package.input(&steps[1], &outputs).unwrap().unwrap()["expected"],
            "absent"
        );
        let apply = &steps[3];
        let pinned = package.input(apply, &outputs).unwrap().unwrap();
        assert_eq!(pinned["desired"]["version"], "2.11.7");
        assert_eq!(pinned["desired"]["archive"]["sha256"], digest);
        assert_eq!(pinned["expected"]["coordinate"], "2.6.2-5ubuntu1");
        outputs.get_mut("target-package-prior").unwrap().output =
            Some(r#"{"present":true,"coordinate":"2.12.0","held":false}"#.into());
        assert_eq!(package.input(apply, &outputs).unwrap(), None);
    }

    #[test]
    fn role_relocate_target_firewall_keeps_wireguard_scope_and_exact_retirements() {
        let mut input = intent();
        let address = "10.44.0.2".parse().unwrap();
        input["ingress"]["firewall"] = json!({
            "desired":[
                ["ufw","allow","in","on","orbit","to","10.44.0.2","comment","orbit:wireguard-members"],
                ["ufw","allow","in","proto","tcp","to","any","port","80","comment","orbit:ingress-http"],
                ["ufw","allow","in","proto","tcp","to","any","port","443","comment","orbit:ingress-https"]
            ],
            "remove":[
                ["ufw","--force","delete","allow","in","proto","tcp","to","any","port","22","comment","orbit:public-ssh-recovery"],
                ["ufw","--force","delete","allow","in","on","orbit","proto","tcp","to","10.44.0.2","port","22","comment","orbit:vpn-ssh"]
            ]
        });
        let rules = target_firewall(&input, address).unwrap();
        let trust = &rules[0];
        let [write, read] = trust.steps(vec![]);
        assert_eq!(write.node_id, 2);
        assert_eq!(read.after, vec!["target-wireguard-members"]);
        assert_eq!(
            trust.input(&write).unwrap(),
            json!({"route":false,"action":"allow","source":"any","destination":"10.44.0.2",
            "port":"any","protocol":"any","interface_in":"orbit","comment":"orbit:wireguard-members","ensure":"present"})
        );
        let ssh = &rules[3];
        let [write, _] = ssh.steps(vec![read.name]);
        assert_eq!(ssh.input(&write).unwrap()["ensure"], "absent");
        assert!(ssh.verify(&json!({"rules":[ssh.tuple()]})).is_err());

        input["ingress"]["firewall"]["desired"][0][5] = json!("10.44.0.7");
        assert!(target_firewall(&input, address).is_err());
    }

    #[test]
    fn role_relocate_binds_the_target_service_and_reads_active_state() {
        let mut input = intent();
        input["ingress"]["services"] = json!([{"name":"caddy.service","index":0}]);
        let [start, read] = target_service(&input, vec!["target-reload-manager".into()]).unwrap();
        assert_eq!(start.node_id, 2);
        assert_eq!(read.after, vec![start.name.clone()]);
        assert_eq!(target_service_input(&start).unwrap()["state"], "running");
        assert_eq!(target_service_input(&start).unwrap()["strict"], true);
        assert!(graph::features(&start).contains(&"systemd.unit.strict"));
        assert_eq!(
            target_service_input(&read).unwrap()["unit"],
            "caddy.service"
        );
        let mut evidence =
            json!({"load_state":"loaded","active_state":"active","unit_file_state":"enabled"});
        verify_target_service(&evidence).unwrap();
        evidence["active_state"] = json!("failed");
        assert!(verify_target_service(&evidence).is_err());
    }

    #[test]
    fn role_relocate_preserves_backend_host_router_sni_and_public_tls_pins() {
        let mut input = intent();
        input["process_probes"] =
            json!([{"host":"10.44.0.3","port":8080,"domain":"backend.example"}]);
        input["router_probes"] = json!([{"host":"10.44.0.4","domain":"router.example"}]);
        input["public_certificates"] = json!(["public.example"]);
        let probes = target_probes(&input).unwrap();
        let orders: Vec<_> = probes
            .iter()
            .map(|probe| probe.input(&probe.step(vec![])).unwrap())
            .collect();
        assert_eq!(orders[0]["url"], "http://10.44.0.3:8080/");
        assert_eq!(orders[0]["headers"][0]["value"], "backend.example");
        assert_eq!(orders[0]["status"], "any");
        assert_eq!(orders[1]["ca"], "/etc/ssl/certs/ca-certificates.crt");
        assert_eq!(orders[1]["resolve"], "router.example:443:10.44.0.4");
        assert_eq!(orders[2]["resolve"], "public.example:443:127.0.0.1");
        assert_eq!(orders[2]["status"], "non5xx");
        assert_eq!(probes[2].step(vec![]).budget_ms, 330_000);
        input["public_certificates"] = json!(["public.example@127.0.0.1"]);
        assert!(target_probes(&input).is_err());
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
