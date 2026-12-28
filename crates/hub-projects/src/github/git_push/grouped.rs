//! The branch of a grouped pull request, which every run of a `workflow` Project schedule updates in turn. Each run starts
//! again from the default branch, so its commit does not build on the one before. An update therefore replaces the
//! branch, and only from a commit that the Hub itself left there.

use super::*;

/// The default branch no longer has the commit the work started from.
pub const STALE_BASE: &str = "workflow.stale_base";
/// Someone else has, or changed, the branch or its pull request.
pub const BRANCH_CONFLICT: &str = "workflow.publish_branch_conflict";

/// What is left to do for the branch.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Create it, or replace the named commit.
    Push(Option<Commit>),
    /// An earlier try pushed the commit already.
    Adopt,
}

/// The refusal of a branch or a pull request that is not the Hub's to change.
pub fn conflict() -> Refusal {
    Refusal::conflict(
        BRANCH_CONFLICT,
        "The publish branch is not at the commit Orbit last published with its pull request open. Nothing was overwritten.",
    )
}

/// Decides from the commit `remote` that the branch has now. `published` is the commit the last successful publication
/// left on it, and `open` says that the Hub's own pull request is open on it. Only both together let a push replace a
/// commit: a branch that outlived its pull request, or has the commit of another run that is not done, is not replaced.
///
/// # Errors
///
/// Refuses every other branch with [`BRANCH_CONFLICT`].
pub fn step(
    remote: Option<Commit>,
    commit: &Commit,
    published: Option<&Commit>,
    open: bool,
) -> HostResult<Step> {
    match remote {
        None => Ok(Step::Push(None)),
        Some(head) if head == *commit => Ok(Step::Adopt),
        Some(head) if open && published == Some(&head) => Ok(Step::Push(Some(head))),
        Some(_) => Err(conflict()),
    }
}

/// The commit that `branch` has on the remote, or `None` when there is no such branch.
///
/// # Errors
///
/// Refuses when the remote cannot be read.
pub async fn head(branch: &str, remote: Remote<'_>) -> HostResult<Option<Commit>> {
    let scratch = tempfile::tempdir().map_err(|_| failed("Could not read the publish branch."))?;
    let reference = format!("refs/heads/{branch}");
    let args = ["ls-remote", "--refs", "--", remote.url()?, &reference];
    let refs = git(scratch.path(), Some(remote), &args).await?;
    // The name is a pattern that also matches the end of a longer name.
    for line in String::from_utf8_lossy(&refs).lines() {
        if let Some((commit, name)) = line.split_once('\t')
            && name == reference
        {
            return Commit::parse(commit)
                .map(Some)
                .ok_or_else(|| failed("Could not read the publish branch."));
        }
    }
    Ok(None)
}

/// Proves that `default_branch` on the remote still has `base` in its history.
///
/// # Errors
///
/// Refuses with [`STALE_BASE`] when it does not, and otherwise when the remote cannot be read.
pub async fn check_base(base: &Commit, default_branch: &str, remote: Remote<'_>) -> HostResult<()> {
    const DEFAULT: &str = "refs/orbit/default";
    let scratch = tempfile::tempdir().map_err(|_| failed("Could not stage the default branch."))?;
    let folder = scratch.path();
    let format = if base.as_str().len() == 40 {
        "--object-format=sha1"
    } else {
        "--object-format=sha256"
    };
    git(folder, None, &["init", "--bare", "--template=", format]).await?;
    let source = format!("refs/heads/{default_branch}");
    git(folder, None, &["check-ref-format", &source]).await?;
    // The whole history, and nothing else: a commit that is not here is not in it.
    let refspec = format!("{source}:{DEFAULT}");
    let args = [
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-maintenance",
        "--",
        remote.url()?,
        &refspec,
    ];
    git(folder, Some(remote), &args).await?;
    let ask = async |args: &[&str]| {
        let output = run(folder, None, args).await;
        output
            .and_then(|output| output.status.code())
            .ok_or_else(|| failed("Could not read the default branch."))
    };
    let commit = format!("{}^{{commit}}", base.as_str());
    if ask(&["cat-file", "-e", &commit]).await? == 0 {
        match ask(&["merge-base", "--is-ancestor", base.as_str(), DEFAULT]).await? {
            0 => return Ok(()),
            1 => {}
            _ => return Err(failed("Could not read the default branch.")),
        }
    }
    Err(Refusal::conflict(
        STALE_BASE,
        "The default branch no longer has the commit that the run's Instance started from.",
    ))
}

/// Pushes the commit of `checkout` to `branch`, which has the commit `replaced` or does not exist. The commit must build
/// on `base`. A branch that changed in between stays as it is.
///
/// # Errors
///
/// Refuses when the bundle, the checkout or the remote does not allow the push.
pub async fn push(
    bundle: &[u8],
    base: &Commit,
    checkout: &TaskCheckout,
    branch: &str,
    replaced: Option<&Commit>,
    remote: Remote<'_>,
    verify_checkout: impl AsyncFnOnce() -> HostResult<()>,
) -> HostResult<()> {
    let reference = format!("refs/heads/{branch}");
    let destination = Destination {
        lease: Some(lease(&reference, replaced)),
        reference,
        descends_from: Some(base),
    };
    deliver(bundle, base, checkout, destination, remote, verify_checkout).await
}

