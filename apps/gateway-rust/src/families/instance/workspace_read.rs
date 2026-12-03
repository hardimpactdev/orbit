//! Shared read-only workspace observations for Instance and Task admission.

use std::{path::PathBuf, time::Duration};

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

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
#[allow(
    dead_code,
    reason = "This reader is shared with the separate Tasks admission layer"
)]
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
        Transport::Composed => composed(
            &row,
            &copy,
            fallback.as_ref(),
            &baseline,
            published,
            deadline,
        )
        .await
        .unwrap_or_else(unknown),
        Transport::Ssh => ssh(&row, &copy, fallback.as_ref(), &baseline, published).await,
    };
    Ok(shape(instance, &raw, started))
}

type Observation<T> = Result<T, &'static str>;

async fn signed(
    row: &Placement,
    action: &str,
    target: i64,
    deadline: Instant,
    slice: Option<Duration>,
    input: impl Fn(u64) -> Value,
) -> Observation<Value> {
    let mut sends = 0;
    let mut failed = 0;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left <= REPLY {
            break;
        }
        let budget = slice.unwrap_or(left).min(left - REPLY);
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or_default().max(1);
        let expiry = u64::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or_default();
        sends += 1;
        match timeout_at(
            deadline.min(Instant::now() + budget + REPLY),
            engine::request_read_expiring(
                row.instance,
                row.node,
                action,
                &target.to_string(),
                input(budget_ms),
                expiry,
            ),
        )
        .await
        {
            Ok(Ok(reply)) => return Ok(reply),
            Ok(Err(_)) => failed += 1,
            Err(_) => {}
        }
    }
    Err(if sends > 0 && sends == failed {
        "unreachable"
    } else {
        "timeout"
    })
}

fn strings(field: &Value) -> Vec<String> {
    field
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn oid(id: &str) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sorted_oids(mut ids: Vec<String>) -> Vec<String> {
    ids.retain(|id| oid(id));
    ids.sort_unstable();
    ids.dedup();
    ids
}

async fn carry(row: &Placement, deadline: Instant, values: &[String]) -> Observation<Value> {
    let content = json!(values).to_string();
    if content.len() <= 200 {
        return Ok(json!(values));
    }
    let mut reference = json!({"blob":{"content":content}});
    timeout_at(deadline, engine::put_content(row.node, &mut reference))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "unreachable")?;
    Ok(reference)
}

async fn observe(
    row: &Placement,
    action: &str,
    deadline: Instant,
    failure: &'static str,
    input: impl Fn(u64) -> Value,
) -> Observation<Value> {
    let reply = signed(row, action, row.node, deadline, None, input).await?;
    if (reply["status"] == "failed" && reply["code"] == "executor.order_expired")
        || (reply["status"] == "refused" && reply["reason"] == "expired")
    {
        return Err("timeout");
    }
    if reply["status"] == "failed" {
        return Err(match reply["code"].as_str() {
            Some("git.instance_unavailable") => "git.instance_unavailable",
            Some("git.instance_unreachable") => "git.instance_unreachable",
            _ => failure,
        });
    }
    reply["stdout"]
        .as_str()
        .filter(|_| reply["status"] == "output")
        .and_then(|output| serde_json::from_str(output).ok())
        .ok_or("unreachable")
}

async fn worktree(
    row: &Placement,
    runtime: &Runtime,
    deadline: Instant,
    opts: &Value,
    failure: &'static str,
) -> Observation<Value> {
    let answer = observe(row, "git.worktree.read", deadline, failure, |ms| {
        let mut input = json!({
            "worktree":"/srv/workspace","at":{"instance":runtime.destination(),"user":"agent"},
            "budget_ms":ms.min(10_000),"lossy_names":true,
        });
        if let Some(fields) = opts.as_object() {
            input
                .as_object_mut()
                .expect("worktree input is an object")
                .extend(fields.clone());
        }
        input
    })
    .await?;
    (answer["state"] == "present")
        .then_some(answer)
        .ok_or(failure)
}

fn heads(tree: &Value) -> Vec<(String, String)> {
    tree["heads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|head| {
            let name = head["ref"].as_str()?.strip_prefix("refs/heads/")?;
            let commit = head["commit"].as_str()?.to_owned();
            oid(&commit).then_some((name.to_owned(), commit))
        })
        .collect()
}

