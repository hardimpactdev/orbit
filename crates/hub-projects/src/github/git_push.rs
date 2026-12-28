//! Pushes the reviewed objects from a private bare repository on the Hub.

use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_extension::{HostResult, Refusal};
use orbit_proto::{instance_check::Commit, instance_publish::TaskCheckout};
use tokio::process::Command;
use zeroize::Zeroizing;

// The one isolation recipe for Git on untrusted repositories lives in `orbit-git`. That crate needs the Node's Incus, so the
// Hub compiles the same dependency-free file instead of depending on it.
#[path = "../../../git/src/hardened.rs"]
#[allow(
    dead_code,
    unreachable_pub,
    reason = "the shared file also serves guest scripts, which the Hub has none of"
)]
mod hardened;
use hardened::HardenedGit;

pub mod base_update;
pub mod grouped;
pub mod recovery;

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

/// Import a credential-free bundle, check the exact ref it names and push a single fast-forward update.
/// Configuration and hooks in the source checkout never reach this repository.
pub async fn push(
    bundle: &[u8],
    base: &Commit,
    checkout: &TaskCheckout,
    expected_head: Option<&Commit>,
    remote: Remote<'_>,
    verify_checkout: impl AsyncFnOnce() -> HostResult<()>,
) -> HostResult<()> {
    // A non-forced push alone could recreate a deleted ref or advance a
    // branch reset to an older ancestor. The explicit lease compares the
    // recorded SHA at the remote update. A lease permits rewrites, so prove
    // ancestry separately in the isolated repository before either push.
    let reference = format!("refs/heads/{}", checkout.branch);
    let destination = Destination {
        lease: expected_head.map(|head| lease(&reference, Some(head))),
        reference,
        descends_from: expected_head,
    };
    deliver(bundle, base, checkout, destination, remote, verify_checkout).await
}

/// Where a push goes, and what must hold for it.
struct Destination<'a> {
    /// The full name of the remote ref.
    reference: String,
    lease: Option<String>,
    /// A commit that the pushed one must build on.
    descends_from: Option<&'a Commit>,
}

/// The option that lets a push change `reference` only from `head`, or only create it.
fn lease(reference: &str, head: Option<&Commit>) -> String {
    let head = head.map_or("", Commit::as_str);
    format!("--force-with-lease={reference}:{head}")
}

/// Stages the bundle of `checkout` and pushes its commit to `destination`, once `verify_checkout` still agrees.
async fn deliver(
    bundle: &[u8],
    base: &Commit,
    checkout: &TaskCheckout,
    destination: Destination<'_>,
    remote: Remote<'_>,
    verify_checkout: impl AsyncFnOnce() -> HostResult<()>,
) -> HostResult<()> {
    let expected = checkout.commit.as_str();
    let source = format!("refs/heads/{}", checkout.branch);
    let url = remote.url()?;
    let refspec = format!("{expected}:{}", destination.reference);
    let push = async |folder: &Path, dry_run: Option<&str>| {
        let mut args = vec!["push", "--no-follow-tags", "--recurse-submodules=no"];
        args.extend(destination.lease.as_deref());
        args.extend(dry_run);
        args.extend(["--", url, &refspec]);
        git(folder, Some(remote), &args).await
    };

    // A merge bundle can require older parents, and a remote branch can predate
    // the base. Let Git check the fast-forward without writing a ref. If either
    // check or the shallow fetch fails, start clean with the original full fetch.
    let prepare = async |depth| {
        let repo = stage(bundle, base, expected, &source, remote, depth).await?;
        if let Some(head) = destination.descends_from {
            git(
                repo.path(),
                None,
                &["merge-base", "--is-ancestor", head.as_str(), expected],
            )
            .await?;
        }
        Ok::<_, Refusal>(repo)
    };
    let scratch = match prepare(Some("--depth=1")).await {
        Ok(repo) if push(repo.path(), Some("--dry-run")).await.is_ok() => repo,
        _ => prepare(None).await?,
    };
    verify_checkout().await?;
    push(scratch.path(), None).await?;
    Ok(())
}

