//! `instance.create` and `instance.deploy`: the params, their checks, and the Instance's real container as the
//! [`Machine`] the phases run on.

use std::process::{Command, Stdio};

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use super::phases::{self, Machine, Relation, Step, Workspace};
use super::render::{self, Names, Web};
use super::transfer::{SeedArchive, import_seed_archive};
use super::{
    AGENT_UID, Environment, FLAVOR, Source, UNBORN, WORKSPACE, address, as_agent, bridge_gateway,
    checkout, container_name, copy, copy_seed, create_from_image, exec, fetch, git_error,
    in_workspace, incus, mail, mail_path, mark_checkout, mirror, own_machine_id, parse, project,
    pull_file, push_file, remote_head, snapshot, start_container, valid_branch, valid_seed,
    wait_active, wait_port, write_env,
};
use crate::executor::Context;
use crate::executor::roles::instances;

/// Where a deploy step leaves its record (Orbit's `.git/orbit-deploy-steps/done/<name>`).
const STEP_RECORDS: &str = "/srv/workspace/.git/orbit-deploy-steps/done";

/// Params of `instance.create`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateParams {
    instance_id: u64,
    instance_name: String,
    repository_url: String,
    /// The GitHub App's write token for the repository: the node fetches with it, and the workspace's Git and `gh`
    /// get it ([`super::github`]). None for a repository the App does not cover. A secret.
    #[serde(default)]
    github_token: Option<String>,
    /// The branch to check out; none means the repository's default branch.
    #[serde(default)]
    branch: Option<String>,
    /// The default's seed to copy; none makes the container from the Instance image.
    #[serde(default)]
    source: Option<Source>,
    /// A default's container from a seed archive in place of the Instance image: an existing seed it adopts.
    #[serde(default)]
    seed_archive: Option<SeedArchive>,
    /// The application folder, which holds `.env`.
    application: String,
    /// The `.env` the Gateway rendered and how it merges into the file already there. Secrets.
    environment: Environment,
    #[serde(default)]
    steps: Vec<Step>,
    /// FrankenPHP's root and application folder; none for a Project that serves no web.
    #[serde(default)]
    web: Option<Web>,
    /// Each Process as `process.create` takes it; `start` names its desired state. They hold environment values.
    #[serde(default)]
    processes: Vec<Value>,
    /// Take the seed: the Project's default.
    #[serde(default)]
    seed: bool,
    /// The Project's mail setting: `mailpit` (the default) points the stock mailer line at the node's Mailpit.
    #[serde(default)]
    mail: mail::Mail,
    /// The Instance's Conn Server: the node address and port it is published on, its label and project title.
    conn: super::conn::Conn,
}

/// Params of `instance.deploy`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployParams {
    instance_id: u64,
    instance_name: String,
    repository_url: String,
    /// The GitHub App's read token the node fetches with; none for a repository the App does not cover. A secret.
    #[serde(default)]
    source_token: Option<String>,
    branch: String,
    /// The commit to deploy; none deploys the branch head.
    #[serde(default)]
    commit: Option<String>,
    application: String,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    web: Option<Web>,
    #[serde(default)]
    processes: Vec<Value>,
}

fn check_url(url: &str) -> Result<(), String> {
    if url.starts_with('-') || url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url is not a repository URL".into());
    }
    Ok(())
}

fn check_steps(steps: &[Step]) -> Result<(), String> {
    for step in steps {
        let name_ok = (1..=63).contains(&step.name.len())
            && step
                .name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if !name_ok {
            return Err("params.steps: a step name is not a token".into());
        }
        // A setup step runs at most 540 s, a dev deploy step 900 s; the Gateway holds each list to its own limit.
        if !(1..=900).contains(&step.timeout_seconds) {
            return Err(format!("step {}: timeout out of range", step.name));
        }
        if step.inputs.len() > 32 || step.inputs.iter().any(|p| !valid_input(p)) {
            return Err(format!(
                "step {}: inputs must be at most 32 workspace paths",
                step.name
            ));
        }
    }
    Ok(())
}