async fn stopped(row: &Placement, deadline: Instant) -> &'static str {
    let path = format!(
        "/data/caddy/orbit/hibernation/app-instance-{}.asleep",
        row.instance
    );
    match observe(
        row,
        "file.read",
        deadline,
        "stopped",
        |_| json!({"path":path}),
    )
    .await
    {
        Ok(value) if value["state"] == "present" => "asleep",
        _ => "stopped",
    }
}

async fn composed(
    row: &Placement,
    copy: &Runtime,
    default: Option<&Runtime>,
    baseline: &Value,
    published: &[String],
    deadline: Instant,
) -> Observation<Value> {
    let mut untracked = strings(&baseline["untracked"]);
    for orbit_file in [".env", ".env.testing"] {
        if !untracked.iter().any(|name| name == orbit_file) {
            untracked.push(orbit_file.into());
        }
    }
    let except = json!({"untracked_except":carry(row,deadline,&untracked).await?});
    let (observed, default_tree) = tokio::join!(
        worktree(row, copy, deadline, &except, "not_a_repository"),
        async {
            if let Some(default) = default {
                match worktree(row, default, deadline, &Value::Null, "unreadable").await {
                    Ok(tree) => Ok(Some(tree)),
                    Err("unreadable" | "git.instance_unavailable" | "git.instance_unreachable") => {
                        Ok(None)
                    }
                    Err(reason) => Err(reason),
                }
            } else {
                Ok(None)
            }
        },
    );
    let tree = match observed {
        Ok(tree) => tree,
        Err("git.instance_unavailable") => return Err(stopped(row, deadline).await),
        Err("git.instance_unreachable") => {
            let state = observe(row, "incus.instance.read", deadline, "unreachable", |ms| {
                let mut input = copy.destination();
                input["timeout_seconds"] = json!(ms.div_ceil(1000));
                input
            })
            .await?;
            if state["state"] != "present" {
                return Err("unreachable");
            }
            return Err(if state["status"] == "Running" {
                "not_a_repository"
            } else {
                stopped(row, deadline).await
            });
        }
        Err(reason) => return Err(reason),
    };
    let default_tree = default_tree?;
    let default_heads = default_tree
        .as_ref()
        .map(|tree| sorted_oids(heads(tree).into_iter().map(|(_, oid)| oid).collect()));
    let baseline_kind = if !baseline.is_null() {
        "recorded"
    } else if default_tree.is_some() {
        "default_now"
    } else {
        "none"
    };
    let mut exclusions = default_heads
        .clone()
        .unwrap_or_else(|| strings(&baseline["heads"]));
    exclusions.extend(published.iter().cloned());
    let mut branches = heads(&tree);
    branches.sort();
    let tips = sorted_oids(branches.iter().map(|(_, id)| id.clone()).collect());
    let width = tips.first().map_or(0, String::len);
    let exclusions = sorted_oids(
        exclusions
            .into_iter()
            .filter(|id| id.len() == width)
            .collect(),
    );

    let mut branch = tree["branch"].as_str().map(str::to_owned);
    let has_stashes = tree["stashes"]
        .as_array()
        .is_some_and(|stashes| !stashes.is_empty());
    if branch.as_deref().is_some_and(|name| {
        name.starts_with("heads/")
            || (name == "stash" && has_stashes)
            || (!name.is_empty() && name.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'))
    }) {
        let result = observe(row, "git.worktree.read", deadline, "unreadable", |ms| {
            json!({
                "worktree":"/srv/workspace","at":{"instance":copy.destination(),"user":"agent"},
                "budget_ms":ms.min(10_000),"counts_only":true,
            })
        })
        .await;
        match result {
            Ok(value) if value["state"] == "present" => {
                branch = value["branch"].as_str().map(str::to_owned)
            }
            Ok(_) | Err("unreadable") => {}
            Err(reason) => return Err(reason),
        }
    }
    let branch = branch.as_deref().filter(|name| !name.trim().is_empty());
    let current = branches
        .iter()
        .find(|(name, _)| Some(name.as_str()) == branch)
        .map(|(_, commit)| commit.as_str());
    let commits = if tips.iter().all(|tip| exclusions.binary_search(tip).is_ok()) {
        json!({"count":0,"branch_count":0,"branches":[],"head":0})
    } else {
        History {
            row,
            copy,
            deadline,
        }
        .count(
            default.zip(default_heads.as_deref()),
            &branches,
            &tips,
            &exclusions,
            current,
        )
        .await?
    };
    let seen = if let Some(default) = &default_tree {
        default["stashes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|stash| stash["commit"].as_str())
            .map(str::to_owned)
            .collect()
    } else {
        strings(&baseline["stashes"])
    };
    let stashes = tree["stashes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|stash| {
            let commit = stash["commit"].as_str()?;
            (!seen.iter().any(|seen| seen == commit))
                .then(|| shorten(stash["label"].as_str().unwrap_or_default()))
        })
        .collect::<Vec<_>>();
    let paths = |value: &Value| {
        let count = value["count"].as_i64().filter(|count| *count >= 0)?;
        let paths = strings(&value["paths"]);
        Some((count, paths))
    };
    let (mut modified, mut untracked) = (
        paths(&tree["modified"]).ok_or("not_a_repository")?,
        paths(&tree["untracked"]).ok_or("not_a_repository")?,
    );
    let cut = |(count, paths): &(i64, Vec<String>)| paths.len() < (*count).min(5) as usize;
    if cut(&modified) || cut(&untracked) {
        let mut options = except;
        options["heads_bound"] = json!({"first":0,"heads":[],"stashes":[]});
        let named = worktree(row, copy, deadline, &options, "not_a_repository").await?;
        modified = paths(&named["modified"]).ok_or("not_a_repository")?;
        untracked = paths(&named["untracked"]).ok_or("not_a_repository")?;
    }
    let names = |(count, paths): (i64, Vec<String>)| json!({"count":count,"names":paths.iter().take(5).map(|p| shorten(p)).collect::<Vec<_>>()});
    Ok(json!({
        "state":"clean","reason":null,"baseline":baseline_kind,"head":branch.map(shorten),"head_commit":current,
        "modified":names(modified),"untracked":names(untracked),"commits":commits,
        "stashes":{"count":stashes.len(),"names":stashes.iter().take(5).collect::<Vec<_>>()},
    }))
}

struct History<'a> {
    row: &'a Placement,
    copy: &'a Runtime,
    deadline: Instant,
}

