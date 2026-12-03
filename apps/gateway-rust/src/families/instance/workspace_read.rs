//! Shared read-only workspace observations for Instance and Task admission.

use std::{path::PathBuf, time::Duration};

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
    activity_http::gateway_db,
    engine,
    families::node_tool::control_ssh::{Endpoint, HostKey, ReadError, SshIdentity},
};

const PROJECTS: [&str; 2] = ["orbit-instances", "orbit-instances-nested"];
const LEGACY: &str = "instance.work_read";
const COMPOSED_ACTIONS: &[&str] = &[
    "file.read",
    "git.history.read",
    "git.worktree.read",
    "incus.instance.read",
];
const COMPOSED_FEATURES: &[&str] = &[
    "git.at_overridden_keys",
    "git.at_safe_directory",
    "git.history.count_set",
    "git.history.reachable_not_remotes",
    "git.history.reachable_sets",
    "git.history.reachable_skip",
    "git.history.reached",
    "git.worktree.counts_only",
    "git.worktree.heads_bound",
    "git.worktree.lossy_names",
    "git.worktree.untracked_except",
];
const SSH_READER: &str =
    include_str!("../../../../gateway/resources/instances/workspace-git-read.py");
const REQUEST: Duration = Duration::from_secs(4);
const SLICE: Duration = Duration::from_secs(2);
const REPLY: Duration = Duration::from_millis(500);
const LOOKUP: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
enum Transport {
    Legacy,
    Composed,
    Ssh,
}

fn select(report: &Value) -> Transport {
    let has = |field: &str, name: &str| {
        report[field]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == name))
    };
    if has("actions", LEGACY) {
        Transport::Legacy
    } else if COMPOSED_ACTIONS.iter().all(|name| has("actions", name))
        && COMPOSED_FEATURES.iter().all(|name| has("features", name))
    {
        Transport::Composed
    } else {
        Transport::Ssh
    }
}

#[derive(laravel::db::FromRow)]
struct Runtime {
    project: String,
    name: String,
}

impl Runtime {
    fn valid(&self, instance: i64) -> bool {
        PROJECTS.contains(&self.project.as_str()) && self.name == format!("instance-{instance}")
    }

    fn destination(&self) -> Value {
        json!({"project":self.project,"name":self.name})
    }
}

#[derive(laravel::db::FromRow)]
struct Placement {
    instance: i64,
    node: i64,
    project: i64,
    name: String,
    container: String,
    incus_project: String,
    workspace_baseline: Option<String>,
    host: Option<String>,
    user: String,
    key_type: Option<String>,
    key: Option<String>,
    fingerprint: Option<String>,
}