/// A path relative to the workspace's root, without `..` or a control character.
fn valid_input(p: &str) -> bool {
    (1..=1024).contains(&p.len())
        && !p.starts_with('/')
        && !p.split('/').any(|s| s.is_empty() || s == "." || s == "..")
        && !p.bytes().any(|b| b.is_ascii_control())
}

fn check_web(web: Option<&Web>) -> Result<(), String> {
    if let Some(w) = web
        && (!in_workspace(&w.root) || !in_workspace(&w.application))
    {
        return Err("params.web paths must be inside the workspace".into());
    }
    Ok(())
}

/// Params [`CreateParams`]. Answers `{container, address, branch, commit, from, seed, units, processes, phases}`.
pub fn create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: CreateParams = parse(params)?;
    if p.branch.as_deref().is_some_and(|b| !valid_branch(b)) {
        return Err("params.branch is not a branch name".into());
    }
    if p.source.as_ref().is_some_and(|s| !valid_seed(&s.snapshot)) {
        return Err("params.source.snapshot is not seed-<commit>".into());
    }
    if p.seed && p.source.is_some() {
        return Err("params.seed: only a default takes the seed".into());
    }
    if p.seed_archive.is_some() && !p.seed {
        return Err("params.seed_archive: only a default comes from a seed archive".into());
    }
    if let Some(a) = &p.seed_archive {
        a.check()?;
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_url(&p.repository_url)?;
    check_steps(&p.steps)?;
    check_web(p.web.as_ref())?;
    p.conn.check()?;
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, p.repository_url);
    m.token = p.github_token;
    m.conn = Some(p.conn);
    m.branch = p.branch;
    m.source = p.source;
    m.seed_archive = p.seed_archive;
    m.application = p.application;
    m.environment = Some(p.environment);
    m.mail = p.mail;
    m.web = p.web;
    m.processes = p.processes;
    let plan = phases::CreatePlan {
        instance_id: p.instance_id,
        steps: &p.steps,
        seed: p.seed,
    };
    let mut out = phases::create(&mut m, &plan)?;
    out["container"] = json!(m.name);
    Ok(out)
}

/// Params [`DeployParams`]. Answers `{deployed, commit, seed, phases, ...}`.
pub fn deploy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: DeployParams = parse(params)?;
    if !valid_branch(&p.branch) || p.branch == UNBORN {
        return Err("params.branch is not a branch name".into());
    }
    if p.commit.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit is not a full commit id".into());
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_url(&p.repository_url)?;
    check_steps(&p.steps)?;
    check_web(p.web.as_ref())?;
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, p.repository_url);
    m.token = p.source_token;
    m.branch = Some(p.branch.clone());
    m.application = p.application;
    m.web = p.web;
    m.processes = p.processes;
    if !incus::exists(&m.project, &m.name)? {
        return Err(format!("container {} not found", m.name));
    }
    let plan = phases::DeployPlan {
        instance_id: p.instance_id,
        branch: &p.branch,
        commit: p.commit.as_deref(),
        steps: &p.steps,
    };
    let mut out = phases::deploy(&mut m, &plan)?;
    out["container"] = json!(m.name);
    Ok(out)
}

/// Params of `instance.setup`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupParams {
    instance_id: u64,
    instance_name: String,
    application: String,
    steps: Vec<Step>,
}

/// `instance.setup`: the Project's setup steps in the running container, from the start of the list ([`phases::setup`]).
/// Answers `{steps, seconds}`.
pub fn setup(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SetupParams = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_steps(&p.steps)?;
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, String::new());
    m.application = p.application;
    if !incus::exists(&m.project, &m.name)? {
        return Err(format!(
            "instance.setup_unavailable: container {} not found",
            m.name
        ));
    }
    m.start_container()?;
    phases::setup(&mut m, &p.steps, phases::SETUP_BUDGET_SECONDS)
}

/// Params of `instance.source_read`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceParams {
    instance_id: u64,
}