impl History<'_> {
    async fn queries(
        &self,
        runtime: &Runtime,
        queries: &[Value],
        failure: &'static str,
    ) -> Observation<Vec<Value>> {
        let mut result = Vec::new();
        let mut start = 0;
        while start < queries.len() {
            let mut end = start;
            let mut bytes = 0;
            while end < queries.len() && end - start < 64 {
                let size = queries[end].to_string().len() + 1;
                if end > start && bytes + size > 2400 {
                    break;
                }
                bytes += size;
                end += 1;
            }
            let batch = &queries[start..end];
            let out = observe(self.row,"git.history.read",self.deadline,failure,|ms| json!({
                "repository":"/srv/workspace","at":{"instance":runtime.destination(),"user":"agent"},
                "budget_ms":ms.min(10_000),"queries":batch,
            })).await?;
            let answers = out["answers"]
                .as_array()
                .filter(|answers| answers.len() == batch.len())
                .ok_or(failure)?;
            result.extend(answers.iter().cloned());
            start = end;
        }
        Ok(result)
    }

    async fn listed_exclusions(&self, exclusions: &[String]) -> Observation<Value> {
        if exclusions.len() <= 5000 {
            return carry(self.row, self.deadline, exclusions).await;
        }
        let mut self_checks = Vec::new();
        for part in exclusions.chunks(5000) {
            let list = carry(self.row, self.deadline, part).await?;
            self_checks.push(json!({"reached":{"commits":list,"from":list}}));
        }
        let answers = self
            .queries(self.copy, &self_checks, "not_a_repository")
            .await?;
        let mut held = exclusions
            .chunks(5000)
            .zip(answers.iter())
            .flat_map(|(part, reply)| masked(part, reply))
            .collect::<Vec<_>>();
        for pass in 0..3 {
            if held.len() <= 5000 {
                break;
            }
            let count = held.len().div_ceil(5000);
            let mut parts = vec![vec![]; count];
            for (index, id) in held.iter().enumerate() {
                let part = match pass {
                    0 => index / 5000,
                    1 => index % count,
                    _ => ((index + 2500) % held.len()) / 5000 % count,
                };
                parts[part].push(id.clone());
            }
            let mut references = Vec::new();
            for part in &parts {
                references.push(carry(self.row, self.deadline, part).await?);
            }
            let mut pairs = Vec::new();
            let mut owners = Vec::new();
            for (one, list) in references.iter().enumerate() {
                for (other, from) in references.iter().enumerate() {
                    if one != other {
                        pairs.push(json!({"reached":{"commits":list,"from":from}}));
                        owners.push(one);
                    }
                }
            }
            let answers = self.queries(self.copy, &pairs, "not_a_repository").await?;
            let dropped = owners
                .into_iter()
                .zip(&answers)
                .flat_map(|(owner, reply)| masked(&parts[owner], reply))
                .collect::<std::collections::BTreeSet<_>>();
            held.retain(|id| !dropped.contains(id));
        }
        if held.len() > 5000 {
            return Err("not_a_repository");
        }
        carry(self.row, self.deadline, &held).await
    }

    async fn inherited(
        &self,
        total: i64,
        not: &Value,
        default: &Runtime,
        default_heads: &[String],
    ) -> Observation<Vec<String>> {
        if !(1..=5000).contains(&total) || default_heads.is_empty() {
            return Ok(vec![]);
        }
        let from = carry(
            self.row,
            self.deadline,
            &default_heads[..default_heads.len().min(5000)],
        )
        .await?;
        let observed = self
            .queries(
                self.copy,
                &[json!({"reached":{"commits":from,"from":from}})],
                "not_a_repository",
            )
            .await?;
        if masked(
            &default_heads[..default_heads.len().min(5000)],
            &observed[0],
        )
        .len()
            == default_heads.len().min(5000)
        {
            return Ok(vec![]);
        }
        let mut lost = vec![];
        let mut skip = 0;
        loop {
            let pages = self
                .queries(
                    self.copy,
                    &[json!({"reachable":{
                        "tips":[],"tips_refs":["heads"],"not":not,"not_remotes":true,"skip":skip,
                    }})],
                    "not_a_repository",
                )
                .await?;
            let page = &pages[0];
            lost.extend(strings(&page["commits"]).into_iter().filter(|id| oid(id)));
            if lost.len() > 5000 {
                return Ok(vec![]);
            }
            let next = page["next_skip"].as_i64().filter(|next| *next > skip);
            match (page["truncated"] == true, next) {
                (true, Some(next)) => skip = next,
                _ => break,
            }
        }
        let lost = sorted_oids(lost);
        if lost.is_empty() {
            return Ok(vec![]);
        }
        let commits = carry(self.row, self.deadline, &lost).await?;
        match self
            .queries(
                default,
                &[json!({"reached":{"commits":commits,"from":from}})],
                "unreadable",
            )
            .await
        {
            Ok(held) => Ok(masked(&lost, &held[0])),
            Err("unreadable" | "git.instance_unavailable" | "git.instance_unreachable") => {
                Ok(vec![])
            }
            Err(reason) => Err(reason),
        }
    }

    async fn count(
        &self,
        default: Option<(&Runtime, &[String])>,
        branches: &[(String, String)],
        tips: &[String],
        exclusions: &[String],
        current: Option<&str>,
    ) -> Observation<Value> {
        let not = self.listed_exclusions(exclusions).await?;
        let query = |tips: &[&str], all: bool, minus: Value| {
            let mut count = json!({"tips":tips,"not":not,"not_remotes":true,"ignore_missing":true});
            if all {
                count["tips_refs"] = json!(["heads"]);
            }
            if minus != json!([]) {
                count["minus"] = minus;
            }
            json!({"count_set":count})
        };
        let mut batch = vec![query(&[], true, json!([]))];
        for tip in tips {
            batch.push(query(&[], true, json!([tip])));
            batch.push(query(&[tip], false, json!([])));
        }
        let folded = batch.len() <= 64
            && batch.iter().map(|q| q.to_string().len() + 1).sum::<usize>() <= 2400;
        let before = self
            .queries(
                self.copy,
                if folded { &batch } else { &batch[..1] },
                "not_a_repository",
            )
            .await?;
        let total = number(&before[0])?;
        if total == 0 {
            return Ok(json!({"count":0,"branch_count":0,"branches":[],"head":0}));
        }
        let inherited = if let Some((default, default_heads)) = default {
            let width = tips[0].len();
            let compatible = default_heads
                .iter()
                .filter(|id| id.len() == width)
                .cloned()
                .collect::<Vec<_>>();
            self.inherited(total, &not, default, &compatible).await?
        } else {
            vec![]
        };
        let mut members = std::collections::BTreeMap::new();
        let count = if folded && inherited.is_empty() {
            for (i, tip) in tips.iter().enumerate() {
                if total - number(&before[1 + 2 * i])? == 1 {
                    members.insert(tip.as_str(), number(&before[2 + 2 * i])?);
                }
            }
            total
        } else {
            let minus = carry(self.row, self.deadline, &inherited).await?;
            let mut batch = vec![query(&[], true, minus.clone())];
            for tip in tips {
                let mut skip = inherited.clone();
                skip.push(tip.clone());
                batch.push(query(
                    &[],
                    true,
                    carry(self.row, self.deadline, &sorted_oids(skip)).await?,
                ));
            }
            let answers = self.queries(self.copy, &batch, "not_a_repository").await?;
            let count = number(&answers[0])?;
            for (tip, answer) in tips.iter().zip(&answers[1..]) {
                if count - number(answer)? == 1 {
                    members.insert(tip.as_str(), 0);
                }
            }
            let mut named = branches
                .iter()
                .filter(|(_, id)| members.contains_key(id.as_str()))
                .take(5)
                .map(|(_, id)| id.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            if let Some(current) = current.filter(|id| members.contains_key(*id)) {
                named.insert(current);
            }
            let own = named
                .iter()
                .map(|tip| query(&[tip], false, minus.clone()))
                .collect::<Vec<_>>();
            let answers = self.queries(self.copy, &own, "not_a_repository").await?;
            for (id, answer) in named.into_iter().zip(&answers) {
                members.insert(id, number(answer)?);
            }
            count
        };
        let named = branches
            .iter()
            .filter_map(|(name, id)| {
                members
                    .get(id.as_str())
                    .map(|count| json!({"name":shorten(name),"count":count}))
            })
            .collect::<Vec<_>>();
        Ok(json!({"count":count,"branch_count":named.len(),
            "branches":named.iter().take(5).collect::<Vec<_>>(),
            "head":current.and_then(|id| members.get(id)).copied().unwrap_or_default(),
        }))
    }
}

