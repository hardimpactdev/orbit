//! Proves that a pull request head moved only because its target branch did: a clean merge of the target, a clean rebase
//! onto it, or both in turn. The proof reads nothing but Git objects the Hub fetched from the remote into a private bare
//! repository, through the same hardened Git as a push. It takes no worker's word and trusts no exit status alone.
//!
//! When expanding what this proves, bump [`orbit_extension::task_merge::BASE_UPDATE_PROOF_VERSION`]
//! so previous refusals can be retried.
//!
//! Two independent facts must both hold:
//!
//! - **The patch is the same.** Each side's patch against its own merge base with the target is compared byte for byte.
//!   We omit unchanged context, line positions, section headings and blob names since the base can change them. A rebase also
//!   compares every commit's own patch, author and message, in order.
//! - **The integration is the clean one.** Every added merge, and every rebased commit, is replayed here without a
//!   conflict and must give exactly the tree the candidate has. This also catches what a patch text cannot show.
//!
//! Anything else is [`BaseUpdateVerdict::Unproven`], and an object that cannot be read is an error. Both mean a review.

use orbit_extension::task_merge::{BaseUpdate, BaseUpdateKind, BaseUpdateProof, BaseUpdateVerdict};

use super::*;

/// Merges of the target on top of each other, and commits of a rebased series, beyond which nothing is proven.
const MAX_COMMITS: usize = 250;
/// Where the fetched target tip is kept, so it is pinned for the whole proof.
const TARGET: &str = "refs/orbit/target";

/// Why nothing was proven, or a repository that could not answer.
enum Stop {
    Unproven(&'static str),
    Failed(Refusal),
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::Failed(refusal)
    }
}

type Step<T> = Result<T, Stop>;

fn unreadable() -> Refusal {
    Refusal::conflict(
        "tasks.base_update_unavailable",
        "Could not read the Git objects of the pull request update.",
    )
}

/// Fetches the update's commits from `remote` and proves it, or says why it proves nothing.
///
/// # Errors
///
/// Refuses when a commit, the target branch or one of their objects cannot be fetched or read.
pub async fn prove(update: &BaseUpdate, remote: Remote<'_>) -> HostResult<BaseUpdateVerdict> {
    let scratch = tempfile::tempdir().map_err(|_| unreadable())?;
    let repo = Repo(scratch.path());
    match repo.fetch(update, remote).await {
        Ok(()) => {}
        Err(_) => return Err(unreadable()),
    }
    match repo.prove(update).await {
        Ok(proof) => Ok(BaseUpdateVerdict::Proven(proof)),
        Err(Stop::Unproven(reason)) => Ok(BaseUpdateVerdict::Unproven(reason)),
        Err(Stop::Failed(refusal)) => Err(refusal),
    }
}

struct Repo<'a>(&'a Path);

struct Entry {
    commit: String,
    parents: Vec<String>,
}