async fn stage(
    bundle: &[u8],
    base: &Commit,
    expected: &str,
    reference: &str,
    remote: Remote<'_>,
    depth: Option<&str>,
) -> HostResult<tempfile::TempDir> {
    let scratch =
        tempfile::tempdir().map_err(|_| failed("Could not stage the reviewed bundle."))?;
    let folder = scratch.path();
    tokio::fs::write(folder.join("reviewed.bundle"), bundle)
        .await
        .map_err(|_| failed("Could not stage the reviewed bundle."))?;
    let format = if expected.len() == 40 {
        "--object-format=sha1"
    } else {
        "--object-format=sha256"
    };
    git(folder, None, &["init", "--bare", "--template=", format]).await?;
    git(folder, None, &["check-ref-format", reference]).await?;
    let heads = git(folder, None, &["bundle", "list-heads", "./reviewed.bundle"]).await?;
    if heads != format!("{expected} {reference}\n").as_bytes() {
        return Err(failed("The bundle does not name only the reviewed branch."));
    }
    // Detached maintenance can outlive this disposable repository and race cleanup.
    let fetch = async |source, url: &str, target: &str, depth: Option<&str>| {
        let mut args = vec![
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
        ];
        args.extend(depth);
        args.extend(["--", url, target]);
        git(folder, source, &args).await
    };
    fetch(Some(remote), remote.url()?, base.as_str(), depth).await?;
    fetch(None, "./reviewed.bundle", reference, None).await?;
    git(
        folder,
        None,
        &["cat-file", "-e", &format!("{expected}^{{commit}}")],
    )
    .await?;
    Ok(scratch)
}

async fn git(folder: &Path, remote: Option<Remote<'_>>, args: &[&str]) -> HostResult<Vec<u8>> {
    match run(folder, remote, args).await {
        Some(output) if output.status.success() => Ok(output.stdout),
        _ => Err(failed(format!(
            "Git could not {} the reviewed branch.",
            args[0]
        ))),
    }
}

