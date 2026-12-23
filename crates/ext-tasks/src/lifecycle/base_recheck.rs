//! The base recheck before a task's first turn: a Linux copy of a previewed draft reports the commit it started from,
//! a macOS VM runs the task runner's node and template, drift is recorded and noted rather than refused, and a refused
//! copy is removed with its reservation and VM slot.

use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use orbit_extension::{InstanceFacts, MacRunner};

use super::{ActiveCopy, ActualBase, BASE_INCOMPATIBLE, Owner, assess, bind_base, recheck};
use crate::{
    brief::draft::PreviewedBase,
    model::AttentionReason,
    store,
    workflow::wake_tests::{BASE, Fake, HEAD, INSTANCE, NAME, app, fake},
};

fn copy(starting_commit: Option<&str>) -> InstanceFacts {
    InstanceFacts {
        id: INSTANCE,
        project_id: 1,
        node: "dev".into(),
        name: NAME.into(),
        branch: Some(NAME.into()),
        domain: None,
        production: false,
        restricted: true,
        status: "active".into(),
        power: "awake".into(),
        busy: false,
        starting_commit: starting_commit.map(str::to_owned),
        vm_template: None,
    }
}

fn mac_copy(node: &str, template: Option<&str>, starting_commit: Option<&str>) -> InstanceFacts {
    InstanceFacts {
        node: node.into(),
        vm_template: template.map(str::to_owned),
        ..copy(starting_commit)
    }
}

fn previewed(base_ref: &str, base_commit: &str) -> PreviewedBase {
    PreviewedBase {
        repo: Some("acme/shop".into()),
        base_ref: Some(base_ref.into()),
        base_commit: Some(base_commit.into()),
    }
}

fn nick() -> MacRunner {
    MacRunner {
        node: "nick".into(),
        vm_template: orbit_proto::instance::VmTemplate {
            name: "nick-vm".into(),
        },
    }
}

#[test]
fn base_recheck_exact_match_records_the_commit_with_no_note() {
    let base = assess(
        None,
        Some(&previewed("main", HEAD)),
        Some("main"),
        &copy(Some(HEAD)),
        None,
    )
    .unwrap();
    assert_eq!(
        base,
        ActualBase {
            commit: Some(HEAD.into()),
            vm_template: None,
            note: None,
        }
    );
}

#[test]
fn base_recheck_default_branch_advance_records_the_actual_commit_and_notes_the_drift() {
    let base = assess(
        None,
        Some(&previewed("main", HEAD)),
        Some("main"),
        &copy(Some(BASE)),
        None,
    )
    .unwrap();
    assert_eq!(base.commit.as_deref(), Some(BASE));
    let note = base.note.unwrap();
    assert!(
        note.contains(&format!("previewed against main at {HEAD}")),
        "{note}"
    );
    assert!(
        note.contains(&format!("started from main at {BASE}")),
        "{note}"
    );

    // A previewed ref other than the default branch is drift too, even at the same commit; the copy's own task branch
    // is never what it is compared with.
    let note = assess(
        None,
        Some(&previewed("release", HEAD)),
        Some("main"),
        &copy(Some(HEAD)),
        None,
    )
    .unwrap()
    .note
    .unwrap();
    assert!(
        note.contains(&format!("previewed against release at {HEAD}")),
        "{note}"
    );
    assert!(
        note.contains(&format!("started from main at {HEAD}")),
        "{note}"
    );
}

#[test]
fn base_recheck_refuses_a_linux_copy_of_a_previewed_draft_without_a_valid_starting_commit() {
    for starting in [
        None,
        Some("abc123"),
        Some("not-a-commit-not-a-commit-not-a-commit-x"),
    ] {
        let refusal = assess(
            None,
            Some(&previewed("main", HEAD)),
            Some("main"),
            &copy(starting),
            None,
        )
        .unwrap_err();
        assert_eq!(refusal.code, BASE_INCOMPATIBLE, "{starting:?}");
    }
}

#[test]
fn base_recheck_refuses_a_mac_vm_on_another_node_or_template() {
    for facts in [
        mac_copy("studio", Some("nick-vm"), Some(HEAD)),
        mac_copy("nick", Some("studio-vm"), Some(HEAD)),
        mac_copy("nick", None, Some(HEAD)),
    ] {
        // The runner's identity is checked with or without provenance.
        for provenance in [None, Some(previewed("main", HEAD))] {
            let refusal = assess(
                Some(&nick()),
                provenance.as_ref(),
                Some("main"),
                &facts,
                None,
            )
            .unwrap_err();
            assert_eq!(refusal.code, BASE_INCOMPATIBLE, "{facts:?}");
        }
    }
}