/// The legacy signed and pinned SSH branches share the stock workspace shape.
/// Composed reads that need history observations are fenced until those are available.
#[allow(dead_code, reason = "This reader is shared with the separate Tasks admission layer")]
pub async fn read(instance: i64, published: &[String]) -> laravel::Result<Value> {
    let started = Instant::now();
    let db = gateway_db()?;
    let row = db
        .query(
            "select i.id as instance,i.node_id as node,i.project_id as project,i.name,
                r.container_name as container,r.incus_project,r.workspace_baseline,
                n.wireguard_ip as host,n.user,n.ssh_host_key_type as key_type,
                n.ssh_host_key as key,n.ssh_host_fingerprint as fingerprint
         from instances i join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
         join nodes n on n.id=i.node_id where i.id=? and n.status='active'",
        )
        .bind(instance)
        .select_one_as::<Placement>()
        .await?;
    let Some(row) = row else {
        return Ok(shape(instance, &Value::Null, started));
    };
    let copy = Runtime {
        project: row.incus_project.clone(),
        name: row.container.clone(),
    };
    if !copy.valid(instance) {
        return Ok(shape(instance, &Value::Null, started));
    }
    let baseline: Value = if row.name == "default" {
        Value::Null
    } else {
        row.workspace_baseline
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default()
    };
    let fallback = if baseline.is_null() && row.name != "default" {
        db.query(
            "select i.id,r.incus_project,r.container_name from instances i
                  join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
                  where i.name='default' and i.project_id=? and i.node_id=?",
        )
        .bind(row.project)
        .bind(row.node)
        .select_one_as::<(i64, String, String)>()
        .await?
        .and_then(|(id, project, name)| {
            let runtime = Runtime { project, name };
            runtime.valid(id).then_some(runtime)
        })
    } else {
        None
    };
    let deadline = started + REQUEST;
    let report = timeout_at(
        deadline.min(Instant::now() + LOOKUP),
        engine::node_report(row.node),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default();
    let raw = match select(&report) {
        Transport::Legacy => {
            legacy(
                &row,
                &copy,
                fallback.as_ref(),
                &baseline,
                published,
                deadline,
            )
            .await
        }
        Transport::Composed => {
            composed(
                &row,
                &copy,
                fallback.as_ref(),
                &baseline,
                published,
                deadline,
            )
            .await?
        }
        Transport::Ssh => ssh(&row, &copy, fallback.as_ref(), &baseline, published).await,
    };
    Ok(shape(instance, &raw, started))
}

fn composed_unavailable() -> laravel::Error {
    laravel::abort_with(503, "instance.workspace_composed_unavailable")
}

async fn composed(
    row: &Placement,
    copy: &Runtime,
    default: Option<&Runtime>,
    baseline: &Value,
    published: &[String],
    deadline: Instant,
) -> laravel::Result<Value> {
    if default.is_some() {
        return Err(composed_unavailable());
    }
    let strings = |field: &Value| {
        field
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut untracked = strings(&baseline["untracked"]);
    for orbit_file in [".env", ".env.testing"] {
        if !untracked.iter().any(|name| name == orbit_file) {
            untracked.push(orbit_file.into());
        }
    }
    let contents = json!(untracked).to_string();
    let mut except = if contents.len() <= 200 {
        json!(untracked)
    } else {
        json!({"blob":{"content":contents}})
    };
    if except.is_object() {
        match timeout_at(deadline, engine::put_content(row.node, &mut except)).await {
            Err(_) => return Ok(unknown("timeout")),
            Ok(Err(_)) => return Ok(unknown("unreachable")),
            Ok(Ok(())) => {}
        }
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if left <= REPLY {
        return Ok(unknown("timeout"));
    }
    let input = json!({
        "worktree":"/srv/workspace","at":{"instance":copy.destination(),"user":"agent"},
        "budget_ms":(left-REPLY).as_millis(),"lossy_names":true,"untracked_except":except,
    });
    let result = timeout_at(
        deadline,
        engine::request_read(
            row.instance,
            row.node,
            "workspace-tree",
            "git.worktree.read",
            input,
        ),
    )
    .await;
    let tree: Value = match result {
        Err(_) | Ok(Ok(None)) => return Ok(unknown("timeout")),
        Ok(Err(_)) => return Ok(unknown("unreachable")),
        Ok(Ok(Some(answer))) if answer["status"] == "output" => answer["stdout"]
            .as_str()
            .and_then(|output| serde_json::from_str(output).ok())
            .ok_or_else(composed_unavailable)?,
        Ok(Ok(Some(_))) => return Err(composed_unavailable()),
    };
    if tree["state"] != "present" {
        return Err(composed_unavailable());
    }
    let mut exclusions = strings(&baseline["heads"]);
    exclusions.extend(published.iter().cloned());
    let heads = tree["heads"].as_array().ok_or_else(composed_unavailable)?;
    if !all_tips_excluded(heads, &exclusions) {
        return Err(composed_unavailable());
    }
    let branch = tree["branch"]
        .as_str()
        .filter(|name| !name.trim().is_empty());
    if branch.is_some_and(|name| {
        name.starts_with("heads/")
            || name == "stash"
            || name.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
    }) {
        return Err(composed_unavailable());
    }
    let head_commit = branch.and_then(|branch| {
        heads.iter().find_map(|head| {
            (head["ref"].as_str()?.strip_prefix("refs/heads/")? == branch)
                .then(|| head["commit"].as_str())
                .flatten()
        })
    });
    let seen = strings(&baseline["stashes"]);
    let stashes = tree["stashes"]
        .as_array()
        .ok_or_else(composed_unavailable)?
        .iter()
        .filter_map(|stash| {
            let commit = stash["commit"].as_str()?;
            (!seen.iter().any(|seen| seen == commit))
                .then(|| shorten(stash["label"].as_str().unwrap_or_default()))
        })
        .collect::<Vec<_>>();
    let paths = |value: &Value| {
        let count = value["count"].as_i64().filter(|count| *count >= 0)?;
        let paths = strings(&value["paths"]);
        if paths.len() < usize::try_from(count.min(5)).ok()? {
            return None;
        }
        Some(
            json!({"count":count,"names":paths.iter().take(5).map(|p| shorten(p)).collect::<Vec<_>>()}),
        )
    };
    Ok(json!({
        "state":"clean","reason":null,"baseline":if baseline.is_null() {"none"} else {"recorded"},
        "head":branch.map(shorten),"head_commit":head_commit,
        "modified":paths(&tree["modified"]).ok_or_else(composed_unavailable)?,
        "untracked":paths(&tree["untracked"]).ok_or_else(composed_unavailable)?,
        "commits":{"count":0,"branch_count":0,"branches":[],"head":0},
        "stashes":{"count":stashes.len(),"names":stashes.iter().take(5).collect::<Vec<_>>()},
    }))
}

fn all_tips_excluded(heads: &[Value], exclusions: &[String]) -> bool {
    heads.iter().all(|head| {
        head["ref"]
            .as_str()
            .is_some_and(|name| name.starts_with("refs/heads/"))
            && head["commit"]
                .as_str()
                .is_some_and(|commit| exclusions.iter().any(|excluded| excluded == commit))
    })
}

fn shorten(name: &str) -> String {
    if name.chars().count() > 200 {
        name.chars().take(199).chain(std::iter::once('…')).collect()
    } else {
        name.to_owned()
    }
}

async fn legacy(
    row: &Placement,
    copy: &Runtime,
    default: Option<&Runtime>,
    baseline: &Value,
    published: &[String],
    deadline: Instant,
) -> Value {
    let mut input = copy.destination();
    if let Some(default) = default {
        input["default"] = default.destination();
    }
    if !baseline.is_null() || !published.is_empty() {
        let state = json!({"baseline":baseline,"published":published});
        input["state"] = json!({"blob":{"content":state.to_string()}});
        match timeout_at(deadline, engine::put_content(row.node, &mut input)).await {
            Err(_) => return unknown("timeout"),
            Ok(Err(_)) => return unknown("unreachable"),
            Ok(Ok(())) => {}
        }
    }
    let mut sent = 0;
    let mut failed = 0;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left <= REPLY {
            break;
        }
        let budget = SLICE.min(left - REPLY);
        sent += 1;
        input["budget_ms"] = json!(budget.as_millis().max(1));
        match timeout(
            budget + REPLY,
            engine::request_read_at(
                row.instance,
                row.node,
                "workspace-read",
                LEGACY,
                &row.instance.to_string(),
                input.clone(),
            ),
        )
        .await
        {
            Ok(Ok(Some(answer))) => {
                if answer["status"] == "failed" && answer["code"] == "executor.order_expired" {
                    return unknown("timeout");
                }
                return answer["stdout"]
                    .as_str()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .filter(|_| answer["status"] == "output")
                    .unwrap_or_else(|| unknown("unreachable"));
            }
            Ok(Err(_)) => failed += 1,
            _ => {}
        }
    }
    unknown(if sent > 0 && sent == failed {
        "unreachable"
    } else {
        "timeout"
    })
}

async fn ssh(
    row: &Placement,
    copy: &Runtime,
    default: Option<&Runtime>,
    baseline: &Value,
    published: &[String],
) -> Value {
    match ssh_read(row, copy, default, baseline, published).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| unknown("unreachable")),
        Err(ReadError::Deadline) => unknown("timeout"),
        Err(_) => unknown("unreachable"),
    }
}

