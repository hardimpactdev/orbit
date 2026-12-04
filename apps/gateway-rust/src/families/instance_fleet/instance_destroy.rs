//! Receipt-driven removal of a Gateway-admitted development clone.
use laravel::db::AnyTransaction;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
};

pub(crate) const PLAN: &str = "instance.destroy.development-clone";
const KIND: &str = "instance.destroy";

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt(node, line)),
};

const INCOMPLETE: &str = "instance.removal_incomplete";
const RULE_SLOTS: usize = 16;
const DISK_SLOTS: usize = 4;
const SPARE_SLOTS: usize = 4;

#[derive(Debug, PartialEq)]
pub(super) enum Work {
    Send(Value),
    Done(&'static str),
    Skip,
}

#[derive(Debug)]
pub(super) struct Refusal(pub(super) &'static str);

pub(super) struct Container<'a> {
    instance_id: i64,
    name: &'a str,
    project: &'a str,
    pool: &'a str,
    acl: &'a str,
    firewall_prefix: &'a str,
    inner: Option<&'a str>,
    ci_hold: bool,
}

/// Keep the retained ordinary graph intact. A volume-bearing graph must bind
/// the read-only inventory before any host mutation and check removal afterward.
pub(crate) fn validates_inner_steps(input: &Value, steps: &[crate::route_engine::Step]) -> bool {
    let container = &input["container_destroy"];
    let inner = !container["inner_volume"].is_null();
    let ci_hold = container["ci_hold"] == true;
    if !inner && !ci_hold {
        return true;
    }
    use std::collections::{BTreeMap, BTreeSet};

    let graph: BTreeMap<_, _> = steps
        .iter()
        .map(|step| (step.name.as_str(), step))
        .collect();
    let behind = |step: &str, required: &str| {
        let mut pending = vec![step];
        let mut seen = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if !seen.insert(name) {
                continue;
            }
            if let Some(row) = graph.get(name) {
                if row.after.iter().any(|parent| parent == required) {
                    return true;
                }
                pending.extend(row.after.iter().map(String::as_str));
            }
        }
        false
    };
    let mut previous = BTreeSet::new();
    let ordered = steps.iter().all(|step| {
        let ready = step
            .after
            .iter()
            .all(|dependency| previous.contains(dependency.as_str()));
        previous.insert(step.name.as_str());
        ready
    });
    let ci_release = !ci_hold
        || (graph.get("ci-release").is_some_and(|step| {
            step.action == "instance.ci_release" && step.node_id == 0 && step.target == "gateway"
        }) && behind("ci-release", "verify")
            && behind("verify", "relist")
            && behind("relist", "delete")
            && ["verify", "relist", "delete"].iter().all(|name| {
                graph
                    .get(name)
                    .is_some_and(|step| step_action(name) == Some(step.action.as_str()))
            }));
    if !ci_release || !ordered {
        return false;
    }
    if !inner {
        return true;
    }
    ordered
        && graph.len() == steps.len()
        && [
            "read",
            "volumes",
            "plan",
            "stop",
            "delete",
            "inner",
            "build",
            "relist-inner",
            "verify",
        ]
        .iter()
        .all(|name| {
            graph
                .get(name)
                .is_some_and(|step| step_action(name) == Some(step.action.as_str()))
        })
        && behind("plan", "volumes")
        && ["check", "rules", "ruleplan", "guard", "relist"]
            .iter()
            .all(|name| {
                graph
                    .get(name)
                    .is_some_and(|step| step_action(name) == Some(step.action.as_str()))
            })
        && behind("stop", "plan")
        && behind("stop", "check")
        && behind("stop", "ruleplan")
        && behind("check", "read")
        && behind("ruleplan", "rules")
        && behind("guard", "stop")
        && behind("delete", "guard")
        && behind("verify", "relist")
        && behind("inner", "delete")
        && behind("build", "delete")
        && behind("verify", "relist-inner")
        && ["inner", "build"]
            .iter()
            .all(|step| behind("relist-inner", step))
        && (0..DISK_SLOTS).all(|slot| {
            let name = format!("detach-{slot}");
            graph
                .get(name.as_str())
                .is_some_and(|step| step.action == "incus.device.ensure")
                && behind(&name, "stop")
                && behind("delete", &name)
        })
        && (0..SPARE_SLOTS).all(|slot| {
            let name = format!("spare-{slot}");
            graph
                .get(name.as_str())
                .is_some_and(|step| step.action == "incus.volume.ensure")
                && behind(&name, "delete")
                && behind("relist-inner", &name)
        })
}