#[test]
fn base_recheck_mac_matching_template_records_the_template_and_any_commit() {
    let base = assess(
        Some(&nick()),
        Some(&previewed("main", HEAD)),
        Some("main"),
        &mac_copy("nick", Some("nick-vm"), Some(HEAD)),
        None,
    )
    .unwrap();
    assert_eq!(
        base,
        ActualBase {
            commit: Some(HEAD.into()),
            vm_template: Some("nick-vm".into()),
            note: None,
        }
    );
    // The Linux default-seed rule does not apply to a VM: no starting commit is no refusal.
    let base = assess(
        Some(&nick()),
        Some(&previewed("main", HEAD)),
        Some("main"),
        &mac_copy("nick", Some("nick-vm"), None),
        None,
    )
    .unwrap();
    assert_eq!(base.commit, None);
    assert_eq!(base.vm_template.as_deref(), Some("nick-vm"));
}

#[test]
fn base_recheck_no_provenance_passes_through() {
    let base = assess(None, None, Some("main"), &copy(None), None).unwrap();
    assert_eq!(base, ActualBase::default());
    let base = assess(None, None, None, &copy(Some(HEAD)), None).unwrap();
    assert_eq!(base.commit.as_deref(), Some(HEAD));
    assert_eq!(base.note, None);
}

#[test]
fn base_recheck_resume_keeps_an_already_recorded_commit() {
    let base = assess(
        None,
        Some(&previewed("main", HEAD)),
        Some("main"),
        &copy(None),
        Some(HEAD),
    )
    .unwrap();
    assert_eq!(base.commit.as_deref(), Some(HEAD));
    assert_eq!(base.note, None);
}

