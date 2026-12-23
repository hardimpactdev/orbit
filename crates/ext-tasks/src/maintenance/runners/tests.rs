use laravel::Application;
use uuid::Uuid;

use super::*;

fn place() -> Place {
    Place {
        node: "build".into(),
        number: 1,
        runner: Some(Runner {
            project: 1,
            repository: "acme/probe-project".into(),
            name: "orbit-runner-build-1".into(),
        }),
        proof_copy: None,
        retiring: true,
    }
}

#[test]
fn teardown_proceeds_without_github_access_but_keeps_other_failures() {
    let place = place();
    let gone = Refusal::conflict(GITHUB_ACCESS_GONE, "Install the Gateway's GitHub App.");
    assert!(teardown_registration(&place, Err(gone)).unwrap().is_none());

    let registered = GitHubRunner { id: 45, busy: true };
    assert!(
        teardown_registration(&place, Ok(Some(registered)))
            .unwrap()
            .is_some_and(|runner| runner.id == 45 && runner.busy)
    );
    assert!(teardown_registration(&place, Ok(None)).unwrap().is_none());

    // An outage may hide a busy runner, so teardown waits for GitHub to answer.
    let outage = Refusal::new(502, "github.unavailable", "GitHub is unavailable.");
    assert_eq!(
        teardown_registration(&place, Err(outage)).unwrap_err().code,
        "github.unavailable"
    );
}

#[laravel::test(app = crate::tests::app)]
async fn release_frees_the_claim_even_when_the_runner_restart_fails(_app: Application) {
    let db = laravel::db::default_connection().unwrap();
    db.query("INSERT INTO nodes (name) VALUES ('build')")
        .statement()
        .await
        .unwrap();
    db.query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .statement()
        .await
        .unwrap();
    let mut place = place();
    place.retiring = false;
    store::insert(&db, &place).await.unwrap();
    let copy = Uuid::new_v4();
    store::set_claim(&db, &place, Some(copy)).await.unwrap();

    let failure = pool::release_place(&db, &place, async {
        // The claim is already gone when the restart runs.
        let current = store::list(&db, Some("build")).await?;
        assert!(current[0].proof_copy.is_none());
        Err(Refusal::conflict(
            "ci.process_failed",
            "The runner did not start.",
        ))
    })
    .await
    .unwrap();
    assert_eq!(failure.unwrap().code, "ci.process_failed");
    assert!(
        store::list(&db, Some("build")).await.unwrap()[0]
            .proof_copy
            .is_none()
    );

    store::set_claim(&db, &place, Some(copy)).await.unwrap();
    assert!(
        pool::release_place(&db, &place, async { Ok(()) })
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store::list(&db, Some("build")).await.unwrap()[0]
            .proof_copy
            .is_none()
    );
}