impl Repo<'_> {
    async fn fetch(&self, update: &BaseUpdate, remote: Remote<'_>) -> HostResult<()> {
        let approved = update.approved.as_str();
        let format = if approved.len() == 40 {
            "--object-format=sha1"
        } else {
            "--object-format=sha256"
        };
        git(self.0, None, &["init", "--bare", "--template=", format]).await?;
        let target = format!("refs/heads/{}", update.target_branch);
        git(self.0, None, &["check-ref-format", &target]).await?;
        // The whole history: a shallow one could hide a second merge base. Git checks that it is complete.
        let mut args = vec![
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--",
        ];
        let refspec = format!("{target}:{TARGET}");
        args.extend([
            remote.url()?,
            &refspec,
            update.approved_base.as_str(),
            update.published_base.as_str(),
            approved,
            update.candidate.as_str(),
        ]);
        git(self.0, Some(remote), &args).await.map(drop)
    }

    /// Git's exit code and output. A call that was killed, timed out or never started has no answer.
    async fn ask(&self, args: &[&str]) -> Step<(i32, Vec<u8>)> {
        let output = run(self.0, None, args).await.ok_or_else(unreadable)?;
        let code = output.status.code().ok_or_else(unreadable)?;
        Ok((code, output.stdout))
    }

    async fn read(&self, args: &[&str]) -> Step<Vec<u8>> {
        match self.ask(args).await? {
            (0, output) => Ok(output),
            _ => Err(unreadable().into()),
        }
    }

    async fn line(&self, args: &[&str]) -> Step<String> {
        let output = String::from_utf8(self.read(args).await?).map_err(|_| unreadable())?;
        Ok(output.trim_end_matches('\n').to_owned())
    }

    /// The full name of the object `name` peels to. A commit named by its own ID must answer itself.
    async fn object(&self, name: &str, kind: &str) -> Step<String> {
        self.line(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{{kind}}}"),
        ])
        .await
    }

    async fn commit(&self, commit: &Commit) -> Step<String> {
        let read = self.object(commit.as_str(), "commit").await?;
        if read.eq_ignore_ascii_case(commit.as_str()) {
            Ok(read)
        } else {
            Err(unreadable().into())
        }
    }

    async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Step<bool> {
        match self
            .ask(&["merge-base", "--is-ancestor", ancestor, descendant])
            .await?
            .0
        {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(unreadable().into()),
        }
    }

    /// The one merge base of two commits. With several, which patch a pull request has is a matter of choice.
    async fn merge_base(&self, one: &str, other: &str) -> Step<String> {
        let (code, output) = self.ask(&["merge-base", "--all", one, other]).await?;
        let output = String::from_utf8(output).map_err(|_| unreadable())?;
        let mut bases = output.lines();
        match (code, bases.next(), bases.next()) {
            (0, Some(base), None) => Ok(base.to_owned()),
            (0 | 1, ..) => Err(Stop::Unproven("the merge base is ambiguous")),
            _ => Err(unreadable().into()),
        }
    }

    /// The tree of a three-way merge without a conflict. Git picks the merge base of two commits itself; a replayed
    /// commit names its own parent.
    async fn merge(&self, base: Option<&str>, ours: &str, theirs: &str) -> Step<String> {
        let base = base.map(|base| format!("--merge-base={base}"));
        let mut args = vec!["merge-tree", "--write-tree", "--no-messages"];
        args.extend(base.as_deref());
        args.extend([ours, theirs]);
        let (code, output) = self.ask(&args).await?;
        match code {
            0 => {
                let output = String::from_utf8(output).map_err(|_| unreadable())?;
                Ok(output.trim_end_matches('\n').to_owned())
            }
            1 => Err(Stop::Unproven("the update conflicts when replayed")),
            _ => Err(unreadable().into()),
        }
    }

    async fn entry(&self, commit: &str) -> Step<Entry> {
        let line = self
            .line(&["rev-list", "--parents", "--no-walk", commit])
            .await?;
        entry(&line)
    }

    /// The commits of `base..head`, oldest first, when they are one line of single-parent commits from `base` to `head`.
    async fn series(&self, base: &str, head: &str) -> Step<Vec<Entry>> {
        let range = format!("{base}..{head}");
        let output = self
            .line(&["rev-list", "--reverse", "--topo-order", "--parents", &range])
            .await?;
        let series = output.lines().map(entry).collect::<Step<Vec<_>>>()?;
        if series.is_empty() || series.len() > MAX_COMMITS {
            return Err(Stop::Unproven("the commit series is empty or too long"));
        }
        let mut parent = base;
        for entry in &series {
            if entry.parents != [parent] {
                return Err(Stop::Unproven("the commit series is not linear"));
            }
            parent = &entry.commit;
        }
        Ok(series)
    }

    /// The exact patch from `from` to `to`, without what a moved base alone changes.
    async fn patch(&self, from: &str, to: &str) -> Step<Vec<u8>> {
        let raw = self
            .read(&[
                "diff-tree",
                "-r",
                "--patch",
                "--binary",
                "--full-index",
                "--unified=0",
                "--diff-algorithm=myers",
                "--no-renames",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                from,
                to,
            ])
            .await?;
        Ok(normalized(&raw))
    }

    /// The author and the message, which a clean rebase keeps.
    async fn authorship(&self, commit: &str) -> Step<Vec<u8>> {
        self.read(&["show", "--no-patch", "--format=%an%n%ae%n%B", commit])
            .await
    }

    async fn prove(&self, update: &BaseUpdate) -> Step<BaseUpdateProof> {
        let target = self.object(TARGET, "commit").await?;
        let assessed_base = self.commit(&update.approved_base).await?;
        let published_base = self.commit(&update.published_base).await?;
        let approved = self.commit(&update.approved).await?;
        let candidate = self.commit(&update.candidate).await?;

        if let Some(onto) = &update.onto
            && !self.is_ancestor(onto.as_str(), &candidate).await?
        {
            return Err(Stop::Unproven(
                "the update does not build on the published head",
            ));
        }

        let approved_base = self.merge_base(&approved, &target).await?;
        let candidate_base = self.merge_base(&candidate, &target).await?;
        // Once the target took in part of the approved commits, the merge base lies inside them and hides that part, also
        // from the replay. Only the base the review itself compared with shows the whole approved patch.
        if approved_base != assessed_base {
            return Err(Stop::Unproven(
                "the approved head no longer has the base its review assessed",
            ));
        }
        if candidate_base == candidate {
            return Err(Stop::Unproven("the target already contains the head"));
        }
        // Against the published head, not only the approved one: a rewind to an earlier update is a step back.
        if published_base == candidate_base
            || !self.is_ancestor(&published_base, &candidate_base).await?
        {
            return Err(Stop::Unproven("the base did not advance"));
        }
        if self.patch(&approved_base, &approved).await?
            != self.patch(&candidate_base, &candidate).await?
        {
            return Err(Stop::Unproven("the pull request's patch changed"));
        }

        let top = self.without_merges(&approved, &candidate, &target).await?;
        let kind = if top == approved {
            BaseUpdateKind::Merge
        } else {
            self.rebased(&approved_base, &approved, &top, &target)
                .await?;
            BaseUpdateKind::Rebase
        };
        let parse = |commit: &str| Commit::parse(commit).ok_or_else(unreadable);
        Ok(BaseUpdateProof {
            kind,
            approved_base: parse(&approved_base)?,
            candidate_base: parse(&candidate_base)?,
            target: parse(&target)?,
        })
    }

    /// Takes the merges of the target off the top of `candidate`, each replayed, down to the approved head or the first
    /// commit that is no merge.
    async fn without_merges(&self, approved: &str, candidate: &str, target: &str) -> Step<String> {
        let mut at = candidate.to_owned();
        for _ in 0..MAX_COMMITS {
            if at == approved {
                return Ok(at);
            }
            let entry = self.entry(&at).await?;
            let [ours, theirs] = entry.parents.as_slice() else {
                return if entry.parents.len() == 1 {
                    Ok(at)
                } else {
                    Err(Stop::Unproven("the update has an unsupported merge"))
                };
            };
            if !self.is_ancestor(theirs, target).await? || self.is_ancestor(ours, target).await? {
                return Err(Stop::Unproven("the update merges more than its target"));
            }
            self.merge_base(ours, theirs).await?;
            if self.merge(None, ours, theirs).await? != self.object(&at, "tree").await? {
                return Err(Stop::Unproven("the merge holds more than a clean merge"));
            }
            at.clone_from(ours);
        }
        Err(Stop::Unproven("the update has too many merges"))
    }

    /// Compares the approved series with the rebased one, commit by commit, and replays each on its new base.
    async fn rebased(&self, base: &str, approved: &str, head: &str, target: &str) -> Step<()> {
        let onto = self.merge_base(head, target).await?;
        if onto == base || !self.is_ancestor(base, &onto).await? {
            return Err(Stop::Unproven("the base did not advance"));
        }
        let before = self.series(base, approved).await?;
        let after = self.series(&onto, head).await?;
        if before.len() != after.len() {
            return Err(Stop::Unproven("the rebase dropped or added a commit"));
        }
        for (old, new) in before.iter().zip(&after) {
            // Both series are linear, so each entry has exactly one parent.
            let (from, to) = (&old.parents[0], &new.parents[0]);
            if self.authorship(&old.commit).await? != self.authorship(&new.commit).await?
                || self.patch(from, &old.commit).await? != self.patch(to, &new.commit).await?
            {
                return Err(Stop::Unproven("the rebase changed a commit"));
            }
            // The previous commit's tree was replayed already, so `to` stands for the replay so far.
            if self.merge(Some(from), to, &old.commit).await?
                != self.object(&new.commit, "tree").await?
            {
                return Err(Stop::Unproven("the rebase holds more than a clean replay"));
            }
        }
        Ok(())
    }
}

