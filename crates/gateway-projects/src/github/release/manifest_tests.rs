use super::*;
use serde_json::json;

const REPO: &str = "hardimpactdev/orbit";
const S0: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
const S1: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
const S2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
const NEWER: &str = "d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3";
const TREE: &str = "e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4";
const STATION_WORKFLOW: &str = ".github/workflows/station-linux.yml";

fn recipe_digest() -> String {
    sha256_hex(b"packages:\n")
}

fn digest(label: &str) -> String {
    sha256_hex(label.as_bytes())
}

fn trust() -> Trust {
    Trust {
        repository: REPO.into(),
        workflow: CANDIDATE_WORKFLOW.into(),
        branch: BRANCH.into(),
    }
}

fn run(id: u64, attempt: u64) -> Value {
    json!({"repository": REPO, "workflow": CANDIDATE_WORKFLOW, "run_id": id, "run_attempt": attempt})
}

fn run_facts(id: u64, attempt: u64, path: &str, sha: &str) -> RunFacts {
    RunFacts {
        id,
        run_attempt: attempt,
        path: path.into(),
        event: "push".into(),
        head_branch: Some(BRANCH.into()),
        head_sha: sha.into(),
        status: Some("completed".into()),
        conclusion: Some("success".into()),
        repository: REPO.into(),
    }
}

/// An artifact entry built at `source` by `run_id` (the Linux Station by its external producer).
fn built(name: &str, version: &str, source: &str, run_id: u64, label: &str) -> Value {
    let (_, component, platform) = COMPONENTS.iter().find(|(id, ..)| *id == name).unwrap();
    let sha = digest(&format!("{name}-{label}"));
    let mut build = json!({"source_commit": source, "run_id": run_id, "run_attempt": 1});
    if name == "station-linux-x86_64" {
        build = json!({"source_commit": source, "run_id": run_id + 1000, "run_attempt": 1,
                       "workflow": STATION_WORKFLOW});
    }
    json!({
        "component": component, "platform": platform, "version": version,
        "ref": format!("https://github.com/{REPO}/releases/download/builds-main/{name}@sha256:{sha}"),
        "sha256": sha, "build": build,
    })
}

/// Passing evidence for `manifest`: one check per platform over its artifacts, and the baseline proofs.
fn evidence_for(manifest: &Value) -> Value {
    let artifacts = manifest["artifacts"].as_object().unwrap();
    let mut by_platform: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tested = Map::new();
    for (name, entry) in artifacts {
        let platform = entry["platform"].as_str().unwrap().to_owned();
        by_platform
            .entry(platform.clone())
            .or_default()
            .push(name.clone());
        tested.insert(
            name.clone(),
            json!({"sha256": entry["sha256"], "platform": platform}),
        );
    }
    let mut checks: Vec<Value> = by_platform
        .into_iter()
        .map(|(platform, names)| {
            json!({"name": format!("smoke-{platform}"), "platform": platform, "artifacts": names,
                   "result": "pass"})
        })
        .collect();
    for proof in BASELINE_PROOFS {
        checks.push(
            json!({"name": proof, "platform": NODE_PLATFORM, "roles": ["hub"], "result": "pass"}),
        );
    }
    json!({
        "schema": EVIDENCE_SCHEMA, "result": "pass", "source_commit": manifest["source_commit"],
        "run": manifest["provenance"], "recipe": manifest["recipe"], "artifacts": tested,
        "checks": checks,
    })
}

/// A manifest with its evidence bound by digest.
struct Fixture {
    manifest: Value,
    evidence: Value,
}

impl Fixture {
    fn bind(mut manifest: Value, evidence: Value) -> Self {
        manifest["evidence_sha256"] = json!(sha256_hex(&canonical(&evidence)));
        Self { manifest, evidence }
    }

    fn new(manifest: Value) -> Self {
        let evidence = evidence_for(&manifest);
        Self::bind(manifest, evidence)
    }

    /// Changes the manifest and rebinds fresh evidence, so only the change is under test.
    fn with(mut self, change: impl FnOnce(&mut Value)) -> Self {
        change(&mut self.manifest);
        Self::new(self.manifest)
    }

