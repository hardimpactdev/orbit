use laravel::Application;
use orbit_hub_core::testing::testing;
use serde_json::{Value, json};

use super::*;

/// Adds the extension's tables to the core's.
async fn migrate() {
    let migrations = crate::ai_router_migrations();
    laravel_database::db::migrations::Migrator {
        connection: laravel::db::default_connection().unwrap(),
        migrations: &migrations,
    }
    .migrate(|_| ())
    .await
    .unwrap();
}

fn snapshot(models: &[&str]) -> String {
    let rows = models
        .iter()
        .map(|id| json!({"provider": "codex", "id": id}));
    json!({
        "collected_at": "2026-12-26T00:00:00Z", "accounts": [], "providers": [],
        "models": rows.collect::<Vec<_>>(), "offered": {"codex": models},
    })
    .to_string()
}

async fn held(which: Document) -> Option<Versioned> {
    document(which).await.unwrap()
}

#[laravel::test(app = testing)]
async fn a_snapshot_replaces_only_the_one_it_was_made_from(_app: Application) {
    migrate().await;
    assert_eq!(held(Document::Snapshot).await, None);
    let first = snapshot(&["gpt-5.5-astra"]);
    let one = save_snapshot(&first, None).await.unwrap();
    let stored = held(Document::Snapshot).await.unwrap();
    assert_eq!((stored.version, &stored.payload), (one, &first));
    let catalog = held(Document::Catalog).await.unwrap();
    let public: Value = serde_json::from_str(&catalog.payload).unwrap();
    assert_eq!(public["families"][0]["latest"], "gpt-5.5-astra");

    // The same models again: the catalog's readers hear nothing.
    let two = save_snapshot(&first, Some(one)).await.unwrap();
    assert!(two > one);
    assert_eq!(held(Document::Catalog).await.unwrap(), catalog);
    // Two changes made from the same snapshot at once: one counts, and the other hears of it.
    let next = snapshot(&["gpt-5.5-astra", "gpt-5.6-astra"]);
    let (a, b) = tokio::join!(
        save_snapshot(&next, Some(two)),
        save_snapshot(&first, Some(two))
    );
    let mut codes = [&a, &b].map(|saved| saved.as_ref().err().map(|refusal| refusal.code));
    codes.sort_unstable();
    assert_eq!(codes, [None, Some("ai_router.snapshot_changed")]);
    let three = held(Document::Snapshot).await.unwrap().version;
    assert_eq!([a, b].into_iter().find_map(Result::ok), Some(three));

    clear_snapshot().await.unwrap();
    assert_eq!(held(Document::Snapshot).await, None);
    assert_eq!(held(Document::Catalog).await, None);
    save_snapshot(&next, None).await.unwrap();
}

/// What cannot be read again is not stored, and a rolled back change leaves both documents as they were.
#[laravel::test(app = testing)]
async fn both_documents_change_together_or_not_at_all(_app: Application) {
    migrate().await;
    let first = snapshot(&["gpt-5.5-astra"]);
    let one = save_snapshot(&first, None).await.unwrap();
    let before = (
        held(Document::Snapshot).await,
        held(Document::Catalog).await,
    );
    assert!(save_snapshot("{}", Some(one)).await.is_err());
    let next = snapshot(&["gpt-5.6-astra"]);
    let rolled_back = db::transaction(async |_| {
        save_snapshot(&next, Some(one)).await.unwrap();
        Err::<(), _>(laravel::Error::msg("no"))
    });
    assert!(rolled_back.await.is_err());
    let after = (
        held(Document::Snapshot).await,
        held(Document::Catalog).await,
    );
    assert_eq!(after, before);
}
