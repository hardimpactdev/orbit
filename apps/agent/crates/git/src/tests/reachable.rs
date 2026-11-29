//! `reachable` with `not_remotes` and `skip`, paged from `skip: 0`, against main's own
//! `rev-list --ignore-missing <tips> --not --remotes <negatives>` (`instance/src/work.rs`) on the same repository.

use super::*;

/// How many ids the Gateway pages to, as main's `held` step takes at most.
const HELD: usize = 5000;

/// Main's list of lost commits, in its order.
fn main_lost(repository: &Path, tips: &[String], negatives: &[String]) -> Vec<String> {
    let mut args = vec!["rev-list", "--ignore-missing"];
    args.extend(tips.iter().map(String::as_str));
    args.extend(["--not", "--remotes"]);
    args.extend(negatives.iter().map(String::as_str));
    git(repository, &args).lines().map(str::to_owned).collect()
}

/// One page: the answer of a read with one `reachable` query that excludes the remotes and passes over `skip`.
fn page(
    s: &Scratch,
    repository: &Path,
    tips: &[String],
    not: &[String],
    skip: u32,
) -> serde_json::Value {
    let answered = history(
        s,
        repository,
        &json!([{"reachable": {"tips": tips, "not": not, "not_remotes": true, "skip": skip}}]),
    )
    .expect("history");
    assert!(read::embedded(&answered) <= read::ANSWER_BYTES, "{skip}");
    answered["answers"][0].clone()
}

/// Pages from `skip: 0` until a page is not `truncated` or `cap` ids are read, checking each page's `next_skip`.
/// Answers the ids, cut to `cap`, and how many pages it read.
fn paged(cap: usize, mut ask: impl FnMut(u32) -> serde_json::Value) -> (Vec<String>, usize) {
    let (mut ids, mut pages, mut skip) = (Vec::new(), 0, 0_u32);
    loop {
        let answer = ask(skip);
        pages += 1;
        let commits: Vec<String> =
            serde_json::from_value(answer["commits"].clone()).expect("commits");
        assert_eq!(
            answer["next_skip"],
            json!(u64::from(skip) + u64::try_from(commits.len()).expect("u64")),
            "{skip}"
        );
        let truncated = answer["truncated"].as_bool().expect("truncated");
        assert!(
            !truncated || !commits.is_empty(),
            "a truncated page moves on"
        );
        ids.extend(commits);
        if !truncated || ids.len() >= cap {
            ids.truncate(cap);
            return (ids, pages);
        }
        skip = u32::try_from(answer["next_skip"].as_u64().expect("next_skip")).expect("u32");
    }
}

