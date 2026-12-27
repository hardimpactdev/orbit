//! The files of one pinned commit of an HTTPS remote, as one tar file on the Node.

use std::path::Path;

use crate::fetch::{askpass, https, proxy_env, transport, transport_failure, Checked};
use crate::{commit, path, resolve, Failure, NodeSystem, REMOTE_SECONDS};

const CODE: &str = "git.archive_failed";
/// The ref that holds the fetched commit in the private repository.
const PINNED: &str = "refs/orbit/pinned";

/// Fetches the one commit `revision` of `url`, without its history, and writes its files to `<folder>/source.tar`. The
/// archive has the repository's root as its own and holds no Git data. `folder` is an empty private folder of the
/// caller, who removes it; nothing is kept elsewhere. `credential` is a `store` line for the URL's host, which only Git's
/// askpass reads.
///
/// # Errors
///
/// `git.input_invalid` for an operand outside its shape, `git.fetch_failed` when the remote does not give the commit,
/// `git.archive_failed` when it is no commit or cannot be written. No detail holds the credential.
pub fn archive_commit(
    system: &NodeSystem,
    url: &str,
    credential: Option<&[u8]>,
    revision: &str,
    folder: &str,
) -> Result<std::path::PathBuf, Failure> {
    let url = https(url)?;
    let revision = commit(revision)?;
    let folder = path(folder, "folder")?;
    let credential = credential.map(|line| askpass(line, url)).transpose()?;
    let source = Checked::Url(url, credential);
    let (allow_protocol, settings, env) = transport(&source);
    let env = proxy_env(system, &source, env);
    archive(system, &folder, revision, |repository, args| {
        let mut args = args.to_vec();
        let refspec = format!("+{revision}:{PINNED}");
        args.extend([url, &refspec]);
        let ran = system.run(
            REMOTE_SECONDS,
            repository,
            allow_protocol,
            &settings,
            &env,
            &args,
        )?;
        if ran.code == Some(0) {
            Ok(())
        } else {
            Err(transport_failure(&source, "fetch", &ran))
        }
    })
}

/// [`archive_commit`] over any transport: `fetch` runs the fetch arguments it is given, with a remote and the refspec
/// into [`PINNED`] after them.
fn archive(
    system: &NodeSystem,
    folder: &Path,
    revision: &str,
    fetch: impl FnOnce(&Path, &[&str]) -> Result<(), Failure>,
) -> Result<std::path::PathBuf, Failure> {
    let repository = folder.join("source.git");
    let target = folder.join("source.tar");
    let format = if revision.len() == 64 {
        "--object-format=sha256"
    } else {
        "--object-format=sha1"
    };
    let name = repository.display().to_string();
    system.text(
        CODE,
        folder,
        &[
            "init",
            "--quiet",
            "--bare",
            "--template=",
            format,
            "--",
            &name,
        ],
    )?;
    fetch(
        &repository,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
        ],
    )?;
    if resolve(system, CODE, &repository, PINNED)?.as_deref() != Some(revision) {
        return Err(Failure::new(CODE, "the fetch brought another object"));
    }
    // A pinned id that names a tag, tree or blob is refused rather than peeled.
    let kind = system.text(CODE, &repository, &["cat-file", "-t", revision])?;
    if kind.trim() != "commit" {
        return Err(Failure::new(CODE, "the pinned object is no commit"));
    }
    let output = format!("--output={}", target.display());
    system.text(
        CODE,
        &repository,
        &["archive", "--format=tar", &output, revision, "--"],
    )?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(at: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .current_dir(at)
            .args(["-c", "user.name=Orbit", "-c", "user.email=git@orbit.test"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("UTF-8")
            .trim()
            .to_owned()
    }

    #[test]
    fn a_pinned_commit_that_is_no_branch_head_becomes_a_tar_without_git_data() {
        let work = tempfile::tempdir().expect("folder");
        let origin = work.path().join("origin");
        std::fs::create_dir_all(origin.join("bin")).expect("folder");
        git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("bin/swamp"), "first").expect("file");
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "first"]);
        let pinned = git(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("bin/swamp"), "second").expect("file");
        git(&origin, &["commit", "-qam", "second"]);
        let tree = git(&origin, &["rev-parse", "HEAD^{tree}"]);

        let system = NodeSystem::new();
        let take = |revision: &str, name: &str| {
            let folder = work.path().join(name);
            std::fs::create_dir(&folder).expect("folder");
            archive(&system, &folder, revision, |repository, args| {
                let mut args = args.to_vec();
                let refspec = format!("+{revision}:{PINNED}");
                let from = origin.to_str().expect("UTF-8");
                args.extend([from, &refspec]);
                let settings = ["protocol.file.allow=always".to_owned()];
                let ran = system.run(60, repository, Some("file"), &settings, &[], &args)?;
                assert_eq!(ran.code, Some(0), "{}", ran.stderr);
                Ok(())
            })
        };
        let tar = take(&pinned, "pinned").expect("archive");
        let list = Command::new("tar")
            .arg("-tf")
            .arg(&tar)
            .output()
            .expect("tar runs");
        assert_eq!(String::from_utf8_lossy(&list.stdout), "bin/\nbin/swamp\n");
        let held = Command::new("tar")
            .arg("-xOf")
            .arg(&tar)
            .arg("bin/swamp")
            .output()
            .expect("tar runs");
        assert_eq!(held.stdout, b"first");
        assert_eq!(
            take(&tree, "tree").expect_err("a tree").code,
            "git.archive_failed"
        );
    }

    #[test]
    fn operands_are_checked_before_anything_runs() {
        let system = NodeSystem::new();
        let id = "a".repeat(40);
        for (url, line, revision) in [
            ("http://example.com/r.git", None, id.as_str()),
            ("https://example.com/r.git", None, "main"),
            (
                "https://example.com/r.git",
                Some("https://x:synthetic@other.com"),
                id.as_str(),
            ),
        ] {
            let failure = archive_commit(
                &system,
                url,
                line.map(str::as_bytes),
                revision,
                "/nonexistent",
            )
            .expect_err(url);
            assert_eq!(failure.code, "git.input_invalid", "{failure}");
            assert!(!failure.detail.contains("synthetic"));
        }
    }
}
