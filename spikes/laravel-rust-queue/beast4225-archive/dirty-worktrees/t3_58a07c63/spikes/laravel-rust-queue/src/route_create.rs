//! An ordinary private, single-Node create from the captured route_create plan.
use orbit_executor_core::action::Action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::route_caddy::{self, Replace};
use crate::route_engine::{
    CADDY_LOCK, CADDYFILE, Outputs, Step, TRUST_FILE, TRUST_NAME, blob, config_apply, config_file,
    file_guard, invalid, observation, owner, result, text,
};

const PLAN_LISTS: &[&str] = &[
    "lan",
    "ingress_ports",
    "env_files",
    "ingress",
    "dns",
    "awake",
];

fn number(value: &Value) -> laravel::Result<i64> {
    value
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

fn list<'a>(plan: &'a Value, key: &str) -> laravel::Result<&'a [Value]> {
    plan[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

fn entry<'a>(plan: &'a Value, key: &str, index: usize) -> laravel::Result<&'a Value> {
    list(plan, key)?
        .get(index)
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

fn safe_account(name: &str) -> bool {
    name.len() <= 32
        && name.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_lowercase() || b == b'_' || i > 0 && (b.is_ascii_digit() || b == b'-')
        })
}

fn account_name(plan: &Value, node: i64) -> laravel::Result<&str> {
    let name = text(&plan["nodes"][node.to_string()], "account")?;
    if !safe_account(name) {
        return Err(invalid("route.account_invalid"));
    }
    Ok(name)
}