async fn ssh_read(
    row: &Placement,
    copy: &Runtime,
    default: Option<&Runtime>,
    baseline: &Value,
    published: &[String],
) -> Result<Vec<u8>, ReadError> {
    let host = row.host.as_deref().ok_or(ReadError::Invalid)?;
    host.parse::<std::net::IpAddr>()
        .map_err(|_| ReadError::Invalid)?;
    let endpoint = Endpoint::new(host, 22, &row.user)?;
    let algorithm = row.key_type.as_deref().ok_or(ReadError::Invalid)?;
    let key = row.key.as_deref().ok_or(ReadError::Invalid)?;
    let fingerprint = row.fingerprint.as_deref().ok_or(ReadError::Invalid)?;
    let key = HostKey::approved(&format!("{algorithm} {key}"), fingerprint)?;
    let home = PathBuf::from(std::env::var_os("ORBIT_HOME").ok_or(ReadError::Invalid)?);
    let path = home.join("ssh/id_ed25519");
    let identity = SshIdentity::configured(&path)?;
    // Both container names are validated against the placement before they can
    // enter the SSH command. JSON values travel on stdin, encoded as data.
    let marker = format!(
        "/data/caddy/orbit/hibernation/app-instance-{}.asleep",
        row.instance
    );
    let mut command = format!(
        "timeout 3 python3 - read {} {} {marker}",
        copy.project, copy.name
    );
    if let Some(default) = default {
        command.push_str(&format!(" {} {}", default.project, default.name));
    }
    command.push_str(r#"; status=$?; if [ "$status" -eq 124 ]; then echo '{"state":"unknown","reason":"timeout"}'; else exit "$status"; fi"#);
    let literal = |value: &Value| {
        format!(
            "json.loads(base64.b64decode(\"{}\"))",
            base64::engine::general_purpose::STANDARD.encode(value.to_string())
        )
    };
    let input = format!(
        "import base64\nimport json\nINSTANCE_PROJECTS = {}\nBASELINE = {}\nPUBLISHED = {}\nBUDGET = 2.0\n{SSH_READER}",
        literal(&json!(PROJECTS)),
        literal(baseline),
        literal(&json!(published))
    );
    identity
        .read(
            &endpoint,
            &key,
            &command,
            input.as_bytes(),
            65_536,
            Instant::now() + REQUEST,
            REQUEST,
        )
        .await
}

fn unknown(reason: &str) -> Value {
    json!({"state":"unknown","reason":reason})
}

fn listed(value: &Value) -> Option<Value> {
    let count = value["count"].as_i64().filter(|count| *count >= 0)?;
    let names = value["names"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .take(5)
        .collect::<Vec<_>>();
    Some(json!({"count":count,"names":names}))
}

fn commits(value: &Value) -> Option<Value> {
    let count = value["count"].as_i64()?;
    let branch_count = value["branch_count"].as_i64()?;
    let head = value["head"]
        .as_i64()
        .filter(|head| (0..=count).contains(head))
        .unwrap_or_default();
    let branches = value["branches"]
        .as_array()?
        .iter()
        .take(5)
        .filter_map(|branch| {
            Some(json!({"name":branch["name"].as_str()?,"count":branch["count"].as_i64()?}))
        })
        .collect::<Vec<_>>();
    Some(json!({"count":count,"branch_count":branch_count,"branches":branches,"head":head}))
}

fn shape(instance: i64, raw: &Value, started: Instant) -> Value {
    let read_at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let classes = listed(&raw["modified"])
        .zip(listed(&raw["untracked"]))
        .zip(listed(&raw["stashes"]).zip(commits(&raw["commits"])));
    if let Some(((modified, untracked), (stashes, commits))) = classes
        && matches!(raw["state"].as_str(), Some("clean" | "dirty"))
        && matches!(
            raw["baseline"].as_str(),
            Some("recorded" | "default_now" | "none")
        )
    {
        let uncommitted = modified["count"]
            .as_i64()
            .unwrap_or_default()
            .saturating_add(untracked["count"].as_i64().unwrap_or_default());
        let unpushed = commits["count"].as_i64().unwrap_or_default();
        let dirty = uncommitted
            .saturating_add(unpushed)
            .saturating_add(stashes["count"].as_i64().unwrap_or_default())
            > 0;
        let head_commit = raw["head_commit"].as_str().filter(|id| {
            matches!(id.len(), 40 | 64)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        return json!({"instance_id":instance,"state":if dirty {"dirty"} else {"clean"},"reason":null,
            "read_at":read_at,"duration_ms":duration,"baseline":raw["baseline"],"head":raw["head"].as_str(),
            "head_commit":head_commit,"uncommitted":uncommitted,"unpushed":unpushed,"modified":modified,
            "untracked":untracked,"commits":commits,"stashes":stashes});
    }
    let reason = raw["reason"]
        .as_str()
        .filter(|reason| {
            raw["state"] == "unknown"
                && matches!(
                    *reason,
                    "stopped" | "asleep" | "timeout" | "not_a_repository" | "unreachable"
                )
        })
        .unwrap_or("unreachable");
    json!({"instance_id":instance,"state":"unknown","reason":reason,"read_at":read_at,"duration_ms":duration,
        "baseline":null,"head":null,"head_commit":null,"uncommitted":null,"unpushed":null,
        "modified":null,"untracked":null,"commits":null,"stashes":null})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_same_transport_priority_and_requires_every_composed_feature() {
        let mut report = json!({"actions":COMPOSED_ACTIONS,"features":COMPOSED_FEATURES});
        assert_eq!(select(&report), Transport::Composed);
        report["features"].as_array_mut().unwrap().pop();
        assert_eq!(select(&report), Transport::Ssh);
        report["actions"]
            .as_array_mut()
            .unwrap()
            .push(json!(LEGACY));
        assert_eq!(select(&report), Transport::Legacy);
    }

    #[test]
    fn checks_all_exclusions_before_needing_history() {
        let heads = [json!({"ref":"refs/heads/task","commit":"kept"})];
        let mut exclusions = (0..5_200).map(|id| id.to_string()).collect::<Vec<_>>();
        exclusions.push("kept".into());
        assert!(all_tips_excluded(&heads, &exclusions));
        exclusions.pop();
        assert!(!all_tips_excluded(&heads, &exclusions));
    }

    #[test]
    fn shapes_workspace_observations_without_trusting_the_reported_verdict() {
        let raw = json!({
            "state":"clean","baseline":"recorded","head":"task-1","head_commit":"a".repeat(40),
            "modified":{"count":0,"names":[]},"untracked":{"count":1,"names":["extra.txt"]},
            "commits":{"count":2,"branch_count":1,"branches":[{"name":"task-1","count":2}],"head":2},
            "stashes":{"count":0,"names":[]},
        });
        let result = shape(7, &raw, Instant::now());
        assert_eq!(result["instance_id"], 7);
        assert_eq!(result["state"], "dirty");
        assert_eq!(result["uncommitted"], 1);
        assert_eq!(result["unpushed"], 2);
        let result = shape(7, &unknown("asleep"), Instant::now());
        assert_eq!(result["reason"], "asleep");
        assert_eq!(result["head_commit"], Value::Null);
    }
}