#[cfg(test)]
mod tests {
    use super::super::tests::{bundle, commit, run};
    use super::*;

    const BRANCH: &str = "orbit/upgrade";
    const REFERENCE: &str = "refs/heads/orbit/upgrade";

    fn parse(text: &str) -> Commit {
        Commit::parse(&text.repeat(40)).unwrap()
    }

    #[test]
    fn only_a_commit_the_hub_left_is_replaced() {
        let (ours, last, foreign) = (parse("a"), parse("b"), parse("c"));
        assert_eq!(
            step(Some(last.clone()), &ours, Some(&last), true).unwrap(),
            Step::Push(Some(last.clone()))
        );
        for (published, open) in [
            (Some(&last), true),
            (Some(&last), false),
            (None, true),
            (None, false),
        ] {
            let step = |remote| step(remote, &ours, published, open);
            assert_eq!(step(None).unwrap(), Step::Push(None));
            assert_eq!(step(Some(ours.clone())).unwrap(), Step::Adopt);
            let refused = step(Some(foreign.clone())).unwrap_err();
            assert_eq!(refused.code, BRANCH_CONFLICT);
        }
        // The branch outlived its pull request, or the Hub published nothing here before.
        for (published, open) in [(Some(&last), false), (None, true)] {
            let refused = step(Some(last.clone()), &ours, published, open).unwrap_err();
            assert_eq!(refused.code, BRANCH_CONFLICT);
        }
    }

    /// The second run starts from an advanced default branch, so its commit replaces the first one's. A commit pushed in
    /// between stays, also when it comes after the branch was read.
    #[tokio::test]
    async fn a_run_replaces_only_the_commit_it_names() {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path();
        run(work, &["init", "-q"]);
        commit(work, "old");
        let base = commit(work, "base");
        run(work, &["clone", "-q", "--bare", ".", "remote.git"]);
        let path = work.join("remote.git");
        let remote = Remote::Local(&path);
        // A branch whose name only ends the same way.
        let longer = format!("refs/heads/x/{REFERENCE}");
        run(&path, &["update-ref", &longer, base.as_str()]);
        assert_eq!(head(BRANCH, remote).await.unwrap(), None);

        let publish = async |base: &Commit, commit: &Commit, replaced, race: Option<&Commit>| {
            let checkout = TaskCheckout {
                instance_id: 1,
                branch: "sched-1".into(),
                commit: commit.clone(),
            };
            let bundle = bundle(work, "sched-1", commit);
            super::push(
                &bundle,
                base,
                &checkout,
                BRANCH,
                replaced,
                remote,
                async || {
                    if let Some(race) = race {
                        run(&path, &["update-ref", REFERENCE, race.as_str()]);
                    }
                    Ok(())
                },
            )
            .await
        };
        run(work, &["checkout", "-qb", "one"]);
        let first = commit(work, "first");
        publish(&base, &first, None, None).await.unwrap();
        assert_eq!(head(BRANCH, remote).await.unwrap(), Some(first.clone()));

        run(work, &["checkout", "-q", "main"]);
        let advanced = commit(work, "advanced");
        run(work, &["push", "-q", path.to_str().unwrap(), "main"]);
        run(work, &["checkout", "-qb", "two"]);
        let second = commit(work, "second");
        // It exists, so it is not created.
        let refused = publish(&advanced, &second, None, None).await.unwrap_err();
        assert_eq!(refused.code, "tasks.branch_push_failed");
        publish(&advanced, &second, Some(&first), None)
            .await
            .unwrap();
        assert_eq!(head(BRANCH, remote).await.unwrap(), Some(second.clone()));
        run(&path, &["fsck", "--strict"]);

        // A person's commit lands after the branch was read.
        run(work, &["checkout", "-q", "two"]);
        let human = commit(work, "human");
        run(work, &["push", "-q", path.to_str().unwrap(), "two:human"]);
        run(work, &["checkout", "-q", "-B", "three", advanced.as_str()]);
        let third = commit(work, "third");
        let refused = publish(&advanced, &third, Some(&second), Some(&human)).await;
        assert_eq!(refused.unwrap_err().code, "tasks.branch_push_failed");
        assert_eq!(head(BRANCH, remote).await.unwrap(), Some(human));

        // A commit that does not build on the base is never published.
        let refused = publish(&advanced, &first, Some(&second), None).await;
        assert_eq!(refused.unwrap_err().code, "tasks.branch_push_failed");
    }

    #[tokio::test]
    async fn a_base_that_left_the_default_branch_is_stale() {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path();
        run(work, &["init", "-q"]);
        let old = commit(work, "old");
        let base = commit(work, "base");
        commit(work, "advanced");
        run(work, &["clone", "-q", "--bare", ".", "remote.git"]);
        let path = work.join("remote.git");
        let remote = Remote::Local(&path);
        check_base(&base, "main", remote).await.unwrap();

        // History was rewritten: the commit may still exist, but the branch does not have it.
        run(&path, &["update-ref", "refs/heads/main", old.as_str()]);
        for base in [&base, &parse("d")] {
            let refused = check_base(base, "main", remote).await.unwrap_err();
            assert_eq!(refused.code, STALE_BASE);
        }
        // A remote that cannot be read says nothing about the base.
        let refused = check_base(&old, "gone", remote).await.unwrap_err();
        assert_eq!(refused.code, "tasks.branch_push_failed");
    }
}
