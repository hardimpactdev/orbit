//! A session records its bound folder's identity (device, inode) when it opens, whoever opens
//! it. A pre-warmed session sits in the folder before any turn; a folder renamed away and made
//! again at the same path before the first turn is another directory, so the first turn must
//! not continue on that session.

use std::sync::atomic::Ordering;

use super::*;

const ID: &str = "t-identity";

/// An engine with the switch on and an `antigravity`-driver provider (the only driver that
/// pre-warms), a thread launched idle into `folder`, and nothing open yet.
struct Fixture {
    _db: TempDb,
    folder: String,
    engine: SqliteEngine,
    provider: Arc<FakeProvider>,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let db = TempDb::new(&format!("folder-identity-{name}"));
        let base = std::fs::canonicalize(&db.0).unwrap();
        let root = git_repo(&base.join("project"));
        let folder = base.join("folders").join("work");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.to_str().unwrap().to_owned();

        let provider = Arc::new(FakeProvider::new("antigravity").with_driver("antigravity"));
        let host = Arc::new(LaunchHost::default());
        let mut config = EngineConfig::new(db.path());
        config.home = Some(base.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![provider.clone()];
        config.host = Some(host);
        config.folder_launch = true;
        let engine = SqliteEngine::open(config).unwrap();

        let mut input = without_message(launch_input(ID, ID, "hi"));
        input["projectId"] = json!(SqliteEngine::project_id_for(&root.to_string_lossy()));
        input["modelSelection"] = json!({"instanceId": "antigravity", "model": "test"});
        input["workspaceStrategy"] = json!({"type": "existing_folder", "folderPath": folder});
        match engine.launch_thread(input).await {
            Ok(_) => {}
            Err(EngineError::Rejected(e)) => panic!("the launch was refused: {}", e["message"]),
            Err(EngineError::Internal(e)) => panic!("the launch failed: {e}"),
        }
        assert_eq!(
            projection(&engine, ID).await["thread"]["folderPath"],
            json!(folder),
            "the thread is bound to the folder"
        );
        assert_eq!(opened(&provider), 0, "an idle launch opens no session");
        Self {
            _db: db,
            folder,
            engine,
            provider,
        }
    }

    /// A client is connected and the thread is the foreground one: the engine pre-warms it.
    async fn prewarm(&self) {
        let inner = self.engine.inner().clone();
        inner.connected_clients.store(1, Ordering::Release);
        inner.on_client_presence_changed(true);
        inner.maybe_prewarm_thread(ID.to_owned());
        inner.wait_for_prewarm(ID).await;
        assert!(
            inner.live_thread(ID).is_some(),
            "the pre-warm left a live session"
        );
        assert_eq!(opened(&self.provider), 1, "the pre-warm opened one session");
        assert_eq!(cwds(&self.provider), [json!(self.folder)]);
    }

    /// The folder is renamed away and another directory is made at the same path.
    fn replace_folder(&self) {
        std::fs::rename(&self.folder, format!("{}.moved", self.folder)).unwrap();
        std::fs::create_dir(&self.folder).unwrap();
    }

    /// The thread's first turn, to its end.
    async fn first_turn(&self) {
        dispatch(&self.engine, message(ID, "c-first", "hello")).await;
        let p = run_to_end(&self.engine, ID, &format!("run:{ID}:1")).await;
        assert_eq!(
            run_statuses(&p),
            [(format!("run:{ID}:1"), "completed".to_owned())]
        );
        assert_eq!(p["thread"]["folderPath"], json!(self.folder), "still bound");
    }
}

fn opened(provider: &FakeProvider) -> usize {
    provider.sessions.load(Ordering::SeqCst)
}

/// The folder every provider session was opened in, in order.
fn cwds(provider: &FakeProvider) -> Vec<Value> {
    crate::lock(&provider.opened_policies)
        .iter()
        .map(|p| p["cwd"].clone())
        .collect()
}

/// A session opened by pre-warm, before the first turn, records the folder's identity. The
/// folder is replaced at the same path; the first turn must not use that session. A second
/// session opens, in the folder at its path, and runs the turn.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_replaced_before_the_first_turn_does_not_reuse_the_prewarmed_session() {
    let fx = Fixture::new("replaced").await;
    fx.prewarm().await;
    fx.replace_folder();

    fx.first_turn().await;

    assert_eq!(
        opened(&fx.provider),
        2,
        "the pre-warmed session sat in the replaced directory: a new one opens"
    );
    assert_eq!(
        cwds(&fx.provider),
        [json!(fx.folder), json!(fx.folder)],
        "the turn runs in the folder at its path"
    );
    fx.engine.shutdown().await;
}

/// Control: no replacement, so the pre-warmed session serves the first turn.
#[tokio::test(flavor = "current_thread")]
async fn an_unchanged_folder_reuses_the_prewarmed_session() {
    let fx = Fixture::new("unchanged").await;
    fx.prewarm().await;

    fx.first_turn().await;

    assert_eq!(
        opened(&fx.provider),
        1,
        "the pre-warmed session serves the turn"
    );
    assert_eq!(cwds(&fx.provider), [json!(fx.folder)]);
    fx.engine.shutdown().await;
}
