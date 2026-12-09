//! GitHub branch and PR operations and execution of the isolated task runner.

use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Write as _},
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use orbit_core_yaml::{Package, Proof, Recipe};
use serde::Deserialize;

use super::{Backend, Outcome, ProofReceipt, ProofRequest, RECIPE, releases};

pub(super) struct Workflow {
    source: String,
    repository: String,
    branch: String,
    draft: Option<OpenPull>,
}

const BRANCH_PREFIX: &str = "bot/core-yaml-";

#[derive(Debug, Deserialize)]
struct OpenPull {
    #[serde(rename = "draft")]
    is_draft: bool,
    number: u64,
    html_url: String,
    head: Head,
}

#[derive(Debug, Deserialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    repo: Option<Repository>,
}

#[derive(Debug, Deserialize)]
struct Repository {
    full_name: String,
}

fn latest_draft(pages: Vec<Vec<OpenPull>>, repository: &str) -> Option<OpenPull> {
    pages
        .into_iter()
        .flatten()
        .filter(|pr| {
            pr.is_draft
                && pr
                    .head
                    .repo
                    .as_ref()
                    .is_some_and(|repo| repo.full_name == repository)
                && pr
                    .head
                    .branch
                    .strip_prefix(BRANCH_PREFIX)
                    .and_then(|suffix| suffix.split_once('-'))
                    .is_some_and(|(run, attempt)| {
                        run.parse::<u64>().is_ok() && attempt.parse::<u64>().is_ok()
                    })
        })
        .max_by_key(|pr| pr.number)
}

#[derive(Deserialize)]
struct MergeResponse {
    merged: bool,
    message: String,
}

impl Workflow {
    pub(super) fn from_env(source: String) -> Result<Self> {
        let repository = env::var("GITHUB_REPOSITORY")?;
        ensure!(
            repository == "hardimpactdev/orbit" || repository == "hardimpactdev/orbit-omega",
            "Core YAML nightly requires the Orbit repository"
        );
        let run_id = env::var("GITHUB_RUN_ID")?.parse::<u64>()?;
        let attempt = env::var("GITHUB_RUN_ATTEMPT")?.parse::<u64>()?;
        Ok(Self {
            source,
            repository,
            branch: format!("{BRANCH_PREFIX}{run_id}-{attempt}"),
            draft: None,
        })
    }

    fn find_draft(&self) -> Result<Option<OpenPull>> {
        let json = output(
            Command::new("gh").args([
                "api",
                "--paginate",
                "--slurp",
                &format!(
                    "repos/{}/pulls?state=open&base=main&per_page=100",
                    self.repository
                ),
            ]),
            "look up nightly draft pull requests",
        )?;
        Ok(latest_draft(serde_json::from_str(&json)?, &self.repository))
    }
}

fn authenticated_git() -> Command {
    let mut command = Command::new("git");
    command.args([
        "-c",
        "credential.helper=",
        "-c",
        "credential.helper=!gh auth git-credential",
    ]);
    command
}