/// Extend the prepared ordinary graph without changing the order of its existing steps.
pub(crate) fn prepare_nested_cleanup(
    input: &Value,
    node: i64,
    steps: &[crate::route_engine::Step],
) -> laravel::Result<Vec<crate::route_engine::Step>> {
    use crate::route_engine::Step;
    use orbit_executor_core::action::Action;

    if validates_inner_steps(input, steps) {
        return Ok(steps.to_vec());
    }
    let c = &input["container_destroy"];
    let inner = !c["inner_volume"].is_null();
    let ci_hold = c["ci_hold"] == true;
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    if steps.iter().any(|step| {
        matches!(
            step.name.as_str(),
            "volumes" | "plan" | "inner" | "build" | "relist-inner" | "ci-release"
        ) || step.name.starts_with("spare-")
    }) {
        return Err(invalid());
    }
    let host = |name: &str, action, parent: &str| {
        Step::host(name, node, action, vec![parent.to_owned()], 600_000, 15_000)
    };
    let mut result = Vec::new();
    for mut step in steps.iter().cloned() {
        if inner && step.name == "rules" {
            result.push(host("volumes", Action::IncusVolumeList, "check"));
            result.push(Step::local(
                "plan",
                "instance.destroy_check",
                vec!["volumes".into()],
                30_000,
            ));
            step.after.push("plan".into());
        }
        if inner && step.name == "acl" {
            result.push(host("inner", Action::IncusVolumeEnsure, "delete"));
            result.push(host("build", Action::IncusVolumeEnsure, "inner"));
            let mut last = String::from("build");
            for slot in 0..SPARE_SLOTS {
                let name = format!("spare-{slot}");
                result.push(host(&name, Action::IncusVolumeEnsure, &last));
                last = name;
            }
            step.after.push(last);
        }
        if inner && step.name == "verify" {
            result.push(host("relist-inner", Action::IncusVolumeList, "relist"));
            step.after.push("relist-inner".into());
        }
        let verified = step.name == "verify";
        result.push(step);
        if ci_hold && verified {
            let mut release = Step::local(
                "ci-release",
                "instance.ci_release",
                vec!["verify".into()],
                250_000,
            );
            release.resend_ms = 255_000;
            result.push(release);
        }
    }
    if !validates_inner_steps(input, &result) {
        return Err(invalid());
    }
    Ok(result)
}

pub(crate) fn matches_admitted_clone(input: &Value, instance: i64, node: i64) -> bool {
    Container::from(input, instance, node).is_ok()
}

impl<'a> Container<'a> {
    pub(super) fn from(input: &'a Value, instance_id: i64, node_id: i64) -> Result<Self, Refusal> {
        let c = &input["container_destroy"];
        let source = c["clone_source_instance_id"].as_i64();
        let name = format!("instance-{instance_id}");
        let rule_prefix = format!("orbit:{name}-");
        if instance_id < 1
            || node_id < 1
            || input["instance_id"] != instance_id
            || input["node_id"] != node_id
            || input["environment"] != "development"
            || input["force"] != true
            || !input["name"]
                .as_str()
                .is_some_and(|name| !name.is_empty() && name != "default")
            || c["instance_id"] != instance_id
            || c["name"] != name
            || c["acl"] != name
            || c["firewall_prefix"] != rule_prefix
            || !matches!(
                c["project"].as_str(),
                Some("orbit-instances" | "orbit-instances-nested")
            )
            || c["pool"] != "orbit-instances"
            || source.is_none_or(|id| id < 1 || id == instance_id)
            || (!c["inner_volume"].is_null()
                && !(c["project"] == "orbit-instances-nested"
                    && c["inner_volume"] == format!("inner-{instance_id}")))
            || !(c["ci_hold"].is_null()
                || (c["project"] == "orbit-instances-nested" && c["ci_hold"] == true))
        {
            return Err(Refusal(
                "the admitted clone identity is outside the removal plan",
            ));
        }

        Ok(Self {
            instance_id,
            name: c["name"].as_str().unwrap_or_default(),
            project: c["project"].as_str().unwrap_or_default(),
            pool: c["pool"].as_str().unwrap_or_default(),
            acl: c["acl"].as_str().unwrap_or_default(),
            firewall_prefix: c["firewall_prefix"].as_str().unwrap_or_default(),
            inner: c["inner_volume"].as_str(),
            ci_hold: c["ci_hold"] == true,
        })
    }

