//! Manual report only. Run with `--state FILE` or replay with `--state FILE --rerun PROVIDER`.
//! A newer observation supersedes the pending comparison, never the trusted pin or initial baseline.

mod feeds;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use feeds::{Provider, Release, Source};

const PROVIDERS: [Provider; 5] = [
    Provider::Codex,
    Provider::ClaudeCode,
    Provider::ClaudeAgentSdk,
    Provider::GrokUnified,
    Provider::Antigravity,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    last_good: Release,
    seen: Release,
}

fn cross_digest_pin_and_vendor(provider: Provider, pin: &Release, vendor: &Release) -> bool {
    match provider {
        Provider::ClaudeCode => {
            pin.integrity.starts_with("sha256:") && vendor.integrity.starts_with("sha512-")
        }
        Provider::Antigravity => {
            pin.integrity.starts_with("sha256:") && vendor.integrity.starts_with("sha512:")
        }
        Provider::Codex | Provider::ClaudeAgentSdk | Provider::GrokUnified => false,
    }
}

impl Observation {
    fn validate(&self, provider: Provider) -> Result<()> {
        ensure!(
            self.last_good.darwin_arm64.is_some() == self.seen.darwin_arm64.is_some(),
            "incomplete platform history"
        );
        provider.validate(&self.last_good, Source::Baseline)?;
        provider.validate(&self.seen, Source::Vendor)?;
        // Claude Code and Antigravity recipes hash archives with SHA-256 while vendor feeds
        // advertise SHA-512. Compare each against its own history, never equate different digests,
        // and still require exact URL agreement at the same version.
        ensure!(
            self.seen.version >= self.last_good.version,
            "vendor downgrade"
        );
        if self.seen.version == self.last_good.version {
            if cross_digest_pin_and_vendor(provider, &self.last_good, &self.seen) {
                ensure!(
                    self.seen.url == self.last_good.url,
                    "URL differs from baseline"
                );
            } else {
                ensure!(
                    self.seen == self.last_good,
                    "integrity or URL differs from baseline"
                );
            }
        }
        Ok(())
    }

    fn pending(&self) -> bool {
        self.seen.version > self.last_good.version
    }
}

// Enrich a Linux-only observation exactly once. Never drop or replace an
// already observed Darwin digest at the same version.
fn same_identity(previous: &Release, next: &Release) -> bool {
    previous.url == next.url
        && previous.integrity == next.integrity
        && (previous.darwin_arm64.is_none() || previous.darwin_arm64 == next.darwin_arm64)
}

fn check_progress(previous: &Release, next: &Release) -> Result<()> {
    ensure!(next.version >= previous.version, "version downgrade");
    ensure!(
        next.version != previous.version || same_identity(previous, next),
        "integrity or URL changed at same version"
    );
    Ok(())
}

fn check_baseline_progress(provider: Provider, previous: &Release, next: &Release) -> Result<()> {
    ensure!(next.version >= previous.version, "version downgrade");
    if next.version == previous.version {
        // One-way migration from an earlier unpinned Antigravity baseline (vendor SHA-512)
        // to the checked-in core.yaml pin (recipe SHA-256) at the exact same version and URL.
        if provider == Provider::Antigravity
            && previous.integrity.starts_with("sha512:")
            && next.integrity.starts_with("sha256:")
        {
            ensure!(
                next.url == previous.url,
                "integrity or URL changed at same version"
            );
        } else {
            ensure!(
                same_identity(previous, next),
                "integrity or URL changed at same version"
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    // Null means the feed hasn't supplied a valid observation yet.
    linux_x86_64: BTreeMap<Provider, Option<Observation>>,
    checksum: String,
}

impl State {
    // Detect accidental edits even when a changed hash or a dropped observation parses.
    fn checksum(&self) -> Result<String> {
        let bytes = serde_json::to_vec(&self.linux_x86_64)?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    fn load(path: &Path) -> Result<Self> {
        let bytes = match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() <= 65536,
                    "expected a small regular state file"
                );
                fs::read(path).context("cannot read state")?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    linux_x86_64: PROVIDERS.map(|p| (p, None)).into(),
                    checksum: String::new(),
                });
            }
            Err(_) => anyhow::bail!("cannot read state"),
        };
        let state: Self = serde_json::from_slice(&bytes).context("invalid state")?;
        ensure!(
            state.linux_x86_64.keys().copied().eq(PROVIDERS),
            "incomplete state"
        );
        ensure!(
            state.checksum == state.checksum()?,
            "state checksum mismatch"
        );
        for (&provider, observation) in &state.linux_x86_64 {
            if let Some(history) = observation {
                history
                    .validate(provider)
                    .context("invalid observation in state")?;
            }
        }
        Ok(state)
    }

    fn save(mut self, path: &Path, parent: &Path) -> Result<()> {
        let mut file = NamedTempFile::new_in(parent)?;
        self.checksum = self.checksum()?;
        serde_json::to_writer_pretty(&mut file, &self)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    fn observe(&mut self, provider: Provider, pin: Release, seen: Release) -> Result<bool> {
        ensure!(
            provider == Provider::ClaudeAgentSdk
                || (pin.darwin_arm64.is_some() && seen.darwin_arm64.is_some()),
            "incomplete Linux x64 and Darwin arm64 pair"
        );
        provider.validate(&pin, Source::Pin)?;
        let slot = self
            .linux_x86_64
            .get_mut(&provider)
            .context("missing provider")?;
        let previous = slot.as_ref();
        let next = Observation {
            last_good: pin,
            seen,
        };
        next.validate(provider)?;
        if let Some(old) = previous {
            check_baseline_progress(provider, &old.last_good, &next.last_good)?;
            check_progress(&old.seen, &next.seen)?;
            if next.last_good.version == old.seen.version {
                if cross_digest_pin_and_vendor(provider, &next.last_good, &old.seen) {
                    ensure!(
                        next.last_good.url == old.seen.url,
                        "URL changed at same version"
                    );
                } else {
                    check_progress(&old.seen, &next.last_good)?;
                }
            }
        }
        let new = next.pending() && previous.is_none_or(|old| next.seen.version > old.seen.version);
        *slot = Some(next);
        Ok(new)
    }

    fn pending(&self, provider: Provider) -> Result<&Observation> {
        self.linux_x86_64
            .get(&provider)
            .and_then(Option::as_ref)
            .filter(|observation| observation.pending())
            .context("no pending comparison")
    }
}