fn accounts(plan: &Value, node: i64) -> laravel::Result<Vec<&str>> {
    let mut names = vec![account_name(plan, node)?];
    for link in list(plan, "links")? {
        let name = text(link, "owner")?;
        if !safe_account(name) {
            return Err(invalid("route.account_invalid"));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

struct Graph {
    steps: Vec<Step>,
    after: Vec<String>,
    node: i64,
    prefix: String,
}

impl Graph {
    fn host(&mut self, part: &str, action: Action, budget: i64, resend: i64) {
        self.push(Step::host(
            &format!("{}-{part}", self.prefix),
            self.node,
            action,
            self.after.clone(),
            budget,
            resend,
        ));
    }

    fn local(&mut self, part: &str, action: &str) {
        self.push(Step::local(
            &format!("{}-{part}", self.prefix),
            action,
            self.after.clone(),
            30_000,
        ));
    }

    fn push(&mut self, step: Step) {
        self.after = vec![step.name.clone()];
        self.steps.push(step);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Site {
    LegacyCreate,
    TargetSet,
    GuardedCreate,
}

fn build(plan: &Value) -> laravel::Result<Vec<Step>> {
    build_graph(plan, Site::LegacyCreate)
}

pub(crate) fn build_site(plan: &Value, staged_caddy: bool) -> laravel::Result<Vec<Step>> {
    if staged_caddy {
        build_graph(plan, Site::TargetSet)
    } else {
        build(plan)
    }
}

fn build_guarded(plan: &Value) -> laravel::Result<Vec<Step>> {
    for key in ["links", "url_lines", "php_files", "php_tests", "php_reloads"] {
        if !list(plan, key)?.is_empty() {
            return Err(invalid("route.plan_outside_static_site"));
        }
    }
    let node = number(entry(plan, "site_nodes", 0)?)?;
    let leaf = entry(plan, "leaves", 0)?;
    let probe = entry(plan, "probes", 0)?;
    if leaf["domain"] != plan["domain"] || probe["domain"] != plan["domain"]
        || number(&probe["node_id"])? != node
        || text(probe, "address")?.parse::<std::net::IpAddr>().is_err()
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    build_graph(plan, Site::GuardedCreate)
}

fn build_graph(plan: &Value, site: Site) -> laravel::Result<Vec<Step>> {
    for key in PLAN_LISTS {
        if !list(plan, key)?.is_empty() {
            return Err(invalid("route.plan_outside_private_tld"));
        }
    }
    let [node] = list(plan, "site_nodes")? else {
        return Err(invalid("route.single_node_required"));
    };
    let node = number(node)?;
    for key in [
        "acl",
        "links",
        "php_files",
        "php_tests",
        "php_reloads",
        "leaves",
        "caddy",
        "url_lines",
        "probes",
    ] {
        for row in list(plan, key)? {
            if number(&row["node_id"])? != node {
                return Err(invalid("route.single_node_required"));
            }
        }
    }
    if list(plan, "leaves")?.len() != 1
        || list(plan, "caddy")?.len() != 1
        || list(plan, "probes")?.len() != usize::from(site != Site::TargetSet)
        || list(plan, "trust")? != [json!(node)]
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let prefix = format!("site-{node}");
    let account_reads: Vec<_> = accounts(plan, node)?
        .iter()
        .enumerate()
        .map(|(i, _)| format!("{prefix}-account-{i}"))
        .collect();
    let mut steps: Vec<_> = account_reads
        .iter()
        .map(|name| Step::host(name, node, Action::AccountRead, vec![], 30_000, 10_000))
        .collect();
    let read_trust = format!("{prefix}-read-trust");
    steps.push(Step::host(
        &read_trust,
        node,
        Action::FileRead,
        vec![],
        30_000,
        10_000,
    ));
    let check_account = format!("{prefix}-accounts");
    let check_trust = format!("{prefix}-trustcheck");
    steps.push(Step::local(
        &check_account,
        "account.check",
        account_reads,
        10_000,
    ));
    steps.push(Step::local(
        &check_trust,
        "trust.check",
        vec![read_trust],
        10_000,
    ));
    steps.push(Step::host(
        "csr-0",
        node,
        Action::TlsEnsureCsr,
        vec![check_account, check_trust],
        60_000,
        15_000,
    ));
    steps.push(Step::local(
        "sign-0",
        "certificate.sign",
        vec!["csr-0".into()],
        30_000,
    ));

    let mut graph = Graph {
        steps,
        after: vec!["sign-0".into()],
        node,
        prefix,
    };
    let access = access_orders(plan)?;
    let mut seen_tree = false;
    for row in access.chunk_by(|a, b| a.group == b.group) {
        for order in row {
            graph.host(
                &format!("acl-{}", order.index),
                Action::PosixAclEnsure,
                150_000,
                15_000,
            );
        }
        for order in row.iter().filter(|o| o.input["scope"] == "tree") {
            graph.local(&format!("aclcheck-{}", order.index), "acl.check");
            seen_tree = true;
        }
    }
    if seen_tree {
        graph.local("aclcheck-all", "acl.check");
    }
    for (i, _) in list(plan, "url_lines")?.iter().enumerate() {
        graph.host(&format!("url-{i}"), Action::DotenvEnsure, 60_000, 15_000);
    }
    for (i, _) in list(plan, "links")?.iter().enumerate() {
        graph.host(&format!("link-{i}"), Action::FileEnsure, 60_000, 15_000);
    }
    let pools = pools(plan)?;
    if !pools.is_empty() {
        for i in 0..pools.len() {
            graph.host(&format!("read-pool-{i}"), Action::FileRead, 30_000, 15_000);
            graph.host(
                &format!("unlink-pool-{i}"),
                Action::FileEnsure,
                30_000,
                15_000,
            );
        }
        graph.host("pools", Action::ConfigApply, 180_000, 15_000);
        for i in 0..pools.len() {
            graph.host(
                &format!("unit-{i}"),
                Action::SystemdUnitEnsure,
                60_000,
                15_000,
            );
        }
        graph.host("reload", Action::ConfigApply, 180_000, 15_000);
    }
    for part in [
        "cert-0",
        "current-0",
        "folder-0",
        "key-0",
        "copy-0",
        "copylink-0",
    ] {
        graph.host(part, Action::FileEnsure, 60_000, 15_000);
    }
    graph.host("trust", Action::CaTrustEnsure, 120_000, 15_000);
    graph.host("read-caddy", Action::FileRead, 30_000, 15_000);
    if site == Site::LegacyCreate {
        graph.host("unlink-caddy", Action::FileEnsure, 30_000, 15_000);
        graph.host("caddy", Action::ConfigApply, 180_000, 15_000);
    } else {
        graph.host("caddy", Action::ConfigApply, 210_000, 195_000);
    }
    if site != Site::TargetSet {
        graph.push(Step::local(
            "probe-0",
            "route.probe",
            graph.after.clone(),
            60_000,
        ));
    }

    crate::route_engine::validate(&graph.steps)?;
    Ok(graph.steps)
}

struct AccessOrder {
    group: usize,
    index: usize,
    input: Value,
}

fn access_orders(plan: &Value) -> laravel::Result<Vec<AccessOrder>> {
    let mut orders = Vec::new();
    for (group, row) in list(plan, "acl")?.iter().enumerate() {
        let argv = list(row, "argv")?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("route.acl_shape_unsupported"))?;
        let (account, command) = match argv.as_slice() {
            [
                "/usr/sbin/runuser",
                "-u",
                account,
                "--",
                "/usr/bin/env",
                "-C",
                "/",
                command @ ..,
            ] if safe_account(account) => (Some(*account), command),
            _ => (None, argv.as_slice()),
        };
        let (paths, perms, default, mask) = match command {
            ["/usr/bin/setfacl", "-m", "u:caddy:--x", "--", paths @ ..] if account.is_none() => {
                (paths, "--x", false, "recalculate")
            }
            [
                "/usr/bin/setfacl",
                "-P",
                "-R",
                "-n",
                "-m",
                entry,
                "--",
                paths @ ..,
            ] if account.is_some() => {
                let perms = match *entry {
                    "u:caddy:---" => "---",
                    "u:caddy:r-X" => "r-X",
                    _ => return Err(invalid("route.acl_shape_unsupported")),
                };
                (paths, perms, false, "keep")
            }
            [
                "/usr/bin/find",
                "-P",
                paths @ ..,
                "-type",
                "d",
                "-exec",
                "/usr/bin/setfacl",
                "-m",
                entry,
                "--",
                "{}",
                "+",
            ] if account.is_some() => {
                let perms = match *entry {
                    "d:u:caddy:---" => "---",
                    "d:u:caddy:r-x" => "r-x",
                    _ => return Err(invalid("route.acl_shape_unsupported")),
                };
                (paths, perms, true, "recalculate")
            }
            _ => return Err(invalid("route.acl_shape_unsupported")),
        };
        for path in paths {
            let optional = row["optional_paths"]
                .as_array()
                .is_some_and(|paths| paths.contains(&json!(path)));
            let mut input = json!({"path": path, "user": "caddy", "perms": perms, "default": default, "optional": optional, "scope": "path", "mask": mask});
            if let Some(account) = account {
                input["scope"] = json!("tree");
                input["owner"] = json!(account);
                input["hard_links"] = json!("change");
                if !default {
                    input["walk"] = json!({"special_files": true});
                }
            }
            orders.push(AccessOrder {
                group,
                index: orders.len(),
                input,
            });
        }
    }
    Ok(orders)
}

struct Pool<'a> {
    path: &'a str,
    content: &'a str,
    unit: &'a str,
    validator: Value,
}

fn pools(plan: &Value) -> laravel::Result<Vec<Pool<'_>>> {
    let files = list(plan, "php_files")?;
    let tests = list(plan, "php_tests")?;
    let reloads = list(plan, "php_reloads")?;
    if files.len() != tests.len() || files.len() != reloads.len() {
        return Err(invalid("route.pool_shape_unsupported"));
    }
    files
        .iter()
        .zip(tests)
        .zip(reloads)
        .map(|((file, test), reload)| {
            let path = text(file, "path")?;
            let content = text(file, "content")?;
            let unit = text(reload, "unit")?;
            let version = path
                .strip_prefix("/etc/php/")
                .and_then(|path| path.strip_suffix("/fpm/pool.d/orbit-scopes.conf"))
                .filter(|value| {
                    value.split_once('.').is_some_and(|(a, b)| {
                        a.len() == 1
                            && (1..=2).contains(&b.len())
                            && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
                    })
                })
                .ok_or_else(|| invalid("route.pool_shape_unsupported"))?;
            if unit != format!("php{version}-fpm.service")
                || test["argv"] != json!([format!("/usr/sbin/php-fpm{version}"), "-t"])
            {
                return Err(invalid("route.pool_shape_unsupported"));
            }
            Ok(Pool {
                path,
                content,
                unit,
                validator: json!({"kind": "php-fpm", "version": version}),
            })
        })
        .collect()
}

fn step_part(step: &Step) -> laravel::Result<&str> {
    step.name
        .strip_prefix("site-")
        .and_then(|name| name.split_once('-'))
        .map(|(_, part)| part)
        .ok_or_else(|| invalid("route.unknown_site_step"))
}

fn index(part: &str) -> laravel::Result<usize> {
    part.parse().map_err(|_| invalid("route.unknown_site_step"))
}

fn present_account(outputs: &Outputs, name: &str) -> laravel::Result<Value> {
    let value = observation(outputs, name)?;
    if value["state"] != "present"
        || !safe_account(text(&value, "user")?)
        || !safe_account(text(&value, "group")?)
        || !text(&value, "home")?.starts_with('/')
        || value["gid"].as_u64().is_none()
    {
        return Err(invalid("route.account_invalid"));
    }
    Ok(value)
}

pub(crate) fn input(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    if plan["staged_caddy"] == true {
        match step_part(step).ok() {
            Some("read-caddy") => return Ok(Some(route_caddy::read_input())),
            Some("caddy") => {
                let observed = observation(outputs, &format!("site-{}-read-caddy", step.node_id))?;
                let desired = text(entry(plan, "caddy", 0)?, "content")?;
                return guarded_publication(plan, desired, &observed).map(Some);
            }
            _ => {}
        }
        return input_with_numeric_gid(plan, step, outputs);
    }
    site_input(plan, step, outputs, false)
}

pub(crate) fn publication_step(step: &Step) -> bool {
    step.action == Action::ConfigApply.name()
        && step_part(step).is_ok_and(|part| part == "caddy")
}

pub(crate) fn failure<'a>(name: &str, code: &'a str) -> (&'static str, &'a str) {
    match name.split('-').next() {
        Some("csr") => ("Make a CSR on the Node", "app-dev.certificate_request_failed"),
        Some("sign") => ("Sign the CSR", "app-dev.certificate_sign_failed"),
        Some("site") => ("Install cert, publish site", "route.publish_failed"),
        Some("probe") => ("Probe the site over TLS", "route.probe_failed"),
        _ => ("native-create", code),
    }
}

fn guarded_publication(plan: &Value, desired: &str, observed: &Value) -> laravel::Result<Value> {
    let allowed = match (observed["state"].as_str(), observed["type"].as_str()) {
        (Some("present"), Some("file")) => {
            let seen = text(observed, "sha256")?;
            seen == text(plan, "catalog_caddy_sha256")?
                || seen == hex::encode(Sha256::digest(desired.as_bytes()))
        }
        (Some("absent"), None) => plan["allow_caddy_absent"] == true,
        _ => false,
    };
    if !allowed {
        return Err(invalid("route.publication_stale"));
    }
    route_caddy::publish_input(desired, observed, Replace::IfDifferent)
}

pub(crate) fn input_with_numeric_gid(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    site_input(plan, step, outputs, true)
}

fn site_input(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
    numeric_gid: bool,
) -> laravel::Result<Option<Value>> {
    let leaf = entry(plan, "leaves", 0)?;
    let directory = text(leaf, "directory")?;
    if step.name == "csr-0" {
        return Ok(Some(
            json!({"directory":directory, "key":format!("{directory}/key.pem"), "user":"root", "group":"caddy",
            "directory_mode":"0750", "key_mode":"0640", "subject":"/CN=Orbit", "domain":text(leaf,"domain")?}),
        ));
    }
    let part = step_part(step)?;
    let node = step.node_id;
    let prefix = format!("site-{node}");
    let account = |i| present_account(outputs, &format!("{prefix}-account-{i}"));
    let file_read = |part: &str| observation(outputs, &format!("{prefix}-read-{part}"));
    let conditional_unlink = |path, part| {
        let value = file_read(part)?;
        let _ = file_guard(&value)?;
        Ok((value["type"] == "symlink").then(|| json!({"path":path,"state":"absent"})))
    };
    let blob_file = |path, content: &str, owner| json!({"path":path,"state":"file","content":blob(content),"owner":owner});
    let link = |path: &str, target: &str, user: &str, group: &str| json!({"path":path,"state":"link","target":target,"user":user,"group":group});
    let value = match part {
        "read-trust" => json!({"path":TRUST_FILE}),
        "read-caddy" => json!({"path":CADDYFILE}),
        "unlink-caddy" => return conditional_unlink(CADDYFILE, "caddy"),
        "caddy" => {
            let seen = file_read("caddy")?;
            let digest = file_guard(&seen)?;
            if digest.is_some_and(|seen| {
                plan["catalog_caddy_sha256"]
                    .as_str()
                    .is_some_and(|captured| captured != seen)
            }) {
                return Err(invalid("route.publication_stale"));
            }
            config_apply(
                CADDY_LOCK,
                "caddy",
                vec![config_file(
                    CADDYFILE,
                    text(entry(plan, "caddy", 0)?, "content")?,
                    owner("root", "caddy", "0640"),
                    digest,
                )],
                vec![json!({"kind":"caddy","config":CADDYFILE,"user":"caddy"})],
                vec![json!({"unit":"caddy.service","load":"reload"})],
            )
        }
        "trust" => {
            json!({"state":"present","name":TRUST_NAME,"certificate":blob(text(plan,"root_certificate")?),"owner":owner("root","root","0644")})
        }
        "cert-0" => blob_file(
            format!("{directory}/cert.pem"),
            result(outputs, "sign-0")?,
            owner("root", "caddy", "0644"),
        ),
        "current-0" => link(
            text(leaf, "current")?,
            text(leaf, "target")?,
            "root",
            "root",
        ),
        "folder-0" | "key-0" | "copy-0" | "copylink-0" => {
            let account = account(0)?;
            let home = text(&account, "home")?.trim_end_matches('/');
            let user = text(&account, "user")?;
            let group = text(&account, "group")?;
            let target = text(leaf, "target")?;
            let copy = format!("{home}/.orbit/certificates/{}", text(leaf, "scope")?);
            let folder = format!("{copy}/{target}");
            match part {
                "folder-0" => {
                    json!({"path":folder,"state":"directory","owner":owner("root","root","0755")})
                }
                "key-0" => {
                    json!({"path":format!("{folder}/key.pem"),"state":"file","source_path":format!("{directory}/key.pem"),"owner":owner(user,group,"0600")})
                }
                "copy-0" => blob_file(
                    format!("{folder}/cert.pem"),
                    result(outputs, "sign-0")?,
                    owner(user, group, "0600"),
                ),
                _ => link(&format!("{copy}/current"), target, user, group),
            }
        }
        "pools" | "reload" => {
            let pools = pools(plan)?;
            let account = account(0)?;
            let reload = part == "reload";
            let pool_group = if numeric_gid {
                account["gid"].as_u64().ok_or_else(|| invalid("route.account_invalid"))?.to_string()
            } else {
                text(&account, "group")?.to_owned()
            };
            let mut files = Vec::new();
            for (i, pool) in pools.iter().enumerate() {
                let content = pool
                    .content
                    .replace("__ORBIT_NODE_GROUP__", &pool_group)
                    .replace(
                        "/__ORBIT_NODE_HOME__",
                        text(&account, "home")?.trim_end_matches('/'),
                    );
                let seen = file_read(&format!("pool-{i}"))?;
                let expected = reload.then(|| hex::encode(Sha256::digest(content.as_bytes())));
                files.push(config_file(
                    pool.path,
                    &content,
                    owner("root", "root", "0644"),
                    if reload {
                        expected.as_deref()
                    } else {
                        file_guard(&seen)?
                    },
                ));
            }
            config_apply(
                CADDY_LOCK,
                if reload {
                    "pool-reload"
                } else {
                    "pool-install"
                },
                files,
                pools.iter().map(|pool| pool.validator.clone()).collect(),
                pools
                    .iter()
                    .filter(|_| reload)
                    .map(|pool| json!({"unit":pool.unit,"load":"reload"}))
                    .collect(),
            )
        }
        _ => {
            let (kind, i) = part
                .rsplit_once('-')
                .ok_or_else(|| invalid("route.unknown_site_step"))?;
            let i = index(i)?;
            match kind {
                "account" => {
                    json!({"user": accounts(plan,node)?.get(i).ok_or_else(|| invalid("route.account_missing"))?})
                }
                "acl" => {
                    access_orders(plan)?
                        .into_iter()
                        .nth(i)
                        .ok_or_else(|| invalid("route.acl_shape_unsupported"))?
                        .input
                }
                "url" => {
                    let row = entry(plan, "url_lines", i)?;
                    let value = text(row, "line")?
                        .strip_prefix("APP_URL=")
                        .ok_or_else(|| invalid("route.url_shape_unsupported"))?;
                    json!({"path":text(row,"path")?,"user":text(row,"owner")?,"values":[{"key":"APP_URL","value":value}]})
                }
                "link" => {
                    let row = entry(plan, "links", i)?;
                    let i = accounts(plan, node)?
                        .iter()
                        .position(|name| row["owner"] == *name)
                        .ok_or_else(|| invalid("route.account_missing"))?;
                    let resolved = account(i)?;
                    link(
                        text(row, "path")?,
                        text(row, "target")?,
                        text(&resolved, "user")?,
                        text(&resolved, "group")?,
                    )
                }
                "read-pool" | "unlink-pool" | "unit" => {
                    let pools = pools(plan)?;
                    let pool = pools
                        .get(i)
                        .ok_or_else(|| invalid("route.pool_shape_unsupported"))?;
                    match kind {
                        "read-pool" => json!({"path":pool.path}),
                        "unlink-pool" => {
                            return conditional_unlink(pool.path, &format!("pool-{i}"));
                        }
                        _ => {
                            json!({"unit":pool.unit,"enabled":true,"state":"running","budget_ms":30000})
                        }
                    }
                }
                _ => return Err(invalid("route.unknown_site_step")),
            }
        }
    };
    Ok(Some(value))
}

pub(crate) fn check(plan: &Value, step: &Step, outputs: &Outputs) -> laravel::Result<()> {
    let node = number(entry(plan, "site_nodes", 0)?)?;
    let prefix = format!("site-{node}");
    match step.action.as_str() {
        "account.check" => {
            for i in 0..accounts(plan, node)?.len() {
                present_account(outputs, &format!("{prefix}-account-{i}"))?;
            }
        }
        "trust.check" => {
            let value = observation(outputs, &format!("{prefix}-read-trust"))?;
            let digest = hex::encode(Sha256::digest(text(plan, "root_certificate")?));
            if value["state"] != "absent" && file_guard(&value)? != Some(digest.as_str()) {
                return Err(invalid("route.trust_rotation"));
            }
        }
        "acl.check" => {
            let part = step_part(step)?;
            let all = part == "aclcheck-all";
            let reasons = if all {
                &["skipped_hard_links", "skipped_mounts"][..]
            } else {
                &[
                    "skipped_foreign_owner",
                    "skipped_inaccessible",
                    "skipped_unreachable",
                ][..]
            };
            let wanted = if all {
                None
            } else {
                Some(index(
                    part.strip_prefix("aclcheck-")
                        .ok_or_else(|| invalid("route.unknown_site_step"))?,
                )?)
            };
            for order in access_orders(plan)?.into_iter().filter(|order| {
                order.input["scope"] == "tree" && wanted.is_none_or(|i| order.index == i)
            }) {
                let output = observation(outputs, &format!("{prefix}-acl-{}", order.index))?;
                if output["changes"].as_i64().is_none()
                    || reasons.iter().any(|key| output[*key] != 0)
                {
                    return Err(invalid("route.publish_failed"));
                }
            }
        }
        _ => return Err(invalid("route.unknown_gateway_step")),
    }
    Ok(())
}

use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode},
    response::Response,
};