    pub(super) fn work(
        &self,
        step: &str,
        output: impl Fn(&str) -> Option<String>,
    ) -> Result<Work, Refusal> {
        let read = || checked_read(answer(&output, "read")?, self.pool, self.inner);
        let volume = |name| {
            Work::Send(json!({"project":self.project,"pool":self.pool,
            "name":name,"state":"absent","timeout_ms":300_000,"with_snapshots":true}))
        };
        let rules = || inventory(answer(&output, "rules")?, "rules");
        let ensure = |state: &str| {
            Work::Send(json!({
                "project": self.project, "name": self.name, "state": state,
                "force": true, "timeout_seconds": 300,
            }))
        };
        let work = match step {
            "read" => Work::Send(json!({
                "project": self.project, "name": self.name, "timeout_seconds": 30, "expanded": true,
            })),
            "check" => Work::Done(if read()?.is_some() {
                "checked"
            } else {
                "absent"
            }),
            "volumes" if self.inner.is_some() => Work::Send(json!({
                "project":self.project,"pool":self.pool,"name_prefix":format!("spare-{}-", self.inner.unwrap_or_default()),
                "timeout_ms":30_000,
            })),
            "plan" if self.inner.is_some() => {
                self.spares(&output)?;
                Work::Done("planned")
            }
            "inner" if self.inner.is_some() => volume(self.inner.unwrap_or_default().into()),
            "build" if self.inner.is_some() => {
                volume(format!("build-{}", self.inner.unwrap_or_default()))
            }
            step if step.starts_with("spare-") && self.inner.is_some() => {
                let slot = step["spare-".len()..]
                    .parse::<usize>()
                    .ok()
                    .filter(|slot| *slot < SPARE_SLOTS)
                    .ok_or(Refusal("the spare slot is outside the removal plan"))?;
                match self.spares(&output)?.get(slot) {
                    Some(name) => volume(name.clone()),
                    None => Work::Skip,
                }
            }
            "rules" => Work::Send(json!({"comment_prefix": self.firewall_prefix})),
            "ruleplan" => {
                let rows = rules()?;
                if rows.len() > RULE_SLOTS || rows.iter().any(|rule| !self.owned_rule(rule)) {
                    return Err(Refusal(
                        "an owned firewall rule cannot be deleted by its tuple",
                    ));
                }
                Work::Done("planned")
            }
            "stop" => match read()? {
                Some(read) if read["status"] != "Stopped" && read["ephemeral"] != true => {
                    ensure("stopped")
                }
                _ => Work::Skip,
            },
            "guard" => {
                if read()?.is_some_and(|read| {
                    read["config"]["security.protection.delete"]
                        .as_str()
                        .is_some_and(|value| {
                            matches!(
                                value.to_ascii_lowercase().as_str(),
                                "true" | "1" | "yes" | "on"
                            )
                        })
                }) {
                    return Err(Refusal("the container is protected from deletion"));
                }
                Work::Done("unprotected")
            }
            "delete" => {
                if read()?.is_some() {
                    ensure("absent")
                } else {
                    Work::Skip
                }
            }
            "acl" => Work::Send(json!({
                "project": "default", "name": self.acl, "state": "absent", "timeout_ms": 60_000,
            })),
            "relist" => Work::Send(json!({
                "project": self.project, "pool": self.pool, "name_prefix": self.name,
                "timeout_ms": 30_000,
            })),
            "relist-inner" if self.inner.is_some() => Work::Send(json!({
                "project":self.project,"pool":self.pool,"name_prefix":self.inner,"timeout_ms":30_000,
            })),
            "verify" => {
                let volumes = inventory(answer(&output, "relist")?, "volumes")?;
                if volumes
                    .iter()
                    .any(|volume| !volume["type"].is_string() || !volume["name"].is_string())
                {
                    return Err(Refusal("the relist answer holds no typed volumes"));
                }
                if volumes.iter().any(|volume| {
                    (volume["type"] == "container" && volume["name"] == self.name)
                        || (volume["type"] == "custom"
                            && self.inner.is_some_and(|inner| volume["name"] == inner))
                }) {
                    return Err(Refusal("an owned Incus resource still exists"));
                }
                if let Some(inner) = self.inner {
                    let volumes = inventory(answer(&output, "relist-inner")?, "volumes")?;
                    for volume in volumes {
                        let kind = volume["type"]
                            .as_str()
                            .ok_or(Refusal("untyped Incus volume"))?;
                        let name = volume["name"]
                            .as_str()
                            .ok_or(Refusal("untyped Incus volume"))?;
                        if kind == "custom" && name == inner {
                            return Err(Refusal("the inner volume still exists"));
                        }
                    }
                }
                Work::Done("verified")
            }
            "discard" => Work::Send(json!({"legacy": true})),
            step if self.inner.is_none() && step.starts_with("detach-") => Work::Skip,
            step if step.starts_with("detach-") => {
                let slot = step["detach-".len()..]
                    .parse::<usize>()
                    .ok()
                    .filter(|slot| *slot < DISK_SLOTS)
                    .ok_or(Refusal("the disk slot is outside the removal plan"))?;
                let read = read()?;
                let disks = read.as_ref().and_then(|row| row["disks"].as_array());
                let device = disks
                    .into_iter()
                    .flatten()
                    .filter(|disk| {
                        disk["origin"] == "instance"
                            && !disk["pool"].is_null()
                            && !disk["source"].is_null()
                    })
                    .nth(slot);
                match device {
                    Some(device) => Work::Send(json!({"project":self.project,"instance":self.name,
                        "device":device["key"],"state":"absent","timeout_ms":60_000})),
                    None => Work::Skip,
                }
            }
            step if step.starts_with("rule-") => {
                let slot = step["rule-".len()..]
                    .parse::<usize>()
                    .ok()
                    .filter(|slot| *slot < RULE_SLOTS)
                    .ok_or(Refusal("the firewall slot is outside the removal plan"))?;
                match rules()?.get(slot) {
                    Some(rule) if self.owned_rule(rule) => {
                        let mut rule = rule.clone();
                        rule["ensure"] = json!("absent");
                        Work::Send(rule)
                    }
                    Some(_) => {
                        return Err(Refusal("the firewall rule no longer matches the clone"));
                    }
                    None => Work::Skip,
                }
            }
            step => {
                let id = self.instance_id;
                let path = match step {
                    "file-mail" => format!("/var/lib/orbit/instance-mail/instance-{id}"),
                    "file-mirror" => format!("/var/lib/orbit/instance-repositories/{id}.git"),
                    "file-seeding" => {
                        format!("/var/lib/orbit/instance-repositories/{id}.git.seeding")
                    }
                    "file-base" => format!("/var/tmp/orbit-task-base-{id}"),
                    "file-asleep" => {
                        format!("/data/caddy/orbit/hibernation/app-instance-{id}.asleep")
                    }
                    "file-cold" => format!("/data/caddy/orbit/hibernation/app-instance-{id}.cold"),
                    "file-log" => format!("/data/caddy/orbit/hibernation/app-instance-{id}.log"),
                    "file-awake" => format!("/dev/shm/orbit/hibernation/app-instance-{id}.awake"),
                    "file-power" => format!("/var/lib/orbit/executor/power/{id}"),
                    _ => return Err(Refusal("the step is outside the clone removal plan")),
                };
                Work::Send(json!({"state": "absent", "path": path, "recursive": true}))
            }
        };
        Ok(work)
    }