/// One hardened Git call, or `None` when it did not run to its end.
async fn run(folder: &Path, remote: Option<Remote<'_>>, args: &[&str]) -> Option<Output> {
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
    tokio::time::timeout(
        Duration::from_secs(120),
        command
            .env("GIT_ALLOW_PROTOCOL", allow_protocol)
            .args(["-c", protocol])
            .args(args)
            .output(),
    )
    .await
    .ok()?
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn run(at: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(at)
            .env_clear()
            .env("HOME", at)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=orbit@example.invalid",
            ])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub(super) fn commit(at: &Path, name: &str) -> Commit {
        std::fs::write(at.join(name), name).unwrap();
        run(at, &["add", name]);
        run(at, &["commit", "-q", "-m", name]);
        Commit::parse(&run(at, &["rev-parse", "HEAD"])).unwrap()
    }

    #[tokio::test]
    async fn shallow_base_supports_revisions_and_deepens_for_an_older_merge_parent() {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path();
        run(work, &["init", "-q"]);
        let old = commit(work, "old");
        let base = commit(work, "base");
        commit(work, "advanced");
        run(work, &["clone", "-q", "--bare", ".", "remote.git"]);
        let remote = work.join("remote.git");
        run(work, &["checkout", "-qb", "task-1", base.as_str()]);

        // Export the same range as the agent, even after the default branch advances.
        let publish = async || {
            run(
                work,
                &[
                    "bundle",
                    "create",
                    "reviewed.bundle",
                    "refs/heads/task-1",
                    &format!("^{}", base.as_str()),
                ],
            );
            let checkout = TaskCheckout {
                instance_id: 1,
                branch: "task-1".into(),
                commit: Commit::parse(&run(work, &["rev-parse", "HEAD"])).unwrap(),
            };
            push(
                &std::fs::read(work.join("reviewed.bundle")).unwrap(),
                &base,
                &checkout,
                None,
                Remote::Local(&remote),
                async || Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(
                run(&remote, &["rev-parse", "task-1"]),
                checkout.commit.as_str()
            );
        };

        let first = commit(work, "first");
        publish().await;
        let staged = stage(
            &std::fs::read(work.join("reviewed.bundle")).unwrap(),
            &base,
            first.as_str(),
            "refs/heads/task-1",
            Remote::Local(&remote),
            Some("--depth=1"),
        )
        .await
        .unwrap();
        assert_eq!(
            run(staged.path(), &["rev-list", base.as_str()]),
            base.as_str()
        );
        assert_eq!(run(&remote, &["rev-parse", "task-1~2"]), old.as_str());

        // A pre-existing branch older than the base needs the full chain to fast-forward.
        run(&remote, &["update-ref", "refs/heads/task-1", old.as_str()]);
        publish().await;

        commit(work, "second");
        publish().await;
        assert_eq!(run(&remote, &["rev-parse", "task-1^"]), first.as_str());

        // The merge bundle lists both the base and its parent as prerequisites.
        run(work, &["checkout", "-qb", "side", old.as_str()]);
        let side = commit(work, "side");
        run(work, &["checkout", "-q", "task-1"]);
        run(work, &["merge", "-q", "--no-edit", "side"]);
        publish().await;
        assert_eq!(run(&remote, &["rev-parse", "task-1^2"]), side.as_str());
        run(&remote, &["fsck", "--strict"]);
    }

    /// A self-contained bundle, as exported when the guest lacks the base.
    pub(super) fn bundle(work: &Path, branch: &str, commit: &Commit) -> Vec<u8> {
        run(work, &["branch", "-f", branch, commit.as_str()]);
        let path = work.join("reviewed.bundle");
        run(
            work,
            &[
                "bundle",
                "create",
                path.to_str().unwrap(),
                &format!("refs/heads/{branch}"),
            ],
        );
        std::fs::read(path).unwrap()
    }

    #[tokio::test]
    async fn a_revision_leaves_a_racing_reset_or_deletion_untouched() {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path();
        run(work, &["init", "-q"]);
        let base = commit(work, "base");
        let published = commit(work, "published");
        run(work, &["clone", "-q", "--bare", ".", "remote.git"]);
        let remote = work.join("remote.git");
        let checkout = TaskCheckout {
            instance_id: 1,
            branch: "task-1".into(),
            commit: commit(work, "repair"),
        };
        let bundle = bundle(work, &checkout.branch, &checkout.commit);
        let reference = "refs/heads/task-1";
        for delete in [false, true] {
            run(&remote, &["update-ref", reference, published.as_str()]);
            let result = push(
                &bundle,
                &base,
                &checkout,
                Some(&published),
                Remote::Local(&remote),
                async || {
                    // After staging and the dry run, just before the real push.
                    if delete {
                        run(&remote, &["update-ref", "-d", reference]);
                    } else {
                        run(&remote, &["update-ref", reference, base.as_str()]);
                    }
                    Ok(())
                },
            )
            .await;
            assert_eq!(result.unwrap_err().code, "tasks.branch_push_failed");
            let actual = run(
                &remote,
                &["for-each-ref", "--format=%(objectname)", reference],
            );
            assert_eq!(actual, if delete { "" } else { base.as_str() });
        }
    }

    /// A revision only fast-forwards the published branch: a candidate that does not descend from the published head is
    /// refused and leaves the branch where it was.
    #[tokio::test]
    async fn a_revision_that_is_not_a_fast_forward_is_refused_and_the_branch_stays() {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        let remote = scratch.path().join("remote.git");
        std::fs::create_dir(&work).unwrap();
        run(&work, &["init", "-q"]);
        commit(&work, "old");
        let base = commit(&work, "base");
        let published = commit(&work, "published");
        run(
            scratch.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        run(
            &work,
            &[
                "push",
                "-q",
                remote.to_str().unwrap(),
                "main",
                &format!("{}:refs/heads/task-1", published.as_str()),
            ],
        );
        let push = async |commit: &Commit| {
            let checkout = TaskCheckout {
                instance_id: 1,
                branch: "task-1".into(),
                commit: commit.clone(),
            };
            super::push(
                &bundle(&work, "task-1", commit),
                &base,
                &checkout,
                Some(&published),
                Remote::Local(&remote),
                async || Ok(()),
            )
            .await
        };
        let head = || run(&remote, &["rev-parse", "refs/heads/task-1"]);

        // A rewritten candidate on the base, not on the published head.
        run(&work, &["checkout", "-q", "-b", "rewritten", base.as_str()]);
        let rewritten = commit(&work, "rewritten");
        let refused = push(&rewritten).await.unwrap_err();
        assert_eq!(refused.code, "tasks.branch_push_failed");
        assert_eq!(head(), published.as_str());

        // The fix-up on top of the published head fast-forwards it.
        run(
            &work,
            &["checkout", "-q", "-b", "fixup", published.as_str()],
        );
        let fixup = commit(&work, "fixup");
        push(&fixup).await.unwrap();
        assert_eq!(head(), fixup.as_str());
    }
}
