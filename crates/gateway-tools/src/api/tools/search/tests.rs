use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Fixtures(Mutex<Vec<Registry>>);

impl Fetch for Fixtures {
    async fn fetch(&self, registry: Registry, query: &str) -> Result<Vec<u8>, ()> {
        self.0.lock().unwrap().push(registry);
        let body = match registry {
            Registry::Formula => {
                r#"[{"name":"ripgrep","desc":"Fast search","deprecated":true,"versions":{"stable":"14"},"homepage":"https://github.com/example/rg/"}]"#
            }
            Registry::Cask => {
                r#"[{"token":"ripgrep-app","name":["RipGrep"],"disabled":true,"depends_on":{"macos":{">=":["14"]},"arch":[{"type":"arm","bits":64}]}}]"#
            }
            Registry::Npm => {
                r#"{"objects":[{"package":{"name":"rg-cli","version":"2","links":{"homepage":"http://www.github.com/example/rg?ref=test#readme"}}}]}"#
            }
            Registry::Cargo => {
                r#"{"crates":[{"name":"ripgrep","max_version":"14"},{"name":"ripgrep-alt","homepage":"https://github.com"}]}"#
            }
            Registry::Mas => {
                r#"{"results":[{"trackId":123,"trackName":"Ripgrep Pro","sellerUrl":"http://github.com/"}]}"#
            }
            Registry::Composer if query == "broken" => r#"{"error":"token=synthetic-value"}"#,
            Registry::Composer => r#"{"results":[{"name":"test/cli","description":"Example"}]}"#,
        };
        Ok(body.as_bytes().to_vec())
    }
}

fn target(active: &[&str]) -> Target {
    Target {
        supported: prefs::defaults("macos").unwrap(),
        preferences: Preferences {
            priority: vec!["brew-cask".into(), "cargo".into(), "bun".into()],
            muted: vec![],
        },
        inventory: active
            .iter()
            .map(|m| (m.to_string(), BTreeMap::new()))
            .collect(),
        managed: HashMap::new(),
    }
}

#[tokio::test]
async fn catalogs_are_shared_but_availability_and_installation_are_per_node() {
    let cache = Cache::new(Fixtures::default());
    let mut node = target(&["brew", "cargo", "vp", "bun", "pnpm", "npm", "mas"]);
    node.managed.insert(("brew".into(), "ripgrep".into()), 77);
    node.inventory
        .get_mut("cargo")
        .unwrap()
        .insert("ripgrep".into(), "14".into());
    let results = node.run(&cache, "ripgrep", None, 20).await;
    assert_eq!(results.groups.len(), 3); // bare GitHub roots do not merge
    let best = &results.groups[0];
    assert_eq!(best.recommended.as_ref().unwrap().manager, "cargo");
    let managers: Vec<_> = best.options.iter().map(|o| o.manager.as_str()).collect();
    assert_eq!(
        managers,
        ["brew-cask", "cargo", "bun", "brew", "vp", "npm", "pnpm"]
    );
    let cask = &best.options[0];
    assert!(!cask.active_on_node);
    let warnings = cask.package.warnings.join(" ");
    for expected in ["Disabled", "macOS", "14", "architecture", "arm"] {
        assert!(warnings.contains(expected));
    }
    assert_eq!(best.options[1].state, "unmanaged");
    assert_eq!(best.options[2].state, "available");
    assert_eq!(best.options[3].state, "managed");
    assert_eq!(best.options[3].tool_id, Some(77));
    assert!(best.options[3].package.warnings[0].contains("Deprecated"));
    let other = target(&["brew-cask", "vp"]);
    let results = other.run(&cache, "ripgrep", None, 1).await;
    assert_eq!(results.groups.len(), 1);
    assert_eq!(
        results.groups[0].recommended.as_ref().unwrap().manager,
        "brew-cask"
    );
    assert!(
        results.groups[0]
            .options
            .iter()
            .all(|o| o.state == "available")
    );
    let no_report = target(&[]).run(&cache, "fast", None, 20).await;
    assert!(no_report.groups[0].recommended.is_none());
    let calls = cache.fetch.0.lock().unwrap();
    for registry in [
        Registry::Formula,
        Registry::Cask,
        Registry::Npm,
        Registry::Mas,
        Registry::Cargo,
    ] {
        assert_eq!(calls.iter().filter(|r| **r == registry).count(), 1);
    }
    assert_eq!(calls.len(), 5);
}

#[tokio::test]
async fn partial_failure_is_safe_and_filters_skip_unneeded_registries() {
    let cache = Cache::new(Fixtures::default());
    let mut node = target(&["composer", "cargo", "bun", "vp"]);
    node.preferences.muted = vec![
        "brew".into(),
        "brew-cask".into(),
        "cargo".into(),
        "bun".into(),
    ];
    let results = node.run(&cache, "broken", None, 10).await;
    assert_eq!(results.warnings.len(), 1);
    assert_eq!(results.warnings[0].manager, "composer");
    assert_eq!(
        results.groups[0].recommended.as_ref().unwrap().manager,
        "vp"
    );
    assert!(
        !serde_json::to_string(&results)
            .unwrap()
            .contains("synthetic-value")
    );
    let filtered = node.run(&cache, "test", Some("composer"), 20).await;
    assert_eq!(filtered.groups[0].options[0].package.package, "test/cli");
    assert_eq!(cache.fetch.0.lock().unwrap().len(), 3);
}