/// A bare repository whose every commit has one committer time, so `rev-list` breaks every tie by the order it reads its
/// revisions in: `main` of 30 commits, `side-0` to `side-3` of 3 commits each forking at 5, 12, 20 and 25, and on `main` a
/// merge of `side-1`. Answers the repository and each branch's commits, oldest first, the merge last on `main`.
fn tied(s: &Scratch) -> (PathBuf, Vec<String>, Vec<Vec<String>>) {
    use std::fmt::Write as _;
    let repository = s.at("tied");
    std::fs::create_dir(&repository).expect("repository");
    git(&repository, &["init", "--quiet", "--bare"]);
    let mut stream = String::new();
    let commit = |stream: &mut String,
                  branch: &str,
                  mark: usize,
                  from: Option<usize>,
                  merge: Option<usize>| {
        // The mark is the message, so no two commits are the same object.
        let message = mark.to_string();
        let _ = write!(
            stream,
            "commit refs/heads/{branch}\nmark :{mark}\ncommitter T <t@t> 1000000000 +0000\ndata {}\n{message}\n",
            message.len()
        );
        if let Some(from) = from {
            let _ = writeln!(stream, "from :{from}");
        }
        if let Some(merge) = merge {
            let _ = writeln!(stream, "merge :{merge}");
        }
        stream.push('\n');
    };
    for mark in 1..=30 {
        commit(
            &mut stream,
            "main",
            mark,
            (mark > 1).then(|| mark - 1),
            None,
        );
    }
    for (side, fork) in [5, 12, 20, 25].into_iter().enumerate() {
        for step in 0..3 {
            let mark = 100 + side * 10 + step;
            commit(
                &mut stream,
                &format!("side-{side}"),
                mark,
                Some(if step == 0 { fork } else { mark - 1 }),
                None,
            );
        }
    }
    commit(&mut stream, "main", 200, Some(30), Some(112));
    let marks = s.at("tied.marks");
    let mut child = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(&repository)
        .args(["fast-import", "--quiet"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("fast-import");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stream.as_bytes())
        .expect("stream");
    assert!(child.wait().expect("fast-import").success());
    let ids: std::collections::HashMap<usize, String> = std::fs::read_to_string(&marks)
        .expect("marks")
        .lines()
        .map(|line| {
            let (mark, id) = line.split_once(' ').expect("mark");
            (
                mark.trim_start_matches(':').parse().expect("mark"),
                id.to_owned(),
            )
        })
        .collect();
    let main = (1..=30)
        .chain([200])
        .map(|mark| ids[&mark].clone())
        .collect();
    let sides = (0..4)
        .map(|side| {
            (0..3)
                .map(|step| ids[&(100 + side * 10 + step)].clone())
                .collect()
        })
        .collect();
    (repository, main, sides)
}

#[test]
fn reachable_not_remotes_answers_main_lost_order_at_every_skip_through_a_symbolic_origin_head_with_tied_times(
) {
    let s = scratch();
    let (repository, main, sides) = tied(&s);
    // origin/main at commit 8, origin/HEAD a symbolic ref to it, and upstream/x at side 2's second commit.
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &main[7]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        &repository,
        &["update-ref", "refs/remotes/upstream/x", &sides[2][1]],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    // Tips out of any order, a missing id and a missing ref among them, one twice; main passes only object ids.
    let tips = vec![
        sides[3][2].clone(),
        main[30].clone(),
        missing.clone(),
        sides[0][2].clone(),
        "refs/heads/side-2".to_owned(),
        "refs/heads/gone".to_owned(),
        sides[0][2].clone(),
    ];
    let given: Vec<String> = tips
        .iter()
        .filter(|tip| *tip != "refs/heads/gone")
        .map(|tip| {
            if tip == "refs/heads/side-2" {
                sides[2][2].clone()
            } else {
                tip.clone()
            }
        })
        .collect();
    let negatives = vec![sides[3][0].clone(), missing];
    let lost = main_lost(&repository, &given, &negatives);
    // upstream/x reaches main 1 to 20 and side 2's first two; side 3's first reaches main 1 to 25.
    assert_eq!(
        lost.len(),
        5 + 1 + 3 + 1 + 3 + 2,
        "main 26 to 30, the merge, side 1, side 2's last, side 0, side 3's last two"
    );
    // The times tie, so main's order hangs on the order of its tips: the same tips reversed list the same set otherwise.
    let reversed: Vec<String> = given.iter().rev().cloned().collect();
    let other = main_lost(&repository, &reversed, &negatives);
    assert_ne!(other, lost);
    assert_eq!(
        other.iter().collect::<std::collections::BTreeSet<_>>(),
        lost.iter().collect::<std::collections::BTreeSet<_>>()
    );
    // Every page of every skip is main's list from there, in its order, and the last skip past it is empty.
    for skip in 0..=lost.len() + 1 {
        let answer = page(
            &s,
            &repository,
            &tips,
            &negatives,
            u32::try_from(skip).expect("skip"),
        );
        let rest = lost.get(skip..).unwrap_or_default();
        assert_eq!(
            answer,
            json!({"commits": rest, "truncated": false, "next_skip": skip + rest.len()}),
            "{skip}"
        );
    }
    // The remotes exclude only with `not_remotes`: without it the list is main's without `--remotes`.
    let mut plain = vec!["rev-list", "--ignore-missing"];
    plain.extend(given.iter().map(String::as_str));
    plain.push("--not");
    plain.extend(negatives.iter().map(String::as_str));
    let plain: Vec<String> = git(&repository, &plain)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        history(
            &s,
            &repository,
            &json!([{"reachable": {"tips": tips, "not": negatives, "not_remotes": false, "skip": 0}}])
        ),
        Ok(json!({"answers": [{"commits": plain, "truncated": false, "next_skip": plain.len()}]}))
    );
    assert!(plain.len() > lost.len());
    // A symbolic ref named as a revision still refuses: only `not_remotes` reads through one.
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([{"reachable": {"tips": [main[30]], "not": ["refs/remotes/origin/HEAD"], "not_remotes": true}}])
        )),
        "git.ref_symbolic"
    );
}

#[test]
fn reachable_pages_past_5000_lost_commits_to_main_first_5000_in_order() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "paged", 6000, 1200);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[499]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        &repository,
        &["update-ref", "refs/remotes/upstream/x", &sides[700]],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let tips: Vec<String> = [chain[5999].clone(), missing.clone()]
        .into_iter()
        .chain(sides[..80].iter().cloned())
        .collect();
    let negatives = vec![sides[1].clone(), missing];
    let lost = main_lost(&repository, &tips, &negatives);
    assert!(lost.len() > HELD + 300, "{}", lost.len());
    let (ids, pages) = paged(HELD, |skip| page(&s, &repository, &tips, &negatives, skip));
    assert_eq!(
        ids,
        lost[..HELD],
        "the Gateway's 5,000 ids are main's first 5,000, in order"
    );
    assert!(
        pages >= 5,
        "each page holds at most what the 48 KiB bound fits: {pages}"
    );
    // Paged to the end, the pages are main's whole list, and the page after it is empty and not truncated.
    let (all, _) = paged(usize::MAX, |skip| {
        page(&s, &repository, &tips, &negatives, skip)
    });
    assert_eq!(all, lost);
    let past = u32::try_from(lost.len()).expect("skip");
    assert_eq!(
        page(&s, &repository, &tips, &negatives, past),
        json!({"commits": [], "truncated": false, "next_skip": lost.len()})
    );
    assert_eq!(
        page(&s, &repository, &tips, &negatives, i32::MAX.unsigned_abs()),
        json!({"commits": [], "truncated": false, "next_skip": i32::MAX})
    );
    // Two pages in one read share the bound in query order: the second holds what is left, and its next_skip says so.
    let answered = history(
        &s,
        &repository,
        &json!([
            {"reachable": {"tips": tips, "not": negatives, "not_remotes": true, "skip": 0}},
            {"reachable": {"tips": tips, "not": negatives, "not_remotes": true, "skip": 7}},
        ]),
    )
    .expect("history");
    assert!(read::embedded(&answered) <= read::ANSWER_BYTES);
    let first = answered["answers"][0]["commits"]
        .as_array()
        .expect("commits")
        .len();
    let second = answered["answers"][1]["commits"]
        .as_array()
        .expect("commits")
        .len();
    assert!(first > 1000 && second < 100, "{first} {second}");
    assert_eq!(answered["answers"][0]["next_skip"], json!(first));
    assert_eq!(answered["answers"][1]["next_skip"], json!(7 + second));
    assert_eq!(answered["answers"][1]["truncated"], true);
    assert_eq!(
        answered["answers"][1]["commits"],
        json!(lost[7..7 + second])
    );
}