    fn spares(&self, output: &impl Fn(&str) -> Option<String>) -> Result<Vec<String>, Refusal> {
        let prefix = format!("spare-{}-", self.inner.ok_or(Refusal("no inner volume"))?);
        let mut spares = Vec::new();
        for row in inventory(answer(output, "volumes")?, "volumes")? {
            let kind = row["type"]
                .as_str()
                .ok_or(Refusal("untyped Incus volume"))?;
            let name = row["name"]
                .as_str()
                .ok_or(Refusal("untyped Incus volume"))?;
            if kind == "custom"
                && let Some(suffix) = name.strip_prefix(&prefix)
            {
                let id = suffix.strip_prefix("seed-").unwrap_or(suffix);
                if !id.is_empty()
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    spares.push(name.to_owned());
                }
            }
        }
        if spares.len() > SPARE_SLOTS {
            return Err(Refusal("too many owned spare volumes"));
        }
        Ok(spares)
    }

    fn owned_rule(&self, rule: &Value) -> bool {
        rule["unaddressable"].is_null()
            && rule["comment"]
                .as_str()
                .is_some_and(|comment| comment.starts_with(self.firewall_prefix))
    }
}

fn answer(output: &impl Fn(&str) -> Option<String>, step: &str) -> Result<Value, Refusal> {
    output(step)
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(Value::is_object)
        .ok_or(Refusal("the receipt output is not a JSON object"))
}

fn inventory(mut answer: Value, field: &str) -> Result<Vec<Value>, Refusal> {
    answer[field]
        .take()
        .as_array_mut()
        .filter(|rows| rows.iter().all(Value::is_object))
        .map(std::mem::take)
        .ok_or(Refusal("the answer holds no typed inventory"))
}

fn checked_read(read: Value, pool: &str, inner: Option<&str>) -> Result<Option<Value>, Refusal> {
    if read["state"] == "absent" {
        return Ok(None);
    }
    let disks = read["disks"]
        .as_array()
        .ok_or(Refusal("the instance read holds no disks"))?;
    if read["state"] != "present"
        || !read["status"].is_string()
        || !read["ephemeral"].is_boolean()
        || !read["config"].is_object()
        || disks.iter().any(|disk| {
            !disk["key"].is_string()
                || !matches!(disk["origin"].as_str(), Some("instance" | "profile"))
                || disk.get("pool").is_none()
                || disk.get("source").is_none()
        })
    {
        return Err(Refusal("the instance read is not the typed answer"));
    }
    if read["type"] != "container"
        || !disks
            .iter()
            .any(|disk| disk["key"] == "root" && disk["pool"] == pool)
    {
        return Err(Refusal(
            "the admitted name is not a container on the admitted pool",
        ));
    }
    let custom: Vec<_> = disks
        .iter()
        .filter(|disk| !disk["pool"].is_null() && !disk["source"].is_null())
        .collect();
    if custom.len() > DISK_SLOTS
        || custom.iter().any(|disk| {
            disk["origin"] != "instance"
                || disk["pool"] != pool
                || !inner.is_some_and(|name| disk["source"] == name)
        })
    {
        return Err(Refusal(
            "a custom volume is outside the admitted clone removal plan",
        ));
    }
    Ok(Some(read))
}

#[derive(laravel::db::FromRow)]
struct Target {
    target_id: i64,
    node_id: i64,
}

async fn target(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
) -> laravel::Result<Target> {
    if row.kind != KIND
        || state["engine"]["owner"] != "rust"
        || state["engine"]["plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{}", row.id)
    {
        return Err(engine::fail("engine.instance_plan_mismatch"));
    }
    tx.query(
        "select target_id, node_id from operations where id=? and target_type='instance'
            and operation_version=1 and parent_operation_id is null
            and lock_key='instance:' || target_id",
    )
    .bind(row.id)
    .select_one_as()
    .await?
    .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))
}

fn step_action(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "incus.instance.read",
        "rules" => "ufw.rule.list",
        "ci-release" => "instance.ci_release",
        "relist" | "volumes" | "relist-inner" => "incus.volume.list",
        "inner" | "build" => "incus.volume.ensure",
        name if name.starts_with("spare-") => "incus.volume.ensure",
        "stop" | "delete" => "incus.instance.ensure",
        "acl" => "incus.acl.ensure",
        "discard" => "discard",
        "check" | "ruleplan" | "guard" | "verify" | "plan" => "instance.destroy_check",
        name if name.starts_with("detach-") => "incus.device.ensure",
        name if name.starts_with("rule-") => "ufw.ensure_rule",
        name if name.starts_with("file-") => "file.ensure",
        _ => return None,
    })
}

