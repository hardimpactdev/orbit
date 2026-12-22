use chrono::TimeZone as _;
use laravel::Application;
use orbit_gateway_core::release_storage::promotion::{self, NewPromotion};
use orbit_gateway_projects::github::release::baseline::VARIABLE_PERMISSION_MESSAGE;
use orbit_gateway_projects::github::release::manifest::{
    COMPONENTS, Origin, RunFacts, SourceFacts, canonical, sha256_hex,
};
use serde_json::{Map, Value, json};

use super::*;

const REPO: &str = "hardimpactdev/orbit";
/// The promoted release's source commit.
pub(crate) const SOURCE: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
/// An earlier commit whose builds the release carries.
pub(crate) const OLDER: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
/// What the Hub runs.
const RUNNING: &str = "9999999999999999999999999999999999999999";
/// An independent newer green commit on main that was never promoted.
const NEWER_GREEN: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 19, 12, minute, 0)
        .single()
        .unwrap()
}

fn entry(name: &str, built_at: &str) -> Value {
    entry_with(
        name,
        built_at,
        &sha256_hex(format!("{name}-{built_at}").as_bytes()),
    )
}

fn entry_with(name: &str, built_at: &str, sha: &str) -> Value {
    let (_, component, platform) = COMPONENTS.iter().find(|(id, ..)| *id == name).unwrap();
    let mut build = json!({"source_commit": built_at, "run_id": 100, "run_attempt": 1});
    if name == STATION_LINUX {
        build["workflow"] = json!(".github/workflows/station-linux.yml");
    }
    json!({
        "component": component, "platform": platform, "version": "1.0.1",
        "ref": format!("https://github.com/{REPO}/releases/download/builds-main/{name}@sha256:{sha}"),
        "sha256": sha, "build": build,
    })
}

/// A promoted manifest: the Hub, the Linux Technician and Station rebuilt at [`SOURCE`], everything
/// else carried from [`OLDER`], and the iPhone app pending.
pub(crate) fn promoted_manifest() -> Vec<u8> {
    promoted_manifest_with(&[])
}

/// [`promoted_manifest`] with each `(artifact, built_at, sha256)` entry of `overrides` in place of
/// its default entry.
pub(crate) fn promoted_manifest_with(overrides: &[(&str, &str, &str)]) -> Vec<u8> {
    let rebuilt = [HUB, TECHNICIAN_LINUX, STATION_LINUX];
    let artifacts: Map<String, Value> = COMPONENTS
        .iter()
        .map(|(name, ..)| {
            if let Some((_, built_at, sha)) = overrides.iter().find(|(id, ..)| id == name) {
                return ((*name).to_owned(), entry_with(name, built_at, sha));
            }
            let built_at = if rebuilt.contains(name) {
                SOURCE
            } else {
                OLDER
            };
            ((*name).to_owned(), entry(name, built_at))
        })
        .collect();
    canonical(&json!({
        "schema": manifest::MANIFEST_SCHEMA, "outcome": "candidate", "version": "1.0.1",
        "source_commit": SOURCE, "source_tree": "d".repeat(40), "bootstrap": true, "previous": null,
        "recipe": {"revision": SOURCE, "path": manifest::RECIPE, "sha256": "e".repeat(64)},
        "artifacts": artifacts,
        "pending": {"commander-ios-arm64": {"reason": "private-apple-build", "since_commit": SOURCE}},
        "provenance": {"repository": REPO, "workflow": manifest::CANDIDATE_WORKFLOW, "run_id": 100, "run_attempt": 1},
        "evidence_sha256": "f".repeat(64),
    }))
}

/// Promotes `bytes` as the active release, fenced on whatever the Hub holds now, so a test can
/// promote again (a newer approved build) after its first promotion.
pub(crate) async fn store(bytes: &[u8]) -> String {
    let evidence = b"{}\n";
    let sha256 = sha256_hex(bytes);
    let previous = promotion::active()
        .await
        .unwrap()
        .map(|active| active.active_sha256);
    promotion::promote(
        &NewPromotion {
            manifest: bytes,
            sha256: &sha256,
            evidence,
            evidence_sha256: &sha256_hex(evidence),
            version: "1.0.1",
            source_commit: SOURCE,
            previous_sha256: previous.as_deref(),
        },
        at(0),
    )
    .await
    .unwrap();
    sha256
}

