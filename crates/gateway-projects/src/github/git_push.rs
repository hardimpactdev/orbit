//! Pushes the reviewed objects from a private bare repository on the Gateway.

use std::{path::Path, process::Stdio, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_extension::{HostResult, Refusal};
use orbit_proto::{instance_check::Commit, instance_publish::TaskCheckout};
use tokio::process::Command;
use zeroize::Zeroizing;

// The one isolation recipe for Git on untrusted repositories lives in `orbit-git`. That crate needs the Node's Incus, so the
// Gateway compiles the same dependency-free file instead of depending on it.
#[path = "../../../git/src/hardened.rs"]
#[allow(
    dead_code,
    unreachable_pub,
    reason = "the shared file also serves guest scripts, which the Gateway has none of"
)]
mod hardened;
use hardened::HardenedGit;

#[derive(Clone, Copy)]
pub enum Remote<'a> {
    GitHub {
        url: &'a str,
        token: &'a str,
    },
    #[cfg(any(test, feature = "test-fixtures"))]
    Local(&'a Path),
}

impl Remote<'_> {
    fn url(&self) -> HostResult<&str> {
        match self {
            Self::GitHub { url, .. } => Ok(url),
            #[cfg(any(test, feature = "test-fixtures"))]
            Self::Local(path) => path
                .to_str()
                .ok_or_else(|| failed("Could not read the remote path.")),
        }
    }
}

fn failed(message: impl Into<String>) -> Refusal {
    Refusal::conflict("tasks.branch_push_failed", message)
}

/// Import a credential-free bundle, check the exact ref it names and push a single non-forced refspec.
/// Configuration and hooks in the source checkout never reach this repository.
pub async fn push(
    bundle: &[u8],
    base: &Commit,
    checkout: &TaskCheckout,
    remote: Remote<'_>,
    verify_checkout: impl AsyncFnOnce() -> HostResult<()>,
) -> HostResult<()> {
    let scratch =
        tempfile::tempdir().map_err(|_| failed("Could not stage the reviewed bundle."))?;
    let folder = scratch.path();
    tokio::fs::write(folder.join("reviewed.bundle"), bundle)
        .await
        .map_err(|_| failed("Could not stage the reviewed bundle."))?;
    let expected = checkout.commit.as_str();
    let reference = format!("refs/heads/{}", checkout.branch);
    let format = if expected.len() == 40 {
        "--object-format=sha1"
    } else {
        "--object-format=sha256"
    };
    git(folder, None, &["init", "--bare", "--template=", format]).await?;
    git(folder, None, &["check-ref-format", &reference]).await?;
    let heads = git(folder, None, &["bundle", "list-heads", "./reviewed.bundle"]).await?;
    if heads != format!("{expected} {reference}\n").as_bytes() {
        return Err(failed("The bundle does not name only the reviewed branch."));
    }
    let url = remote.url()?;
    git(
        folder,
        Some(remote),
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            url,
            base.as_str(),
        ],
    )
    .await?;
    git(
        folder,
        None,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            "./reviewed.bundle",
            &reference,
        ],
    )
    .await?;
    git(
        folder,
        None,
        &["cat-file", "-e", &format!("{expected}^{{commit}}")],
    )
    .await?;
    verify_checkout().await?;
    git(
        folder,
        Some(remote),
        &[
            "push",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            url,
            &format!("{expected}:{reference}"),
        ],
    )
    .await?;
    Ok(())
}

async fn git(folder: &Path, remote: Option<Remote<'_>>, args: &[&str]) -> HostResult<Vec<u8>> {
    let mut command = Command::new(HardenedGit::BINARY);
    command
        .current_dir(folder)
        .env_clear()
        .envs(HardenedGit::ENV)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .args(HardenedGit::options(&["transfer.fsckObjects=true"]));
    let (allow_protocol, protocol) = match remote {
        Some(Remote::GitHub { token, .. }) => {
            let password = Zeroizing::new(format!("x-access-token:{token}"));
            let basic = Zeroizing::new(STANDARD.encode(password.as_bytes()));
            let header = Zeroizing::new(format!("Authorization: Basic {}", basic.as_str()));
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header.as_str());
            ("https", "protocol.https.allow=always")
        }
        _ => ("file", "protocol.file.allow=always"),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        command
            .env("GIT_ALLOW_PROTOCOL", allow_protocol)
            .args(["-c", protocol])
            .args(args)
            .output(),
    )
    .await;
    match result {
        Ok(Ok(output)) if output.status.success() => Ok(output.stdout),
        _ => Err(failed(format!(
            "Git could not {} the reviewed branch.",
            args[0]
        ))),
    }
}