    fn bytes(&self) -> Vec<u8> {
        canonical(&self.manifest)
    }

    fn evidence_bytes(&self) -> Vec<u8> {
        canonical(&self.evidence)
    }
}

fn bootstrap() -> Fixture {
    let artifacts: Map<String, Value> = COMPONENTS
        .iter()
        .map(|(name, ..)| ((*name).to_owned(), built(name, "1.0.0", S0, 100, "v1")))
        .collect();
    Fixture::new(json!({
        "schema": MANIFEST_SCHEMA, "outcome": "candidate", "version": "1.0.0",
        "source_commit": S0, "source_tree": TREE, "bootstrap": true, "previous": null,
        "recipe": {"revision": S0, "path": RECIPE, "sha256": recipe_digest()},
        "artifacts": artifacts, "pending": {}, "provenance": run(100, 1), "evidence_sha256": "",
    }))
}

fn bootstrap_facts() -> SourceFacts {
    SourceFacts {
        source_tree: TREE.into(),
        source_on_branch: true,
        required_check_passed: true,
        recipe_at_source: Some(recipe_digest()),
        recipe_revision_is_ancestor: true,
        predecessor_is_ancestor: None,
        run: run_facts(100, 1, CANDIDATE_WORKFLOW, S0),
        external_runs: BTreeMap::from([(
            "station-linux-x86_64".to_owned(),
            run_facts(1100, 1, STATION_WORKFLOW, S0),
        )]),
    }
}

/// The successor of `promoted` at `source`: the Hub rebuilt by run `run_id`, the iPhone app newly
/// pending, everything else carried.
fn successor(promoted: &Fixture, source: &str, version: &str, run_id: u64) -> Fixture {
    let prior = &promoted.manifest;
    let mut artifacts = prior["artifacts"].clone();
    artifacts["hub-linux-x86_64"] = built("hub-linux-x86_64", version, source, run_id, version);
    Fixture::new(json!({
        "schema": MANIFEST_SCHEMA, "outcome": "candidate", "version": version,
        "source_commit": source, "source_tree": TREE, "bootstrap": false,
        "previous": {"manifest_sha256": sha256_hex(&promoted.bytes()), "version": prior["version"],
                     "source_commit": prior["source_commit"]},
        "recipe": prior["recipe"], "artifacts": artifacts,
        "pending": {"commander-ios-arm64": {"reason": "private-apple-build", "since_commit": source}},
        "provenance": run(run_id, 1), "evidence_sha256": "",
    }))
}

fn successor_facts(source: &str, run_id: u64) -> SourceFacts {
    SourceFacts {
        predecessor_is_ancestor: Some(true),
        run: run_facts(run_id, 1, CANDIDATE_WORKFLOW, source),
        external_runs: BTreeMap::new(),
        ..bootstrap_facts()
    }
}

fn check(
    candidate: &Fixture,
    promoted: Option<&Fixture>,
    facts: &SourceFacts,
) -> Verdict<VerifiedCandidate> {
    let bytes = candidate.bytes();
    let evidence = candidate.evidence_bytes();
    let promoted = promoted.map(Fixture::bytes);
    verify(Inputs {
        candidate: &bytes,
        evidence: &evidence,
        promoted: promoted.as_deref(),
        trust: &trust(),
        facts,
    })
}

fn refusal(result: Verdict<VerifiedCandidate>) -> Refusal {
    match result {
        Ok(_) => panic!("the candidate was accepted"),
        Err(error) => error.refusal,
    }
}

#[test]
fn a_bootstrap_is_accepted_only_while_the_hub_holds_no_promotion() {
    let first = bootstrap();
    let verified = check(&first, None, &bootstrap_facts()).unwrap();
    assert!(verified.bootstrap);
    assert_eq!(verified.previous_sha256, None);
    assert_eq!(verified.sha256, sha256_hex(&first.bytes()));
    assert!(
        verified
            .artifacts
            .values()
            .all(|a| a.origin == Origin::Built)
    );

    // Once a promotion exists, another bootstrap would discard its baseline.
    let again = bootstrap().with(|m| m["version"] = json!("1.0.1"));
    assert_eq!(
        refusal(check(&again, Some(&first), &successor_facts(S0, 100))),
        Refusal::Predecessor
    );
    // And a successor with no promotion to follow is refused too.
    let next = successor(&first, S1, "1.0.1", 101);
    assert_eq!(
        refusal(check(&next, None, &successor_facts(S1, 101))),
        Refusal::Predecessor
    );
}