/// `instance.source_read`: what a development Instance's workspace holds, read-only, so `instance:clone` can take it as
/// a production candidate (Orbit's "Check candidate source"). Answers `{branch, commit, dirty}`.
pub fn source_read(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SourceParams = parse(params)?;
    let mut m = Container::new(ctx, p.instance_id, String::new(), String::new());
    if !incus::exists(&m.project, &m.name)? {
        return Err(format!(
            "instance.candidate_unavailable: container {} not found",
            m.name
        ));
    }
    m.start_container()?;
    let w = m.workspace()?;
    Ok(json!({"branch": w.branch, "commit": w.head, "dirty": w.dirty}))
}

pub(super) fn is_commit(c: &str) -> bool {
    matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// An Instance's container on this node.
struct Container<'a> {
    ctx: &'a Context,
    id: u64,
    instance_name: String,
    project: String,
    name: String,
    mirror: String,
    url: String,
    /// The GitHub App token the node fetches with, and at create the one the workspace gets.
    token: Option<String>,
    branch: Option<String>,
    source: Option<Source>,
    seed_archive: Option<SeedArchive>,
    application: String,
    environment: Option<Environment>,
    web: Option<Web>,
    processes: Vec<Value>,
    /// The units [`Machine::start_units`] waited for, which the check reads again.
    units: Vec<String>,
    mail: mail::Mail,
    /// A create's Conn Server.
    conn: Option<super::conn::Conn>,
}

impl<'a> Container<'a> {
    fn new(ctx: &'a Context, id: u64, instance_name: String, url: String) -> Self {
        Self {
            ctx,
            id,
            instance_name,
            project: project(&ctx.roles),
            name: container_name(id),
            mirror: mirror(&ctx.roles, id),
            url,
            token: None,
            branch: None,
            source: None,
            seed_archive: None,
            application: WORKSPACE.to_owned(),
            environment: None,
            web: None,
            processes: Vec::new(),
            units: Vec::new(),
            mail: mail::Mail::default(),
            conn: None,
        }
    }

    fn branch(&self) -> Result<&str, String> {
        self.branch
            .as_deref()
            .ok_or_else(|| "the Instance has no branch yet".into())
    }

    /// Git as `agent` in the workspace; answers standard output, or the error of a non-zero exit.
    fn git(&self, args: &[&str]) -> Result<String, String> {
        let mut argv = vec!["git"];
        argv.extend_from_slice(args);
        as_agent(&self.project, &self.name, WORKSPACE, 120, &[], &argv)
    }

    /// The Process params as `process.install_instance_definitions` and `process.start` take them.
    fn process_params(&self, start: bool) -> Vec<Value> {
        self.processes
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p["start"] = json!(start);
                p["instance_id"] = json!(self.id);
                p
            })
            .collect()
    }
}

/// Git in the node's mirror; answers its exit code and standard output.
pub(super) fn mirror_git(mirror: &str, args: &[&str]) -> Result<(i32, String), String> {
    let out = Command::new("timeout")
        .args(["120", "git", "-C", mirror])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    ))
}