#[test]
fn reachable_skips_missing_tips_and_answers_an_empty_page_as_main_does() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "missing", 40, 6);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[19]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        &repository,
        &["update-ref", "refs/remotes/upstream/x", &sides[2]],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let cases: [(Vec<String>, Vec<String>, Vec<String>); 5] = [
        // A missing id and a missing ref beside a tip: skipped, as main's `--ignore-missing` skips the id.
        (
            vec![
                missing.clone(),
                "refs/heads/gone".to_owned(),
                chain[39].clone(),
            ],
            vec![chain[29].clone()],
            vec![missing.clone(), chain[39].clone()],
        ),
        // Only missing tips: an empty page.
        (
            vec![missing.clone(), "refs/heads/gone".to_owned()],
            vec![],
            vec![missing.clone()],
        ),
        // Every tip is reached by a remote-tracking ref: an empty page.
        (
            vec![chain[19].clone(), sides[2].clone()],
            vec![],
            vec![chain[19].clone(), sides[2].clone()],
        ),
        // Every tip is excluded by `not`: an empty page.
        (
            vec![chain[39].clone()],
            vec![chain[39].clone()],
            vec![chain[39].clone()],
        ),
        // A missing exclusion is skipped too.
        (
            vec![chain[24].clone()],
            vec![missing.clone()],
            vec![chain[24].clone()],
        ),
    ];
    for (tips, not, given) in cases {
        let negatives: Vec<String> = not
            .iter()
            .filter(|value| !value.starts_with("refs/"))
            .cloned()
            .collect();
        let lost = main_lost(&repository, &given, &negatives);
        for skip in [0, 3] {
            let rest = lost.get(skip..).unwrap_or_default();
            assert_eq!(
                page(
                    &s,
                    &repository,
                    &tips,
                    &not,
                    u32::try_from(skip).expect("skip")
                ),
                json!({"commits": rest, "truncated": false, "next_skip": skip + rest.len()}),
                "{tips:?} {skip}"
            );
        }
    }
    assert_eq!(
        main_lost(&repository, &[chain[39].clone()], &[chain[29].clone()]).len(),
        10
    );
    assert_eq!(
        main_lost(&repository, &[missing], &[]),
        Vec::<String>::new()
    );
    assert_eq!(
        main_lost(&repository, &[chain[19].clone(), sides[2].clone()], &[]),
        Vec::<String>::new()
    );
}

#[test]
fn reachable_without_the_new_inputs_answers_byte_for_byte_as_on_main() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "unchanged", 12, 2);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[5]],
    );
    let listed = |not: &str| -> Vec<String> {
        git(&repository, &["rev-list", &chain[11], &format!("^{not}")])
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let read = |query: serde_json::Value| -> String {
        let answered = history_read(
            &s.system,
            &json!({"repository": repository.display().to_string(), "budget_ms": 10_000, "queries": [query]}),
        )
        .expect("history");
        serde_json::to_string(&answered).expect("json")
    };
    // Main's text: the struct's own fields, in their order whatever serde_json's `preserve_order` says, and no next_skip.
    let main = |commits: &[String]| {
        format!(
            r#"{{"answers":[{{"commits":{},"truncated":false}}]}}"#,
            serde_json::to_string(commits).expect("json")
        )
    };
    let all = listed(&chain[0]);
    assert_eq!(
        read(json!({"reachable": {"tips": [chain[11]], "not": [chain[0]]}})),
        main(&all)
    );
    assert_eq!(
        read(json!({"reachable": {"tips": [chain[11]], "not": [chain[0]], "not_remotes": false}})),
        main(&all)
    );
    // `not_remotes` alone changes the list and keeps the shape: no next_skip without `skip`.
    assert_eq!(
        read(json!({"reachable": {"tips": [chain[11]], "not": [chain[0]], "not_remotes": true}})),
        main(&listed(&chain[5]))
    );
    // Each new input is typed: a wrong type, a negative or fractional skip, one past what `--skip` takes, and null refuse.
    for query in [
        json!({"tips": [chain[11]], "not": [], "skip": null}),
        json!({"tips": [chain[11]], "not": [], "skip": -1}),
        json!({"tips": [chain[11]], "not": [], "skip": 1.5}),
        json!({"tips": [chain[11]], "not": [], "skip": "1"}),
        json!({"tips": [chain[11]], "not": [], "skip": 4_294_967_296_u64}),
        json!({"tips": [chain[11]], "not": [], "skip": 2_147_483_648_u64}),
        json!({"tips": [chain[11]], "not": [], "not_remotes": null}),
        json!({"tips": [chain[11]], "not": [], "not_remotes": "true"}),
        json!({"tips": [chain[11]], "not": [], "not_remotes": 1}),
        json!({"tips": [chain[11]], "not": [], "page": 1}),
    ] {
        assert_eq!(
            code(history(&s, &repository, &json!([{"reachable": query}]))),
            "git.input_invalid",
            "{query}"
        );
    }
}