#[test]
fn a_successor_carries_unaffected_entries_and_never_presents_pending_as_built() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    let verified = check(&next, Some(&first), &successor_facts(S1, 101)).unwrap();
    assert_eq!(verified.previous_sha256, Some(sha256_hex(&first.bytes())));
    let hub = &verified.artifacts["hub-linux-x86_64"];
    assert_eq!((hub.origin, hub.built_at.as_str()), (Origin::Built, S1));
    let ios = &verified.artifacts["commander-ios-arm64"];
    assert_eq!(ios.origin, Origin::Pending);
    assert_eq!(ios.built_at, S0, "a pending entry keeps the promoted build");
    assert_eq!(
        verified.artifacts["dns-linux-x86_64"].origin,
        Origin::Carried
    );
    assert_eq!(
        verified.pending["commander-ios-arm64"],
        ("private-apple-build".to_owned(), S1.to_owned())
    );

    // The pending artifact stays pending, from the same commit, until a candidate builds it.
    let third = successor(&next, S2, "1.0.2", 102).with(|m| {
        m["pending"]["commander-ios-arm64"]["since_commit"] = json!(S1);
    });
    let verified = check(&third, Some(&next), &successor_facts(S2, 102)).unwrap();
    assert_eq!(
        verified.artifacts["commander-ios-arm64"].origin,
        Origin::Pending
    );
    // Its build clears it.
    let built_ios = successor(&next, S2, "1.0.2", 102).with(|m| {
        m["pending"] = json!({});
        m["artifacts"]["commander-ios-arm64"] =
            built("commander-ios-arm64", "1.0.2", S2, 102, "ios");
    });
    let verified = check(&built_ios, Some(&next), &successor_facts(S2, 102)).unwrap();
    assert_eq!(
        verified.artifacts["commander-ios-arm64"].origin,
        Origin::Built
    );
}

fn harmonize(manifest: &mut Value) {
    for (old, new, component) in [
        ("commander-darwin-arm64", "conn-darwin-arm64", "conn"),
        ("commander-ios-arm64", "conn-ios-arm64", "conn"),
        (
            "station-darwin-arm64",
            "conn-server-darwin-arm64",
            "conn-server",
        ),
        (
            "station-linux-x86_64",
            "conn-server-linux-x86_64",
            "conn-server",
        ),
        ("technician-darwin-arm64", "agent-darwin-arm64", "agent"),
        ("technician-linux-x86_64", "agent-linux-x86_64", "agent"),
    ] {
        let artifacts = manifest["artifacts"].as_object_mut().unwrap();
        let mut entry = artifacts.remove(old).unwrap();
        entry["component"] = json!(component);
        artifacts.insert(new.into(), entry);
        if let Some(item) = manifest["pending"].as_object_mut().unwrap().remove(old) {
            manifest["pending"][new] = item;
        }
    }
}

#[test]
fn harmonized_successor_keeps_the_promoted_build_and_pending_history() {
    let prior = successor(&bootstrap(), S1, "1.0.1", 101);
    let next = successor(&prior, S2, "1.0.2", 102).with(|m| {
        m["pending"] = prior.manifest["pending"].clone();
        harmonize(m);
    });
    let facts = successor_facts(S2, 102);
    let verified = check(&next, Some(&prior), &facts).unwrap();
    assert_eq!(verified.bytes, next.bytes());
    assert_eq!(verified.previous_sha256, Some(sha256_hex(&prior.bytes())));
    assert_eq!(
        verified.artifacts["conn-server-linux-x86_64"].origin,
        Origin::Carried
    );
    assert_eq!(verified.artifacts["conn-ios-arm64"].origin, Origin::Pending);
    assert_eq!(verified.pending["conn-ios-arm64"].1, S1);
    let release = PromotedRelease::read(&verified.bytes).unwrap();
    assert_eq!(release.approved_commit("technician-linux-x86_64"), Some(S0));
    assert_eq!(release.approved_commit("agent-linux-x86_64"), Some(S0));
    let altered =
        next.with(|m| m["artifacts"]["agent-linux-x86_64"]["build"]["run_id"] = json!(123));
    assert_eq!(
        refusal(check(&altered, Some(&prior), &facts)),
        Refusal::CarriedForward
    );
}