fn hub_digest(release: &PromotedRelease) -> String {
    release.artifact(HUB).unwrap().sha256.clone()
}

#[laravel::test(app = crate::app::testing)]
async fn without_a_promotion_every_consumer_falls_back_to_latest_green(_app: Application) {
    // Before the first promotion every product consumer uses its latest-green fallback.
    assert_eq!(stored_release().await.unwrap(), None);
    for artifact in [HUB, TECHNICIAN_LINUX, DNS, STATION_LINUX] {
        assert_eq!(approved(artifact).await.unwrap(), None, "{artifact}");
        let selected = select(
            artifact,
            Some(RUNNING),
            |_| false,
            async || Ok(Some(NEWER_GREEN.to_owned())),
            async |_, _| panic!("no ancestry check without a promotion"),
        )
        .await
        .unwrap();
        assert_eq!(selected.as_deref(), Some(NEWER_GREEN), "{artifact}");
        // Nothing running yet (Technician bootstrap) also uses legacy selection.
        let first = select(
            artifact,
            None,
            |_| false,
            async || Ok(Some(NEWER_GREEN.to_owned())),
            async |_, _| panic!("no check"),
        )
        .await
        .unwrap();
        assert_eq!(first.as_deref(), Some(NEWER_GREEN), "{artifact}");
        // Without a promotion, digest checks pass without requiring a promoted manifest.
        check_digest(artifact, SOURCE, &"0".repeat(64))
            .await
            .unwrap();
    }
    assert_eq!(Technicians::active().await.unwrap(), None);
    assert_eq!(linux_station().await.unwrap(), None);
    assert_eq!(darwin_station().await.unwrap(), None);
    assert_eq!(converge_recipe().await.unwrap(), RecipeCheck::Unpromoted);
}

#[laravel::test(app = crate::app::testing)]
async fn an_active_promotion_overrides_independent_newer_green_builds(_app: Application) {
    store(&promoted_manifest()).await;
    let release = stored_release().await.unwrap().unwrap();
    assert_eq!(release.approved_commit(HUB), Some(SOURCE));
    assert_eq!(approved(DNS).await.unwrap().unwrap().built_at, OLDER);
    assert!(!hub_digest(&release).is_empty());

    for artifact in [HUB, TECHNICIAN_LINUX, STATION_LINUX] {
        // The approved build, never the newer green one: legacy is never consulted once promoted.
        let selected = select(
            artifact,
            Some(RUNNING),
            |_| false,
            async || panic!("legacy latest-green must not be consulted when a promotion is active"),
            async |head, base| {
                assert_eq!((head.as_str(), base.as_str()), (SOURCE, RUNNING));
                Ok(true)
            },
        )
        .await
        .unwrap();
        assert_eq!(selected.as_deref(), Some(SOURCE), "{artifact}");
    }
    // A carried entry is selected at its own build commit, never the release's source commit.
    let carried = select(
        DNS,
        Some(RUNNING),
        |_| false,
        async || panic!("legacy must not run"),
        async |head, _| {
            assert_eq!(head, OLDER);
            Ok(true)
        },
    )
    .await
    .unwrap();
    assert_eq!(carried.as_deref(), Some(OLDER));

    // Already running the approved build: nothing to do.
    let same = select(
        HUB,
        Some(SOURCE),
        |_| false,
        async || panic!("legacy must not run"),
        async |_, _| panic!("no check"),
    )
    .await
    .unwrap();
    assert_eq!(same, None);
    // Running something the approved build does not advance (newer, or on another line): keep it.
    let behind = select(
        HUB,
        Some(NEWER_GREEN),
        |_| false,
        async || panic!("legacy must not run"),
        async |_, _| Ok(false),
    )
    .await
    .unwrap();
    assert_eq!(behind, None);
    // An approved Gateway release that already failed is not retried.
    let failed = select(
        HUB,
        Some(RUNNING),
        |sha| sha == SOURCE,
        async || panic!("legacy must not run"),
        async |_, _| Ok(true),
    )
    .await
    .unwrap();
    assert_eq!(failed, None);
    // Nothing running yet (Technician bootstrap): the approved build.
    let first = select(
        TECHNICIAN_LINUX,
        None,
        |_| false,
        async || panic!("legacy must not run"),
        async |_, _| panic!("no check"),
    )
    .await
    .unwrap();
    assert_eq!(first.as_deref(), Some(SOURCE));
    // The approved Linux Station entry is exact.
    let station = linux_station().await.unwrap().unwrap();
    assert_eq!(
        (station.built_at.as_str(), station.sha256.as_str()),
        (
            SOURCE,
            release.artifact(STATION_LINUX).unwrap().sha256.as_str()
        )
    );
}

