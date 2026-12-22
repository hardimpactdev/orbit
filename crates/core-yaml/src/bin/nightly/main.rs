//! Nightly machine-recipe upgrade workflow.
//!
//! The configured runner reads one JSON request from stdin. It must provision a
//! disposable task copy for the requested project, build and run the requested
//! commit there, and run exactly the requested proofs on the candidate runtime.
//! It returns one JSON receipt on stdout and sends infrastructure logs to stderr.
//! A completed run returns a receipt even when a proof fails. The runner owns
//! task-copy cleanup, including on failure. The scheduler owns GitHub writes.

mod github;
mod releases;

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
};

use anyhow::{Context, Result, ensure};
use orbit_core_yaml::{Package, Proof, Recipe};
use semver::Version;
use serde::{Deserialize, Serialize};

const RECIPE: &str = "crates/core-yaml/core.yaml";

#[derive(Debug, PartialEq, Eq)]
struct Change {
    name: String,
    old: Version,
    new: Version,
}

#[derive(Debug, Serialize)]
struct ProofRequest<'a> {
    project: &'static str,
    repository: &'a str,
    branch: &'a str,
    commit: &'a str,
    proofs: &'a BTreeSet<Proof>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofReceipt {
    commit: String,
    instance: String,
    results: Vec<ProofResult>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofResult {
    proof: Proof,
    passed: bool,
    log: String,
}

impl ProofReceipt {
    fn verify(&self, commit: &str, proofs: &BTreeSet<Proof>) -> Result<()> {
        ensure!(
            self.commit == commit,
            "proof receipt names a different commit"
        );
        ensure!(
            !self.instance.trim().is_empty(),
            "proof receipt has no task instance"
        );
        let reported: BTreeSet<_> = self.results.iter().map(|result| result.proof).collect();
        ensure!(
            &reported == proofs && reported.len() == self.results.len(),
            "proof receipt does not contain exactly the requested proofs"
        );
        Ok(())
    }
}

trait Backend {
    fn newer(&mut self, name: &str, pin: &Package) -> Result<Option<Package>>;
    fn publish(&mut self, recipe: &Recipe) -> Result<String>;
    fn prove(&mut self, commit: &str, proofs: &BTreeSet<Proof>) -> Result<ProofReceipt>;
    fn verify_rust(&mut self, commit: &str) -> Result<()>;
    fn open_pr(&mut self, report: &str, outcome: Outcome) -> Result<String>;
    fn merge(&mut self, pr: &str, commit: &str) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Passed,
    Failed,
}

fn select(recipe: &mut Recipe, backend: &mut impl Backend) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for (name, pin) in &mut recipe.packages {
        // CLI changes require a manual Conn comparison before either platform moves.
        if orbit_core_yaml::provider::linux_key(name).is_some() {
            continue;
        }
        let Some(candidate) = backend.newer(name, pin)? else {
            continue;
        };
        let version = |version: Option<&str>| {
            Version::parse(version.with_context(|| format!("{name} has no version"))?)
                .with_context(|| format!("invalid {name} version"))
        };
        let old = version(pin.version.as_deref())?;
        let new = version(candidate.version.as_deref())?;
        if !releases::allowed_upgrade(&old, &new) {
            continue;
        }
        ensure!(
            candidate.proofs == pin.proofs
                && candidate.artifacts.keys().eq(pin.artifacts.keys())
                && candidate.image == pin.image,
            "upstream update for {name} changed the machine recipe shape"
        );
        *pin = candidate;
        changes.push(Change {
            name: name.clone(),
            old,
            new,
        });
    }
    Ok(changes)
}

fn run(recipe: &mut Recipe, backend: &mut impl Backend) -> Result<Option<Outcome>> {
    let changes = select(recipe, backend)?;
    if changes.is_empty() {
        return Ok(None);
    }
    let proofs = recipe.proofs_for(changes.iter().map(|change| change.name.as_str()))?;
    let commit = backend.publish(recipe)?;
    let mut report = format!("Core YAML upgrade at `{commit}`\n\n");
    for change in changes {
        writeln!(
            report,
            "- `{}` {} → {}",
            change.name, change.old, change.new
        )?;
    }
    writeln!(
        report,
        "\nRequested proofs: {}",
        serde_json::to_string(&proofs)?
    )?;

    let receipt = backend.prove(&commit, &proofs).and_then(|receipt| {
        receipt.verify(&commit, &proofs)?;
        Ok(receipt)
    });
    let outcome = match receipt {
        Ok(receipt) => {
            writeln!(report, "\nTask instance: {}", receipt.instance)?;
            for result in &receipt.results {
                let status = if result.passed { "passed" } else { "failed" };
                writeln!(
                    report,
                    "- {} {status}",
                    serde_json::to_string(&result.proof)?
                )?;
                if !result.passed {
                    // Indent proof output so it cannot change the structure of the PR body.
                    for line in result.log.lines().take(30) {
                        let excerpt: String = line.chars().take(250).collect();
                        writeln!(report, "\n    {excerpt}")?;
                    }
                }
            }
            if receipt.results.iter().all(|result| result.passed) {
                match backend.verify_rust(&commit) {
                    Ok(()) => {
                        writeln!(report, "\nWorkspace Rust tests and Clippy passed.")?;
                        Outcome::Passed
                    }
                    Err(error) => {
                        writeln!(
                            report,
                            "\nWorkspace Rust verification failed: {error:#}. See the workflow logs."
                        )?;
                        Outcome::Failed
                    }
                }
            } else {
                Outcome::Failed
            }
        }
        Err(error) => {
            writeln!(report, "\nProof run failed: {error:#}")?;
            Outcome::Failed
        }
    };
    let pr = backend.open_pr(&report, outcome)?;
    if outcome == Outcome::Passed {
        backend.merge(&pr, &commit)?;
    }
    Ok(Some(outcome))
}

fn main() -> Result<()> {
    let source = fs::read_to_string(RECIPE)?;
    let mut recipe = Recipe::parse(&source)?;
    let mut backend = github::Workflow::from_env(source)?;
    match run(&mut recipe, &mut backend)? {
        None => writeln!(io::stdout(), "Core YAML pins are current.")?,
        Some(Outcome::Passed) => writeln!(
            io::stdout(),
            "Core YAML upgrade passed its targeted proofs."
        )?,
        Some(Outcome::Failed) => anyhow::bail!("Core YAML upgrade failed. See the draft PR."),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