#[test]
fn harmonized_build_still_requires_the_trusted_external_run() {
    let candidate = bootstrap().with(harmonize);
    let mut facts = bootstrap_facts();
    let run = facts.external_runs.remove("station-linux-x86_64").unwrap();
    assert_eq!(
        refusal(check(&candidate, None, &facts)),
        Refusal::Provenance
    );
    facts
        .external_runs
        .insert("conn-server-linux-x86_64".into(), run);
    check(&candidate, None, &facts).unwrap();

    let name = "conn-server-linux-x86_64";
    let workflow = ".github/workflows/conn-server-linux.yml";
    let renamed = candidate.with(|m| m["artifacts"][name]["build"]["workflow"] = json!(workflow));
    assert_eq!(refusal(check(&renamed, None, &facts)), Refusal::Provenance);
    facts.external_runs.get_mut(name).unwrap().path = workflow.into();
    check(&renamed, None, &facts).unwrap();

    let forged = ".github/workflows/conn-server-linux-build.yml";
    let unknown = renamed.with(|m| m["artifacts"][name]["build"]["workflow"] = json!(forged));
    facts.external_runs.get_mut(name).unwrap().path = forged.into();
    assert_eq!(refusal(check(&unknown, None, &facts)), Refusal::Artifacts);
}

#[test]
fn one_naming_set_is_required_across_artifacts_components_and_pending() {
    for duplicate in [false, true] {
        let mixed = bootstrap().with(|m| {
            let entries = m["artifacts"].as_object_mut().unwrap();
            let mut agent = entries["technician-linux-x86_64"].clone();
            agent["component"] = json!("agent");
            entries.insert("agent-linux-x86_64".into(), agent);
            if !duplicate {
                entries.remove("technician-linux-x86_64");
            }
        });
        assert_eq!(
            refusal(check(&mixed, None, &bootstrap_facts())),
            Refusal::Artifacts
        );
        assert!(PromotedRelease::read(&mixed.bytes()).is_err());
    }
    let mismatch = bootstrap()
        .with(|m| m["artifacts"]["station-darwin-arm64"]["component"] = json!("conn-server"));
    assert_eq!(
        refusal(check(&mismatch, None, &bootstrap_facts())),
        Refusal::Artifacts
    );
    let mixed = successor(&bootstrap(), S1, "1.0.1", 101).with(|m| {
        harmonize(m);
        m["pending"] =
            json!({"commander-ios-arm64": {"reason": "private-apple-build", "since_commit": S1}});
    });
    assert!(PromotedRelease::read(&mixed.bytes()).is_err());
}

#[test]
fn tampered_bytes_are_refused() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    let verified = check(&next, Some(&first), &successor_facts(S1, 101)).unwrap();
    let hub = &verified.artifacts["hub-linux-x86_64"];
    assert!(hub.verify_bytes(b"hub-linux-x86_64-1.0.1").is_ok());
    assert_eq!(
        hub.verify_bytes(b"tampered").unwrap_err().refusal,
        Refusal::Digest
    );

    // A byte changed after CI emitted it: not canonical, or no longer the bound evidence.
    let mut bytes = next.bytes();
    bytes.insert(1, b' ');
    let evidence = next.evidence_bytes();
    let promoted = first.bytes();
    let tampered = verify(Inputs {
        candidate: &bytes,
        evidence: &evidence,
        promoted: Some(&promoted),
        trust: &trust(),
        facts: &successor_facts(S1, 101),
    });
    assert_eq!(refusal(tampered), Refusal::Schema);

    // A carried entry whose digest (and reference) were swapped: not the promoted entry, not built here.
    let swapped = next.with(|m| {
        let sha = digest("swapped");
        m["artifacts"]["dns-linux-x86_64"]["sha256"] = json!(sha);
        m["artifacts"]["dns-linux-x86_64"]["ref"] = json!(format!("https://x/dns@sha256:{sha}"));
    });
    assert_eq!(
        refusal(check(&swapped, Some(&first), &successor_facts(S1, 101))),
        Refusal::CarriedForward
    );

    // A reference that is not immutable, or a preview one.
    for reference in [
        "https://x/hub".to_owned(),
        format!("preview:hub@sha256:{}", digest("hub-linux-x86_64-1.0.1")),
    ] {
        let mutable = successor(&first, S1, "1.0.1", 101)
            .with(|m| m["artifacts"]["hub-linux-x86_64"]["ref"] = json!(reference));
        assert_eq!(
            refusal(check(&mutable, Some(&first), &successor_facts(S1, 101))),
            Refusal::Artifacts
        );
    }
}

