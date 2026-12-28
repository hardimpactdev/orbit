//! Proves that a task branch's bundle can be restored after its Instance is gone.
//!
//! The export leaves out what the commit the Instance was cloned from holds, so a bundle alone is not the whole branch.
//! It restores wherever the repository's default branch is, once these hold, checked the way a person would restore it:
//!
//! - that commit is on the default branch itself, where nothing collects it as garbage. A commit that GitHub still
//!   serves by ID, but no branch holds, is not enough;
//! - a repository with only the default branch takes the bundle: every commit it builds on is there, and Git finds every
//!   object of the branch;
//! - the restored branch is the exported commit.

use super::*;

/// Where the default branch is kept while the bundle is restored onto it.
const BASE: &str = "refs/orbit/base";

fn unproven(message: &str) -> Refusal {
    Refusal::conflict("tasks.recovery_unproven", message)
}

/// Restores `bundle` onto a fresh fetch of `base_branch` from `remote`, in a private repository that is then dropped.
///
/// # Errors
///
/// Refuses when the default branch cannot be fetched, or when the bundle does not restore exactly `checkout` onto it.
pub async fn prove(
    bundle: &[u8],
    base: &Commit,
    base_branch: &str,
    checkout: &TaskCheckout,
    remote: Remote<'_>,
) -> HostResult<()> {
    let expected = checkout.commit.as_str();
    let reference = format!("refs/heads/{}", checkout.branch);
    let default = format!("refs/heads/{base_branch}");
    let staging = || unproven("Could not stage the bundle.");
    let scratch = tempfile::tempdir().map_err(|_| staging())?;
    let folder = scratch.path();
    tokio::fs::write(folder.join("recovery.bundle"), bundle)
        .await
        .map_err(|_| staging())?;
    let format = if expected.len() == 40 {
        "--object-format=sha1"
    } else {
        "--object-format=sha256"
    };
    git(folder, None, &["init", "--bare", "--template=", format])
        .await
        .map_err(|_| staging())?;
    for name in [&reference, &default] {
        git(folder, None, &["check-ref-format", name])
            .await
            .map_err(|_| staging())?;
    }
    let heads = git(folder, None, &["bundle", "list-heads", "./recovery.bundle"])
        .await
        .map_err(|_| unproven("The export is not a readable Git bundle."))?;
    if heads != format!("{expected} {reference}\n").as_bytes() {
        return Err(unproven("The bundle does not name only the task branch."));
    }
    let fetch = async |source, url: &str, refspec: String| {
        git(
            folder,
            source,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--",
                url,
                &refspec,
            ],
        )
        .await
    };
    // The whole branch: a shallow one could neither show that it holds the base nor give an older merge parent.
    fetch(Some(remote), remote.url()?, format!("{default}:{BASE}"))
        .await
        .map_err(|_| unproven("Could not fetch the repository's default branch."))?;
    git(
        folder,
        None,
        &["merge-base", "--is-ancestor", base.as_str(), BASE],
    )
    .await
    .map_err(|_| {
        unproven("The commit the task started from is not on the repository's default branch.")
    })?;
    fetch(
        None,
        "./recovery.bundle",
        format!("{reference}:{reference}"),
    )
    .await
    .map_err(|_| {
        unproven("The task branch does not restore onto the repository's default branch.")
    })?;
    let restored = git(
        folder,
        None,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .await
    .map_err(|_| unproven("The restored task branch has no commit."))?;
    if restored != format!("{expected}\n").as_bytes() {
        return Err(unproven(
            "The restored task branch is not the exported commit.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{commit, run};
    use super::*;

    /// A repository with `main` at a base commit, its bare remote, and the task branch checked out on the base.
    fn repository(scratch: &Path) -> (std::path::PathBuf, std::path::PathBuf, Commit) {
        let work = scratch.join("work");
        std::fs::create_dir(&work).unwrap();
        run(&work, &["init", "-q"]);
        commit(&work, "old");
        let base = commit(&work, "base");
        let remote = scratch.join("remote.git");
        run(
            scratch,
            &["clone", "-q", "--bare", "work", remote.to_str().unwrap()],
        );
        run(&work, &["checkout", "-q", "-b", "task-1"]);
        (work, remote, base)
    }

    /// The task branch as the node exports it: without what `base` holds.
    fn export(work: &Path, base: &Commit) -> Vec<u8> {
        run(
            work,
            &[
                "bundle",
                "create",
                "-q",
                "../export.bundle",
                "refs/heads/task-1",
                &format!("^{}", base.as_str()),
            ],
        );
        std::fs::read(work.join("../export.bundle")).unwrap()
    }

    fn checkout(commit: &Commit) -> TaskCheckout {
        TaskCheckout {
            instance_id: 1,
            branch: "task-1".into(),
            commit: commit.clone(),
        }
    }

    async fn proved(
        bundle: &[u8],
        base: &Commit,
        head: &Commit,
        remote: &Path,
    ) -> Result<(), String> {
        prove(bundle, base, "main", &checkout(head), Remote::Local(remote))
            .await
            .map_err(|refusal| {
                assert_eq!(refusal.code, "tasks.recovery_unproven");
                refusal.message
            })
    }

    #[tokio::test]
    async fn a_proven_bundle_restores_the_branch_in_a_fresh_clone_and_pushes_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let (work, remote, base) = repository(scratch.path());
        commit(&work, "first");
        let head = commit(&work, "second");
        let bundle = export(&work, &base);
        // The default branch moved on since the Instance was cloned.
        run(&work, &["checkout", "-q", "main"]);
        commit(&work, "later");
        run(&work, &["push", "-q", remote.to_str().unwrap(), "main"]);

        proved(&bundle, &base, &head, &remote).await.unwrap();
        assert_eq!(
            run(&remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );

        // With the Instance's checkout gone, the documented commands give the work back.
        std::fs::remove_dir_all(&work).unwrap();
        std::fs::write(scratch.path().join("task.bundle"), &bundle).unwrap();
        run(
            scratch.path(),
            &["clone", "-q", remote.to_str().unwrap(), "restored"],
        );
        let restored = scratch.path().join("restored");
        run(
            &restored,
            &["fetch", "-q", "../task.bundle", "task-1:recovered/task-1"],
        );
        run(&restored, &["switch", "-q", "recovered/task-1"]);
        assert_eq!(run(&restored, &["rev-parse", "HEAD"]), head.as_str());
        assert_eq!(
            std::fs::read_to_string(restored.join("first")).unwrap(),
            "first"
        );
        run(&restored, &["fsck", "--strict"]);
    }

    /// A conflict round merges a newer default branch: the bundle carries it, or builds on it.
    #[tokio::test]
    async fn a_branch_that_merged_an_older_side_of_the_default_branch_is_proven() {
        let scratch = tempfile::tempdir().unwrap();
        let (work, remote, base) = repository(scratch.path());
        commit(&work, "task");
        run(&work, &["checkout", "-q", "-b", "side", "main~1"]);
        commit(&work, "side");
        run(&work, &["checkout", "-q", "task-1"]);
        run(&work, &["merge", "-q", "--no-edit", "side"]);
        let head = Commit::parse(&run(&work, &["rev-parse", "HEAD"])).unwrap();
        proved(&export(&work, &base), &base, &head, &remote)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_bundle_that_could_not_be_restored_later_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let (work, remote, base) = repository(scratch.path());
        let orphan = commit(&work, "only in the guest");
        let head = commit(&work, "work");
        let bundle = export(&work, &base);

        // Another commit or branch than the one that was asked for.
        let wrong = proved(&bundle, &base, &orphan, &remote).await.unwrap_err();
        assert!(wrong.contains("does not name only"), "{wrong}");

        // It builds on a commit that no clone of the default branch holds.
        let thin = export(&work, &orphan);
        let unheld = proved(&thin, &orphan, &head, &remote).await.unwrap_err();
        assert!(unheld.contains("is not on the repository's"), "{unheld}");
        let missing = proved(&thin, &base, &head, &remote).await.unwrap_err();
        assert!(missing.contains("does not restore"), "{missing}");

        // GitHub still serves the base by its ID, but the default branch was rewritten without it.
        run(&remote, &["branch", "keep", "main"]);
        run(&remote, &["update-ref", "refs/heads/main", "main~1"]);
        let rewritten = proved(&bundle, &base, &head, &remote).await.unwrap_err();
        assert!(
            rewritten.contains("is not on the repository's"),
            "{rewritten}"
        );

        // Cut short on the way.
        let cut = proved(&bundle[..bundle.len() - 30], &base, &head, &remote).await;
        assert!(cut.is_err());
        let garbage = proved(b"not a bundle", &base, &head, &remote)
            .await
            .unwrap_err();
        assert!(garbage.contains("not a readable Git bundle"), "{garbage}");

        // The repository cannot be read.
        let gone = proved(&bundle, &base, &head, &scratch.path().join("gone.git"))
            .await
            .unwrap_err();
        assert!(gone.contains("Could not fetch"), "{gone}");
    }
}