/// Main's tips of a work read (`work.rs`): the object of every branch, once each, sorted by id.
fn main_heads(repository: &Path) -> Vec<String> {
    git(
        repository,
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
    )
    .lines()
    .map(str::to_owned)
    .collect::<std::collections::BTreeSet<_>>()
    .into_iter()
    .collect()
}

/// A bare repository of `main`, 40 commits, and `side-0` to `side-<n>`, two commits each forking at `1 + side % 40`, every
/// commit at one committer time. Answers the repository, `main` oldest first, and each side's two commits.
fn tied_branches(s: &Scratch, sides: usize) -> (PathBuf, Vec<String>, Vec<[String; 2]>) {
    use std::fmt::Write as _;
    let repository = s.at("branches");
    std::fs::create_dir(&repository).expect("repository");
    git(&repository, &["init", "--quiet", "--bare"]);
    let mut stream = String::new();
    let mut commit = |branch: &str, mark: usize, from: Option<usize>| {
        let message = mark.to_string();
        let _ = write!(
            stream,
            "commit refs/heads/{branch}\nmark :{mark}\ncommitter T <t@t> 1000000000 +0000\ndata {}\n{message}\n",
            message.len()
        );
        if let Some(from) = from {
            let _ = writeln!(stream, "from :{from}");
        }
        stream.push('\n');
    };
    for mark in 1..=40 {
        commit("main", mark, (mark > 1).then(|| mark - 1));
    }
    for side in 0..sides {
        let mark = 100 + side * 2;
        commit(&format!("side-{side}"), mark, Some(1 + side % 40));
        commit(&format!("side-{side}"), mark + 1, Some(mark));
    }
    let mut child = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(&repository)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("fast-import");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stream.as_bytes())
        .expect("stream");
    assert!(child.wait().expect("fast-import").success());
    let main: Vec<String> = git(&repository, &["rev-list", "--reverse", "refs/heads/main"])
        .lines()
        .map(str::to_owned)
        .collect();
    let side_ids = (0..sides)
        .map(|side| {
            let tip = git(
                &repository,
                &["rev-parse", &format!("refs/heads/side-{side}")],
            );
            [git(&repository, &["rev-parse", &format!("{tip}~1")]), tip]
        })
        .collect();
    (repository, main, side_ids)
}