fn route_action(name: &str) -> Option<&'static str> {
    if name == "release" {
        return Some("route.release");
    }
    let (kind, _) = name.split_once('-')?;
    Some(match kind {
        "account" => "account.read",
        "identity" | "guard" => "route.guard",
        "dnsread" | "caddyread" => "file.read",
        "dnsunlink" | "caddyunlink" | "leaf" | "leafhome" => "file.ensure",
        "dns" | "withdraw" => "config.apply",
        "poll" => "http.probe",
        "sibling" => "route.probe",
        _ => return None,
    })
}

fn step_matches(step: &StepRow, target: &Target) -> bool {
    if step.on_failure != 0 || step.optional != 0 {
        return false;
    }
    if route_action(&step.name) == Some(step.action.as_str()) {
        return match step.action.as_str() {
            "route.guard" | "route.release" | "route.probe" => {
                step.node_id == 0 && step.target == "gateway"
            }
            _ => step.node_id > 0 && step.target == step.node_id.to_string(),
        };
    }
    if step_action(&step.name) != Some(step.action.as_str()) {
        return false;
    }
    if matches!(
        step.action.as_str(),
        "instance.destroy_check" | "instance.ci_release"
    ) {
        return step.node_id == 0 && step.target == "gateway";
    }
    let id = if step.action == "discard" {
        target.target_id
    } else {
        target.node_id
    };
    step.node_id == target.node_id && step.target == id.to_string()
}

enum Transition {
    Send(Value),
    Done(String),
    Failed { code: String, detail: String },
    RequestWithdrawal,
}

fn withdrawal(step: &StepRow, state: &Value) -> laravel::Result<Transition> {
    let work = &state["engine"]["withdrawal_work"];
    if work["name"] != step.name {
        return Ok(Transition::RequestWithdrawal);
    }
    if let Some(code) = work["code"].as_str() {
        return Ok(Transition::Failed {
            code: code.to_owned(),
            detail: work["detail"].as_str().unwrap_or_default().to_owned(),
        });
    }
    if let Some(output) = work["output"].as_str() {
        return Ok(Transition::Done(output.to_owned()));
    }
    if step.node_id > 0 && work["input"].is_object() {
        return Ok(Transition::Send(work["input"].clone()));
    }
    Err(engine::fail("engine.instance_plan_mismatch"))
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    loop {
        let work = {
            let _writer = WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            engine::claim(&mut tx, id).await?;
            let Some(row) = engine::operation(&mut tx, id).await? else {
                return Ok(());
            };
            let mut state = engine::state_of(&row);
            let pending = row.status == "queued" && state["engine"]["start_pending"] == true;
            if (!pending && row.status != "running") || !state["engine"]["finished_ms"].is_null() {
                return Ok(());
            }

            let target = target(&mut tx, &row, &state).await?;
            let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
            let container = Container::from(&input, target.target_id, target.node_id)
                .map_err(|refusal| engine::fail(refusal.0))?;
            let steps = engine::steps(&mut tx, id).await?;
            if steps.is_empty() || steps.iter().any(|step| !step_matches(step, &target)) {
                return Err(engine::fail("engine.instance_plan_mismatch"));
            }
            let now = engine::now_ms();
            if pending {
                state["engine"]["started_ms"] = json!(now);
                state["engine"]["start_pending"] = json!(false);
                let timestamp = json!(engine::now());
                engine::change(
                    &mut tx,
                    id,
                    false,
                    "status='running', started_at=?, dispatched_at=?, state=?",
                    vec![timestamp.clone(), timestamp, state.clone()],
                )
                .await?;
                tx.commit().await?;
                continue;
            }
            let failed = steps.iter().any(|step| step.status == "failed");
            let cancelled = row.cancel_requested_at.is_some();
            let sent = steps.iter().find(|step| {
                step.status == "sent"
                    && (!failed && !cancelled || step.first_order_expires_ms.is_some())
            });
            let next = match sent {
                Some(step) if deadline && step.resend_at_ms.is_some_and(|at| now >= at) => {
                    Some(step)
                }
                Some(_) => None,
                None if failed || cancelled => None,
                None => steps.iter().find(|step| step.status == "pending"),
            };
            let Some(step) = next else {
                if sent.is_none() {
                    state["engine"]["finished_ms"] = json!(now);
                    state["engine"]["withdrawal_requested"] = Value::Null;
                    state["engine"]["withdrawal_work"] = Value::Null;
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=null",
                        vec![state],
                    )
                    .await?;
                    tx.commit().await?;
                }
                return Ok(());
            };
            let work = if step.name == "ci-release"
                && container.ci_hold
                && steps
                    .iter()
                    .any(|row| row.name == "verify" && row.status == "done")
            {
                Transition::Send(json!({"node":target.node_id,"instance":target.target_id}))
            } else if route_action(&step.name).is_some() {
                withdrawal(step, &state)?
            } else {
                match container.work(&step.name, |name| {
                    steps
                        .iter()
                        .find(|row| row.name == name && row.status == "done")
                        .and_then(|row| row.output.clone())
                }) {
                    Ok(Work::Send(input)) => Transition::Send(input),
                    Ok(Work::Done(output)) => Transition::Done(output.to_owned()),
                    Ok(Work::Skip) => Transition::Done("not needed".to_owned()),
                    Err(refusal) => Transition::Failed {
                        code: INCOMPLETE.to_owned(),
                        detail: refusal.0.to_owned(),
                    },
                }
            };
            let work = match work {
                Transition::RequestWithdrawal => {
                    state["engine"]["withdrawal_requested"] = json!(step.name);
                    state["engine"]["withdrawal_work"] = Value::Null;
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=?",
                        vec![state, json!(step.name)],
                    )
                    .await?;
                    tx.commit().await?;
                    return Ok(());
                }
                Transition::Send(input) => {
                    if !receipt_bound::within_replay_window(
                        step.first_order_expires_ms,
                        now + engine::EXPIRES_AFTER_MS as i64,
                    ) {
                        engine::step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
                        tx.commit().await?;
                        return Ok(());
                    }
                    let mut step = step.clone();
                    step.sends += 1;
                    step.resend_at_ms = Some(now + step.resend_ms);
                    engine::step_update(&mut tx, step.id,
                        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                        vec![json!(step.sends), json!(now), json!(step.resend_at_ms)]).await?;
                    engine::change(&mut tx, id, false, "current_step=?", vec![json!(step.name)])
                        .await?;
                    Some((step, input, format!("instance:{}", target.target_id)))
                }
                Transition::Done(output) => {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='done', done_ms=?, output=?",
                        vec![json!(now), json!(output)],
                    )
                    .await?;
                    None
                }
                Transition::Failed { code, detail } => {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='failed', done_ms=?, error_code=?, error_detail=?",
                        vec![json!(now), json!(code), json!(detail)],
                    )
                    .await?;
                    None
                }
            };
            tx.commit().await?;
            work
        };
        if let Some((step, mut input, fence)) = work {
            if step.action == "instance.ci_release" {
                release_ci_hold(id, &step, &input).await?;
                continue;
            }
            if step.action == "config.apply" {
                engine::put_content(step.node_id, &mut input).await?;
            }
            if !receipt_bound::publish_step(id, &step, input, &fence).await? {
                return Ok(());
            }
        }
    }
}

