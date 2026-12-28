use laravel::http::client;
use orbit_hub_test_support::github::{TEST_KEY, store_app};
use serde_json::{Value, json};

use super::super::DEFAULT_CHECK;
use super::*;

const API: &str = "https://api.github.com";

fn sha(n: u64) -> String {
    format!("{n:040x}")
}

/// A commit of the fake main: commit `n`'s first parent is `n - 1`.
struct Pushed {
    commit: u64,
    /// The recorded plan: the commit main was at before, and what each commit since needs, releases and other runtimes
    /// in one list.
    plan: Option<(u64, Vec<(u64, Names)>)>,
    green: bool,
}

type Names = &'static [&'static str];

/// Commit `commit`, with a plan that gives every commit after its base the same needs.
fn pushed(commit: u64, plan: Option<(u64, Names)>) -> Pushed {
    Pushed {
        commit,
        plan: plan.map(|(base, names)| (base, (base + 1..=commit).map(|n| (n, names)).collect())),
        green: true,
    }
}

/// A merge queue batch on `base`: one commit after another, and the last one carries the plan of them all.
fn batch(base: u64, needs: &[Names]) -> Vec<Pushed> {
    let commits: Vec<_> = (base + 1..).zip(needs.iter().copied()).collect();
    let tip = base + needs.len() as u64;
    let mut pushed: Vec<_> = (base + 1..tip).map(|n| pushed(n, None)).collect();
    pushed.push(Pushed {
        commit: tip,
        plan: Some((base, commits)),
        green: true,
    });
    pushed
}

/// GitHub with main at the last of `main`, over commit 1. builds-main is not faked: reading it fails the test.
fn github(main: &[Pushed]) -> client::HttpFake {
    let mut rows: Vec<Value> = main
        .iter()
        .map(|c| json!({"sha": sha(c.commit), "parents": [{"sha": sha(c.commit - 1)}]}))
        .collect();
    rows.reverse();
    rows.push(json!({"sha": sha(1), "parents": []}));
    let mut http = client::fake()
        .with("*/repos/a/shop/installation", json!({"id": 5}))
        .with(
            "*/app/installations/5/access_tokens",
            json!({
                "token": "fixture",
                "permissions": {"contents": "read", "checks": "read"},
                "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
            }),
        )
        .with("*/repos/a/shop/commits?*", json!(rows));
    for c in main {
        let run = |id: u64, name: &str, green: bool| {
            json!({"id": id, "name": name, "app": {"slug": "github-actions"}, "head_sha": sha(c.commit),
                   "status": "completed", "conclusion": if green { "success" } else { "failure" }})
        };
        let mut runs = vec![run(c.commit + 500, DEFAULT_CHECK, true)];
        if let Some((base, commits)) = &c.plan {
            runs.push(run(c.commit, LINUX_CHECK, c.green));
            let commits: Vec<_> = commits
                .iter()
                .map(|(commit, names)| {
                    let (releases, other): (Vec<&str>, Vec<&str>) = names
                        .iter()
                        .copied()
                        .partition(|name| name.starts_with("orbit-") && !name.contains("darwin"));
                    json!({"sha": sha(*commit), "releases": releases, "other_runtimes": other})
                })
                .collect();
            let plan = json!({"base": sha(*base), "commits": commits}).to_string();
            http = http.with(
                &format!("*/check-runs/{}/annotations?*", c.commit),
                json!([
                    {"title": "", "message": "a runner notice"},
                    {"title": TITLE, "message": plan},
                ]),
            );
        }
        http = http.with(
            &format!("*/commits/{}/check-runs?*", sha(c.commit)),
            json!({"total_count": runs.len(), "check_runs": runs}),
        );
    }
    http.prevent_stray_requests()
}