#[test]
fn mismatched_compatibility_evidence_is_refused() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    let facts = successor_facts(S1, 101);

    // Evidence bytes that are not the ones the candidate binds.
    let mut other = next.evidence.clone();
    other["checks"][0]["name"] = json!("renamed");
    let unbound = Fixture {
        manifest: next.manifest.clone(),
        evidence: other,
    };
    assert_eq!(
        refusal(check(&unbound, Some(&first), &facts)),
        Refusal::Evidence
    );

    let rebind = |change: &dyn Fn(&mut Value)| {
        let mut evidence = next.evidence.clone();
        change(&mut evidence);
        Fixture::bind(next.manifest.clone(), evidence)
    };
    let cases: [&dyn Fn(&mut Value); 7] = [
        &|e| e["artifacts"]["hub-linux-x86_64"]["sha256"] = json!(digest("other build")),
        &|e| e["result"] = json!("fail"),
        &|e| e["recipe"]["sha256"] = json!(digest("other recipe")),
        &|e| e["run"]["run_attempt"] = json!(2),
        &|e| e["source_commit"] = json!(S2),
        &|e| e["checks"] = json!([]),
        &|e| e["checks"][0]["result"] = json!("fail"),
    ];
    for change in cases {
        assert_eq!(
            refusal(check(&rebind(change), Some(&first), &facts)),
            Refusal::Evidence
        );
    }
    // Every artifact must be exercised by a passing check.
    let unexercised = rebind(&|e| {
        let checks = e["checks"].as_array_mut().unwrap();
        checks.retain(|c| c["platform"] != "ios-arm64");
    });
    assert_eq!(
        refusal(check(&unexercised, Some(&first), &facts)),
        Refusal::Evidence
    );

    // A recipe change needs the baseline proofs on the node platform.
    let mut facts_changed = facts.clone();
    facts_changed.recipe_at_source = Some(recipe_digest());
    let mut promoted = bootstrap();
    promoted.manifest["recipe"]["sha256"] = json!(digest("older recipe"));
    let promoted = Fixture::new(promoted.manifest);
    let changed = successor(&promoted, S1, "1.0.1", 101).with(|m| {
        m["recipe"] = json!({"revision": S1, "path": RECIPE, "sha256": recipe_digest()});
    });
    check(&changed, Some(&promoted), &facts_changed).unwrap();
    let mut without_proofs = changed.evidence.clone();
    without_proofs["checks"]
        .as_array_mut()
        .unwrap()
        .retain(|c| c["name"] != "doctor");
    let without_proofs = Fixture::bind(changed.manifest.clone(), without_proofs);
    assert_eq!(
        refusal(check(&without_proofs, Some(&promoted), &facts_changed)),
        Refusal::Evidence
    );
}