#[test]
fn reachable_tips_refs_with_a_blob_not_answers_main_order_over_120_branches_with_tied_times() {
    let s = scratch();
    let (repository, main, sides) = tied_branches(&s, 120);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &main[9]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        &repository,
        &["update-ref", "refs/remotes/upstream/x", &sides[5][0]],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let heads = main_heads(&repository);
    assert_eq!(heads.len(), 121);
    // Main's negatives: some sides' first commits and a missing id, here as a blob.
    let negatives: Vec<String> = sides[..8]
        .iter()
        .map(|side| side[0].clone())
        .chain([missing])
        .collect();
    let not = blob_of(&s, &json!(negatives));
    let lost = main_lost(&repository, &heads, &negatives);
    assert!(lost.len() > 200, "{}", lost.len());
    // The times tie, so the order of the tips matters: branches in name order, as `--branches` reads them, list otherwise.
    let by_name: Vec<String> = git(
        &repository,
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    assert_ne!(main_lost(&repository, &by_name, &negatives), lost);
    let paged = |tips: serde_json::Value, not: &serde_json::Value, skip: usize| {
        let answered = history(
            &s,
            &repository,
            &json!([{"reachable": {"tips": tips, "tips_refs": ["heads"], "not": not, "not_remotes": true, "skip": skip}}]),
        )
        .expect("history");
        answered["answers"][0].clone()
    };
    for skip in [0, 1, 13, 100, lost.len() - 1, lost.len(), lost.len() + 1] {
        let rest = lost.get(skip..).unwrap_or_default();
        let expected = json!({"commits": rest, "truncated": false, "next_skip": skip + rest.len()});
        assert_eq!(paged(json!([]), &not, skip), expected, "{skip}");
        // The same list inline answers the same.
        assert_eq!(
            paged(json!([]), &json!(negatives), skip),
            expected,
            "{skip}"
        );
    }
    // Listed tips come first, then the branches.
    let tips: Vec<String> = [main[39].clone(), sides[50][1].clone()]
        .into_iter()
        .chain(heads.iter().cloned())
        .collect();
    let listed = main_lost(&repository, &tips, &negatives);
    assert_eq!(
        paged(
            blob_of(&s, &json!([main[39], "refs/heads/side-50"])),
            &not,
            0
        ),
        json!({"commits": listed, "truncated": false, "next_skip": listed.len()})
    );
    // `stash` adds the stash's object after the branches, and a missing stash adds nothing.
    let stashed = git(
        &repository,
        &[
            "commit-tree",
            &format!("{}^{{tree}}", main[0]),
            "-p",
            &main[0],
            "-m",
            "stash",
        ],
    );
    git(&repository, &["update-ref", "refs/stash", &stashed]);
    let with_stash: Vec<String> = heads.iter().cloned().chain([stashed]).collect();
    let answered = history(
        &s,
        &repository,
        &json!([{"reachable": {"tips": [], "tips_refs": ["heads", "stash"], "not": not, "not_remotes": true}}]),
    )
    .expect("history");
    assert_eq!(
        answered["answers"][0],
        json!({"commits": main_lost(&repository, &with_stash, &negatives), "truncated": false})
    );
}

#[test]
fn reachable_tips_refs_and_a_blob_not_page_past_5000_commits_from_1201_branches_as_main_does() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "heads", 6000, 1200);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[499]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let heads = main_heads(&repository);
    assert_eq!(heads.len(), 1201);
    let negatives: Vec<String> = sides[..200].iter().cloned().chain([missing]).collect();
    let not = blob_of(&s, &json!(negatives));
    let lost = main_lost(&repository, &heads, &negatives);
    assert!(lost.len() > HELD, "{}", lost.len());
    let (ids, pages) = paged(HELD, |skip| {
        let answered = history(
            &s,
            &repository,
            &json!([{"reachable": {"tips": [], "tips_refs": ["heads"], "not": not, "not_remotes": true, "skip": skip}}]),
        )
        .expect("history");
        assert!(read::embedded(&answered) <= read::ANSWER_BYTES);
        answered["answers"][0].clone()
    });
    assert_eq!(ids, lost[..HELD], "main's first 5,000, in order");
    assert!(pages >= 5, "{pages}");
}

#[test]
fn reachable_sets_refuse_as_count_set_lists_do() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "refused", 12, 2);
    let over: Vec<String> = (0..5001).map(|_| chain[0].clone()).collect();
    let cold = "0".repeat(64);
    for (query, expected) in [
        (json!({"tips": [], "not": []}), "git.input_invalid"),
        (
            json!({"tips": [], "tips_refs": [], "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [], "tips_refs": ["remotes"], "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [], "tips_refs": [{"heads": null}], "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [], "tips_refs": null, "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": blob_of(&s, &json!(over)), "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [chain[0]], "not": blob_of(&s, &json!(over))}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [chain[0]], "not": blob_of(&s, &json!(over[..2500]))}),
            "git.ok",
        ),
        (
            json!({"tips": blob_of(&s, &json!(over[..2500])), "not": blob_of(&s, &json!(over[..2501]))}),
            "git.input_invalid",
        ),
        (
            json!({"tips": blob_of(&s, &json!({"a": 1})), "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": blob_of(&s, &json!([chain[0][..12]])), "not": []}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [chain[0]], "not": {"blob": {"sha256": cold}}}),
            "git.read_failed",
        ),
        (
            json!({"tips": [chain[0]], "not": {"blob": {"sha256": cold}, "extra": 1}}),
            "git.input_invalid",
        ),
        (
            json!({"tips": [chain[0]], "not": null}),
            "git.input_invalid",
        ),
    ] {
        let read = history(&s, &repository, &json!([{"reachable": query}]));
        if expected == "git.ok" {
            assert!(read.is_ok(), "{query}");
        } else {
            assert_eq!(code(read), expected, "{query}");
        }
    }
    // A malformed reachable query fetches no blob, as a malformed set query; a well-formed one fetches its blobs.
    let blob = json!({"blob": {"sha256": cold}});
    assert!(history_shape_refused(
        &json!({"queries": [{"reachable": {"tips": [], "tips_refs": ["remotes"], "not": blob}}]})
    ));
    assert!(!history_shape_refused(
        &json!({"queries": [{"reachable": {"tips": [], "tips_refs": ["heads"], "not": blob}}]})
    ));
    // A symbolic branch refuses `heads`, as for `count_set`.
    git(
        &repository,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([{"reachable": {"tips": [], "tips_refs": ["heads"], "not": []}}])
        )),
        "git.ref_symbolic"
    );
}

