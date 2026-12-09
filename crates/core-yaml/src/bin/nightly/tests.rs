use super::*;
use orbit_core_yaml::SOURCE;

#[derive(Default)]
struct Fake {
    updates: Vec<(&'static str, &'static str)>,
    events: Vec<String>,
    fail: Option<Proof>,
    omit: Option<Proof>,
    stale_sha: bool,
    proofs: BTreeSet<Proof>,
    report: String,
}

impl Backend for Fake {
    fn newer(&mut self, name: &str, pin: &Package) -> Result<Option<Package>> {
        Ok(self
            .updates
            .iter()
            .find(|(package, _)| *package == name)
            .map(|(_, version)| {
                let mut candidate = pin.clone();
                candidate.version = Some((*version).to_owned());
                candidate
            }))
    }

    fn publish(&mut self, recipe: &Recipe) -> Result<String> {
        self.events.push("publish".into());
        for (name, version) in &self.updates {
            ensure!(
                recipe.packages[*name].version.as_deref() == Some(*version),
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
            ("caddy", "2.11.7"),
            ("node", "23.1.0"),
            ("vp", "1.5.0-rc.1"),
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
        updates: vec![("caddy", "2.11.8"), ("node", "24.23.0"), ("vp", "1.5.0")],
        ..Fake::default()
    };
    assert_eq!(
        run(&mut Recipe::parse(SOURCE).unwrap(), &mut fake).unwrap(),
        Some(Outcome::Passed)
    );
    assert_eq!(fake.events, ["publish", "prove", "open Passed", "merge"]);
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
    assert!(fake.report.contains("2.11.7 → 2.11.8"));
}

#[test]
fn failed_proof_opens_draft_with_log() {
    let mut fake = Fake {
        updates: vec![("composer", "2.10.0")],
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
            updates: vec![("composer", "2.10.0")],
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
    let source = format!("# Preserve recipe comments.\n{SOURCE}");
    let mut recipe = Recipe::parse(&source).unwrap();
    let pin = recipe.packages.get_mut("caddy").unwrap();
    pin.version = Some("2.11.8".to_owned());
    let artifact = pin.artifacts.get_mut("CADDY_DEB").unwrap();
    artifact.url = artifact.url.replace("2.11.7", "2.11.8");
    artifact.sha256 = "a".repeat(64);

    let result = github::update_yaml(&source, &recipe).unwrap();
    assert_eq!(Recipe::parse(&result).unwrap(), recipe);
    let unchanged = |text: &str| {
        text.lines()
            .skip_while(|line| *line != "  php:")
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(unchanged(&result), unchanged(&source));
    assert!(result.starts_with("# Preserve recipe comments."));
}