#[test]
fn a_stale_or_unrelated_predecessor_is_refused() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    // The Hub has promoted `next` meanwhile: a candidate built on `first` is stale.
    let stale = successor(&first, S2, "1.0.2", 102);
    assert_eq!(
        refusal(check(&stale, Some(&next), &successor_facts(S2, 102))),
        Refusal::Predecessor
    );
    // The right digest but a different version or source commit.
    let wrong_version =
        successor(&first, S1, "1.0.1", 101).with(|m| m["previous"]["version"] = json!("0.9.0"));
    assert_eq!(
        refusal(check(
            &wrong_version,
            Some(&first),
            &successor_facts(S1, 101)
        )),
        Refusal::Predecessor
    );
    // The predecessor's source is not an ancestor of the candidate's.
    let mut facts = successor_facts(S1, 101);
    facts.predecessor_is_ancestor = Some(false);
    assert_eq!(
        refusal(check(&next, Some(&first), &facts)),
        Refusal::Predecessor
    );
    // A version the promoted release already used.
    let reused = successor(&first, S1, "1.0.0", 101);
    assert_eq!(
        refusal(check(&reused, Some(&first), &successor_facts(S1, 101))),
        Refusal::Predecessor
    );
}

#[test]
fn pending_entries_follow_the_deferral_policy() {
    let first = bootstrap();
    let facts = successor_facts(S1, 101);
    // An artifact with a CI producer may never be pending.
    let hub_pending = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["pending"]["hub-linux-x86_64"] =
            json!({"reason": "private-apple-build", "since_commit": S1});
    });
    assert_eq!(
        refusal(check(&hub_pending, Some(&first), &facts)),
        Refusal::Pending
    );
    // A reason the policy does not allow.
    let wrong_reason = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["pending"]["commander-ios-arm64"]["reason"] = json!("unpinned-cef-bootstrap");
    });
    assert_eq!(
        refusal(check(&wrong_reason, Some(&first), &facts)),
        Refusal::Pending
    );
    // A pending entry that is not the promoted bytes would present a build as pending.
    let rebuilt_pending = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]["commander-ios-arm64"] =
            built("commander-ios-arm64", "1.0.1", S1, 101, "ios");
    });
    assert_eq!(
        refusal(check(&rebuilt_pending, Some(&first), &facts)),
        Refusal::Pending
    );
    // Newly pending since another commit.
    let wrong_since = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["pending"]["commander-ios-arm64"]["since_commit"] = json!(S0);
    });
    assert_eq!(
        refusal(check(&wrong_since, Some(&first), &facts)),
        Refusal::Pending
    );
    // The first release defers nothing.
    let deferred_bootstrap = bootstrap().with(|m| {
        m["pending"] = json!({"commander-ios-arm64": {"reason": "private-apple-build", "since_commit": S0}});
    });
    assert_eq!(
        refusal(check(&deferred_bootstrap, None, &bootstrap_facts())),
        Refusal::Pending
    );
    // An earlier pending artifact neither rebuilt nor still pending would drop its change.
    let next = successor(&first, S1, "1.0.1", 101);
    let dropped = successor(&next, S2, "1.0.2", 102).with(|m| m["pending"] = json!({}));
    assert_eq!(
        refusal(check(&dropped, Some(&next), &successor_facts(S2, 102))),
        Refusal::Pending
    );
    // ... or restart its since commit.
    let restarted = successor(&next, S2, "1.0.2", 102);
    assert_eq!(
        refusal(check(&restarted, Some(&next), &successor_facts(S2, 102))),
        Refusal::Pending
    );
}

#[test]
fn a_missing_or_altered_carried_artifact_is_refused() {
    let first = bootstrap();
    let facts = successor_facts(S1, 101);
    let missing = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove("dns-linux-x86_64");
    });
    assert_eq!(
        refusal(check(&missing, Some(&first), &facts)),
        Refusal::Artifacts
    );
    let unknown = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]["extra-linux-x86_64"] = m["artifacts"]["dns-linux-x86_64"].clone();
    });
    assert_eq!(
        refusal(check(&unknown, Some(&first), &facts)),
        Refusal::Artifacts
    );
    // A carried entry whose build provenance was rewritten.
    let rewritten = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]["dns-linux-x86_64"]["build"]["run_attempt"] = json!(2);
    });
    assert_eq!(
        refusal(check(&rewritten, Some(&first), &facts)),
        Refusal::CarriedForward
    );
}