async fn release_ci_hold(id: i64, step: &StepRow, input: &Value) -> laravel::Result<()> {
    engine::schedule_deadline(
        id,
        &step.name,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    let node = input["node"]
        .as_i64()
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    let instance = input["instance"]
        .as_i64()
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    let result = crate::families::instance::ci_runner_hold::Hold::Release
        .execute(node, instance)
        .await;
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    if let Some(current) = engine::steps(&mut tx, id)
        .await?
        .into_iter()
        .find(|current| {
            current.id == step.id && current.status == "sent" && current.sends == step.sends
        })
    {
        let receipt = if result.is_ok() {
            receipt_bound::Receipt::Done(String::new())
        } else {
            receipt_bound::Receipt::Failed {
                code: INCOMPLETE.to_owned(),
            }
        };
        receipt_bound::record(&mut tx, &current, receipt).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = engine::state_of(&row);
        if row.status != "running" || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let target = target(&mut tx, &row, &state).await?;
        let steps = engine::steps(&mut tx, id).await?;
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node)
        else {
            return Ok(());
        };
        if !step_matches(step, &target) {
            return Err(engine::fail("engine.instance_plan_mismatch"));
        }
        let identity = format!("{id}:{name}");
        let mut reply = &line;
        while reply["status"] == "refused" && reply["reason"] == "replayed_nonce" {
            reply = &reply["first"];
        }
        let receipt = if name == "discard"
            && step.first_order_expires_ms.is_some()
            && line["operation"] == identity
            && reply["operation"] == identity
            && reply["action"] == step.action
            && reply["target"] == step.target
            && matches!(
                serde_json::from_value::<Outcome>(reply.clone()),
                Ok(Outcome::Done)
            ) {
            Some(receipt_bound::Receipt::Done(String::new()))
        } else {
            let success = match step.action.as_str() {
                "incus.instance.read"
                | "ufw.rule.list"
                | "incus.volume.list"
                | "file.read"
                | "account.read" => "output",
                "discard" => "done",
                _ => "applied",
            };
            receipt_bound::result(step, &line, &identity, success, |_| true)
        };
        let Some(receipt) = receipt else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, step, receipt).await?;
        tx.commit().await?;
    }
    advance(id, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admitted() -> Value {
        json!({
            "instance_id": 41, "node_id": 3, "environment": "development", "force": true,
            "name": "proof-copy",
            "container_destroy": {
                "instance_id": 41, "project": "orbit-instances", "name": "instance-41",
                "pool": "orbit-instances", "acl": "instance-41", "clone_source_instance_id": 40,
                "firewall_prefix": "orbit:instance-41-",
            },
        })
    }

    fn running_container() -> Value {
        json!({
            "state": "present", "status": "Running", "type": "container", "ephemeral": false,
            "config": {},
            "disks": [{
                "key": "root", "origin": "instance", "pool": "orbit-instances", "source": null
            }],
        })
    }

    #[tokio::test]
    async fn queued_prepared_removal_starts_and_preserves_a_pending_cancel() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for schema in [
                "create table operations (id integer primary key, kind text, input text,
                 state text, status text, current_step text, cancel_requested_at text, lock_key text,
                 operation_version integer, target_type text, target_id integer, node_id integer,
                 parent_operation_id integer, sequence integer, started_at text, dispatched_at text, updated_at text)",
                "create table operation_engine_steps (id integer primary key, operation_id integer,
                 name text, node_id integer, action text, target text, after text, status text,
                 sends integer, budget_ms integer, resend_ms integer, first_sent_ms integer,
                 resend_at_ms integer, done_ms integer, output text, error_code text,
                 first_order_expires_ms integer, optional integer, on_failure integer, success text)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
            ] {
                db.query(schema).statement().await?;
            }
            db.query("insert into operations values (1,'instance.destroy',?,?,'queued',null,
                '2026-01-01 00:00:00','instance:41',1,'instance',41,3,null,1,null,null,null)")
                .bind(admitted().to_string())
                .bind(json!({"swamp_run_id":"engine-1","engine":{
                    "owner":"rust","plan":PLAN,"start_pending":true
                }}).to_string())
                .statement().await?;
            db.query("insert into operation_engine_steps values (1,1,'read',3,
                'incus.instance.read','3','[]','pending',0,600000,15000,null,null,null,null,null,null,0,0,'output')")
                .statement().await?;

            advance(1, false).await?;
            advance(1, true).await?;

            let mut tx = db.begin().await?;
            let row = engine::operation(&mut tx, 1).await?.unwrap();
            let state = engine::state_of(&row);
            assert_eq!(row.status, "running");
            assert!(row.cancel_requested_at.is_some());
            assert_eq!(state["engine"]["start_pending"], false);
            assert!(state["engine"]["started_ms"].is_number());
            assert!(state["engine"]["finished_ms"].is_number());
            assert_eq!(engine::steps(&mut tx, 1).await?[0].sends, 0);
            Ok(())
        }).await
    }

    #[test]
    fn only_a_distinct_forced_development_clone_has_a_plan() {
        let mut input = admitted();
        assert!(Container::from(&input, 41, 3).is_ok());
        assert!(Container::from(&input, 40, 3).is_err());
        assert!(Container::from(&input, 41, 2).is_err());
        input["container_destroy"]["clone_source_instance_id"] = json!(41);
        assert!(Container::from(&input, 41, 3).is_err());
    }

    #[test]
    fn read_receipt_controls_stop_and_delete_and_checks_the_pool() {
        let input = admitted();
        let container = Container::from(&input, 41, 3).unwrap();
        let mut read = running_container();
        let stopped = container.work("stop", |_| Some(read.to_string())).unwrap();
        assert!(matches!(stopped, Work::Send(input) if input["state"] == "stopped"));
        read["ephemeral"] = json!(true);
        assert_eq!(
            container.work("stop", |_| Some(read.to_string())).unwrap(),
            Work::Skip
        );
        assert!(
            matches!(container.work("delete", |_| Some(read.to_string())), Ok(Work::Send(input)) if input["state"] == "absent")
        );
        read["disks"][0]["pool"] = json!("foreign");
        assert!(container.work("check", |_| Some(read.to_string())).is_err());
        assert!(container.work("check", |_| None).is_err());
    }

    #[test]
    fn malformed_inventories_do_not_authorize_mutations() {
        let input = admitted();
        let container = Container::from(&input, 41, 3).unwrap();
        let rules = json!({"rules": [{"unaddressable": true, "comment": "orbit:instance-41-web"}]});
        assert!(
            container
                .work("ruleplan", |_| Some(rules.to_string()))
                .is_err()
        );
        assert!(
            container
                .work("rule-0", |_| Some(rules.to_string()))
                .is_err()
        );
        assert!(
            container
                .work("verify", |_| Some(json!({"volumes": [null]}).to_string()))
                .is_err()
        );
        let present = json!({"volumes": [{"type": "container", "name": "instance-41"}]});
        assert!(
            container
                .work("verify", |_| Some(present.to_string()))
                .is_err()
        );
    }
    #[test]
    fn inner_volume_removal_detaches_only_the_owned_disk_and_removes_owned_spares() {
        let mut input = admitted();
        input["container_destroy"]["project"] = json!("orbit-instances-nested");
        input["container_destroy"]["inner_volume"] = json!("inner-41");
        let nested = Container::from(&input, 41, 3).unwrap();
        let mut read = running_container();
        let disk = json!({"key":"inner-pool","origin":"instance","pool":"orbit-instances","source":"inner-41"});
        read["disks"].as_array_mut().unwrap().push(disk);
        assert!(
            matches!(nested.work("detach-0", |_| Some(read.to_string())),
            Ok(Work::Send(input)) if input["device"] == "inner-pool")
        );
        assert_eq!(
            nested.work("detach-1", |_| Some(read.to_string())).unwrap(),
            Work::Skip
        );
        assert!(matches!(nested.work("inner", |_| None),
            Ok(Work::Send(input)) if input["name"] == "inner-41" && input["with_snapshots"] == true));
        assert!(matches!(nested.work("build", |_| None),
            Ok(Work::Send(input)) if input["name"] == "build-inner-41"));
        let volumes = json!({"volumes":[{"type":"custom","name":"spare-inner-41-seed-a3"},
            {"type":"custom","name":"spare-inner-41-not-owned"},{"type":"custom","name":"spare-inner-42-a3"}]});
        assert!(
            matches!(nested.work("spare-0", |_| Some(volumes.to_string())),
            Ok(Work::Send(input)) if input["name"] == "spare-inner-41-seed-a3")
        );
        assert_eq!(
            nested
                .work("spare-1", |_| Some(volumes.to_string()))
                .unwrap(),
            Work::Skip
        );
        read["disks"][1]["source"] = json!("inner-42");
        assert!(nested.work("check", |_| Some(read.to_string())).is_err());
        assert!(
            nested
                .work("verify", |name| Some(if name == "relist-inner" {
                    json!({"volumes":[{"type":"custom","name":"inner-41"}]}).to_string()
                } else {
                    json!({"volumes":[]}).to_string()
                }))
                .is_err()
        );
    }

    #[test]
    fn retained_clone_does_not_add_volume_work_and_nested_binding_requires_the_new_chain() {
        let mut input = admitted();
        let ordinary = Container::from(&input, 41, 3).unwrap();
        let read = running_container();
        assert_eq!(
            ordinary
                .work("detach-0", |_| Some(read.to_string()))
                .unwrap(),
            Work::Skip
        );
        assert!(ordinary.work("inner", |_| None).is_err());
        assert!(validates_inner_steps(&input, &[]));
        input["container_destroy"]["project"] = json!("orbit-instances-nested");
        input["container_destroy"]["inner_volume"] = json!("inner-41");
        assert!(!validates_inner_steps(&input, &[]));
        input["container_destroy"]["inner_volume"] = json!("inner-42");
        assert!(Container::from(&input, 41, 3).is_err());
    }
    #[test]
    fn a_proof_copy_cannot_bind_without_release_after_verified_removal() {
        use crate::route_engine::Step;

        let mut input = admitted();
        input["container_destroy"]["project"] = json!("orbit-instances-nested");
        input["container_destroy"]["ci_hold"] = json!(true);
        assert!(matches_admitted_clone(&input, 41, 3));
        assert!(!validates_inner_steps(&input, &[]));
        let step = |name: &str, action: &str, parent: Option<&str>, local: bool| Step {
            name: name.into(),
            action: action.into(),
            node_id: if local { 0 } else { 3 },
            target: if local { "gateway".into() } else { "3".into() },
            after: parent.into_iter().map(str::to_owned).collect(),
            budget_ms: 30_000,
            resend_ms: 10_000,
        };
        let mut graph = [
            step("delete", "incus.instance.ensure", None, false),
            step("relist", "incus.volume.list", Some("delete"), false),
            step("verify", "instance.destroy_check", Some("relist"), true),
            step("ci-release", "instance.ci_release", Some("verify"), true),
        ];
        assert!(validates_inner_steps(&input, &graph));
        graph.swap(2, 3);
        assert!(!validates_inner_steps(&input, &graph));
    }
    #[test]
    fn prepared_nested_removal_adds_volume_cleanup_without_rewriting_the_ordinary_chain() {
        use crate::route_engine::Step;

        let mut regular = Vec::new();
        let names = [
            "read", "check", "rules", "ruleplan", "stop", "guard", "detach-0", "detach-1",
            "detach-2", "detach-3", "delete", "acl", "relist", "verify",
        ];
        for (i, name) in names.into_iter().enumerate() {
            let action = step_action(name).unwrap();
            let local = action == "instance.destroy_check";
            regular.push(Step {
                name: name.into(),
                action: action.into(),
                node_id: if local { 0 } else { 3 },
                target: if local { "gateway".into() } else { "3".into() },
                after: i
                    .checked_sub(1)
                    .map(|p| names[p].into())
                    .into_iter()
                    .collect(),
                budget_ms: 30_000,
                resend_ms: 10_000,
            });
        }
        let mut input = admitted();
        let kept = prepare_nested_cleanup(&input, 3, &regular).unwrap();
        assert_eq!(
            kept.iter()
                .map(|s| (&s.name, &s.action, &s.after))
                .collect::<Vec<_>>(),
            regular
                .iter()
                .map(|s| (&s.name, &s.action, &s.after))
                .collect::<Vec<_>>()
        );
        input["container_destroy"]["project"] = json!("orbit-instances-nested");
        input["container_destroy"]["inner_volume"] = json!("inner-41");
        input["container_destroy"]["ci_hold"] = json!(true);
        let prepared = prepare_nested_cleanup(&input, 3, &regular).unwrap();
        assert!(validates_inner_steps(&input, &prepared));
        assert_eq!(prepared.last().unwrap().name, "ci-release");
        assert!(
            prepared
                .windows(2)
                .any(|s| s[0].name == "delete" && s[1].name == "inner")
        );
    }
}