#[test]
fn reachable_set_form_ids_are_full_in_the_repository_format_as_count_set_ids_are() {
    let s = scratch();
    let wide = s.at("wide");
    std::fs::create_dir(&wide).expect("wide");
    git(&wide, &["init", "--quiet", "--object-format=sha256"]);
    git(&wide, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
    let id = git(&wide, &["rev-parse", "HEAD"]);
    assert_eq!(id.len(), 64);
    let short = id[..40].to_owned();
    let (narrow, chain, _) = graph(&s, "narrow", 4, 1);
    let long = "a".repeat(64);
    for (repository, wrong, tip) in [(&wide, &short, &id), (&narrow, &long, &chain[3])] {
        for query in [
            json!({"tips": blob_of(&s, &json!([wrong])), "not": []}),
            json!({"tips": [tip], "not": blob_of(&s, &json!([wrong]))}),
            json!({"tips": [wrong], "tips_refs": ["heads"], "not": []}),
            json!({"tips": [], "tips_refs": ["heads"], "not": [wrong]}),
        ] {
            assert_eq!(
                code(history(&s, repository, &json!([{"reachable": query}]))),
                "git.input_invalid",
                "{query}"
            );
        }
        // count_set refuses the same ids.
        assert_eq!(
            code(history(
                &s,
                repository,
                &json!([{"count_set": {"tips": blob_of(&s, &json!([wrong])), "not_remotes": true, "ignore_missing": true}}])
            )),
            "git.input_invalid"
        );
        // Full ids answer, in a blob as inline; the legacy inline form takes any 40 or 64 digits, as on main.
        assert!(history(
            &s,
            repository,
            &json!([{"reachable": {"tips": blob_of(&s, &json!([tip])), "not": []}}])
        )
        .is_ok());
        assert!(history(
            &s,
            repository,
            &json!([{"reachable": {"tips": [tip], "not": [wrong]}}])
        )
        .is_ok());
    }
}

#[test]
fn every_reachable_refusal_its_order_shows_comes_before_any_blob() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "cold", 4, 1);
    let cold = json!({"blob": {"sha256": "0".repeat(64)}});
    let over: Vec<String> = (0..5001).map(|_| chain[0].clone()).collect();
    for query in [
        json!({"tips": [chain[3]], "not": cold, "skip": 2_147_483_648_u64}),
        json!({"tips": [], "not": cold}),
        json!({"tips": [], "tips_refs": [], "not": cold}),
        json!({"tips": ["not-a-revision"], "not": cold}),
        json!({"tips": cold, "not": ["refs/heads/a b"]}),
        json!({"tips": cold, "not": [chain[0][..12]]}),
        json!({"tips": cold, "not": over}),
        json!({"tips": vec![chain[3].clone(); 2500], "not": vec![chain[0].clone(); 2501]}),
    ] {
        let input = json!({"queries": [{"reachable": query}]});
        assert!(history_shape_refused(&input), "{query}");
        assert_eq!(
            code(history(&s, &repository, &json!([{"reachable": query}]))),
            "git.input_invalid",
            "{query}"
        );
    }
    // With nothing to refuse in the order, the blobs are fetched, and a cold one fails as a blob that is not there.
    for query in [
        json!({"tips": [chain[3]], "not": cold, "skip": 2_147_483_647}),
        json!({"tips": cold, "not": [chain[0]]}),
        json!({"tips": [], "tips_refs": ["heads"], "not": cold}),
    ] {
        assert!(
            !history_shape_refused(&json!({"queries": [{"reachable": query}]})),
            "{query}"
        );
        assert_eq!(
            code(history(&s, &repository, &json!([{"reachable": query}]))),
            "git.read_failed",
            "{query}"
        );
    }
}

#[test]
fn a_bad_reachable_refuses_before_any_query_of_its_order_reads_a_blob() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "order", 4, 1);
    let cold = json!({"blob": {"sha256": "0".repeat(64)}});
    let warm = blob_of(&s, &json!([chain[0]]));
    let over: Vec<String> = (0..5001).map(|_| chain[0].clone()).collect();
    let bad = [
        json!({"reachable": {"tips": [chain[3]], "not": [], "skip": 2_147_483_648_u64}}),
        json!({"reachable": {"tips": [], "not": []}}),
        json!({"reachable": {"tips": ["not-a-revision"], "not": []}}),
        json!({"reachable": {"tips": over, "not": []}}),
        json!({"reachable": {"tips": vec![chain[3].clone(); 2500], "not": vec![chain[0].clone(); 2501]}}),
    ];
    for blob in [&cold, &warm] {
        let first = [
            json!({"reachable": {"tips": blob, "not": []}}),
            json!({"reachable": {"tips": [chain[3]], "not": blob}}),
            json!({"common_paths": {"to": chain[3], "base": chain[0], "against": blob, "names": 0}}),
            json!({"count_set": {"tips": blob, "not_remotes": true, "ignore_missing": true}}),
            json!({"reached": {"commits": blob, "from": [chain[3]]}}),
        ];
        for (with_blob, bad) in first
            .iter()
            .flat_map(|with_blob| bad.iter().map(move |bad| (with_blob, bad)))
        {
            for queries in [json!([with_blob, bad]), json!([bad, with_blob])] {
                assert!(
                    history_shape_refused(&json!({"queries": queries})),
                    "{queries}"
                );
                assert_eq!(
                    code(history(&s, &repository, &queries)),
                    "git.input_invalid",
                    "{queries}"
                );
            }
        }
        // The blob-bearing queries alone pass both checks: a cold blob then fails as a blob that is not there.
        for with_blob in &first {
            assert!(
                !history_shape_refused(&json!({"queries": [with_blob]})),
                "{with_blob}"
            );
            let read = history(&s, &repository, &json!([with_blob]));
            if blob == &cold {
                assert_eq!(code(read), "git.read_failed", "{with_blob}");
            } else {
                assert!(read.is_ok(), "{with_blob}");
            }
        }
    }
}