#[test]
fn a_newer_green_artifact_cannot_be_selected_independently() {
    let first = bootstrap();
    let facts = successor_facts(S1, 101);
    // A newer green Technician from another commit, or another run, is not this candidate's build.
    for (source, run_id) in [(NEWER, 101), (S1, 150)] {
        let newer = successor(&first, S1, "1.0.1", 101).with(|m| {
            m["artifacts"]["technician-linux-x86_64"] =
                built("technician-linux-x86_64", "1.0.1", source, run_id, "newer");
        });
        assert_eq!(
            refusal(check(&newer, Some(&first), &facts)),
            Refusal::CarriedForward
        );
    }
    // An external producer's build needs that workflow's verified run at the source commit.
    let station = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]["station-linux-x86_64"] =
            built("station-linux-x86_64", "1.0.1", S1, 101, "station");
    });
    assert_eq!(
        refusal(check(&station, Some(&first), &facts)),
        Refusal::Provenance
    );
    let mut with_station = facts.clone();
    with_station.external_runs.insert(
        "station-linux-x86_64".into(),
        run_facts(1101, 1, STATION_WORKFLOW, S1),
    );
    let verified = check(&station, Some(&first), &with_station).unwrap();
    assert_eq!(
        verified.artifacts["station-linux-x86_64"].origin,
        Origin::Built
    );
    with_station.external_runs.insert(
        "station-linux-x86_64".into(),
        run_facts(1101, 1, STATION_WORKFLOW, NEWER),
    );
    assert_eq!(
        refusal(check(&station, Some(&first), &with_station)),
        Refusal::Provenance
    );
}

#[test]
fn provenance_source_and_recipe_must_match_github() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    let refused = |change: &dyn Fn(&mut SourceFacts)| {
        let mut facts = successor_facts(S1, 101);
        change(&mut facts);
        refusal(check(&next, Some(&first), &facts))
    };
    assert_eq!(refused(&|f| f.run.run_attempt = 2), Refusal::Provenance);
    assert_eq!(
        refused(&|f| f.run.conclusion = Some("failure".into())),
        Refusal::Provenance
    );
    assert_eq!(
        refused(&|f| f.run.head_branch = Some("feature".into())),
        Refusal::Provenance
    );
    assert_eq!(
        refused(&|f| f.run.path = ".github/workflows/other.yml".into()),
        Refusal::Provenance
    );
    assert_eq!(refused(&|f| f.source_tree = S2.into()), Refusal::Source);
    assert_eq!(refused(&|f| f.source_on_branch = false), Refusal::Source);
    assert_eq!(
        refused(&|f| f.required_check_passed = false),
        Refusal::Source
    );
    assert_eq!(
        refused(&|f| f.recipe_at_source = Some(digest("x"))),
        Refusal::Recipe
    );
    assert_eq!(
        refused(&|f| f.recipe_revision_is_ancestor = false),
        Refusal::Recipe
    );

    // A recipe reference that is altered or incomplete is refused before GitHub's facts count.
    for change in [
        (|m: &mut Value| m["recipe"]["path"] = json!("core.yaml")) as fn(&mut Value),
        |m| m["recipe"]["sha256"] = json!("not-a-digest"),
        |m| m["recipe"]["revision"] = json!("main"),
        |m| {
            m["recipe"].as_object_mut().unwrap().remove("revision");
        },
        |m| m["recipe"] = json!(null),
    ] {
        let altered = successor(&first, S1, "1.0.1", 101).with(change);
        assert_eq!(
            refusal(check(&altered, Some(&first), &successor_facts(S1, 101))),
            Refusal::Recipe
        );
        // A stored manifest with that recipe is never read for consumers either.
        assert_eq!(
            PromotedRelease::read(&altered.bytes()).unwrap_err().refusal,
            Refusal::Recipe
        );
    }

    let foreign = successor(&first, S1, "1.0.1", 101)
        .with(|m| m["provenance"]["repository"] = json!("someone/fork"));
    assert_eq!(
        refusal(check(&foreign, Some(&first), &successor_facts(S1, 101))),
        Refusal::Provenance
    );
    let preview = successor(&first, S1, "0.0.0-preview", 101);
    assert_eq!(
        refusal(check(&preview, Some(&first), &successor_facts(S1, 101))),
        Refusal::Schema
    );
}

