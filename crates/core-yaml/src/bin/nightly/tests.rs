use super::*;
use orbit_core_yaml::SOURCE;

#[derive(Default)]
struct Fake {
    updates: Vec<(&'static str, String)>,
    rust_failure: bool,
    events: Vec<String>,
    fail: Option<Proof>,
    omit: Option<Proof>,
    stale_sha: bool,
    proofs: BTreeSet<Proof>,
    report: String,
}

impl Backend for Fake {
    fn newer(&mut self, name: &str, pin: &Package) -> Result<Option<Package>> {
        ensure!(
            !matches!(
                name,
                "claude-code" | "codex" | "agy" | "grok" | "ai-router" | "models"
            ),
            "unattended provider lookup"
        );
        Ok(self
            .updates
            .iter()
            .find(|(package, _)| *package == name)
            .map(|(_, version)| {
                let mut candidate = pin.clone();
                candidate.version = Some(version.clone());
                candidate
            }))
    }

    fn publish(&mut self, recipe: &Recipe) -> Result<String> {
        self.events.push("publish".into());
        for (name, version) in &self.updates {
            ensure!(
                recipe.packages[*name].version.as_deref() == Some(version.as_str()),
                "wrong candidate version"
            );
        }
        Ok("candidate".into())
    }

    fn prove(&mut self, commit: &str, proofs: &BTreeSet<Proof>) -> Result<ProofReceipt> {
        ensure!(commit == "candidate", "wrong proof commit");
        self.events.push("prove".into());
        self.proofs = proofs.clone();
        Ok(ProofReceipt {
            commit: if self.stale_sha { "stale" } else { commit }.into(),
            instance: "task-1".into(),
            results: proofs
                .iter()
                .copied()
                .filter(|proof| Some(*proof) != self.omit)
                .map(|proof| ProofResult {
                    proof,
                    passed: Some(proof) != self.fail,
                    log: "test failure output".into(),
                })
                .collect(),
        })
    }

    fn verify_rust(&mut self, commit: &str) -> Result<()> {
        ensure!(commit == "candidate", "wrong Rust verification commit");
        self.events.push("verify Rust".into());
        ensure!(!self.rust_failure, "workspace test failed");
        Ok(())
    }

    fn open_pr(&mut self, report: &str, outcome: Outcome) -> Result<String> {
        self.report = report.into();
        self.events.push(format!("open {outcome:?}"));
        Ok("pr".into())
    }