fn masked(ids: &[String], answer: &Value) -> Vec<String> {
    let mask = answer["mask"].as_str().unwrap_or_default().as_bytes();
    ids.iter()
        .enumerate()
        .filter(|(index, _)| {
            let code = mask
                .get(index / 4)
                .and_then(|byte| (*byte as char).to_digit(16))
                .unwrap_or_default();
            code & (8 >> (index % 4)) != 0
        })
        .map(|(_, id)| id.clone())
        .collect()
}

fn number(value: &Value) -> Observation<i64> {
    value
        .as_i64()
        .filter(|count| *count >= 0)
        .ok_or("not_a_repository")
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
    let answer = match signed(
        row,
        LEGACY,
        row.instance,
        deadline,
        Some(SLICE),
        |budget_ms| {
            let mut input = input.clone();
            input["budget_ms"] = json!(budget_ms);
            input
        },
    )
    .await
    {
        Ok(answer) => answer,
        Err(reason) => return unknown(reason),
    };
    if (answer["status"] == "failed" && answer["code"] == "executor.order_expired")
        || (answer["status"] == "refused" && answer["reason"] == "expired")
    {
        return unknown("timeout");
    }
    answer["stdout"]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .filter(|_| answer["status"] == "output")
        .unwrap_or_else(|| unknown("unreachable"))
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

    #[tokio::test]
    #[ignore = "requires the live workspace parity fixture"]
    async fn read_live_workspace() -> laravel::Result<()> {
        let instance = std::env::var("ORBIT_WORKSPACE_PROOF_INSTANCE")
            .map_err(engine::fail)?
            .parse::<i64>()
            .map_err(engine::fail)?;
        let path = std::env::var("DB_DATABASE").map_err(engine::fail)?;
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(format!("sqlite://{path}")),
                );
            })
            .create();
        app.scope(async || {
            let result = read(instance, &[]).await?;
            println!("{}", result);
            Ok(())
        })
        .await
    }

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
        let tips = ["kept".to_owned()];
        let mut exclusions = (0..5_200).map(|id| id.to_string()).collect::<Vec<_>>();
        exclusions.push("kept".into());
        exclusions.sort_unstable();
        assert!(tips.iter().all(|tip| exclusions.binary_search(tip).is_ok()));
        exclusions.pop();
        assert!(!tips.iter().all(|tip| exclusions.binary_search(tip).is_ok()));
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