#[laravel::test(app = crate::app::testing)]
async fn pending_entries_are_consumed_as_the_carried_build_never_the_candidate(_app: Application) {
    store(&promoted_manifest()).await;
    let ios = approved("commander-ios-arm64").await.unwrap().unwrap();
    assert_eq!(ios.origin, Origin::Pending);
    assert_eq!(
        ios.built_at, OLDER,
        "a pending entry is the promoted build, not one of {SOURCE}"
    );
    let desktop = approved("commander-darwin-arm64").await.unwrap().unwrap();
    assert_eq!(
        (desktop.origin, desktop.built_at.as_str()),
        (Origin::Carried, OLDER)
    );
    assert_eq!(approved(HUB).await.unwrap().unwrap().origin, Origin::Built);
}

#[laravel::test(app = crate::app::testing)]
async fn an_unreadable_promotion_fails_closed_without_latest_green(_app: Application) {
    // A stored active manifest that is not a complete production manifest (missing carried artifact).
    let mut value: Value = serde_json::from_slice(&promoted_manifest()).unwrap();
    value["artifacts"].as_object_mut().unwrap().remove(DNS);
    store(&canonical(&value)).await;
    let err = stored_release().await.unwrap_err();
    assert!(err.starts_with(RELEASE_INVALID), "{err}");
    assert!(
        approved(DNS)
            .await
            .unwrap_err()
            .starts_with(RELEASE_INVALID)
    );
    assert!(
        check_digest(HUB, SOURCE, &"0".repeat(64))
            .await
            .unwrap_err()
            .starts_with(RELEASE_INVALID)
    );
    let selected = select(
        DNS,
        Some(RUNNING),
        |_| false,
        async || {
            panic!("must never fall back to legacy latest-green when active promotion is corrupt")
        },
        async |_, _| panic!("no ancestry check"),
    )
    .await
    .unwrap_err();
    match selected {
        SelectError::Promotion { code, message } => {
            assert_eq!(code, RELEASE_INVALID);
            assert!(
                message.contains("read the active promoted release"),
                "{message}"
            );
        }
        other => panic!("expected truthful Promotion error, got {other:?}"),
    }
}