pub(super) fn output(command: &mut Command, operation: &str) -> Result<String> {
    let result = command
        .output()
        .with_context(|| format!("start {operation}"))?;
    ensure!(
        result.status.success(),
        "{operation} failed ({}): {}",
        result.status,
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

impl Backend for Workflow {
    fn newer(&mut self, name: &str, pin: &Package) -> Result<Option<Package>> {
        releases::newer(name, pin)
    }

    fn publish(&mut self, recipe: &Recipe) -> Result<String> {
        let updated = update_yaml(&self.source, recipe)?;
        let base = output(
            Command::new("git").args(["rev-parse", "HEAD"]),
            "read base commit",
        )?;
        output(
            authenticated_git().args(["fetch", "origin", "main"]),
            "fetch main",
        )?;
        let main = output(
            Command::new("git").args(["rev-parse", "FETCH_HEAD"]),
            "read main",
        )?;
        ensure!(base == main, "main moved while checking releases");
        self.draft = self.find_draft()?;
        if let Some(draft) = &self.draft {
            self.branch.clone_from(&draft.head.branch);
        }
        output(
            Command::new("git").args(["switch", "--detach", &base]),
            "check out candidate base",
        )?;
        fs::write(RECIPE, updated)?;
        output(
            Command::new("git").args([
                "-c",
                "user.name=Orbit Core YAML",
                "-c",
                "user.email=orbit-core-yaml[bot]@users.noreply.github.com",
                "commit",
                "-m",
                "chore: upgrade Core YAML pins",
                "--",
                RECIPE,
            ]),
            "commit Core YAML pins",
        )?;
        let head = output(
            Command::new("git").args(["rev-parse", "HEAD"]),
            "read candidate commit",
        )?;
        let remote_ref = format!("refs/heads/{}", self.branch);
        let mut push = authenticated_git();
        push.arg("push");
        if let Some(draft) = &self.draft {
            push.arg(format!(
                "--force-with-lease={remote_ref}:{}",
                draft.head.sha
            ));
        }
        output(
            push.args(["origin", &format!("{head}:{remote_ref}")]),
            "publish candidate branch",
        )?;
        Ok(head)
    }

    fn prove(&mut self, commit: &str, proofs: &BTreeSet<Proof>) -> Result<ProofReceipt> {
        let request = ProofRequest {
            project: "orbit",
            repository: &self.repository,
            branch: &self.branch,
            commit,
            proofs,
        };
        let runner = PathBuf::from(env::var("ORBIT_CORE_YAML_TASK_RUNNER")?);
        ensure!(
            runner.is_absolute() && runner.is_file(),
            "configure an absolute Orbit task runner path"
        );
        let mut job = Command::new(runner)
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("start isolated Orbit task runner")?;
        let mut stdin = job.stdin.take().context("open Orbit task runner input")?;
        let write = serde_json::to_writer(&mut stdin, &request);
        drop(stdin);
        let receipt = job.wait_with_output()?;
        write?;
        ensure!(
            receipt.status.success(),
            "Orbit task runner exited with {}",
            receipt.status
        );
        serde_json::from_slice(&receipt.stdout).context("invalid Orbit task proof receipt")
    }

    fn verify_rust(&mut self, commit: &str) -> Result<()> {
        let head = output(
            Command::new("git").args(["rev-parse", "HEAD"]),
            "read Rust verification commit",
        )?;
        ensure!(
            head == commit,
            "Rust verification checkout differs from the proof commit"
        );
        for args in [
            &["test", "--locked", "--workspace", "--all-features"][..],
            &[
                "clippy",
                "--locked",
                "--workspace",
                "--all-features",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ] {
            let status = Command::new("cargo")
                .args(args)
                .env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN")
                .stdin(Stdio::null())
                .status()
                .with_context(|| format!("start cargo {}", args[0]))?;
            ensure!(status.success(), "cargo {} exited with {status}", args[0]);
        }
        Ok(())
    }

    fn open_pr(&mut self, report: &str, outcome: Outcome) -> Result<String> {
        let mut body = tempfile::NamedTempFile::new()?;
        body.write_all(report.as_bytes())?;
        if let Some(draft) = &self.draft {
            output(
                Command::new("gh")
                    .args(["pr", "edit", &draft.html_url, "--body-file"])
                    .arg(body.path()),
                "update existing nightly draft",
            )?;
            if outcome == Outcome::Passed {
                output(
                    Command::new("gh").args(["pr", "ready", &draft.html_url]),
                    "mark verified nightly draft ready",
                )?;
            }
            writeln!(io::stdout(), "{}", draft.html_url)?;
            return Ok(draft.html_url.clone());
        }
        let mut cmd = Command::new("gh");
        cmd.args([
            "pr",
            "create",
            "--repo",
            &self.repository,
            "--base",
            "main",
            "--head",
            &self.branch,
            "--title",
            "chore: upgrade Core YAML pins",
            "--body-file",
        ])
        .arg(body.path());
        if outcome == Outcome::Failed {
            cmd.arg("--draft");
        }
        let url = output(&mut cmd, "open Core YAML pull request")?;
        writeln!(io::stdout(), "{url}")?;
        Ok(url)
    }

    fn merge(&mut self, pr: &str, commit: &str) -> Result<()> {
        let number = pr
            .rsplit('/')
            .next()
            .context("missing pull request number")?
            .parse::<u64>()?;
        let response = output(
            Command::new("gh").args([
                "api",
                "--method",
                "PUT",
                &format!("repos/{}/pulls/{number}/merge", self.repository),
                "-f",
                &format!("sha={commit}"),
                "-f",
                "merge_method=squash",
            ]),
            "merge the proven commit",
        )?;
        let result: MergeResponse = serde_json::from_str(&response)?;
        ensure!(result.merged, "GitHub refused to merge: {}", result.message);
        Ok(())
    }
}

pub(super) fn update_yaml(source: &str, updated: &Recipe) -> Result<String> {
    let original = Recipe::parse(source)?;
    // Replace complete lines within the changed group so comments and other groups remain intact.
    let mut result = String::new();
    let mut package = "";
    let mut artifact = "";
    for line in source.lines() {
        if let Some(name) = line
            .strip_prefix("  ")
            .and_then(|line| line.strip_suffix(':'))
            && original.packages.contains_key(name)
        {
            package = name;
            artifact = "";
        }
        if let Some(name) = line
            .strip_prefix("      ")
            .and_then(|line| line.strip_suffix(':'))
        {
            artifact = name;
        }
        let replacement = original.packages.get(package).and_then(|old| {
            let new = &updated.packages[package];
            if line.starts_with("    version: ") && old.version != new.version {
                return new
                    .version
                    .as_ref()
                    .map(|version| format!("    version: {version:?}"));
            }
            let old = old.artifacts.get(artifact)?;
            let new = new.artifacts.get(artifact)?;
            if line.starts_with("        url: ") && old.url != new.url {
                return Some(format!("        url: {:?}", new.url));
            }
            if line.starts_with("        sha256: ") && old.sha256 != new.sha256 {
                return Some(format!("        sha256: {:?}", new.sha256));
            }
            None
        });
        result.push_str(replacement.as_deref().unwrap_or(line));
        result.push('\n');
    }
    ensure!(
        &Recipe::parse(&result)? == updated,
        "could not rewrite only the changed pins"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{OpenPull, latest_draft};

    #[test]
    fn repeat_failure_reuses_open_nightly_draft_and_updated_head() {
        let repository = "hardimpactdev/orbit";
        for sha in ["first-failure", "second-failure"] {
            let pull = |number, draft, branch, repo| {
                json!({
                    "draft": draft,
                    "number": number,
                    "html_url": format!("https://github.com/{repository}/pull/{number}"),
                    "head": {"ref": branch, "sha": sha, "repo": {"full_name": repo}}
                })
            };
            let pages = json!([
                [
                    pull(7, true, "bot/core-yaml-100-1", repository),
                    pull(9, false, "bot/core-yaml-200-1", repository),
                ],
                [
                    pull(10, true, "bot/core-yaml-300-1", "fork/orbit"),
                    pull(11, true, "bot/core-yaml-manual", repository),
                ],
            ]);
            let pages: Vec<Vec<OpenPull>> = serde_json::from_value(pages).unwrap();
            let existing = latest_draft(pages, repository).unwrap();
            assert_eq!(existing.number, 7);
            assert_eq!(existing.head.branch, "bot/core-yaml-100-1");
            assert_eq!(existing.head.sha, sha);
        }
    }
}