#[test]
fn github_replies_parse_into_facts() {
    let tree = json!({"sha": S1, "tree": {"sha": TREE}});
    assert_eq!(parse_tree(&tree, S1).unwrap(), TREE);
    assert!(parse_tree(&tree, S2).is_err());

    let contents = json!({"type": "file", "encoding": "base64", "content": "cGFja2Fn\nZXM6Cg==\n"});
    assert_eq!(parse_contents_sha256(&contents).unwrap(), recipe_digest());

    let run = parse_run(json!({
        "id": 101, "run_attempt": 1, "path": CANDIDATE_WORKFLOW, "event": "push",
        "head_branch": "main", "head_sha": S1, "status": "completed", "conclusion": "success",
        "repository": {"full_name": REPO},
    }))
    .unwrap();
    assert_eq!(run, run_facts(101, 1, CANDIDATE_WORKFLOW, S1));
}

#[test]
fn canonical_bytes_match_release_manifest_py() {
    // json.dumps(value, sort_keys=True, indent=2, ensure_ascii=False) + "\n"
    let value = json!({"b": [1, {"d": null, "c": "é"}], "a": {}, "e": []});
    assert_eq!(
        String::from_utf8(canonical(&value)).unwrap(),
        "{\n  \"a\": {},\n  \"b\": [\n    1,\n    {\n      \"c\": \"é\",\n      \"d\": null\n    }\n  ],\n  \"e\": []\n}\n"
    );
}

#[test]
fn a_promoted_release_reads_approved_entries_and_keeps_pending_as_the_carried_build() {
    let first = bootstrap();
    let next = successor(&first, S1, "1.0.1", 101);
    let release = PromotedRelease::read(&next.bytes()).unwrap();
    assert_eq!(release.sha256, sha256_hex(&next.bytes()));
    // The verified recipe identity is carried for role planning.
    assert_eq!(
        release.recipe,
        Recipe {
            revision: next.manifest["recipe"]["revision"]
                .as_str()
                .unwrap()
                .to_owned(),
            sha256: recipe_digest(),
        }
    );
    assert_eq!(
        (release.version.as_str(), release.source_commit.as_str()),
        ("1.0.1", S1)
    );
    // The rebuilt Hub is the candidate's build; the carried DNS keeps its own commit.
    assert_eq!(release.approved_commit("hub-linux-x86_64"), Some(S1));
    assert_eq!(
        release.artifact("hub-linux-x86_64").unwrap().origin,
        Origin::Built
    );
    assert_eq!(release.approved_commit("dns-linux-x86_64"), Some(S0));
    assert_eq!(
        release.artifact("dns-linux-x86_64").unwrap().origin,
        Origin::Carried
    );
    // A pending entry is consumed as the promoted build it carries, never as a build of S1.
    let ios = release.artifact("commander-ios-arm64").unwrap();
    assert_eq!((ios.origin, ios.built_at.as_str()), (Origin::Pending, S0));
    assert_eq!(release.approved_commit("unknown-artifact"), None);

    // Bytes that are not a complete canonical production manifest are refused whole.
    let mut tampered = next.bytes();
    tampered.insert(1, b' ');
    assert!(PromotedRelease::read(&tampered).is_err());
    let incomplete = successor(&first, S1, "1.0.1", 101).with(|m| {
        m["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove("dns-linux-x86_64");
    });
    assert_eq!(
        PromotedRelease::read(&incomplete.bytes())
            .unwrap_err()
            .refusal,
        Refusal::Artifacts
    );
}

#[test]
fn remote_control_must_be_built_when_first_added_to_a_promoted_release() {
    let name = "remote-control-darwin-arm64";
    let prior = bootstrap().with(|m| {
        m["artifacts"].as_object_mut().unwrap().remove(name);
    });
    let facts = successor_facts(S1, 101);
    let next = successor(&prior, S1, "1.0.1", 101);
    assert_eq!(
        refusal(check(&next, Some(&prior), &facts)),
        Refusal::Artifacts
    );
    let next = next.with(|m| m["artifacts"][name] = built(name, "1.0.1", S1, 101, "rc"));
    let verified = check(&next, Some(&prior), &facts).unwrap();
    assert_eq!(verified.artifacts[name].origin, Origin::Built);
    assert_eq!(
        verified.artifacts["station-darwin-arm64"].origin,
        Origin::Carried
    );
}