async fn deployed(main: &[Pushed]) -> String {
    let _http = github(main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    settings.deployed_through(API, &sha(1)).await.unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn pushes_that_need_no_hub_are_deployed_up_to_the_first_that_does() {
    store_app(TEST_KEY).await;
    let hub: &[&str] = &["orbit-hub"];
    let dns: &[&str] = &["orbit-dns"];
    let bus: &[&str] = &["orbit-bus"];
    let agent: &[&str] = &["orbit-agent"];

    assert_eq!(deployed(&[]).await, sha(1));
    // Docs, then an Agent, which each merge answers for itself.
    let main = [pushed(2, Some((1, &[]))), pushed(3, Some((2, agent)))];
    assert_eq!(deployed(&main).await, sha(3));
    for needed in [hub, dns, bus] {
        let main = [
            pushed(2, Some((1, &[]))),
            pushed(3, Some((2, needed))),
            pushed(4, Some((3, &[]))),
        ];
        assert_eq!(deployed(&main).await, sha(2), "{needed:?}");
    }
    // A red push still needs its Hub; a red one that needs none is covered by the next green one.
    let red = |needs| Pushed {
        green: false,
        ..pushed(2, Some((1, needs)))
    };
    let main = [red(hub), pushed(3, Some((2, &[])))];
    assert_eq!(deployed(&main).await, sha(1));
    assert_eq!(deployed(&[red(&[])]).await, sha(1));
    let main = [red(&[]), pushed(3, Some((2, &[])))];
    assert_eq!(deployed(&main).await, sha(3));
    // Two commits in one push share the last one's plan.
    let main = [pushed(2, None), pushed(3, Some((1, &[])))];
    assert_eq!(deployed(&main).await, sha(3));
}

/// Commit 2 needed a Hub that was never deployed. Its checks are still green, and builds-main dropped its pair long ago
/// ([`github`] fakes no assets, so nothing could tell from them). It is not deployed, and neither is anything after it.
#[laravel::test(app = crate::app::testing)]
async fn an_undeployed_hub_whose_build_aged_out_is_never_credited() {
    store_app(TEST_KEY).await;
    let main = [
        pushed(2, Some((1, &["orbit-hub", "orbit-agent"]))),
        pushed(3, Some((2, &[]))),
    ];
    assert_eq!(deployed(&main).await, sha(1));

    // Without a readable plan the same commit is unknown, and that ends the walk as well.
    let main = [pushed(2, None), pushed(3, Some((2, &[])))];
    assert_eq!(deployed(&main).await, sha(1));
}

#[laravel::test(app = crate::app::testing)]
async fn a_merge_needs_what_its_own_push_planned() {
    store_app(TEST_KEY).await;
    let main = [
        pushed(2, Some((1, &["orbit-agent"]))),
        pushed(3, None),
        pushed(4, Some((2, &["orbit-hub", "orbit-bus"]))),
        pushed(5, None),
        pushed(6, Some((5, &[]))),
    ];
    let _http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let needs = async |n| settings.needs(API, &sha(n)).await.unwrap();
    let agent = Needs {
        agent: true,
        ..Needs::default()
    };
    let hub = Needs {
        hub: true,
        server: true,
        ..Needs::default()
    };
    assert_eq!(needs(2).await, Some(agent));
    assert_eq!(needs(2).await, Some(agent), "from memory");
    assert_eq!(needs(4).await, Some(hub));
    assert_eq!(needs(3).await, Some(hub), "landed in commit 4's push");
    assert_eq!(needs(5).await, None, "commit 6's push starts after it");
    assert_eq!(needs(6).await, Some(Needs::default()));
}

/// Docs and tests change no runtime. The Conn Server and the Apple apps are runtimes nothing here deploys: a push that
/// changed one, alone or beside a Hub or Agent, says so, and never holds back a later push that did not.
#[laravel::test(app = crate::app::testing)]
async fn another_runtime_marks_its_own_push_and_no_later_one() {
    store_app(TEST_KEY).await;
    let main = [
        pushed(2, Some((1, &[]))),
        pushed(3, Some((2, &["conn-server-linux-x86_64"]))),
        pushed(
            4,
            Some((3, &["conn-darwin-arm64", "remote-control-darwin-arm64"])),
        ),
        pushed(5, Some((4, &["orbit-agent", "orbit-darwin-arm64"]))),
        pushed(6, Some((5, &["uncertain"]))),
        pushed(7, Some((6, &[]))),
        pushed(8, Some((7, &["orbit-hub", "conn-server-linux-x86_64"]))),
        pushed(9, Some((8, &["orbit-agent"]))),
    ];
    assert_eq!(deployed(&main[..6]).await, sha(7));
    assert_eq!(deployed(&main).await, sha(7), "only the Hub ends the walk");

    let _http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let none = Needs::default();
    let other = Needs {
        other: true,
        ..none
    };
    for (commit, needs) in [
        (2, none),
        (3, other),
        (4, other),
        (
            5,
            Needs {
                agent: true,
                ..other
            },
        ),
        (6, other),
        (7, none),
        (8, Needs { hub: true, ..other }),
        // Its macOS build belongs to the Agent, so CI names no other runtime.
        (
            9,
            Needs {
                agent: true,
                ..none
            },
        ),
    ] {
        let found = settings.needs(API, &sha(commit)).await.unwrap();
        assert_eq!(found, Some(needs), "commit {commit}");
    }
}

/// One batch of three pull requests. Each is credited, or not, for what it changed itself.
#[laravel::test(app = crate::app::testing)]
async fn a_batch_answers_for_each_of_its_merges_alone() {
    store_app(TEST_KEY).await;
    let conn: Names = &["conn-server-linux-x86_64"];
    let none = Needs::default();
    let other = Needs {
        other: true,
        ..none
    };
    let hub = Needs { hub: true, ..none };

    // Docs, Conn Server, docs: nothing needs a Hub, so main is deployed up to the end of the batch.
    let mut main = batch(1, &[&[], conn, &[]]);
    main.push(pushed(5, Some((4, &[]))));
    assert_eq!(deployed(&main).await, sha(5));
    let http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let needs = async |n| settings.needs(API, &sha(n)).await.unwrap();
    assert_eq!(needs(2).await, Some(none), "docs beside a Conn Server");
    let sent = http.recorded().len();
    for (commit, expected) in [(2, none), (3, other), (4, none)] {
        assert_eq!(needs(commit).await, Some(expected), "commit {commit}");
    }
    assert_eq!(http.recorded().len(), sent, "one read tells of them all");

    // A Hub anywhere in the batch holds the whole push back, but not the credit of the others.
    for needed in [&["orbit-hub"][..], &["orbit-dns"][..], &["orbit-bus"][..]] {
        for main in [batch(1, &[needed, conn]), batch(1, &[conn, needed])] {
            assert_eq!(deployed(&main).await, sha(1), "{needed:?}");
        }
    }
    let _http = github(&batch(1, &[&["orbit-hub"], conn, &["orbit-hub"]]));
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let needs = async |n| settings.needs(API, &sha(n)).await.unwrap();
    for (commit, expected) in [(2, hub), (3, other), (4, hub)] {
        assert_eq!(needs(commit).await, Some(expected), "commit {commit}");
    }
}

/// A plan that leaves out a commit of its push, or names another one, explains nothing.
#[laravel::test(app = crate::app::testing)]
async fn a_plan_must_name_exactly_the_commits_of_its_push() {
    store_app(TEST_KEY).await;
    let none: Names = &[];
    for commits in [
        vec![(3, none)],
        vec![(9, none), (3, none)],
        vec![(2, none), (2, none), (3, none)],
    ] {
        let mut main = batch(1, &[none, none]);
        main[1].plan = Some((1, commits.clone()));
        assert_eq!(deployed(&main).await, sha(1), "{commits:?}");
    }
    assert_eq!(deployed(&batch(1, &[none, none])).await, sha(3));
}

/// Later wakes read nothing of a batch again: neither its plan, nor its commits that have none of their own.
#[laravel::test(app = crate::app::testing)]
async fn a_batch_is_looked_up_once_for_every_wake() {
    store_app(TEST_KEY).await;
    let main = batch(1, &[&[], &["conn-server-linux-x86_64"], &[]]);
    let http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let lookups = || settings.memory().window().1;
    for _ in 0..5 {
        let head = settings.deployed_through(API, &sha(1)).await.unwrap();
        assert_eq!(head, sha(4));
        assert_eq!(lookups(), 3, "one for each commit, once");
    }
    let sent = http.recorded().len();
    for commit in 2..=4 {
        assert!(settings.needs(API, &sha(commit)).await.unwrap().is_some());
    }
    assert_eq!(http.recorded().len(), sent);
}

/// Both ways to a plan spend one budget, and both stop where it ends with what they know.
#[laravel::test(app = crate::app::testing)]
async fn every_lookup_counts_against_one_budget() {
    store_app(TEST_KEY).await;
    let main: Vec<_> = (2..=9).map(|n| pushed(n, Some((n - 1, &[])))).collect();
    let http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let lookups = || settings.memory().window().1;
    let spent = |count| settings.memory().lookups = Some((Instant::now(), count));

    assert!(settings.needs(API, &sha(9)).await.unwrap().is_some());
    assert_eq!(lookups(), 1);
    // Three are left: the walk gets three commits further and no more.
    spent(LOOKUPS - 3);
    let walk = async || settings.deployed_through(API, &sha(1)).await.unwrap();
    assert_eq!(walk().await, sha(4));
    assert_eq!(lookups(), LOOKUPS);
    let annotations = || {
        let sent = http.recorded();
        let read = sent
            .iter()
            .filter(|(request, _)| request.url().contains("/annotations"));
        read.count()
    };
    assert_eq!(annotations(), 4);
    // Nothing is left for either. What is known still answers.
    assert_eq!(walk().await, sha(4));
    let sent = http.recorded().len();
    assert_eq!(settings.needs(API, &sha(5)).await.unwrap(), None);
    assert_eq!(
        settings.needs(API, &sha(3)).await.unwrap(),
        Some(Needs::default())
    );
    assert_eq!(http.recorded().len(), sent);
    assert_eq!((annotations(), lookups()), (4, LOOKUPS));
    // The next window takes the walk to the end.
    settings.memory().lookups = Some((Instant::now() - LOOKUP_WINDOW, LOOKUPS));
    assert_eq!(walk().await, sha(9));
    assert_eq!(lookups(), 4, "commit 9 was known");
}

/// Undeployed merges are asked about in every report. Known ones cost nothing, unknown ones are left alone for a while,
/// and the rest are learnt a few at a time.
#[laravel::test(app = crate::app::testing)]
async fn asking_again_never_spends_the_rate_limit() {
    store_app(TEST_KEY).await;
    let mut main = vec![
        pushed(2, None),
        pushed(3, Some((2, &["conn-server-linux-x86_64"]))),
    ];
    main.extend((4..=12).map(|n| pushed(n, Some((n - 1, &[])))));
    let http = github(&main);
    let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
    let needs = async |n| settings.needs(API, &sha(n)).await.unwrap();
    assert!(needs(3).await.unwrap().other);
    assert_eq!(needs(2).await, None);
    let sent = http.recorded().len();
    for _ in 0..100 {
        assert!(needs(3).await.unwrap().other);
        assert_eq!(needs(2).await, None);
    }
    assert_eq!(http.recorded().len(), sent);

    // Two were looked up above. Past the limit the answer is "not known yet", until the next window.
    settings.memory().lookups = Some((Instant::now(), LOOKUPS));
    assert_eq!(needs(4).await, None);
    assert_eq!(http.recorded().len(), sent);
    settings.memory().lookups = Some((Instant::now() - LOOKUP_WINDOW, LOOKUPS));
    assert_eq!(needs(4).await, Some(Needs::default()));
}

#[test]
fn only_a_whole_plan_of_known_binaries_counts() {
    let (base, tip) = (sha(1), sha(3));
    let plan = |message: Value| Plan::parse(&message.to_string(), &tip);
    let with = |commits: Value| plan(json!({"base": base, "commits": commits}));
    let entry = |n, releases: Value, other: Value| json!({"sha": sha(n), "releases": releases, "other_runtimes": other});
    let last = entry(3, json!([]), json!([]));
    let agent = Needs {
        agent: true,
        ..Needs::default()
    };
    assert_eq!(
        with(json!([entry(2, json!(["orbit-agent"]), json!([])), last]))
            .unwrap()
            .commits,
        [(sha(2), agent), (sha(3), Needs::default())]
    );
    for broken in [
        json!([]),
        json!({}),
        json!([entry(2, json!([]), json!([]))]),
        json!([last, entry(2, json!([]), json!([]))]),
        json!([entry(3, json!(["orbit-new"]), json!([]))]),
        json!([entry(3, json!("orbit-hub"), json!([]))]),
        json!([{"sha": "main", "releases": [], "other_runtimes": []}, last]),
        // Without the list nobody said that no other runtime changed.
        json!([{"sha": sha(3), "releases": []}]),
        json!([entry(3, json!([]), json!(null))]),
    ] {
        assert_eq!(with(broken.clone()), None, "{broken}");
    }
    assert_eq!(plan(json!({"base": "main", "commits": [last]})), None);
    assert_eq!(plan(json!({"commits": [last]})), None);
    // The form without commits, which never reached main.
    let old = json!({"base": base, "releases": [], "other_runtimes": []});
    assert_eq!(plan(old), None);
}

/// The workflow writes what [`Plan::parse`] reads, under the title it looks for.
#[test]
fn the_workflow_records_the_plan_under_this_title() {
    let workflow = include_str!("../../../../../../.github/workflows/ci.yml");
    assert!(workflow.contains(&format!("::notice title={TITLE}::")));
}