fn facts() -> SourceFacts {
    SourceFacts {
        source_tree: "d".repeat(40),
        source_on_branch: true,
        required_check_passed: true,
        recipe_at_source: Some("e".repeat(64)),
        recipe_revision_is_ancestor: true,
        predecessor_is_ancestor: Some(true),
        run: RunFacts {
            id: 101,
            run_attempt: 1,
            path: manifest::CANDIDATE_WORKFLOW.into(),
            event: "push".into(),
            head_branch: Some("main".into()),
            head_sha: NEWER_GREEN.into(),
            status: Some("completed".into()),
            conclusion: Some("success".into()),
            repository: REPO.into(),
        },
        external_runs: std::collections::BTreeMap::new(),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_rejected_candidate_leaves_the_active_promotion_unchanged(_app: Application) {
    let promoted = promoted_manifest();
    let digest = store(&promoted).await;
    let before = promotion::active().await.unwrap().unwrap();
    let trust = Trust {
        repository: REPO.into(),
        workflow: manifest::CANDIDATE_WORKFLOW.into(),
        branch: "main".into(),
    };
    // A candidate whose newer green Hub replaced the promoted entry without a build of its own, and a
    // tampered one: both refused by the verifier, so the store is never asked.
    let mut value: Value = serde_json::from_slice(&promoted).unwrap();
    value["source_commit"] = json!(NEWER_GREEN);
    value["bootstrap"] = json!(false);
    value["artifacts"][HUB] = entry(HUB, NEWER_GREEN);
    let candidate = canonical(&value);
    let mut tampered = candidate.clone();
    tampered.insert(1, b' ');
    for bytes in [candidate, tampered] {
        let refused = promote_verified(
            Inputs {
                candidate: &bytes,
                evidence: b"{}\n",
                promoted: Some(&promoted),
                trust: &trust,
                facts: &facts(),
            },
            at(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(refused, PromoteError::Refused(_)), "{refused}");
        assert_eq!(promotion::active().await.unwrap().unwrap(), before);
        assert_eq!(promotion::stored(&sha256_hex(&bytes)).await.unwrap(), None);
    }
    assert_eq!(before.active_sha256, digest);
}

#[laravel::test(app = crate::app::testing)]
async fn baseline_publication_writes_the_variable_only_after_the_asset(_app: Application) {
    assert_eq!(
        publish_baseline_with(
            async |_, _| panic!("no promotion, nothing to upload"),
            async |_| panic!("no promotion, no variable"),
            at(1),
        )
        .await,
        None
    );
    let bytes = promoted_manifest();
    let digest = store(&bytes).await;

    // A failed upload never reaches the variable.
    let failed = publish_baseline_with(
        async |d, b| {
            assert_eq!(
                (d.as_str(), b.as_slice()),
                (digest.as_str(), bytes.as_slice())
            );
            Err(BaselineError::Asset("GitHub answered 502".into()))
        },
        async |_| panic!("the variable must not advance before the asset is uploaded"),
        at(1),
    )
    .await
    .unwrap();
    assert_eq!(failed.asset_published_at, None);
    assert_eq!(
        failed.attention_code.as_deref(),
        Some("release_promotion.asset_unavailable")
    );
    assert!(failed.in_flight());

    // The asset uploads; the installation has not approved the Variables permission yet.
    let refused = publish_baseline_with(
        async |_, _| Ok(()),
        async |_| {
            Err(BaselineError::VariablePermission(
                VARIABLE_PERMISSION_MESSAGE.into(),
            ))
        },
        at(2),
    )
    .await
    .unwrap();
    assert_eq!(refused.asset_published_at, Some(at(2)));
    assert_eq!(
        refused.attention_code.as_deref(),
        Some("release_promotion.github_permission_required")
    );
    assert!(
        refused
            .attention_message
            .as_deref()
            .is_some_and(|m| m.contains("Variables (write)"))
    );
    assert!(refused.in_flight(), "the promotion stays ready for retry");
    assert_eq!(
        promotion::active().await.unwrap().unwrap().active_sha256,
        digest
    );

    // After approval: only the variable is retried; the uploaded asset is kept.
    let published = publish_baseline_with(
        async |_, _| panic!("the uploaded asset is not uploaded again"),
        async |d| {
            assert_eq!(d, digest);
            Ok(())
        },
        at(3),
    )
    .await
    .unwrap();
    assert!(published.published());
    assert_eq!(published.attention_code, None);
    assert_eq!(published.asset_published_at, Some(at(2)));

    // Published: nothing more to do.
    let again = publish_baseline_with(
        async |_, _| panic!("published"),
        async |_| panic!("published"),
        at(4),
    )
    .await
    .unwrap();
    assert!(again.published());
}

#[laravel::test(app = crate::app::testing)]
async fn the_hub_gateway_release_refuses_a_binary_that_is_not_the_promoted_digest(
    _app: Application,
) {
    let tampered = "0".repeat(64);
    // Before the first promotion, digest checks pass without a promoted manifest.
    crate::gateway_release::check_promoted_gateway(SOURCE, &tampered)
        .await
        .unwrap();

    store(&promoted_manifest()).await;
    let release = stored_release().await.unwrap().unwrap();
    let promoted = hub_digest(&release);
    crate::gateway_release::check_promoted_gateway(SOURCE, &promoted)
        .await
        .unwrap();
    let refused = crate::gateway_release::check_promoted_gateway(SOURCE, &tampered)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(DIGEST_MISMATCH), "{refused}");
    assert!(refused.contains(&promoted), "{refused}");
    // An automatic release of another commit, such as a newer green build, is not promoted.
    let unpromoted = crate::gateway_release::check_promoted_gateway(NEWER_GREEN, &promoted)
        .await
        .unwrap_err()
        .to_string();
    assert!(unpromoted.contains(NOT_PROMOTED), "{unpromoted}");
}

#[laravel::test(app = crate::app::testing)]
async fn the_fleet_linux_technician_pin_refuses_a_digest_that_is_not_the_promoted_one(
    _app: Application,
) {
    let origin =
        orbit_gateway_core::release_assets::AssetOrigin::parse("https://gateway.example").unwrap();
    // Before the first promotion, Linux Technician pins mint without a promoted manifest.
    let unpromoted =
        crate::gateway_release::agent_assets::promoted_linux_pin(&origin, SOURCE, "0".repeat(64))
            .await
            .unwrap();
    assert_eq!(unpromoted.sha256, "0".repeat(64));

    store(&promoted_manifest()).await;
    let promoted = approved(TECHNICIAN_LINUX).await.unwrap().unwrap();
    assert_eq!(promoted.built_at, SOURCE);

    let pin = crate::gateway_release::agent_assets::promoted_linux_pin(
        &origin,
        SOURCE,
        promoted.sha256.clone(),
    )
    .await
    .unwrap();
    assert_eq!(pin.sha256, promoted.sha256);

    let refused =
        crate::gateway_release::agent_assets::promoted_linux_pin(&origin, SOURCE, "0".repeat(64))
            .await
            .unwrap_err();
    assert_eq!(refused.code, DIGEST_MISMATCH);
    // A pin for another commit is the build the fleet already runs: `fleet::Targets::read` only
    // ever keeps that one, and it has no promoted digest to compare with.
    crate::gateway_release::agent_assets::promoted_linux_pin(&origin, OLDER, "0".repeat(64))
        .await
        .unwrap();

    // A corrupt active promotion fails closed with `release_promotion.invalid`.
    let mut corrupt: Value = serde_json::from_slice(&promoted_manifest()).unwrap();
    corrupt["artifacts"].as_object_mut().unwrap().remove(DNS);
    store(&canonical(&corrupt)).await;
    let invalid =
        crate::gateway_release::agent_assets::promoted_linux_pin(&origin, SOURCE, "0".repeat(64))
            .await
            .unwrap_err();
    assert_eq!(invalid.code, RELEASE_INVALID);
}

#[laravel::test(app = crate::app::testing)]
async fn both_technician_entries_come_from_one_snapshot_at_their_own_commits(_app: Application) {
    assert_eq!(Technicians::active().await.unwrap(), None);
    let digest = store(&promoted_manifest()).await;
    let technicians = Technicians::active().await.unwrap().unwrap();
    assert_eq!(technicians.release, digest);
    // Linux was rebuilt by this release; macOS is the carried entry, at the commit it was built at.
    assert_eq!(technicians.linux.built_at, SOURCE);
    assert_eq!(technicians.linux.origin, Origin::Built);
    assert_eq!(technicians.darwin.built_at, OLDER);
    assert_eq!(technicians.darwin.origin, Origin::Carried);
    assert_eq!(
        (
            technicians.darwin.component.as_str(),
            technicians.darwin.platform.as_str()
        ),
        ("technician", "darwin-arm64")
    );
    assert_ne!(technicians.linux.sha256, technicians.darwin.sha256);
}

#[laravel::test(app = crate::app::testing)]
async fn harmonized_promotion_supplies_existing_fleet_and_station_pins(_app: Application) {
    let mut manifest: Value = serde_json::from_slice(&promoted_manifest()).unwrap();
    for (old, new, component) in promotion::RENAMED_ARTIFACTS {
        let mut entry = manifest["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove(old)
            .unwrap();
        entry["component"] = json!(component);
        manifest["artifacts"][new] = entry;
    }
    manifest["pending"] =
        json!({"conn-ios-arm64": {"reason": "private-apple-build", "since_commit": SOURCE}});
    let digest = store(&canonical(&manifest)).await;
    let technician = Technicians::active().await.unwrap().unwrap();
    assert_eq!(technician.release, digest);
    assert_eq!(technician.linux.component, "technician");
    assert_eq!(technician.darwin.built_at, OLDER);
    assert_eq!(linux_station().await.unwrap().unwrap().built_at, SOURCE);
    assert_eq!(darwin_station().await.unwrap().unwrap().built_at, OLDER);
}

#[test]
fn a_technician_entry_for_another_platform_or_component_or_without_a_build_is_refused() {
    let release = PromotedRelease::read(&promoted_manifest()).unwrap();
    assert!(Technicians::of(&release).is_ok());

    let mut wrong_platform = release.clone();
    wrong_platform
        .artifacts
        .get_mut(TECHNICIAN_DARWIN)
        .unwrap()
        .platform = "linux-x86_64".into();
    let refused = Technicians::of(&wrong_platform).unwrap_err();
    assert!(refused.contains("not technician darwin-arm64"), "{refused}");

    let mut wrong_component = release.clone();
    wrong_component
        .artifacts
        .get_mut(TECHNICIAN_LINUX)
        .unwrap()
        .component = "station".into();
    let refused = Technicians::of(&wrong_component).unwrap_err();
    assert!(refused.contains("not technician linux-x86_64"), "{refused}");

    let mut unbuilt = release.clone();
    unbuilt
        .artifacts
        .get_mut(TECHNICIAN_DARWIN)
        .unwrap()
        .built_at
        .clear();
    let refused = Technicians::of(&unbuilt).unwrap_err();
    assert!(refused.contains("no full build commit"), "{refused}");

    let mut missing = release;
    missing.artifacts.remove(TECHNICIAN_DARWIN);
    let refused = Technicians::of(&missing).unwrap_err();
    assert!(
        refused.contains("does not list technician-darwin-arm64"),
        "{refused}"
    );
}

#[test]
fn the_recipe_roles_plan_from_is_the_promoted_one_or_its_divergence_is_named() {
    let release = PromotedRelease::read(&promoted_manifest()).unwrap();
    let promoted = release.recipe.sha256.clone();
    let built_in = sha256_hex(b"another recipe");

    // Without a promotion there is nothing to verify against.
    assert_eq!(
        check_recipe(None, SOURCE, &built_in),
        Ok(RecipeCheck::Unpromoted)
    );
    // The promoted Hub build with the promoted recipe plans from it.
    let verified = check_recipe(Some(&release), SOURCE, &promoted).unwrap();
    assert_eq!(verified, RecipeCheck::Verified);
    assert_eq!(verified.report(), None);
    // The promoted Hub build compiled from another recipe refuses before any order.
    let refused = check_recipe(Some(&release), SOURCE, &built_in).unwrap_err();
    assert_eq!(refused.code, RECIPE_MISMATCH);
    assert!(refused.message.contains(&promoted), "{}", refused.message);
}

#[test]
fn a_hub_built_from_a_different_recipe_than_the_promoted_one_plans_from_its_own_and_says_so() {
    // Mid-rollout or after a manual rollback, the Hub runs another build than the promoted Hub.
    let release = PromotedRelease::read(&promoted_manifest()).unwrap();
    let built_in = sha256_hex(b"the older Hub's recipe");
    let check = check_recipe(Some(&release), RUNNING, &built_in).unwrap();
    assert_eq!(
        check,
        RecipeCheck::Divergent {
            promoted: release.recipe.clone(),
            hub_commit: RUNNING.into(),
            built_in_sha256: built_in.clone(),
        }
    );
    assert_eq!(
        check.report(),
        Some(json!({
            "status": "divergent",
            "promoted": {"revision": SOURCE, "sha256": release.recipe.sha256},
            "hub": {"commit": RUNNING, "sha256": built_in},
        }))
    );
    // The same Hub carrying the promoted recipe is simply verified.
    assert_eq!(
        check_recipe(Some(&release), RUNNING, &release.recipe.sha256),
        Ok(RecipeCheck::Verified)
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_promotion_without_its_verified_recipe_refuses_every_converge(_app: Application) {
    assert_eq!(converge_recipe().await, Ok(RecipeCheck::Unpromoted));
    let mut value: Value = serde_json::from_slice(&promoted_manifest()).unwrap();
    value["recipe"].as_object_mut().unwrap().remove("sha256");
    store(&canonical(&value)).await;
    let refused = converge_recipe().await.unwrap_err();
    assert_eq!(refused.code, RECIPE_UNVERIFIED);
}

#[test]
fn the_built_in_recipe_digest_is_the_embedded_core_yaml() {
    assert_eq!(
        built_in_recipe_sha256(),
        sha256_hex(orbit_core_yaml::SOURCE.as_bytes())
    );
    assert_eq!(built_in_recipe_sha256().len(), 64);
}