#[test]
fn a_set_form_reachable_counts_its_budget_from_the_start_of_the_read_and_the_legacy_form_as_before()
{
    let s = scratch();
    let (repository, chain, _) = graph(&s, "budget", 4, 1);
    // 5,000 cached entries whose last is no object id.
    let mut entries: Vec<String> = (0..4999).map(|_| chain[3].clone()).collect();
    entries.push("a".repeat(39));
    let bad = blob_of(&s, &json!(entries));
    let good = blob_of(&s, &json!([chain[0]]));
    let past = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(50))
        .expect("a past instant");
    let input = |budget: u64, query: serde_json::Value| json!({"repository": repository.display().to_string(), "budget_ms": budget, "queries": [{"reachable": query}]});
    for query in [
        json!({"tips": bad, "not": []}),
        json!({"tips": [chain[3]], "not": bad}),
        json!({"tips": [chain[3]], "not": good}),
        json!({"tips": [], "tips_refs": ["heads"], "not": []}),
    ] {
        assert_eq!(
            code(history::read_since(
                &s.system,
                &input(1, query.clone()),
                past
            )),
            "git.read_timeout",
            "{query}"
        );
        assert_eq!(
            code(history::read_since(&s.system, &input(1, query), past)),
            code(history::read_since(
                &s.system,
                &json!({"repository": repository.display().to_string(), "budget_ms": 1, "queries": [
                    {"count_set": {"tips": bad, "not_remotes": true, "ignore_missing": true}}
                ]}),
                past
            ))
        );
    }
    // With time left, the refusal stays.
    assert_eq!(
        code(history::read_since(
            &s.system,
            &input(10_000, json!({"tips": bad, "not": []})),
            past
        )),
        "git.input_invalid"
    );
    // The legacy form counts from after its checks, as on main: the same read with a start long past answers.
    assert!(history::read_since(
        &s.system,
        &input(
            10_000,
            json!({"tips": [chain[3]], "not": [chain[0]], "not_remotes": true, "skip": 0})
        ),
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(20))
            .expect("a past instant")
    )
    .is_ok());
}

/// The guest of the real `at` comparison, from `ORBIT_GIT_AT_PROOF=<project>/<instance>/<user>`, and its repository.
struct Guest {
    project: String,
    name: String,
    user: String,
    repository: String,
}

impl Guest {
    /// Test-side Git in the guest as its user, in the repository, never the primitive's own call.
    fn git(&self, args: &[&str], stdin: Option<&str>) -> String {
        let mut command = Command::new(INCUS);
        command
            .args([
                "--project",
                &self.project,
                "exec",
                &self.name,
                "--",
                RUNUSER,
                "-u",
                &self.user,
                "--",
                ENV,
                "-i",
            ])
            .args(["GIT_CONFIG_GLOBAL=/dev/null", GIT, "-C", &self.repository])
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            });
        let mut child = command.spawn().expect("incus");
        if let Some(stdin) = stdin {
            std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes())
                .expect("stdin");
        }
        let out = child.wait_with_output().expect("incus");
        assert!(out.status.success(), "guest git {:?}", args.first());
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    fn exec(&self, args: &[&str]) -> bool {
        Command::new(INCUS)
            .args(["--project", &self.project, "exec", &self.name, "--"])
            .args(args)
            .status()
            .expect("incus")
            .success()
    }
}