impl Machine for Container<'_> {
    fn container_exists(&mut self) -> Result<bool, String> {
        incus::exists(&self.project, &self.name)
    }

    fn make_container(&mut self) -> Result<String, String> {
        let from = match (&self.source, &self.seed_archive) {
            (None, Some(archive)) => {
                import_seed_archive(self.ctx, &self.project, &self.name, archive)?
            }
            (None, None) => create_from_image(&self.ctx.roles, FLAVOR, &self.name, &json!({}))?,
            (Some(src), _) => copy_seed(
                &self.ctx.roles,
                self.id,
                &self.name,
                &container_name(src.instance_id),
                &src.snapshot,
            )?,
        };
        Ok(from.to_owned())
    }

    fn start_container(&mut self) -> Result<(), String> {
        let unshift = self.source.as_ref().map(|s| container_name(s.instance_id));
        let stopped = incus::instance(&self.project, &self.name)?
            .ok_or_else(|| format!("container {} not found", self.name))?
            .status
            != "Running";
        // A copy and an adopted seed are still another container's machine: before the first start each gets its own
        // machine id, starts none of the default's units at boot and keeps none of its credentials.
        if (unshift.is_some() || self.seed_archive.is_some()) && stopped {
            copy::disable_boot_units(
                &mut copy::Container {
                    project: &self.project,
                    name: &self.name,
                },
                &self.ctx.roles.prefix,
            )?;
            copy::remove_credentials(
                &mut copy::Container {
                    project: &self.project,
                    name: &self.name,
                },
                &super::github::token_path(&self.ctx.roles),
                self.id,
            )?;
            own_machine_id(&self.project, &self.name)?;
            // The seed holds its default's unit and proxy port; the copy starts with its own.
            if let Some(conn) = &self.conn {
                super::conn::prepare_copy(&self.project, &self.name, self.id, conn)?;
            }
        }
        start_container(&self.project, &self.name, unshift.as_deref())
    }

    fn address(&mut self) -> Result<String, String> {
        address(&self.project, &self.name)
    }

    fn start_conn(&mut self) -> Result<Value, String> {
        let conn = self
            .conn
            .as_ref()
            .ok_or("the create names no Conn Server")?;
        let source = self.source.as_ref().map(|s| s.instance_id);
        super::conn::start(self.ctx, &self.project, &self.name, self.id, source, conn)
    }

    fn own_access(&mut self) -> Result<Value, String> {
        let reached = super::attach::converge(
            &self.ctx.roles,
            self.id,
            &self.project,
            &self.name,
            &super::attach::Access::default(),
        )?;
        Ok(json!({"acl": reached.acl, "hosts": reached.hosts, "trust": reached.trust}))
    }

    fn checkout_mark(&mut self) -> Result<Option<String>, String> {
        let path = format!("/var/lib/{}/workspace-checkout", self.ctx.roles.prefix);
        let Some(text) = pull_file(&self.project, &self.name, &path)? else {
            return Ok(None);
        };
        let mark: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        // A copy holds its seed's mark, which names the default.
        Ok((mark["instance_id"].as_u64() == Some(self.id))
            .then(|| mark["commit"].as_str().map(str::to_owned))
            .flatten())
    }

    fn first_checkout(&mut self) -> Result<(String, String), String> {
        let branch = match &self.branch {
            Some(b) => b.clone(),
            None => remote_head(&self.url, self.token.as_deref())?,
        };
        // An adopted seed's workspace holds its old checkout, which moves to the branch as a copy's does.
        let fresh = self.source.is_none() && self.seed_archive.is_none();
        let fetched = fetch(
            &self.mirror,
            &self.url,
            &branch,
            self.source.is_none(),
            self.token.as_deref(),
        )?;
        let commit = checkout(
            &self.project,
            &self.name,
            &self.mirror,
            &branch,
            fetched.as_deref(),
            fresh,
        )?;
        // As Orbit's workspaces: `origin` is the repository, so the workspace pulls and pushes it.
        self.git(&["config", "remote.origin.url", &self.url])?;
        self.git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ])?;
        if let Some(token) = &self.token {
            super::github::install(&self.ctx.roles, &self.project, &self.name, token)?;
        }
        mark_checkout(&self.ctx.roles, &self.project, &self.name, self.id, &commit)?;
        self.branch = Some(branch.clone());
        Ok((branch, commit))
    }

    fn write_env(&mut self) -> Result<Value, String> {
        let env = self.environment.as_ref().ok_or("no environment to write")?;
        write_env(
            &self.project,
            &self.name,
            &self.application,
            env,
            self.source.is_none(),
        )
    }

    fn set_up_mail(&mut self) -> Result<Value, String> {
        // Nothing runs yet on a first create; a resumed one restarts its units in the start phase.
        mail_path(
            &self.ctx.roles,
            &self.project,
            &self.name,
            self.id,
            &self.application,
            self.mail,
        )
        .map(|(mail, _)| mail)
    }

    fn fetch(&mut self, wanted: Option<&str>) -> Result<String, String> {
        let branch = self.branch()?.to_owned();
        let head = fetch(
            &self.mirror,
            &self.url,
            &branch,
            true,
            self.token.as_deref(),
        )
        .map_err(|e| format!("instance.container_fetch_failed: {e}"))?
        .ok_or_else(|| format!("the origin has no branch {branch}"))?;
        let Some(wanted) = wanted else {
            return Ok(head);
        };
        let refname = format!("refs/heads/{branch}");
        let (code, chain) = mirror_git(&self.mirror, &["rev-list", "--first-parent", &refname])?;
        if code != 0 || !chain.lines().any(|c| c == wanted) {
            return Err(format!(
                "deployment.commit_not_on_branch: {wanted} is not on {branch}'s first-parent chain"
            ));
        }
        Ok(wanted.to_owned())
    }

    fn workspace(&mut self) -> Result<Workspace, String> {
        let status = self.git(&["status", "--porcelain", "--untracked-files=no"])?;
        let branch = self
            .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|b| b.trim().to_owned());
        let head = self
            .git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .ok()
            .map(|h| h.trim().to_owned());
        Ok(Workspace {
            branch,
            head,
            dirty: !status.trim().is_empty(),
        })
    }

    fn relation(&mut self, head: &str, commit: &str) -> Result<Relation, String> {
        if head == commit {
            return Ok(Relation::At);
        }
        if !is_commit(head) {
            return Ok(Relation::Diverged);
        }
        let known = format!("{head}^{{commit}}");
        if mirror_git(&self.mirror, &["cat-file", "-e", &known])?.0 != 0 {
            // The workspace holds commits the branch never had.
            return Ok(Relation::Diverged);
        }
        let ancestor = |a: &str, b: &str| -> Result<bool, String> {
            Ok(mirror_git(&self.mirror, &["merge-base", "--is-ancestor", a, b])?.0 == 0)
        };
        Ok(if ancestor(head, commit)? {
            Relation::Behind
        } else if ancestor(commit, head)? {
            Relation::Ahead
        } else {
            Relation::Diverged
        })
    }

    fn deploy_checkout(&mut self, commit: &str) -> Result<Value, String> {
        let branch = self.branch()?.to_owned();
        let head = self.workspace()?.head;
        // Only what the workspace lacks travels (Orbit's bundle prerequisite).
        let refname = format!("refs/heads/{branch}");
        let remote = format!("refs/remotes/origin/{branch}");
        let bundle = format!("/tmp/{}-{}.bundle", self.name, std::process::id());
        let system = orbit_git::NodeSystem::new();
        let made = orbit_git::bundle_ensure(
            &system,
            &json!({"repository": self.mirror, "ref": refname, "path": bundle, "mode": "0600",
                "exclude": head.into_iter().collect::<Vec<_>>()}),
        )
        .map_err(git_error);
        let pushed = made.and_then(|_| {
            incus::push_node_file(
                &self.project,
                &self.name,
                &bundle,
                "/tmp/workspace.bundle",
                (AGENT_UID, AGENT_UID, "0600"),
            )
        });
        let _ = std::fs::remove_file(&bundle);
        pushed?;
        let spec = format!("+{refname}:{remote}");
        let fetched = self.git(&["fetch", "--quiet", "/tmp/workspace.bundle", &spec]);
        incus::remove_file(&self.project, &self.name, "/tmp/workspace.bundle")?;
        fetched?;
        // The checkout's own rules, read again after the fetch (Orbit's "Check out the commit").
        let w = self.workspace()?;
        if w.dirty {
            return Err("deployment.checkout_dirty: the workspace has tracked changes".into());
        }
        if w.branch.as_deref() != Some(branch.as_str())
            || self
                .git(&["merge-base", "--is-ancestor", "HEAD", commit])
                .is_err()
        {
            return Err(
                "deployment.branch_diverged: the commit does not fast-forward the workspace".into(),
            );
        }
        self.git(&["checkout", "--quiet", "-B", &branch, commit])?;
        // Untracked files Git does not ignore go, so the seed is clean; `.env` is excluded and ignored files stay.
        let cleaned = as_agent(
            &self.project,
            &self.name,
            WORKSPACE,
            70,
            &[],
            &["timeout", "60", "git", "clean", "-f", "-d"],
        )
        .map_err(|e| format!("the clean failed: {e}"))?;
        let removed = cleaned
            .lines()
            .filter(|l| l.starts_with("Removing "))
            .count();
        // A bounded geometric repack keeps the pack count low; it never fails the deploy.
        let _ = as_agent(
            &self.project,
            &self.name,
            WORKSPACE,
            40,
            &[],
            &[
                "find",
                ".git/objects/pack",
                "-maxdepth",
                "1",
                "-type",
                "f",
                "(",
                "-name",
                "tmp_pack_*",
                "-o",
                "-name",
                "tmp_idx_*",
                "-o",
                "-name",
                "tmp_rev_*",
                ")",
                "-mmin",
                "+60",
                "-delete",
            ],
        );
        let repack = as_agent(
            &self.project,
            &self.name,
            WORKSPACE,
            40,
            &[],
            &[
                "timeout",
                "30",
                "git",
                "repack",
                "-d",
                "-q",
                "--geometric=2",
            ],
        )
        .err();
        mark_checkout(&self.ctx.roles, &self.project, &self.name, self.id, commit)?;
        Ok(
            json!({"removed_count": removed, "repack": repack.map_or_else(|| "ok".to_owned(), |e| format!("failed: {e}"))}),
        )
    }

    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, String> {
        paths
            .iter()
            .map(|path| {
                let spec = format!("HEAD:{path}");
                Ok(self
                    .git(&["rev-parse", "--verify", "--quiet", &spec])
                    .ok()
                    .map(|id| id.trim().to_owned())
                    .filter(|id| is_commit(id)))
            })
            .collect()
    }

    fn step_record(&mut self, name: &str) -> Result<Option<String>, String> {
        let path = format!("{STEP_RECORDS}/{name}");
        Ok(pull_file(&self.project, &self.name, &path)?.map(|d| d.trim().to_owned()))
    }

    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), String> {
        let listed = exec(
            &self.project,
            &self.name,
            30,
            &[
                "find",
                STEP_RECORDS,
                "-maxdepth",
                "1",
                "-type",
                "f",
                "-printf",
                "%f\\n",
            ],
        )
        .unwrap_or_default();
        // A record of a step that is gone could match again later by chance.
        for stale in listed.lines().filter(|n| !keep.iter().any(|k| k == n)) {
            incus::remove_file(
                &self.project,
                &self.name,
                &format!("{STEP_RECORDS}/{stale}"),
            )?;
        }
        let path = format!("{STEP_RECORDS}/{name}");
        match digest {
            Some(d) => push_file(
                &self.project,
                &self.name,
                &path,
                0,
                0,
                "0644",
                format!("{d}\n").as_bytes(),
            ),
            None => incus::remove_file(&self.project, &self.name, &path),
        }
    }

    fn run_step(&mut self, step: &Step) -> Result<(), String> {
        let id = self.id.to_string();
        let env = [
            ("ORBIT_INSTANCE_ID", id.as_str()),
            ("ORBIT_INSTANCE_NAME", self.instance_name.as_str()),
        ];
        let secs = step.timeout_seconds.to_string();
        // Standard output is dropped, as in Orbit; a failing step answers the tail of its standard error.
        let argv = [
            "timeout",
            "--kill-after=10",
            &secs,
            "bash",
            "-eu",
            "-c",
            "exec >/dev/null; eval \"$1\"",
            "bash",
            &step.command,
        ];
        as_agent(
            &self.project,
            &self.name,
            &self.application,
            step.timeout_seconds + 30,
            &env,
            &argv,
        )
        .map(drop)
    }

    fn install_processes(&mut self) -> Result<Value, String> {
        crate::executor::processes::install_instance_definitions_action(
            self.ctx,
            &json!({"instance_id": self.id, "processes": self.process_params(false)}),
        )
    }

    fn start_units(&mut self) -> Result<Value, String> {
        let s = &self.ctx.roles;
        let (project, name) = (&self.project, &self.name);
        let path = instances::path(s, FLAVOR);
        let php_bin = instances::php_bin(s, FLAVOR);
        let n = Names {
            prefix: &s.prefix,
            path: &path,
            php_bin: &php_bin,
        };
        let mut units = Vec::new();
        if let Some(web) = &self.web {
            let proxy = bridge_gateway(s)?;
            push_file(
                project,
                name,
                &n.web_config(),
                0,
                0,
                "0644",
                render::web_config(web, &proxy).as_bytes(),
            )?;
            push_file(
                project,
                name,
                &format!("/etc/systemd/system/{}", n.web_unit()),
                0,
                0,
                "0644",
                render::web_unit(&n, web).as_bytes(),
            )?;
            let unit = n.web_unit();
            exec(project, name, 60, &["systemctl", "daemon-reload"])?;
            exec(
                project,
                name,
                60,
                &["systemctl", "enable", "--quiet", "--", &unit],
            )?;
            exec(project, name, 120, &["systemctl", "restart", "--", &unit])?;
            units.push(unit);
        }
        let mut processes = Vec::new();
        for p in self
            .processes
            .iter()
            .filter(|p| p["start"].as_bool() == Some(true))
        {
            let out = crate::executor::processes::start_action(
                self.ctx,
                &json!({"instance_id": self.id, "process_id": p["process_id"], "name": p["name"]}),
            )?;
            let unit = out["unit"].as_str().unwrap_or_default().to_owned();
            units.push(unit.clone());
            processes.push(json!({"process_id": p["process_id"], "unit": unit}));
        }
        wait_active(project, name, &units)?;
        for p in &mut processes {
            p["state"] = json!("active");
        }
        if self.web.is_some() {
            wait_port(project, name, render::WEB_PORT)?;
        }
        self.units.clone_from(&units);
        Ok(json!({"units": units, "processes": processes}))
    }

    fn check(&mut self, commit: &str) -> Result<(), String> {
        let w = self.workspace()?;
        if w.branch.as_deref() != self.branch.as_deref() || w.head.as_deref() != Some(commit) {
            return Err(format!(
                "deployment.branch_changed: the workspace is not at {commit}"
            ));
        }
        wait_active(&self.project, &self.name, &self.units)
            .map_err(|e| format!("deployment.processes_inactive: {e}"))
    }

    fn snapshots(&mut self) -> Result<Vec<String>, String> {
        Ok(incus::instance(&self.project, &self.name)?
            .ok_or_else(|| format!("container {} not found", self.name))?
            .snapshots)
    }

    fn stop_units(&mut self) -> Result<Vec<String>, String> {
        let pattern = format!("{}-*.service", self.ctx.roles.prefix);
        let listed = exec(
            &self.project,
            &self.name,
            30,
            &[
                "systemctl",
                "list-units",
                "--plain",
                "--no-legend",
                "--state=active",
                "--",
                &pattern,
            ],
        )?;
        let units: Vec<String> = listed
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_owned)
            .collect();
        if !units.is_empty() {
            let mut stop = vec!["systemctl", "stop", "--"];
            stop.extend(units.iter().map(String::as_str));
            exec(&self.project, &self.name, 120, &stop)?;
        }
        Ok(units)
    }

    fn resume_units(&mut self, units: &[String]) -> Result<(), String> {
        if units.is_empty() {
            return Ok(());
        }
        let mut start = vec!["systemctl", "start", "--"];
        start.extend(units.iter().map(String::as_str));
        exec(&self.project, &self.name, 120, &start)?;
        // Review note on Orbit's chart: a unit that fails only on the start after the seed is caught here.
        wait_active(&self.project, &self.name, units)
    }

    fn write_manifest(&mut self, commit: &str) -> Result<(), String> {
        let clean = self
            .git(&["status", "--porcelain"])
            .map(|s| s.trim().is_empty())?;
        let manifest = json!({
            "instance_id": self.id,
            "commit": commit,
            "taken_at": Utc::now(),
            "workspace_clean": clean,
        });
        push_file(
            &self.project,
            &self.name,
            &format!("/etc/{}/seed-manifest.json", self.ctx.roles.prefix),
            0,
            0,
            "0644",
            format!("{manifest}\n").as_bytes(),
        )
    }

    fn snapshot_create(&mut self, name: &str) -> Result<(), String> {
        snapshot(&self.project, &self.name, name, "present").map(drop)
    }

    fn snapshot_rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        // `orbit-incus` has no rename; Orbit renames with the client too. A rename needs no free ID range.
        incus::command(
            300,
            &[
                "incus",
                "snapshot",
                "rename",
                "--project",
                &self.project,
                &self.name,
                from,
                to,
            ],
        )
        .map(drop)
    }

    fn snapshot_delete(&mut self, name: &str) -> Result<(), String> {
        snapshot(&self.project, &self.name, name, "absent").map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_workspace_relative_paths() {
        for ok in ["composer.lock", "apps/web/package.json", ".env.example"] {
            assert!(valid_input(ok), "{ok}");
        }
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a//b", "a/./b", "a\nb"] {
            assert!(!valid_input(bad), "{bad:?}");
        }
    }

    #[test]
    fn params_refuse_bad_shapes() {
        let ctx = crate::executor::tests::ctx();
        let base = json!({"instance_id": 1, "instance_name": "default", "repository_url": "https://x/y",
            "branch": "main", "application": "/srv/workspace"});
        let mut bad = base.clone();
        bad["commit"] = json!("abc");
        assert_eq!(
            deploy(&ctx, &bad).unwrap_err(),
            "params.commit is not a full commit id"
        );
        let mut bad = base.clone();
        bad["steps"] =
            json!([{"name": "a", "command": "x", "timeout_seconds": 10, "inputs": ["../x"]}]);
        assert!(deploy(&ctx, &bad).unwrap_err().contains("inputs"));
        let mut bad = base;
        bad["branch"] = json!(UNBORN);
        assert_eq!(
            deploy(&ctx, &bad).unwrap_err(),
            "params.branch is not a branch name"
        );
        let conn =
            json!({"listen": "10.44.0.10", "port": 4800, "label": "x.shop", "title": "Shop"});
        let ok = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "conn": conn.clone()});
        assert_eq!(
            parse::<CreateParams>(&ok).unwrap().mail,
            mail::Mail::Mailpit
        );
        let mut own = ok;
        own["mail"] = json!("project");
        assert_eq!(
            parse::<CreateParams>(&own).unwrap().mail,
            mail::Mail::Project
        );
        let create_bad = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "seed": true,
            "source": {"instance_id": 2, "snapshot": "seed-0123abc"}, "conn": conn.clone()});
        assert_eq!(
            create(&ctx, &create_bad).unwrap_err(),
            "params.seed: only a default takes the seed"
        );
        let archive = json!({"name": "seed-archive-0001", "sha256": "a".repeat(64), "bytes": 10});
        let copy_from_archive = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "seed_archive": archive,
            "conn": conn.clone()});
        assert_eq!(
            create(&ctx, &copy_from_archive).unwrap_err(),
            "params.seed_archive: only a default comes from a seed archive"
        );
        let mut bad_archive = copy_from_archive;
        bad_archive["seed"] = json!(true);
        bad_archive["seed_archive"]["sha256"] = json!("nope");
        assert!(
            create(&ctx, &bad_archive)
                .unwrap_err()
                .starts_with("params.seed_archive.sha256")
        );
        // Every development Instance runs a Conn Server: a create without one, or with a label the CLI could misread, is
        // refused before anything runs.
        let mut no_conn = create_bad.clone();
        no_conn["seed"] = json!(false);
        no_conn.as_object_mut().unwrap().remove("conn");
        assert!(
            create(&ctx, &no_conn)
                .unwrap_err()
                .contains("missing field `conn`")
        );
        let mut bad_label = create_bad;
        bad_label["seed"] = json!(false);
        bad_label["conn"]["label"] = json!("--help");
        assert_eq!(
            create(&ctx, &bad_label).unwrap_err(),
            "params.conn.label is not <instance>.<project>"
        );
    }
}