/// A `todo` task of Project 1 with its reserved Instance name and an approved brief, and its draft's provenance if any.
async fn task(provenance: Option<(&str, &str)>) -> i64 {
    store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access)
         VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = store::insert(
        &store::New {
            objectives: None,
            project_id: 1,
            parent: None,
            title: "Work",
            brief: "## Problem\n- Fix checkout\n## Expected outcome\n- Works\n## Guardrails\n- Keep cart\n## Proof\n- Check totals",
            status: "todo",
            deliverables: Some(&[crate::deliverable::Deliverable::Review { id: "look".into(), description: "Check totals.".into() }]),
            issue: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    store::reserve_instance(id, NAME).await.unwrap();
    crate::brief_review::approve_for_test(id).await;
    if let Some((base_ref, base_commit)) = provenance {
        store::sql(
            "INSERT INTO task_provenance (task_id, repo, base_ref, base_commit, created_at)
             VALUES (?1, 'acme/shop', ?2, ?3, '2026-12-20 00:00:00+00:00')",
        )
        .unwrap()
        .bind(id)
        .bind(base_ref)
        .bind(base_commit)
        .statement()
        .await
        .unwrap();
    }
    id
}

/// Makes the fake's task copy report `facts`' node, starting commit and template.
fn reports(fake: &Fake, facts: &InstanceFacts) {
    let facts = facts.clone();
    *fake.instance_override.lock().unwrap() = Some(Box::new(move |live| {
        live.node.clone_from(&facts.node);
        live.starting_commit.clone_from(&facts.starting_commit);
        live.vm_template.clone_from(&facts.vm_template);
    }));
}

/// The saved first turn's state, as stored.
async fn saved_workflow(task: i64) -> String {
    store::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .expect("a saved first turn")
}

async fn run(
    fake: &Arc<Fake>,
    id: i64,
    runner: Option<&MacRunner>,
) -> (
    Result<ActualBase, orbit_extension::Refusal>,
    Owner,
    super::store::Attempt,
) {
    let attempt = super::claim_for_test(id).await;
    let mut owner = Owner::Claimed(attempt.clone());
    let result = recheck(
        &fake.host(),
        id,
        ActiveCopy {
            instance: INSTANCE,
            runner,
        },
        &attempt,
        &mut owner,
    )
    .await;
    (result, owner, attempt)
}

#[laravel::test(app = app)]
async fn base_recheck_records_a_default_branch_advance_and_notes_it_in_the_first_turn(
    _app: Application,
) {
    let fake = fake("awake").await;
    let id = task(Some(("main", HEAD))).await;
    reports(&fake, &copy(Some(BASE)));

    let (base, _, attempt) = run(&fake, id, None).await;
    let base = base.unwrap();
    bind_base(id, INSTANCE, "{}", &attempt, &base)
        .await
        .unwrap();

    assert_eq!(
        store::actual_base(id).await.unwrap(),
        (Some(BASE.into()), None)
    );
    let state = saved_workflow(id).await;
    assert!(
        state.contains("Base drift: this brief was previewed against main"),
        "{state}"
    );
    assert!(state.contains(BASE), "{state}");
    assert!(!fake.calls().contains(&"instance_destroy"));

    // A resumed recheck of the same copy keeps the recorded commit, even when the copy reports none now.
    reports(&fake, &copy(None));
    let (again, _, attempt) = run(&fake, id, None).await;
    assert_eq!(again.unwrap().commit.as_deref(), Some(BASE));
    super::fenced(id, &attempt, async {
        Ok(store::record_actual_base(id, None, None).await?)
    })
    .await
    .unwrap();
    assert_eq!(
        store::actual_base(id).await.unwrap(),
        (Some(BASE.into()), None)
    );
}

#[laravel::test(app = app)]
async fn base_recheck_exact_match_binds_with_no_drift_note(_app: Application) {
    let fake = fake("awake").await;
    let id = task(Some(("main", HEAD))).await;
    reports(&fake, &copy(Some(HEAD)));

    let (base, _, attempt) = run(&fake, id, None).await;
    bind_base(id, INSTANCE, "{}", &attempt, &base.unwrap())
        .await
        .unwrap();
    assert_eq!(
        store::actual_base(id).await.unwrap(),
        (Some(HEAD.into()), None)
    );
    assert!(!saved_workflow(id).await.contains("Base drift"));
}

#[laravel::test(app = app)]
async fn base_recheck_missing_starting_commit_refuses_and_removes_the_copy(_app: Application) {
    let fake = fake("awake").await;
    let id = task(Some(("main", HEAD))).await;
    reports(&fake, &copy(None));

    let (refused, owner, _) = run(&fake, id, None).await;
    assert_eq!(refused.unwrap_err().code, BASE_INCOMPATIBLE);
    // The reservation went with the copy: the attempt owns nothing, and no first turn was saved.
    assert!(matches!(owner, Owner::Released));
    assert!(fake.calls().contains(&"instance_destroy"));
    assert!(store::task_instance(id).await.unwrap().is_none());
    let task = store::get(id).await.unwrap().unwrap();
    assert_eq!(task.attention.unwrap().reason, AttentionReason::StartFailed);
    assert_eq!(task.status, "todo");
    assert!(
        store::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
            .unwrap()
            .bind(id)
            .scalar::<String>()
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn base_recheck_mac_template_mismatch_refuses_and_releases_the_vm_slot(_app: Application) {
    let fake = fake("awake").await;
    let id = task(None).await;
    store::sql("UPDATE task_instances SET host = 'nick', slot_taken_at = ?1 WHERE task_id = ?2")
        .unwrap()
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .statement()
        .await
        .unwrap();
    assert!(store::task_instance(id).await.unwrap().unwrap().slot_held);
    reports(&fake, &mac_copy("nick", Some("studio-vm"), Some(HEAD)));

    let (refused, owner, _) = run(&fake, id, Some(&nick())).await;
    assert_eq!(refused.unwrap_err().code, BASE_INCOMPATIBLE);
    assert!(matches!(owner, Owner::Released));
    assert!(fake.calls().contains(&"instance_destroy"));
    // The slot went with the reservation: nothing on the host is held for this task.
    assert!(store::task_instance(id).await.unwrap().is_none());
    assert_eq!(
        store::get(id)
            .await
            .unwrap()
            .unwrap()
            .attention
            .unwrap()
            .reason,
        AttentionReason::StartFailed
    );
}

#[laravel::test(app = app)]
async fn base_recheck_mac_matching_template_records_it_at_bind(_app: Application) {
    let fake = fake("awake").await;
    let id = task(Some(("main", HEAD))).await;
    reports(&fake, &mac_copy("nick", Some("nick-vm"), Some(HEAD)));

    let (base, _, attempt) = run(&fake, id, Some(&nick())).await;
    bind_base(id, INSTANCE, "{}", &attempt, &base.unwrap())
        .await
        .unwrap();
    assert_eq!(
        store::actual_base(id).await.unwrap(),
        (Some(HEAD.into()), Some("nick-vm".into()))
    );
    assert!(!fake.calls().contains(&"instance_destroy"));
}

#[laravel::test(app = app)]
async fn base_recheck_no_provenance_binds_without_a_starting_commit(_app: Application) {
    let fake = fake("awake").await;
    let id = task(None).await;
    reports(&fake, &copy(None));

    let (base, _, attempt) = run(&fake, id, None).await;
    let base = base.unwrap();
    assert_eq!(base, ActualBase::default());
    bind_base(id, INSTANCE, "{}", &attempt, &base)
        .await
        .unwrap();
    assert_eq!(store::actual_base(id).await.unwrap(), (None, None));
    assert!(!saved_workflow(id).await.contains("Base drift"));
    assert_eq!(store::get(id).await.unwrap().unwrap().status, "running");
}