#[derive(Default, Serialize)]
struct Report {
    releases: BTreeMap<Provider, Observation>,
    errors: BTreeMap<Provider, String>,
}

impl Report {
    fn deliver(&self, mut stdout: impl Write) -> Result<()> {
        use std::fmt::Write as _;

        if self.releases.is_empty() && self.errors.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string(self)?;
        if let Err(error) = writeln!(stdout, "{json}").and_then(|()| stdout.flush()) {
            let mut message = format!("failed to write report to stdout ({})", error.kind());
            if !self.releases.is_empty() {
                message.push_str(
                    ". Releases are already saved. An ordinary scan won't repeat them. \
                     Replay each separately using the same state file in place of FILE.",
                );
                for provider in self.releases.keys() {
                    let name = serde_json::to_value(provider)?;
                    let name = name.as_str().context("invalid provider name")?;
                    write!(message, "\n  --state FILE --rerun {name}")?;
                }
            }
            anyhow::bail!(message);
        }
        Ok(())
    }
}

async fn scan(
    path: &Path,
    mut lookup: impl AsyncFnMut(Provider) -> Result<(Release, Release)>,
) -> Result<Report> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Serialize local read/modify/rename across processes without leaving a stale lock file.
    let directory = fs::File::open(parent).context("cannot open state directory")?;
    directory.try_lock().context("state directory busy")?;
    let mut state = State::load(path)?;
    let mut report = Report::default();
    let before = state.clone();
    for provider in PROVIDERS {
        let result = lookup(provider)
            .await
            .and_then(|(pin, seen)| state.observe(provider, pin, seen));
        match result {
            Ok(true) => {
                report
                    .releases
                    .insert(provider, state.pending(provider)?.clone());
            }
            Ok(false) => {}
            Err(error) => {
                report.errors.insert(provider, error.to_string());
            }
        }
    }
    if before != state {
        state.save(path, parent).context("cannot persist state")?;
        directory
            .sync_all()
            .context("cannot sync state directory")?;
    }
    Ok(report)
}

fn rerun(path: &Path, provider: Provider) -> Result<Report> {
    let state = State::load(path)?;
    let mut report = Report::default();
    report
        .releases
        .insert(provider, state.pending(provider)?.clone());
    Ok(report)
}

async fn run() -> Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let report = match args.as_slice() {
        [flag, path] if flag == "--state" => {
            let client = feeds::client()?;
            scan(Path::new(path), async |provider| {
                let fetch = async |url: &str| feeds::fetch(&client, url).await;
                Ok((provider.pin()?, provider.latest(fetch).await?))
            })
            .await?
        }
        [flag, path, rerun_flag, name] if flag == "--state" && rerun_flag == "--rerun" => {
            let provider =
                serde_json::from_value(serde_json::Value::String(name.to_string_lossy().into()))
                    .context("unknown provider")?;
            rerun(Path::new(path), provider)?
        }
        _ => anyhow::bail!("usage: provider-releases --state FILE [--rerun PROVIDER]"),
    };
    report.deliver(io::stdout().lock())?;
    Ok(if report.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    // Never print nested transport, serde or filesystem errors with untrusted details.
    run().await.map_err(|error| anyhow::anyhow!("{error}"))
}