/// The real `at` comparison: `ORBIT_GIT_AT_PROOF=<project>/<instance>/<user>` names a running Incus instance whose user
/// has `/usr/bin/git`. The test makes a bare repository under `/tmp` there with remote-tracking refs, a symbolic
/// `origin/HEAD` among them, pages `reachable` with `at` from `skip: 0`, compares it with main's own `rev-list` run in
/// the same instance, and removes the repository.
#[test]
#[ignore = "needs a running Incus instance: ORBIT_GIT_AT_PROOF=<project>/<instance>/<user>"]
#[expect(
    clippy::too_many_lines,
    reason = "one guest repository, main's call in it, and the pages read with at"
)]
fn reachable_pages_with_at_as_main_rev_list_inside_an_incus_instance() {
    use std::fmt::Write as _;
    let proof = std::env::var("ORBIT_GIT_AT_PROOF").expect("ORBIT_GIT_AT_PROOF");
    let [project, name, user]: [&str; 3] = proof
        .split('/')
        .collect::<Vec<_>>()
        .try_into()
        .expect("<project>/<instance>/<user>");
    let guest = Guest {
        project: project.to_owned(),
        name: name.to_owned(),
        user: user.to_owned(),
        repository: format!("/tmp/orbit-git-at-reachable-{}", std::process::id()),
    };
    assert!(guest.exec(&[
        RUNUSER,
        "-u",
        user,
        "--",
        GIT,
        "init",
        "--quiet",
        "--bare",
        &guest.repository
    ]));
    // 6,000 commits on main and 200 one-commit side branches, as `graph` makes them on the Node.
    let (length, sides) = (6000, 200);
    let mut stream = String::new();
    for mark in 1..=length {
        let _ = write!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\n"
        );
        if mark > 1 {
            let _ = writeln!(stream, "from :{}", mark - 1);
        }
        stream.push('\n');
    }
    for side in 0..sides {
        let mark = length + 1 + side;
        let _ = write!(
            stream,
            "commit refs/heads/side-{side}\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\nfrom :{}\n\n",
            1 + side % length
        );
    }
    guest.git(&["fast-import", "--quiet"], Some(&stream));
    let chain: Vec<String> = guest
        .git(&["rev-list", "--reverse", "refs/heads/main"], None)
        .lines()
        .map(str::to_owned)
        .collect();
    let side_ids: Vec<String> = (0..sides)
        .map(|side| guest.git(&["rev-parse", &format!("refs/heads/side-{side}")], None))
        .collect();
    guest.git(
        &["update-ref", "refs/remotes/origin/main", &chain[499]],
        None,
    );
    guest.git(
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
        None,
    );
    guest.git(
        &["update-ref", "refs/remotes/upstream/x", &side_ids[150]],
        None,
    );
    let main_lost = |tips: &[String], negatives: &[String]| -> Vec<String> {
        let mut args = vec!["rev-list", "--ignore-missing"];
        args.extend(tips.iter().map(String::as_str));
        args.extend(["--not", "--remotes"]);
        args.extend(negatives.iter().map(String::as_str));
        guest.git(&args, None).lines().map(str::to_owned).collect()
    };
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let tips: Vec<String> = [chain[5999].clone(), missing.clone()]
        .into_iter()
        .chain(side_ids.iter().cloned())
        .collect();
    let negatives = vec![side_ids[1].clone(), missing.clone()];
    let lost = main_lost(&tips, &negatives);
    // Main's tips of a work read, every branch's object sorted, here 201, and 101 negatives, sent as `tips_refs` and a blob.
    let heads: Vec<String> = guest
        .git(
            &["for-each-ref", "--format=%(objectname)", "refs/heads"],
            None,
        )
        .lines()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let many: Vec<String> = side_ids[..100]
        .iter()
        .cloned()
        .chain([missing.clone()])
        .collect();
    let branch_lost = main_lost(&heads, &many);
    let empty = main_lost(
        &[chain[100].clone(), side_ids[150].clone(), missing.clone()],
        &[],
    );
    let s = scratch();
    let at = json!({"instance": {"project": project, "name": name}, "user": user});
    let ask = |queries: serde_json::Value| -> serde_json::Value {
        let answered = history_read(
            &s.system,
            &json!({"repository": guest.repository, "budget_ms": 10_000, "at": at, "queries": queries}),
        )
        .map(|answer| serde_json::to_value(answer).expect("json"))
        .expect("history");
        assert!(read::embedded(&answered) <= read::ANSWER_BYTES);
        answered
    };
    let (ids, pages) = paged(HELD, |skip| {
        ask(json!([{"reachable": {"tips": tips, "not": negatives, "not_remotes": true, "skip": skip}}]))["answers"][0].clone()
    });
    let not = blob_of(&s, &json!(many));
    let (branch_ids, branch_pages) = paged(HELD, |skip| {
        ask(json!([{"reachable": {"tips": [], "tips_refs": ["heads"], "not": not, "not_remotes": true, "skip": skip}}]))["answers"][0].clone()
    });
    let emptied = ask(
        json!([{"reachable": {"tips": [chain[100], side_ids[150], missing], "not": [], "not_remotes": true, "skip": 0}}]),
    );
    assert!(guest.exec(&["rm", "-rf", &guest.repository]));
    println!(
        "at {project}/{name} as {user}: main lost {}, paged {} in {pages} pages; from {} branches main lost {}, paged {} in {branch_pages} pages; empty {}",
        lost.len(),
        ids.len(),
        heads.len(),
        branch_lost.len(),
        branch_ids.len(),
        empty.len()
    );
    assert!(branch_lost.len() > HELD, "{}", branch_lost.len());
    assert_eq!(
        branch_ids,
        branch_lost[..HELD],
        "tips_refs pages are main's first 5,000, in order"
    );
    assert!(lost.len() > HELD, "{}", lost.len());
    assert_eq!(
        ids,
        lost[..HELD],
        "the paged ids are main's first 5,000, in order"
    );
    assert_eq!(empty, Vec::<String>::new());
    assert_eq!(
        emptied,
        json!({"answers": [{"commits": [], "truncated": false, "next_skip": 0}]})
    );
}