use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db, request_id, respond},
    engine,
    firewall_ingress::PhpIngress,
};

pub(crate) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    let request = request_id(&headers);
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let answer = match admit_once(peer, &capture, keyed, &request).await {
        Ok(Ok((result, operation))) => {
            if let Some(operation) = operation
                && let Err(error) = engine::publish_start(operation).await
            {
                tracing::error!(operation, %error, "route.create start publish was not confirmed");
            }
            (
                StatusCode::ACCEPTED,
                json!({"data":result,"meta":{"request_id":request}}),
                None,
            )
        }
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::warn!(%failure, "route.create admission failed");
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.engine_plan_unavailable",
                "The private Route plan could not be admitted.",
                json!({}),
            )
        }
    };
    respond(answer.0, &request, answer.1)
}

#[derive(laravel::db::FromRow)]
struct Placement {
    project: i64,
    node: i64,
    updated_at: Option<String>,
    domain_suffix: Option<String>,
    address: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct ExistingStart {
    id: i64,
    idempotency_fingerprint: Option<String>,
}

async fn admit_once(
    peer: SocketAddr,
    capture: &Value,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(Value, Option<i64>), Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    let instance = number(&capture["instance_id"])?;
    let node = number(&capture["node_id"])?;
    if !allows_serving(caller.id, node).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({}),
        )));
    }
    let project = number(&capture["project_id"])?;
    let domain = text(capture, "domain")?;
    if !crate::route_engine::valid_domain(domain) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            "The Route domain is invalid.",
            json!({}),
        )));
    }
    let expected_route = capture["pending_route_id"].as_i64();
    let prior = text(capture, "catalog_caddy_sha256")?;
    if prior.len() != 64 || !prior.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(invalid("route.engine_input_invalid"));
    }
    let mut payload = capture["plan"].clone();
    let plan = &payload["route_create"];
    if plan["domain"] != domain
        || plan["site_nodes"] != json!([node])
        || payload["execution_secrets"] != json!([])
        || plan["route_id"] != expected_route.unwrap_or(0)
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let steps = build_guarded(plan)?;
    let report = engine::node_report(node).await?;
    let has = |key: &str, value: &str| {
        report[key]
            .as_array()
            .is_some_and(|values| values.iter().any(|entry| entry == value))
    };
    let acl = steps.iter().any(|step| step.action == "posix.acl.ensure");
    if !has("features", "tls.csr_input")
        || !has("features", route_caddy::FEATURE)
        || acl
            && [
                "posix.acl.tree",
                "posix.acl.tree_options",
                "posix.acl.tree_hard_links",
            ]
            .iter()
            .any(|value| !has("features", value))
        || steps
            .iter()
            .filter(|step| step.node_id != 0)
            .any(|step| !has("actions", &step.action))
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.create_engine_ineligible",
            "The Node has not reported the required Route actions.",
            json!({}),
        )));
    }

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    // Get SQLite's write reservation before rechecking the mutable catalog.
    tx.query("update instances set id = id where id = ?")
        .bind(instance)
        .statement()
        .await?;
    let placement = tx.query(
        "select i.project_id as project, i.node_id as node, i.updated_at, n.tld as domain_suffix, n.wireguard_ip as address
         from instances i join nodes n on n.id = i.node_id
         where i.id = ? and i.status = 'active' and i.selected_php_version is null
         and n.status = 'active' and n.platform = 'linux' and n.cluster_id is null
         and exists (select 1 from node_roles r where r.node_id = n.id and r.role = 'app-dev' and r.status = 'active')"
    ).bind(instance).select_one_as::<Placement>().await?;
    if !placement.is_some_and(|p| {
        p.node == node
            && p.project == project
            && p.updated_at.as_deref() == capture["instance_updated_at"].as_str()
            && p.address.as_deref().and_then(|ip| ip.split('/').next()) == plan["probes"][0]["address"].as_str()
            && p.domain_suffix
                .is_some_and(|suffix| domain.ends_with(&format!(".{suffix}")))
    }) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_stale",
            "The Route target changed during planning.",
            json!({}),
        )));
    }

    if let Some((key, fingerprint)) = keyed {
        if let Some(existing) = tx.query("select id, idempotency_fingerprint from operations where kind = 'route.create' and idempotency_key = ?")
            .bind(key).select_one_as::<ExistingStart>().await? {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint) {
                return Ok(Err(error(StatusCode::CONFLICT, "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.", json!({}))));
            }
            let answer = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok(Ok((answer,None)));
        }
    }

    let domain_used = tx
        .query("select id from routes where domain = ?")
        .bind(domain)
        .scalar::<i64>()
        .await?;
    let target_used = tx.query("select r.id from routes r join route_targets t on t.route_id = r.id
        where t.instance_id = ? and r.web_root is null and r.id != ? limit 1")
        .bind(instance).bind(expected_route.unwrap_or(0)).scalar::<i64>().await?;
    if domain_used != expected_route || target_used.is_some() {
        let code = if domain_used != expected_route {
            "route.domain_conflict"
        } else {
            "route.target_conflict"
        };
        return Ok(Err(error(
            StatusCode::CONFLICT,
            code,
            "The Route hostname or Instance is already assigned.",
            json!({}),
        )));
    }
    if let Some(route) = expected_route {
        let pending = tx.query("select r.id from routes r join route_targets t on t.route_id = r.id
            where r.id = ? and r.node_id = ? and r.project_id = ? and r.web_root is null and r.cluster_id is null
              and r.status = 'pending' and r.sites_published = 0 and r.kind = 'app' and r.provenance = 'explicit'
              and r.publication = 'private' and r.replaces_route_id is null and r.replaced_by_route_id is null
              and t.instance_id = ? and t.position = 0 and (select count(*) from route_targets where route_id = r.id) = 1
              and exists (select 1 from operations o where o.kind = 'route.create' and o.target_type = 'route'
                and o.target_id = r.id and o.status = 'failed' and json_extract(o.input,'$.route_publication_protocol') = 3)")
            .bind(route).bind(node).bind(project).bind(instance).scalar::<i64>().await?;
        if pending != Some(route) {
            return Ok(Err(error(StatusCode::CONFLICT, "route.publication_stale",
                "The pending Route changed during planning.", json!({}))));
        }
    }
    let hold = tx
        .query(
            "select operation_id from route_publication_holds where node_id = ? union all
                         select operation_id from route_withdrawal_holds where node_id = ? limit 1",
        )
        .bind(node)
        .bind(node)
        .scalar::<i64>()
        .await?;
    if hold.is_some() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_held",
            "The serving Node has a Route publication in progress.",
            json!({}),
        )));
    }

    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let route = if let Some(route) = expected_route {
        route
    } else {
        let route = tx.query("insert into routes (project_id,node_id,domain,provenance,publication,status,kind,sites_published,created_at,updated_at)
                          values (?, ?, ?, 'explicit', 'private', 'pending', 'app', 0, ?, ?) returning id")
        .bind(project).bind(node).bind(domain).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.reserve_failed"))?;
        tx.query("insert into route_targets (route_id,instance_id,position,created_at,updated_at) values (?, ?, 0, ?, ?)")
            .bind(route).bind(instance).bind(&at).bind(&at).statement().await?;
        route
    };
    payload["route_create"]["route_id"] = json!(route);
    payload["route_create"]["catalog_caddy_sha256"] = json!(prior);
    payload["route_create"]["allow_caddy_absent"] = json!(capture["allow_caddy_absent"] == true);
    payload["route_create"]["staged_caddy"] = json!(true);
    payload["route_publication_protocol"] = json!(3);
    payload["route_lifecycle"]["route_id"] = json!(route);
    payload["route_lifecycle"]["result_route_id"] = json!(route);
    for (field, value) in [
        ("route_id", json!(route)),
        ("node_ids", json!([node])),
        ("access_node_ids", json!([node])),
        ("caller_node_id", json!(caller.id)),
        ("instance_id", json!(instance)),
        ("created", json!(expected_route.is_none())),
        ("mode", json!("converge")),
        ("target_instance_ids", json!([instance])),
        ("previous_target_instance_ids", json!([instance])),
        (
            "instance_placements",
            json!([{"instance_id":instance,"node_id":node,"production":false}]),
        ),
        ("removed_instance_ids", json!([])),
        ("public_process", json!(false)),
        ("detached_instances", json!([])),
    ] {
        payload[field] = value;
    }
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,status,sequence,attempts,
                              triggered_by,request_id,idempotency_key,idempotency_fingerprint,write_nodes,created_at,updated_at)
                              values (1,'route.create','route',?,?,?,?, '[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(route).bind(node).bind(format!("route:{route}")).bind(payload.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(json!([node]).to_string()).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.operation_reserve_failed"))?;
    tx.query(
        "insert into route_publication_holds (node_id,operation_id,created_at) values (?, ?, ?)",
    )
    .bind(node)
    .bind(operation)
    .bind(&at)
    .statement()
    .await?;
    crate::route_engine::bind(&mut tx, operation, &steps).await?;
    let answer = crate::firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok((answer, Some(operation))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_engine::StepOutput;

    fn private_site() -> Value {
        json!({
            "domain":"hello.orbit", "site_nodes":[2], "nodes":{"2":{"account":"orbit"}}, "trust":[2],
            "acl":[], "links":[], "url_lines":[], "php_files":[], "php_tests":[], "php_reloads":[],
            "dns":[], "lan":[], "ingress_ports":[], "env_files":[], "ingress":[], "awake":[],
            "leaves":[{"node_id":2,"scope":"app-instance-1","domain":"hello.orbit",
                "directory":"/etc/caddy/orbit-certificates/app-instance-1/versions/0123456789abcdef",
                "current":"/etc/caddy/orbit-certificates/app-instance-1/current","target":"versions/0123456789abcdef","user":"orbit"}],
            "caddy":[{"node_id":2,"content":"fixture Caddyfile"}],
            "probes":[{"node_id":2,"domain":"hello.orbit","address":"10.231.0.2"}]
        })
    }

    #[test]
    fn preflights_are_independent_and_csr_needs_both_checks() {
        let graph = build(&private_site()).unwrap();
        let find = |name| graph.iter().find(|step| step.name == name).unwrap();
        assert_eq!(find("site-2-account-0").after, Vec::<String>::new());
        assert_eq!(find("site-2-read-trust").after, Vec::<String>::new());
        assert_eq!(
            find("csr-0").after,
            ["site-2-accounts", "site-2-trustcheck"]
        );
        assert_eq!(find("site-2-cert-0").after, ["sign-0"]);
        assert_eq!(find("probe-0").after, ["site-2-caddy"]);
        assert_eq!(
            graph
                .iter()
                .filter(|step| step.action == "route.probe")
                .count(),
            1
        );
    }

    #[test]
    fn keeps_certificate_key_copy_local_and_guards_the_reload() {
        let plan = private_site();
        let graph = build(&plan).unwrap();
        let mut outputs = Outputs::new();
        outputs.insert("site-2-account-0".into(), StepOutput {
            output: Some(json!({"state":"present","user":"orbit","group":"work","gid":42,"home":"/home/orbit"}).to_string()), done_ms: Some(1),
        });
        let key = input(
            &plan,
            graph
                .iter()
                .find(|step| step.name == "site-2-key-0")
                .unwrap(),
            &outputs,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            key["source_path"],
            "/etc/caddy/orbit-certificates/app-instance-1/versions/0123456789abcdef/key.pem"
        );
        assert_eq!(key["owner"]["group"], "work");
        assert!(key.get("content").is_none());
        let hash = "a".repeat(64);
        outputs.insert(
            "site-2-read-caddy".into(),
            StepOutput {
                output: Some(json!({"state":"present","type":"file","sha256":hash}).to_string()),
                done_ms: Some(2),
            },
        );
        let reload = graph
            .iter()
            .find(|step| step.name == "site-2-caddy")
            .unwrap();
        assert_eq!(
            input(&plan, reload, &outputs).unwrap().unwrap()["files"][0]["from_sha256"],
            hash
        );
        let mut stale = plan.clone();
        stale["catalog_caddy_sha256"] = json!("c".repeat(64));
        assert!(input(&stale, reload, &outputs).is_err());
    }
}
