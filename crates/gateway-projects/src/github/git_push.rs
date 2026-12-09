//! Pushes the reviewed objects from a private bare repository on the Gateway.

use std::{path::Path, process::Stdio, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_extension::{HostResult, Refusal};
use orbit_proto::{instance_check::Commit, instance_publish::TaskCheckout};
use tokio::process::Command;
use zeroize::Zeroizing;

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
    let mut command = Command::new("/usr/bin/git");
    command
        .current_dir(folder)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "credential.helper=",
            "-c",
            "protocol.allow=never",
            "-c",
            "http.followRedirects=false",
            "-c",
            "transfer.fsckObjects=true",
        ]);
    let protocol = match remote {
        Some(Remote::GitHub { token, .. }) => {
            let password = Zeroizing::new(format!("x-access-token:{token}"));
            let basic = Zeroizing::new(STANDARD.encode(password.as_bytes()));
            let header = Zeroizing::new(format!("Authorization: Basic {}", basic.as_str()));
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header.as_str());
            "protocol.https.allow=always"
        }
        _ => "protocol.file.allow=always",
    };
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        command.args(["-c", protocol]).args(args).output(),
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