fn entry(line: &str) -> Step<Entry> {
    let mut names = line.split(' ').map(str::to_owned);
    let commit = names
        .next()
        .filter(|name| Commit::parse(name).is_some())
        .ok_or_else(unreadable)?;
    Ok(Entry {
        commit,
        parents: names.collect(),
    })
}

/// A patch without line positions, section headings and blob names, and otherwise byte for byte. Those stand only in
/// lines that begin with `@@ -` or `index `: a line of content always begins with ` `, `+`, `-` or `\`, and one of a
/// binary patch holds no space.
fn normalized(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for line in raw.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"@@ -") {
            // Keep both counts, including zero. A range without a comma spans one line.
            let ranges = line.split(|byte| *byte == b' ').skip(1).take(2);
            out.extend_from_slice(b"@@");
            for range in ranges {
                let count = range.split(|byte| *byte == b',').nth(1).unwrap_or(b"1");
                out.push(b' ');
                out.extend_from_slice(count);
            }
            out.push(b'\n');
        } else if line.starts_with(b"index ") {
            // `index <old>..<new> 100644`: the mode stays.
            out.extend_from_slice(b"index");
            if let Some(mode) = line.split(|byte| *byte == b' ').nth(2) {
                out.push(b' ');
                out.extend_from_slice(mode);
            } else {
                out.push(b'\n');
            }
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::tests::run as git;
    use super::*;

    /// A remote with `main` and a pull request branch, as the Hub meets it.
    struct Fixture {
        _scratch: tempfile::TempDir,
        at: std::path::PathBuf,
        base: Commit,
        approved: Commit,
    }

    fn numbered(edit: impl Fn(usize) -> Option<&'static str>) -> String {
        (1..=60)
            .map(|n| edit(n).map_or_else(|| format!("line {n}\n"), |text| format!("{text}\n")))
            .collect()
    }

    impl Fixture {
        /// Three approved commits: two edits of one file, and a binary file with an executable script.
        fn new() -> Self {
            let scratch = tempfile::tempdir().unwrap();
            let at = scratch.path().join("remote");
            std::fs::create_dir(&at).unwrap();
            git(&at, &["init", "-q"]);
            let mut fixture = Self {
                _scratch: scratch,
                at,
                base: Commit::parse(&"0".repeat(40)).unwrap(),
                approved: Commit::parse(&"0".repeat(40)).unwrap(),
            };
            fixture.write("code", numbered(|_| None));
            fixture.write("other", "other\n");
            fixture.base = fixture.commit("base");
            git(&fixture.at, &["checkout", "-qb", "task"]);
            fixture.write("code", numbered(|n| (n == 30).then_some("thirty")));
            fixture.commit("first");
            fixture.write(
                "code",
                numbered(|n| match n {
                    30 => Some("thirty"),
                    50 => Some("fifty"),
                    _ => None,
                }),
            );
            fixture.commit("second");
            fixture.write("blob", b"a\0b".as_slice());
            fixture.write("run.sh", "true\n");
            fixture.approved = fixture.commit("third");
            fixture.advance("zero");
            fixture
        }

        fn write(&self, name: &str, content: impl AsRef<[u8]>) {
            std::fs::write(self.at.join(name), content).unwrap();
        }

        fn git(&self, args: &[&str]) -> String {
            git(&self.at, args)
        }

        fn head(&self) -> Commit {
            Commit::parse(&self.git(&["rev-parse", "HEAD"])).unwrap()
        }

        fn commit(&self, message: &str) -> Commit {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
            self.head()
        }

        /// `main` gets a line at the top of the task's file, which shifts every approved hunk.
        fn advance(&self, line: &str) {
            self.git(&["checkout", "-q", "main"]);
            let code = std::fs::read_to_string(self.at.join("code")).unwrap();
            self.write("code", format!("{line}\n{code}"));
            self.commit(line);
            self.git(&["checkout", "-q", "task"]);
        }

        fn merge(&self) -> Commit {
            self.git(&["merge", "-q", "--no-edit", "main"]);
            self.head()
        }

        fn rebase(&self) -> Commit {
            self.git(&["rebase", "-q", "main"]);
            self.head()
        }

        /// Adds what the work tree holds now to the last commit, its message kept.
        fn amend(&self) -> Commit {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--amend", "--no-edit"]);
            self.head()
        }

        fn reset(&self) {
            self.git(&["checkout", "-qfB", "task", self.approved.as_str()]);
            self.git(&["clean", "-fdq"]);
        }

        fn update(&self, candidate: &Commit) -> BaseUpdate {
            BaseUpdate {
                approved_base: self.base.clone(),
                approved: self.approved.clone(),
                published_base: self.base.clone(),
                onto: None,
                candidate: candidate.clone(),
                target_branch: "main".into(),
            }
        }

        async fn prove(&self, candidate: &Commit) -> HostResult<BaseUpdateVerdict> {
            prove(&self.update(candidate), Remote::Local(&self.at)).await
        }

        async fn proven(&self, candidate: &Commit, kind: BaseUpdateKind) {
            let verdict = self.prove(candidate).await.unwrap();
            let BaseUpdateVerdict::Proven(proof) = verdict else {
                panic!("{verdict:?}");
            };
            assert_eq!(proof.kind, kind);
            assert_eq!(proof.approved_base, self.base);
            let tip = self.git(&["rev-parse", "main"]);
            assert_eq!(
                (proof.candidate_base.as_str(), proof.target.as_str()),
                (tip.as_str(), tip.as_str())
            );
        }

        async fn unproven(&self, case: &str, candidate: &Commit, expected: &str) {
            match self.prove(candidate).await.unwrap() {
                BaseUpdateVerdict::Unproven(reason) => {
                    assert!(reason.contains(expected), "{case}: {reason}");
                }
                proven => panic!("{case}: {proven:?}"),
            }
        }
    }

    #[test]
    fn zero_context_keeps_counts_modes_and_patch_bytes() {
        let patch = b"diff --git a/x b/x\nindex abc..def 100755\n--- a/x\n+++ b/x\n@@ -3,0 +4 @@ heading\n+index x\n@@ -9 +9,0 @@\n-@@ -x\nGIT binary patch\nliteral 1\nKcmZQz\n";
        assert_eq!(
            normalized(patch),
            b"diff --git a/x b/x\nindex 100755\n--- a/x\n+++ b/x\n@@ 0 1\n+index x\n@@ 1 0\n-@@ -x\nGIT binary patch\nliteral 1\nKcmZQz\n"
        );
    }

    async fn prove_nearby_update(base: &str, approved: &str, main: &str) {
        let mut f = Fixture::new();
        f.git(&["checkout", "-q", "main"]);
        f.write("code", base);
        f.base = f.commit("shared code");
        f.git(&["checkout", "-qB", "task"]);
        f.write("code", approved);
        f.approved = f.commit("approved edits");
        f.git(&["checkout", "-q", "main"]);
        f.write("code", main);
        f.commit("nearby edit");
        f.reset();
        f.proven(&f.merge(), BaseUpdateKind::Merge).await;
        f.reset();
        f.proven(&f.rebase(), BaseUpdateKind::Rebase).await;
    }

    #[tokio::test]
    async fn clean_base_update_edits_the_previous_test() {
        let base = "#[test]\nfn previous() {\n    check();\n}\n";
        prove_nearby_update(
            base,
            &format!("{base}\n#[test]\nfn added() {{ verify(); }}\n"),
            &base.replace("check()", "check_more()"),
        )
        .await;
    }

    #[tokio::test]
    async fn clean_base_update_inserts_between_approved_hunks() {
        prove_nearby_update(
            "old\na\nb\nc\nd\nend\n",
            "new\na\nb\nc\nd\nfinish\n",
            "old\na\nb\nx\ny\nz\nc\nd\nend\n",
        )
        .await;
    }

    #[tokio::test]
    async fn clean_base_update_rejects_convergent_and_adjacent_edits() {
        for (line, replacement) in [(30, "thirty"), (29, "adjacent")] {
            let f = Fixture::new();
            f.git(&["checkout", "-q", "main"]);
            let code = std::fs::read_to_string(f.at.join("code")).unwrap();
            f.write(
                "code",
                code.replace(&format!("line {line}\n"), &format!("{replacement}\n")),
            );
            f.commit("target edit");
            for rebase in [false, true] {
                f.reset();
                if rebase {
                    f.git(&["rebase", "-q", "-Xtheirs", "main"]);
                } else {
                    f.git(&["merge", "-q", "--no-edit", "-Xours", "main"]);
                }
                f.unproven(replacement, &f.head(), "patch changed").await;
            }
        }
    }

    #[tokio::test]
    async fn clean_base_update_matches_approved_patch() {
        let f = Fixture::new();
        // A clean merge of main, twice, then a rebase of all of it, then a merge again.
        let merged = f.merge();
        f.proven(&merged, BaseUpdateKind::Merge).await;
        f.advance("minus one");
        f.proven(&f.merge(), BaseUpdateKind::Merge).await;
        let rebased = f.rebase();
        f.proven(&rebased, BaseUpdateKind::Rebase).await;
        f.advance("minus two");
        f.proven(&f.merge(), BaseUpdateKind::Rebase).await;
        f.reset();
        f.proven(&f.rebase(), BaseUpdateKind::Rebase).await;
        // The same rebase from a worker, which may only add to the published head.
        for (onto, proven) in [(&f.approved, false), (&f.base, true)] {
            let update = BaseUpdate {
                onto: Some(onto.clone()),
                ..f.update(&f.head())
            };
            let verdict = prove(&update, Remote::Local(&f.at)).await.unwrap();
            assert_eq!(
                matches!(verdict, BaseUpdateVerdict::Proven(_)),
                proven,
                "{verdict:?}"
            );
        }
        // Main moving on after the update changes nothing about it, but the update no longer ends at its tip.
        let candidate = f.head();
        f.advance("minus three");
        assert!(matches!(
            f.prove(&candidate).await.unwrap(),
            BaseUpdateVerdict::Proven(_)
        ));
    }

    #[tokio::test]
    async fn clean_base_update_rejects_every_edit() {
        let f = Fixture::new();
        let edits: [(&str, &dyn Fn()); 5] = [
            ("text", &|| f.write("run.sh", "false\n")),
            ("whitespace", &|| f.write("run.sh", "true \n")),
            ("binary", &|| f.write("blob", b"a\0c".as_slice())),
            ("extra file", &|| f.write("extra", "")),
            ("mode", &|| {
                f.git(&["update-index", "--chmod=+x", "run.sh"]);
                f.git(&["checkout-index", "-f", "run.sh"]);
            }),
        ];
        for (case, edit) in &edits {
            for rebase in [false, true] {
                f.reset();
                if rebase {
                    f.rebase()
                } else {
                    f.merge()
                };
                edit();
                f.unproven(case, &f.amend(), "patch changed").await;
            }
            // The same edit as a commit of its own on top.
            f.reset();
            f.merge();
            edit();
            f.unproven(case, &f.commit("edit"), "patch changed").await;
        }

        // A change of the target's own content inside the merge or the last rebased commit.
        for rebase in [false, true] {
            f.reset();
            if rebase {
                f.rebase()
            } else {
                f.merge()
            };
            f.write("other", "edited\n");
            f.unproven("target content", &f.amend(), "patch changed")
                .await;
        }

        // An edit inside the series that the last commit takes back leaves the whole patch the same.
        f.reset();
        f.git(&["reset", "-q", "--hard", "HEAD~1"]);
        f.rebase();
        f.write("run.sh", "false\n");
        f.amend();
        f.write("run.sh", "true\n");
        f.write("blob", b"a\0b".as_slice());
        f.unproven("hidden edit", &f.commit("third"), "changed a commit")
            .await;

        // A reworded, squashed, dropped, added or moved commit.
        f.reset();
        f.rebase();
        f.git(&["commit", "-q", "--amend", "-m", "reworded"]);
        f.unproven("reworded", &f.head(), "changed a commit").await;
        f.git(&["reset", "-q", "--soft", "main"]);
        f.unproven("squashed", &f.commit("third"), "dropped or added")
            .await;
        f.reset();
        f.rebase();
        f.unproven("empty extra", &f.commit("extra"), "dropped or added")
            .await;
        f.git(&["reset", "-q", "--hard", "HEAD~2"]);
        f.unproven("dropped", &f.head(), "patch changed").await;

        // Nothing moved, the base did not, or the head is not the task's.
        f.reset();
        f.unproven("unchanged", &f.approved, "did not advance")
            .await;
        f.unproven("same base", &f.commit("more"), "did not advance")
            .await;
        let tip = Commit::parse(&f.git(&["rev-parse", "main"])).unwrap();
        f.unproven("target", &tip, "already contains").await;
    }

    #[tokio::test]
    async fn clean_base_update_rejects_conflicts_ambiguity_and_foreign_merges() {
        let f = Fixture::new();
        // Main took the same edit and another beside it: the resolution that keeps the task's side is still a choice.
        f.git(&["checkout", "-q", "main"]);
        let code = std::fs::read_to_string(f.at.join("code")).unwrap();
        f.write("code", code.replace("line 30\n", "other thirty\n"));
        f.commit("conflicting");
        for rebase in [false, true] {
            f.reset();
            let args: &[&str] = if rebase {
                &["rebase", "-q", "-Xtheirs", "main"]
            } else {
                &["merge", "-q", "--no-edit", "-Xours", "main"]
            };
            f.git(args);
            let verdict = f.prove(&f.head()).await.unwrap();
            assert!(
                matches!(verdict, BaseUpdateVerdict::Unproven(_)),
                "{verdict:?}"
            );
        }
        // The replay itself reports the conflict, whatever the patches say.
        let scratch = tempfile::tempdir().unwrap();
        f.git(&[
            "clone",
            "-q",
            "--bare",
            ".",
            scratch.path().to_str().unwrap(),
        ]);
        assert!(matches!(
            Repo(scratch.path())
                .merge(None, f.approved.as_str(), "refs/heads/main")
                .await,
            Err(Stop::Unproven(reason)) if reason.contains("conflicts")
        ));

        // A merge of anything but the target.
        let f = Fixture::new();
        f.git(&["checkout", "-qb", "side", "main"]);
        f.write("side", "");
        f.commit("side");
        f.git(&["checkout", "-q", "task"]);
        f.git(&["merge", "-q", "--no-edit", "side"]);
        f.unproven("foreign", &f.head(), "patch changed").await;
        f.reset();
        f.git(&["checkout", "-qB", "side", "main"]);
        f.commit("empty side");
        f.git(&["checkout", "-q", "task"]);
        f.git(&["merge", "-q", "--no-edit", "side"]);
        f.unproven("empty foreign", &f.head(), "more than its target")
            .await;
        // The target merged the other way round.
        f.git(&["checkout", "-qB", "task", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", f.approved.as_str()]);
        f.unproven("reversed", &f.head(), "more than its target")
            .await;

        // Two merge bases: the task and main merged each other's earlier heads.
        let f = Fixture::new();
        let main = f.git(&["rev-parse", "main"]);
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-edit", "task"]);
        f.git(&["checkout", "-q", "task"]);
        f.git(&["merge", "-q", "--no-edit", &main]);
        f.unproven("criss-cross", &f.head(), "").await;
        let criss = Repo(&f.at).merge_base("task", "main").await;
        assert!(matches!(criss, Err(Stop::Unproven(reason)) if reason.contains("ambiguous")));
    }

    /// Main takes in the first approved commit as it is and reverts it, while the later ones edit other files. A rebase
    /// then drops that commit, and the merge base of today would hide it from both sides alike.
    #[tokio::test]
    async fn clean_base_update_keeps_approved_commits_the_target_integrated_and_reverted() {
        let f = Fixture::new();
        f.git(&["checkout", "-qB", "task", f.base.as_str()]);
        f.write("first", "approved\n");
        let first = f.commit("first");
        f.write("second", "approved\n");
        let approved = f.commit("second");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", first.as_str()]);
        f.git(&["revert", "--no-edit", first.as_str()]);
        f.git(&["checkout", "-q", "task"]);
        for rebase in [true, false] {
            f.git(&["checkout", "-qB", "task", approved.as_str()]);
            let head = if rebase { f.rebase() } else { f.merge() };
            assert!(!f.at.join("first").exists(), "the update lost the commit");
            let update = BaseUpdate {
                approved: approved.clone(),
                ..f.update(&head)
            };
            let verdict = prove(&update, Remote::Local(&f.at)).await.unwrap();
            assert!(
                matches!(verdict, BaseUpdateVerdict::Unproven(reason) if reason.contains("review assessed")),
                "{verdict:?}"
            );
        }
    }

    /// Both heads are clean updates of the approved one. Going from the later back to the earlier is not an update.
    #[tokio::test]
    async fn clean_base_update_only_moves_forward_from_the_published_head() {
        let f = Fixture::new();
        let older = f.git(&["rev-parse", "main"]);
        for rebase in [true, false] {
            f.reset();
            let first = if rebase { f.rebase() } else { f.merge() };
            f.advance(if rebase { "minus one" } else { "minus two" });
            let first_base =
                Commit::parse(&f.git(&["merge-base", first.as_str(), "main"])).unwrap();
            let second = if rebase { f.rebase() } else { f.merge() };
            let second_base = Commit::parse(&f.git(&["rev-parse", "main"])).unwrap();
            // Another rebase or merge of the older main, never seen before.
            f.reset();
            if rebase {
                f.git(&["rebase", "-q", "--force-rebase", &older]);
            } else {
                f.git(&["merge", "-q", "-m", "again", &older]);
            }
            let stale = f.head();
            for (published_base, candidate, proven) in [
                (&first_base, &second, true),
                (&second_base, &first, false),
                (&second_base, &second, false),
                (&second_base, &stale, false),
            ] {
                let update = BaseUpdate {
                    published_base: published_base.clone(),
                    ..f.update(candidate)
                };
                let verdict = prove(&update, Remote::Local(&f.at)).await.unwrap();
                match verdict {
                    BaseUpdateVerdict::Proven(_) => assert!(proven),
                    BaseUpdateVerdict::Unproven(reason) => {
                        assert!(!proven && reason.contains("did not advance"), "{reason}");
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn clean_base_update_needs_every_object() {
        let f = Fixture::new();
        let candidate = f.merge();
        let missing = Commit::parse(&"1".repeat(40)).unwrap();
        assert_eq!(
            f.prove(&missing).await.unwrap_err().code,
            "tasks.base_update_unavailable"
        );
        // A remote whose own history is cut off cannot prove a base.
        let scratch = tempfile::tempdir().unwrap();
        let shallow = scratch.path().join("shallow");
        let source = format!("file://{}", f.at.display());
        f.git(&[
            "clone",
            "-q",
            "--bare",
            "--depth=1",
            "--no-single-branch",
            &source,
            shallow.to_str().unwrap(),
        ]);
        let update = f.update(&candidate);
        assert!(prove(&update, Remote::Local(&shallow)).await.is_err());
        // One lost blob of the approved head, with every commit still there.
        let blob = f.git(&["rev-parse", &format!("{}:blob", f.approved.as_str())]);
        std::fs::remove_file(f.at.join(".git/objects").join(&blob[..2]).join(&blob[2..])).unwrap();
        assert!(prove(&update, Remote::Local(&f.at)).await.is_err());
        // A branch name is a name, never a refspec.
        let hostile = BaseUpdate {
            target_branch: "main:refs/heads/x".into(),
            ..update
        };
        assert!(prove(&hostile, Remote::Local(&f.at)).await.is_err());
    }
}