    fn merge(&mut self, pr: &str, commit: &str) -> Result<()> {
        ensure!((pr, commit) == ("pr", "candidate"), "wrong merge target");
        self.events.push("merge".into());
        Ok(())
    }
}

#[test]
fn up_to_date_older_and_prerelease_candidates_exit_cleanly() {
    let mut fake = Fake {
        updates: vec![
            ("caddy", current("caddy").to_string()),
            ("node", "0.0.0".into()),
            ("vp", format!("{}-rc.1", next_patch("vp"))),
        ],
        ..Fake::default()
    };
    let mut recipe = Recipe::parse(SOURCE).unwrap();
    assert_eq!(run(&mut recipe, &mut fake).unwrap(), None);
    assert_eq!(recipe, Recipe::parse(SOURCE).unwrap());
    assert_eq!(fake.events, Vec::<String>::new());
}

#[test]
fn changed_pins_select_exact_union_and_green_merges() {
    let mut fake = Fake {
        updates: ["caddy", "node", "vp"]
            .map(|name| (name, next_patch(name)))
            .into(),
        ..Fake::default()
    };
    assert_eq!(
        run(&mut Recipe::parse(SOURCE).unwrap(), &mut fake).unwrap(),
        Some(Outcome::Passed)
    );
    assert_eq!(
        fake.events,
        ["publish", "prove", "verify Rust", "open Passed", "merge"]
    );
    assert_eq!(
        fake.proofs,
        BTreeSet::from([
            Proof::NodeConvergence,
            Proof::Doctor,
            Proof::IngressTlsRouting,
            Proof::ViteStore,
            Proof::JsDeploy,
        ])
    );
    assert!(
        fake.report
            .contains(&format!("{} → {}", current("caddy"), next_patch("caddy")))
    );
}

#[test]
fn failed_proof_opens_draft_with_log() {
    let mut fake = Fake {
        updates: vec![("composer", next_patch("composer"))],
        fail: Some(Proof::PhpRuntime),
        ..Fake::default()
    };
    assert_eq!(
        run(&mut Recipe::parse(SOURCE).unwrap(), &mut fake).unwrap(),
        Some(Outcome::Failed)
    );
    assert_eq!(fake.events, ["publish", "prove", "open Failed"]);
    assert!(fake.report.contains("\"php-runtime\" failed"));
    assert!(fake.report.contains("test failure output"));
}

#[test]
fn incomplete_or_stale_receipt_cannot_merge() {
    for stale_sha in [false, true] {
        let mut fake = Fake {
            updates: vec![("composer", next_patch("composer"))],
            stale_sha,
            omit: (!stale_sha).then_some(Proof::Doctor),
            ..Fake::default()
        };
        assert_eq!(
            run(&mut Recipe::parse(SOURCE).unwrap(), &mut fake).unwrap(),
            Some(Outcome::Failed)
        );
        assert_eq!(fake.events, ["publish", "prove", "open Failed"]);
    }
}

#[test]
fn candidate_rewrite_changes_only_the_selected_package_pin() {
    let source = SOURCE;
    let mut recipe = Recipe::parse(source).unwrap();
    let pin = recipe.packages.get_mut("caddy").unwrap();
    let old = current("caddy").to_string();
    let new = next_patch("caddy");
    pin.version = Some(new.clone());
    let artifact = pin.artifacts.get_mut("CADDY_DEB").unwrap();
    artifact.url = artifact.url.replace(&old, &new);
    artifact.sha256 = "a".repeat(64);

    let result = github::update_yaml(source, &recipe).unwrap();
    assert_eq!(Recipe::parse(&result).unwrap(), recipe);
    let unchanged = |text: &str| {
        text.lines()
            .skip_while(|line| *line != "  php:")
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(unchanged(&result), unchanged(source));
    let comments = |text: &str| {
        text.lines()
            .filter(|line| line.trim_start().starts_with('#'))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(comments(&result), comments(source));
}

fn current(name: &str) -> Version {
    Recipe::parse(SOURCE).unwrap().packages[name]
        .version
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn next_patch(name: &str) -> String {
    let current = current(name);
    Version::new(current.major, current.minor, current.patch + 1).to_string()
}

#[test]
fn rust_failure_after_green_proofs_opens_draft_without_merging() {
    let mut fake = Fake {
        updates: vec![("composer", next_patch("composer"))],
        rust_failure: true,
        ..Fake::default()
    };
    assert_eq!(
        run(&mut Recipe::parse(SOURCE).unwrap(), &mut fake).unwrap(),
        Some(Outcome::Failed)
    );
    assert_eq!(
        fake.events,
        ["publish", "prove", "verify Rust", "open Failed"]
    );
    assert!(fake.report.contains("workspace test failed"));
}

#[test]
fn pre_one_releases_allow_patch_bumps_only() {
    let current = Version::new(0, 7, 2);
    assert!(releases::allowed_upgrade(&current, &Version::new(0, 7, 3)));
    assert!(!releases::allowed_upgrade(&current, &Version::new(0, 8, 0)));
}

#[test]
fn providers_never_enter_the_single_asset_update_path() {
    let original = Recipe::parse(SOURCE).unwrap();
    let mut recipe = original.clone();
    let mut fake = Fake::default();
    assert_eq!(run(&mut recipe, &mut fake).unwrap(), None);
    assert_eq!(fake.events, Vec::<String>::new());

    fake.updates.push(("composer", next_patch("composer")));
    assert_eq!(run(&mut recipe, &mut fake).unwrap(), Some(Outcome::Passed));
    for name in ["claude-code", "codex", "agy", "grok"] {
        assert_eq!(recipe.packages[name], original.packages[name]);
    }
    assert!(fake.report.contains("composer"));
    assert!(!fake.proofs.contains(&Proof::AgentExecution));
}

/// The AI Router and the approved models move only with a provider audit, like the four CLIs.
#[test]
fn the_ai_router_and_approved_models_never_change_overnight() {
    let original = Recipe::parse(SOURCE).unwrap();
    let mut recipe = original.clone();
    let mut fake = Fake {
        updates: ["caddy", "composer", "mailpit"]
            .map(|name| (name, next_patch(name)))
            .into(),
        ..Fake::default()
    };
    assert_eq!(run(&mut recipe, &mut fake).unwrap(), Some(Outcome::Passed));
    assert_eq!(recipe.approved, original.approved);
    assert!(!fake.report.contains("ai-router") && !fake.report.contains("CLIProxyAPI"));

    // The file the nightly publishes keeps the approved section byte for byte.
    for name in ["caddy", "composer", "mailpit"] {
        let pin = recipe.packages.get_mut(name).unwrap();
        for artifact in pin.artifacts.values_mut() {
            artifact.sha256 = "b".repeat(64);
        }
    }
    let result = github::update_yaml(SOURCE, &recipe).unwrap();
    assert_eq!(Recipe::parse(&result).unwrap(), recipe);
    let approved = |text: &str| text.split_once("\npackages:\n").unwrap().0.to_owned();
    assert_eq!(approved(&result), approved(SOURCE));
    assert_ne!(result, SOURCE);
}
