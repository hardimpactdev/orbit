use super::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Default, Clone)]
struct Memory(Arc<Mutex<BTreeMap<String, String>>>);
impl Cache for Memory {
    async fn get(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    async fn set(&self, key: &str, value: &str, _: Option<u64>) -> Result<(), Error> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
    async fn acquire(&self, holder: &str) -> Result<bool, Error> {
        let mut values = self.0.lock().unwrap();
        if values.contains_key(LOCK_KEY) {
            return Ok(false);
        }
        values.insert(LOCK_KEY.into(), holder.into());
        Ok(true)
    }
    async fn release(&self, holder: &str) -> Result<(), Error> {
        let mut values = self.0.lock().unwrap();
        if values.get(LOCK_KEY).is_some_and(|v| v == holder) {
            values.remove(LOCK_KEY);
        }
        Ok(())
    }
}
impl Memory {
    fn value(&self, key: &str) -> Value {
        self.0
            .lock()
            .unwrap()
            .get(key)
            .map(|s| serde_json::from_str(s).unwrap())
            .unwrap_or(Value::Null)
    }
}
type Handler = dyn Fn(&str, &str, Option<Value>) -> Result<Value, Error> + Send + Sync;
struct MockApi(Box<Handler>);
impl Api for MockApi {
    async fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, Error> {
        (self.0)(method, path, body)
    }
}
fn api(
    handler: impl Fn(&str, &str, Option<Value>) -> Result<Value, Error> + Send + Sync + 'static,
) -> MockApi {
    MockApi(Box::new(handler))
}
fn file(provider: &str) -> Value {
    json!({"name": "account.json", "auth_index": "account", "provider": provider})
}
fn quota() -> Value {
    json!({"status_code": 200, "body": {"rate_limit": {"primary_window": {"used_percent": 21, "limit_window_seconds": 18000, "reset_at": 2000000000}}}})
}

#[tokio::test]
async fn reserves_before_network_and_reuses_interval_after_restart() {
    let memory = Memory::default();
    let check = memory.clone();
    let collector = Collector::new(
        memory.clone(),
        api(move |_, path, body| {
            assert_eq!(path, "/api-call");
            assert_eq!(body.unwrap()["header"]["Authorization"], "Bearer $TOKEN$");
            assert_eq!(
                check.value("orbit:ai-router:account:account")["next_check_at"],
                4600.
            );
            Ok(json!({"status_code": 200, "body": {"five_hour": {"utilization": 10}}}))
        }),
    );
    let account = collector
        .account(&file("claude"), &[], 1000.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account["next_check_at"], 1900.);
    let restarted = Collector::new(
        memory.clone(),
        api(|_, path, _| match path {
            "/auth-files" => Ok(json!({"files": [file("claude")]})),
            "/auth-files/models?name=account.json" => Ok(json!({"models": []})),
            _ => panic!("cached quota must not fetch {path}"),
        }),
    );
    restarted.collect(1100.).await.unwrap();
    assert_eq!(
        restarted.snapshot(1100.).await.unwrap()["accounts"][0]["checked_at"],
        1000.
    );
    assert!(!memory.0.lock().unwrap().contains_key(LOCK_KEY));
}
#[tokio::test]
async fn backoff_and_failures_clear_windows_without_inventing_zero() {
    let memory = Memory::default();
    let collector = Collector::new(
        memory.clone(),
        api(|_, _, _| {
            Ok(
                json!({"status_code": 429, "header": {"Retry-After": ["7200"]}, "body": "private diagnostic"}),
            )
        }),
    );
    let account = collector
        .account(&file("codex"), &[], 1000.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account["status"], "backoff");
    assert_eq!(account["next_check_at"], 8200.);
    assert_eq!(account["error"], "HTTP 429");
    assert_eq!(account["windows"], json!([]));
    let no_network = Collector::new(memory.clone(), api(|_, _, _| panic!("must wait")));
    assert_eq!(
        no_network
            .account(&file("codex"), &[], 1100.)
            .await
            .unwrap()
            .unwrap(),
        account
    );
    let collector = Collector::new(memory, api(|_, _, _| Err(Error::Request)));
    let second = collector
        .account(&file("codex"), &[], 8300.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second["failures"], 2);
    assert_eq!(second["next_check_at"], 15500.);
    assert_eq!(second["error"], "Quota request failed");
}
#[tokio::test]
async fn wrapped_response_disabled_account_and_cached_snapshot_expiry() {
    let collector = Collector::new(
        Memory::default(),
        api(|_, _, _| {
            let mut result = quota();
            result["body"] = json!(result["body"].to_string());
            Ok(result)
        }),
    );
    let account = collector
        .account(&file("codex"), &[], 1000.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account["windows"][0]["label"], "5h");
    assert_eq!(account["windows"][0]["remaining_percent"], 79.);
    collector
        .publish(json!({"accounts": [account], "models": []}))
        .await
        .unwrap();
    assert!(
        array(&collector.snapshot(2000000001.).await.unwrap()["providers"][0]["windows"])
            .is_empty()
    );
    let disabled = Collector::new(Memory::default(), api(|_, _, _| panic!("disabled")));
    let mut f = file("codex");
    f["disabled"] = json!(true);
    assert_eq!(
        disabled.account(&f, &[], 1000.).await.unwrap().unwrap()["status"],
        "disabled"
    );
}
#[tokio::test]
async fn lock_contention_and_failed_round_release() {
    let cache = Memory::default();
    cache.acquire("other").await.unwrap();
    let collector = Collector::new(cache.clone(), api(|_, _, _| panic!("held lock")));
    collector.collect(1000.).await.unwrap();
    assert_eq!(cache.get(LOCK_KEY).await.unwrap().as_deref(), Some("other"));
    cache.release("other").await.unwrap();
    let collector = Collector::new(cache.clone(), api(|_, _, _| Err(Error::Http(503, 0.))));
    assert!(collector.collect(1000.).await.is_err());
    assert_eq!(cache.get(LOCK_KEY).await.unwrap(), None);
}
#[tokio::test]
async fn models_keep_failed_file_replace_empty_and_drop_removed_file() {
    let cache = Memory::default();
    let phase = Arc::new(Mutex::new(0));
    let current = phase.clone();
    let collector = Collector::new(
        cache.clone(),
        api(move |_, path, _| {
            let phase = *current.lock().unwrap();
            match path {
                "/auth-files/models?name=a+b.json" if phase == 1 => Err(Error::Request),
                "/auth-files/models?name=a+b.json" => {
                    Ok(json!({"models": [{"id": "shared", "owned_by": "openai"}, {"id": "first"}]}))
                }
                "/auth-files/models?name=second.json" if phase == 2 => Ok(json!({"models": []})),
                "/auth-files/models?name=second.json" => Ok(
                    json!({"models": [{"id": "shared", "owned_by": "anthropic"}, {"id": "second", "type": "openai"}]}),
                ),
                _ => panic!("unexpected model endpoint: {path}"),
            }
        }),
    );
    let files = vec![
        json!({"name": "a b.json", "provider": "xai"}),
        json!({"name": "second.json", "provider": "anthropic"}),
    ];
    let expected = json!([{"id":"shared","provider":"codex"},{"id":"first","provider":"grok"},{"id":"second","provider":"claude"}]);
    assert_eq!(json!(collector.models(&files).await.unwrap()), expected);
    *phase.lock().unwrap() = 1;
    assert_eq!(json!(collector.models(&files).await.unwrap()), expected);
    *phase.lock().unwrap() = 2;
    assert!(collector.models(&files[1..]).await.unwrap().is_empty());
    assert_eq!(cache.value(MODEL_FILES_KEY), json!({"second.json": []}));
}
#[tokio::test]
async fn toggle_uses_auth_filename_preserves_models_and_never_fetches_quota() {
    let cache = Memory::default();
    cache.set(SNAPSHOT_KEY, &json!({"accounts": [{"id": "account", "provider": "codex", "disabled": false, "windows": [{"label":"5h", "used_percent":21}]}], "models": [{"id":"model", "provider":"codex"}], "collected_at":"2026-09-21T10:00:00+00:00"}).to_string(), None).await.unwrap();
    let collector = Collector::new(
        cache.clone(),
        api(|method, path, body| match (method, path) {
            ("GET", "/auth-files") => Ok(json!({"files":[file("codex")]})),
            ("PATCH", "/auth-files/status") => {
                assert_eq!(
                    body.unwrap(),
                    json!({"name":"account.json","disabled":true})
                );
                Ok(json!({}))
            }
            _ => panic!("toggle fetched quota"),
        }),
    );
    assert_eq!(
        collector.toggle("account", true, 1000.).await.unwrap()["disabled"],
        true
    );
    assert_eq!(cache.value(SNAPSHOT_KEY)["models"][0]["id"], "model");
    assert_eq!(
        cache.value(SNAPSHOT_KEY)["providers"][0]["windows"],
        json!([])
    );
    assert_eq!(
        collector.toggle("absent", true, 1000.).await,
        Err(Error::Http(404, 0.))
    );
}
#[tokio::test]
async fn toggle_preserves_live_status_across_collect_tick() {
    let cache = Memory::default();
    let seeded = json!({
        "id": "account",
        "provider": "codex",
        "disabled": true,
        "status": "error",
        "error": "HTTP 500",
        "windows": [],
        "failures": 1,
        "checked_at": 1000.,
        "next_check_at": 4600.
    });
    cache
        .set("orbit:ai-router:account:account", &seeded.to_string(), None)
        .await
        .unwrap();
    cache
        .set(
            SNAPSHOT_KEY,
            &json!({
                "accounts": [seeded],
                "models": [],
                "collected_at": "2026-12-03T01:18:00+00:00"
            })
            .to_string(),
            None,
        )
        .await
        .unwrap();
    let enabled = Arc::new(Mutex::new(false));
    let quota_calls = Arc::new(Mutex::new(0usize));
    let api_enabled = enabled.clone();
    let api_quota_calls = quota_calls.clone();
    let collector = Collector::new(
        cache.clone(),
        api(move |method, path, body| match (method, path) {
            ("GET", "/auth-files") => {
                let mut f = file("codex");
                let is_enabled = *api_enabled.lock().unwrap();
                f["disabled"] = json!(!is_enabled);
                f["status"] = json!(if is_enabled { "active" } else { "disabled" });
                Ok(json!({"files": [f]}))
            }
            ("PATCH", "/auth-files/status") => {
                let body = body.unwrap();
                assert_eq!(body["name"], "account.json");
                *api_enabled.lock().unwrap() = body["disabled"] == false;
                Ok(json!({}))
            }
            ("GET", "/auth-files/models?name=account.json") => Ok(json!({"models": []})),
            (_, "/api-call") => {
                *api_quota_calls.lock().unwrap() += 1;
                panic!("toggle and cached collect tick must not fetch quota");
            }
            _ => panic!("unexpected request: {method} {path}"),
        }),
    );
    let toggled = collector.toggle("account", false, 1100.).await.unwrap();
    assert_eq!(toggled["disabled"], false);
    assert_eq!(toggled["status"], "enabled");
    assert_eq!(*quota_calls.lock().unwrap(), 0);

    collector.collect(1160.).await.unwrap();
    let snapshot = collector.snapshot(1160.).await.unwrap();
    let account = &snapshot["accounts"][0];
    assert_eq!(account["disabled"], false);
    assert_eq!(account["status"], "active");
    assert_eq!(account["next_check_at"], 4600.);
    assert_eq!(
        cache.value("orbit:ai-router:account:account")["next_check_at"],
        4600.
    );
    assert_eq!(*quota_calls.lock().unwrap(), 0);
}
#[tokio::test]
async fn cached_successful_poll_does_not_overwrite_later_live_error_status() {
    let cache = Memory::default();
    let live_status = Arc::new(Mutex::new("active"));
    let quota_calls = Arc::new(Mutex::new(0usize));
    let api_status = live_status.clone();
    let api_quota_calls = quota_calls.clone();
    let collector = Collector::new(
        cache.clone(),
        api(move |method, path, _| match (method, path) {
            ("GET", "/auth-files") => {
                let mut f = file("codex");
                f["status"] = json!(*api_status.lock().unwrap());
                Ok(json!({"files": [f]}))
            }
            ("GET", "/auth-files/models?name=account.json") => Ok(json!({"models": []})),
            ("POST", "/api-call") => {
                let mut calls = api_quota_calls.lock().unwrap();
                *calls += 1;
                assert_eq!(*calls, 1, "cached tick must not fetch quota");
                Ok(quota())
            }
            _ => panic!("unexpected request: {method} {path}"),
        }),
    );
    collector.collect(4600.).await.unwrap();
    assert_eq!(*quota_calls.lock().unwrap(), 1);
    assert_eq!(
        cache.value("orbit:ai-router:account:account")["status"],
        "active"
    );

    *live_status.lock().unwrap() = "error";
    collector.collect(4660.).await.unwrap();
    let snapshot = collector.snapshot(4660.).await.unwrap();
    assert_eq!(snapshot["accounts"][0]["status"], "error");
    assert_eq!(snapshot["accounts"][0]["next_check_at"], 4900.);
    assert_eq!(
        snapshot::codexbar(&snapshot)["providers"][0]["accounts"][0]["unavailable"],
        true
    );
    assert_eq!(*quota_calls.lock().unwrap(), 1);
}
#[tokio::test]
async fn cached_successful_poll_while_live_error_recovers_to_live_active() {
    let cache = Memory::default();
    let live_status = Arc::new(Mutex::new("error"));
    let quota_calls = Arc::new(Mutex::new(0usize));
    let api_status = live_status.clone();
    let api_quota_calls = quota_calls.clone();
    let collector = Collector::new(
        cache.clone(),
        api(move |method, path, _| match (method, path) {
            ("GET", "/auth-files") => {
                let mut f = file("codex");
                f["status"] = json!(*api_status.lock().unwrap());
                // A failed credential is no cooldown: the collector leaves it as CLIProxyAPI reports it.
                f["status_message"] = json!("unauthorized");
                Ok(json!({"files": [f]}))
            }
            ("GET", "/auth-files/models?name=account.json") => Ok(json!({"models": []})),
            ("POST", "/api-call") => {
                let mut calls = api_quota_calls.lock().unwrap();
                *calls += 1;
                assert_eq!(*calls, 1, "cached tick must not fetch quota");
                Ok(quota())
            }
            _ => panic!("unexpected request: {method} {path}"),
        }),
    );
    collector.collect(4600.).await.unwrap();
    assert_eq!(*quota_calls.lock().unwrap(), 1);
    assert_eq!(
        cache.value("orbit:ai-router:account:account")["status"],
        "error"
    );
    assert_eq!(
        cache.value("orbit:ai-router:account:account")["error"],
        Value::Null
    );

    *live_status.lock().unwrap() = "active";
    collector.collect(4660.).await.unwrap();
    let snapshot = collector.snapshot(4660.).await.unwrap();
    let account = &snapshot["accounts"][0];
    assert_eq!(account["status"], "active");
    assert_eq!(account["next_check_at"], 4900.);
    assert_eq!(account["windows"][0]["label"], "5h");
    assert_eq!(
        snapshot::codexbar(&snapshot)["providers"][0]["accounts"][0]["unavailable"],
        false
    );
    assert_eq!(*quota_calls.lock().unwrap(), 1);
}
#[tokio::test]
async fn toggle_with_snapshot_only_fallback_preserves_live_status_across_collect_tick() {
    let cache = Memory::default();
    cache
        .set(
            SNAPSHOT_KEY,
            &json!({
                "accounts": [{
                    "id": "account",
                    "provider": "codex",
                    "disabled": true,
                    "status": "error",
                    "error": "HTTP 500",
                    "windows": [],
                    "failures": 1,
                    "checked_at": 1000.,
                    "next_check_at": 4600.
                }],
                "models": [],
                "collected_at": "2026-12-03T01:18:00+00:00"
            })
            .to_string(),
            None,
        )
        .await
        .unwrap();
    let enabled = Arc::new(Mutex::new(false));
    let live_status = Arc::new(Mutex::new("active"));
    let quota_calls = Arc::new(Mutex::new(0usize));
    let api_enabled = enabled.clone();
    let api_status = live_status.clone();
    let api_quota_calls = quota_calls.clone();
    let collector = Collector::new(
        cache.clone(),
        api(move |method, path, body| match (method, path) {
            ("GET", "/auth-files") => {
                let mut f = file("codex");
                let is_enabled = *api_enabled.lock().unwrap();
                f["disabled"] = json!(!is_enabled);
                f["status"] = json!(if is_enabled {
                    *api_status.lock().unwrap()
                } else {
                    "disabled"
                });
                Ok(json!({"files": [f]}))
            }
            ("PATCH", "/auth-files/status") => {
                let body = body.unwrap();
                assert_eq!(body["name"], "account.json");
                *api_enabled.lock().unwrap() = body["disabled"] == false;
                Ok(json!({}))
            }
            ("GET", "/auth-files/models?name=account.json") => Ok(json!({"models": []})),
            (_, "/api-call") => {
                *api_quota_calls.lock().unwrap() += 1;
                panic!("toggle and cached collect tick must not fetch quota");
            }
            _ => panic!("unexpected request: {method} {path}"),
        }),
    );
    collector.toggle("account", false, 1100.).await.unwrap();
    assert_eq!(*quota_calls.lock().unwrap(), 0);
    assert!(
        cache
            .get("orbit:ai-router:account:account")
            .await
            .unwrap()
            .is_none()
    );

    for (tick, status) in [(1160., "active"), (1220., "error"), (1280., "active")] {
        *live_status.lock().unwrap() = status;
        collector.collect(tick).await.unwrap();
        let snapshot = collector.snapshot(tick).await.unwrap();
        let account = &snapshot["accounts"][0];
        assert_eq!(account["disabled"], false);
        assert_eq!(account["status"], status);
        assert_eq!(account["next_check_at"], 4600.);
    }
    assert_eq!(*quota_calls.lock().unwrap(), 0);
}
#[test]
fn provider_windows_and_projection_keep_the_published_contract() {
    let cases = [
        (
            "grok",
            json!({"config":{"creditUsagePercent":42,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"}}}),
            "7d",
            42.,
        ),
        (
            "kimi",
            json!({"limits":[{"window":{"duration":5,"timeUnit":"TIME_UNIT_HOUR"},"detail":{"used":"3","limit":"10"}}]}),
            "5h",
            30.,
        ),
        (
            "antigravity",
            json!({"groups":[{"displayName":"Gemini Models","buckets":[{"remainingFraction":0.7,"window":"weekly"}]}]}),
            "Gemini models · Weekly limit",
            30.,
        ),
        (
            "claude",
            json!({"limits":[{"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5"}},"is_active":true,"percent":10}],"iguana_necktie":{"utilization":99}}),
            "7-day Fable 5",
            10.,
        ),
    ];
    for (provider, body, label, used) in cases {
        let windows = windows(provider, &body).unwrap();
        assert_eq!(windows[0]["label"], label);
        assert!((number(&windows[0]["used_percent"]).unwrap() - used).abs() < 1e-10);
    }
    let accounts = json!([
        {"id":"one","label":"One","provider":"grok","disabled":false,"windows":[{"label":"7d","used_percent":20,"resets_at":"2030-01-01T00:00:00Z"}]},
        {"id":"two","label":"Two","provider":"grok","disabled":false,"windows":[{"label":"7d","used_percent":60,"resets_at":"2031-01-01T00:00:00Z"}]},
        {"id":"off","label":"Off","provider":"grok","disabled":true,"windows":[{"label":"7d","used_percent":100}]}
    ]);
    let snapshot = json!({"providers":snapshot::pools(array(&accounts)),"collected_at":"2026-09-21T10:00:00+00:00"});
    let view = snapshot::codexbar(&snapshot);
    assert_eq!(view["providers"][0]["id"], "xai");
    assert_eq!(view["providers"][0]["windows"][0]["usedPercent"], 40.);
    assert_eq!(view["providers"][0]["windows"][0]["coveredAccounts"], 2);
    assert_eq!(
        snapshot::quota_stats(&snapshot)["providers"]["grok"]["remaining_percent"],
        60.
    );
    assert!(number(&view["updatedAt"]).unwrap() > 0.);
}
#[test]
fn model_normalization_and_retry_after() {
    let models = models_from_file(
        &json!({"provider":"antigravity"}),
        &json!({"models":[{"id":"a","owned_by":"Anthropic"},{"id":"a","owned_by":"openai"},{"id":"b","owned_by":"moonshot"},{"id":"c","owned_by":"google"},{"id":"d","type":"openai"},{"id":5}]}),
    );
    assert_eq!(
        json!(models),
        json!([{"id":"a","provider":"claude"},{"id":"b","provider":"kimi"},{"id":"c","provider":"google"},{"id":"d","provider":"antigravity"}])
    );
    assert_eq!(retry_delay(&json!({"retry-after":["10"]}), 0.), 10.);
    assert_eq!(
        retry_delay(&json!({"Retry-After":"Thu, 01 Jan 1970 00:01:00 GMT"}), 10.),
        50.
    );
    assert_eq!(retry_delay(&json!({"Retry-After":"invalid"}), 10.), 0.);
}

#[tokio::test]
async fn corrupt_cache_is_reported_without_killing_the_poll_loop() {
    let cache = Memory::default();
    let collector = Collector::new(
        cache.clone(),
        api(|_, _, _| panic!("invalid cache must not poll")),
    );
    cache.set(SNAPSHOT_KEY, "[]", None).await.unwrap();
    assert_eq!(collector.collect(1000.).await, Err(Error::Cache));
    assert_eq!(cache.get(LOCK_KEY).await.unwrap(), None);
    cache
        .set(SNAPSHOT_KEY, r#"{"accounts":[]}"#, None)
        .await
        .unwrap();
    cache
        .set("orbit:ai-router:account:account", "false", None)
        .await
        .unwrap();
    assert_eq!(
        collector.account(&file("codex"), &[], 1000.).await,
        Err(Error::Cache)
    );
    assert_eq!(
        crate::quota::timestamp(&json!("2026-09-21T10:00:00+0000")),
        crate::quota::timestamp(&json!("2026-09-21T10:00:00Z"))
    );
}

#[tokio::test]
async fn grok_period_only_response_uses_the_text_billing_proxy_once() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let collector = Collector::new(
        Memory::default(),
        api(move |method, path, body| {
            assert_eq!((method, path), ("POST", "/api-call"));
            let body = body.unwrap();
            assert_eq!(body["auth_index"], "account");
            assert_eq!(body["header"]["Authorization"], "Bearer $TOKEN$");
            let mut calls = recorded.lock().unwrap();
            calls.push(body.clone());
            if calls.len() == 1 {
                assert_eq!(body["header"]["X-XAI-Token-Auth"], "xai-grok-cli");
                Ok(
                    json!({"status_code":200,"body":{"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"}}}}),
                )
            } else {
                assert_eq!(body["header"]["Content-Type"], "application/grpc-web-text");
                assert_eq!(
                    body["url"],
                    "https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig"
                );
                assert_eq!(body["data"], "AAAAAAA=");
                Ok(
                    json!({"status_code":200,"body":crate::grpc::tests::fixture(None, 900, 2000, "0", &[], 1)}),
                )
            }
        }),
    );
    let account = collector
        .account(&file("xai"), &[], 1000.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account["windows"][0]["remaining_percent"], 100.);
    assert_eq!(account["next_check_at"], 1300.);
    assert_eq!(calls.lock().unwrap().len(), 2);
}

/// The snapshot the collector publishes, as the Gateway's routed-client trigger reads it: pools come from the accounts alone and
/// model ownership from the model lists alone, so either can change while the other stays (tests/fixtures/snapshot-pools-and-models.json).
#[tokio::test]
async fn published_snapshot_keeps_pool_membership_apart_from_model_ownership() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/snapshot-pools-and-models.json"
    ))
    .unwrap();
    let published = |case: &str| {
        let accounts: Vec<Value> = fixture[case]["accounts"].as_array().unwrap().clone();
        json!({"providers": snapshot::pools(&accounts), "accounts": accounts, "models": fixture[case]["models"], "collected_at": "2026-11-27T18:00:00Z"})
    };
    let pools = |snapshot: &Value| {
        snapshot["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pool| pool["provider"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let before = published("before");
    let pool_left = published("pool_left");
    let model_moved = published("model_moved");

    assert_eq!(pools(&before), ["claude", "codex"]);
    assert_eq!(pools(&pool_left), ["claude"]);
    assert_eq!(pool_left["models"], before["models"]);
    assert_eq!(pools(&model_moved), pools(&before));
    assert_ne!(model_moved["models"], before["models"]);
    // The keys the Gateway hydrates (AiRouterSnapshotStore).
    let cache = Memory::default();
    let collector = Collector::new(cache.clone(), api(|_, _, _| Ok(json!({}))));
    collector.publish(pool_left.clone()).await.unwrap();
    let stored = cache.value(SNAPSHOT_KEY);
    assert_eq!(stored["providers"][0]["provider"], "claude");
    assert_eq!(stored["models"], pool_left["models"]);
    assert_eq!(stored["collected_at"], "2026-11-27T18:00:00Z");
}

/// What CLIProxyAPI's disable does to a call from the collector.
#[derive(Clone, Copy, PartialEq)]
enum Disable {
    Applies,
    /// A 4xx answer: the call did not take effect.
    Rejected,
    /// The call took effect and its response was lost.
    Lost,
    /// The call did not take effect and gave no response.
    Dropped,
}
/// One CLIProxyAPI account file, as the real one behaves: it drops its error only when a disabled account is enabled again.
struct Live {
    file: Value,
    quota: Value,
    patches: Vec<bool>,
    lists: usize,
    /// An operator disables the account in CLIProxyAPI itself when this list of the files is read.
    operator_disables_at_list: Option<usize>,
    disable: Disable,
    fail_enable: usize,
    after_disable: Option<Box<dyn Fn() + Send>>,
}
fn live(fields: Value) -> Arc<Mutex<Live>> {
    let mut file = file("codex");
    file["status"] = json!("error");
    for (key, value) in fields.as_object().unwrap() {
        file[key] = value.clone();
    }
    Arc::new(Mutex::new(Live {
        file,
        quota: quota(),
        patches: vec![],
        lists: 0,
        operator_disables_at_list: None,
        disable: Disable::Applies,
        fail_enable: 0,
        after_disable: None,
    }))
}
fn proxy(live: &Arc<Mutex<Live>>) -> MockApi {
    let live = live.clone();
    api(move |method, path, body| {
        let mut live = live.lock().unwrap();
        match (method, path) {
            ("GET", "/auth-files") => {
                live.lists += 1;
                if live.operator_disables_at_list == Some(live.lists) {
                    live.file["disabled"] = json!(true);
                    live.file["status"] = json!("disabled");
                }
                Ok(json!({"files": [live.file.clone()]}))
            }
            ("GET", "/auth-files/models?name=account.json") => Ok(json!({"models": []})),
            ("POST", "/api-call") => Ok(live.quota.clone()),
            ("PATCH", "/auth-files/status") => {
                let body = body.unwrap();
                assert_eq!(body["name"], "account.json");
                let disabled = body["disabled"].as_bool().unwrap();
                live.patches.push(disabled);
                if disabled {
                    match live.disable {
                        Disable::Rejected => return Err(Error::Http(400, 0.)),
                        Disable::Dropped => return Err(Error::Request),
                        Disable::Applies | Disable::Lost => {}
                    }
                    live.file["disabled"] = json!(true);
                    live.file["status"] = json!("disabled");
                    if live.disable == Disable::Lost {
                        return Err(Error::Request);
                    }
                    if let Some(hook) = &live.after_disable {
                        hook();
                    }
                } else {
                    if live.fail_enable > 0 {
                        live.fail_enable -= 1;
                        return Err(Error::Request);
                    }
                    if live.file["disabled"] == true {
                        live.file["status"] = json!("active");
                        live.file["status_message"] = json!("");
                        live.file["next_retry_after"] = Value::Null;
                    }
                    live.file["disabled"] = json!(false);
                }
                Ok(json!({"status": "ok"}))
            }
            _ => panic!("unexpected request: {method} {path}"),
        }
    })
}
fn exhausted() -> Value {
    json!({"status_code": 200, "body": {"rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000, "reset_at": 2000000000}}}})
}
const ACCOUNT: &str = "orbit:ai-router:account:account";
/// 2026-12-03T10:00:00Z, the retry time that CLIProxyAPI names in the tests below.
const RETRY: f64 = 1796292000.;
fn quota_error(status: u64) -> Value {
    json!({"status_code": status, "header": {"Retry-After": ["7200"]}, "body": "private diagnostic"})
}
fn retrying(quota_body: Value) -> Arc<Mutex<Live>> {
    let live = live(
        json!({"status_message": "quota exhausted", "next_retry_after": "2026-12-03T10:00:00Z"}),
    );
    live.lock().unwrap().quota = quota_body;
    live
}

#[tokio::test]
async fn a_quota_cooldown_that_the_fresh_quota_shows_is_over_is_cleared_once() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted", "unavailable": true}));
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    // Disabled and enabled again, in that order: the only way CLIProxyAPI drops a cooldown.
    assert_eq!(live.lock().unwrap().patches, [true, false]);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["status"], "active");
    assert_eq!(account["disabled"], false);
    assert_eq!(account["cooldown_reset_at"], 1000.);
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    assert_eq!(account["windows"][0]["remaining_percent"], 79.);
    let snapshot = collector.snapshot(1000.).await.unwrap();
    assert_eq!(snapshot["accounts"][0]["status"], "active");
    assert_eq!(
        snapshot::codexbar(&snapshot)["providers"][0]["accounts"][0]["unavailable"],
        false
    );
    // The account is active now: later rounds change nothing.
    collector.collect(1400.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
}
#[tokio::test]
async fn a_credential_failure_and_a_quota_that_is_used_up_stay_as_they_are() {
    for (message, quota_body) in [
        ("unauthorized", quota()),
        ("token expired", quota()),
        ("quota exhausted", exhausted()),
    ] {
        let live = live(json!({"status_message": message}));
        live.lock().unwrap().quota = quota_body;
        let cache = Memory::default();
        let collector = Collector::new(cache.clone(), proxy(&live));
        collector.collect(1000.).await.unwrap();
        assert_eq!(
            live.lock().unwrap().patches,
            Vec::<bool>::new(),
            "{message}"
        );
        assert_eq!(cache.value(ACCOUNT)["status"], "error", "{message}");
    }
}
#[tokio::test]
async fn a_cooldown_whose_retry_time_has_passed_is_cleared_without_a_quota_check() {
    let cache = Memory::default();
    // The quota check fails with a server error: it says nothing of the account, and the next one is an hour away.
    let live = retrying(quota_error(500));
    let collector = Collector::new(cache.clone(), proxy(&live));
    // Two minutes before the retry time: nothing says the cooldown is over.
    collector.collect(RETRY - 120.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
    // A minute after it, before the next quota check is due: only the retry time says so.
    collector.collect(RETRY + 60.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
    assert_eq!(cache.value(ACCOUNT)["status"], "active");
}
#[tokio::test]
async fn an_elapsed_retry_time_does_not_override_evidence_of_a_refused_credential_or_a_used_up_quota()
 {
    for (label, quota_body) in [
        ("an exhausted window that resets later", exhausted()),
        ("a quota refused with 401", quota_error(401)),
        ("a quota refused with 403", quota_error(403)),
        ("the provider's backoff", quota_error(429)),
    ] {
        let cache = Memory::default();
        let live = retrying(quota_body);
        let collector = Collector::new(cache.clone(), proxy(&live));
        collector.collect(RETRY - 120.).await.unwrap();
        collector.collect(RETRY + 60.).await.unwrap();
        assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new(), "{label}");
        assert_eq!(
            cache.value(ACCOUNT)["cooldown_reset_pending"],
            Value::Null,
            "{label}"
        );
    }
}
#[tokio::test]
async fn an_active_provider_backoff_holds_back_an_elapsed_retry_time() {
    let cache = Memory::default();
    let live = retrying(quota_error(500));
    let collector = Collector::new(cache.clone(), proxy(&live));
    // The provider's backoff runs past the retry time, as it does after an Orbit toggle cleared the cached error.
    cache
        .set(
            &format!("{BACKOFF_PREFIX}account"),
            &(RETRY as u64 + 3600).to_string(),
            None,
        )
        .await
        .unwrap();
    collector.collect(RETRY + 60.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
}
#[tokio::test]
async fn an_exhausted_window_that_has_reset_does_not_hold_back_an_elapsed_retry_time() {
    let cache = Memory::default();
    let live = retrying(
        json!({"status_code": 200, "body": {"rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000, "reset_at": RETRY as u64 + 30}}}}),
    );
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(RETRY - 120.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
    // The window reset 30 seconds after the retry time; the next quota check is not due.
    collector.collect(RETRY + 60.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
}
#[tokio::test]
async fn a_cooldown_that_returns_is_not_cleared_again_within_the_spacing() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
    // The provider enforces a limit the quota windows do not show.
    {
        let mut live = live.lock().unwrap();
        live.file["status"] = json!("error");
        live.file["status_message"] = json!("quota exhausted");
    }
    collector.collect(1400.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
    collector.collect(2000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false, true, false]);
}
#[tokio::test]
async fn a_disable_that_fails_does_not_end_the_round_and_a_rejected_one_leaves_no_record() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    live.lock().unwrap().disable = Disable::Rejected;
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true]);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["status"], "error");
    // The 4xx answer says the disable did not apply: no reset is pending. The attempt time stays, so it is not repeated at once.
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    assert_eq!(account["cooldown_reset_at"], 1000.);
    assert_eq!(
        collector.snapshot(1000.).await.unwrap()["accounts"][0]["id"],
        "account"
    );
}
#[tokio::test]
async fn a_lost_disable_response_keeps_the_record_and_the_next_round_enables_the_account() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    live.lock().unwrap().disable = Disable::Lost;
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    // The disable applied and the response was lost: the account is disabled and the record says Orbit did it.
    assert_eq!(live.lock().unwrap().patches, [true]);
    assert_eq!(live.lock().unwrap().file["disabled"], true);
    assert_eq!(cache.value(ACCOUNT)["cooldown_reset_pending"], true);
    collector.collect(1100.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false]);
    assert_eq!(live.lock().unwrap().file["disabled"], false);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["status"], "active");
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    assert_eq!(
        collector.snapshot(1100.).await.unwrap()["accounts"][0]["disabled"],
        false
    );
}
#[tokio::test]
async fn a_dropped_disable_leaves_a_record_that_the_next_round_ends_without_an_enable() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    live.lock().unwrap().disable = Disable::Dropped;
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true]);
    assert_eq!(cache.value(ACCOUNT)["cooldown_reset_pending"], true);
    // The account is enabled still: the round ends the record, and the 15 minutes since the attempt hold the next clear back.
    collector.collect(1400.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true]);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    assert_eq!(account["cooldown_reset_at"], 1000.);
}
#[tokio::test]
async fn an_operator_who_disabled_the_account_before_the_reset_is_not_overridden() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    // The round's list is the first read of the files; the reset reads the live file again as the second.
    live.lock().unwrap().operator_disables_at_list = Some(2);
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
    assert_eq!(live.lock().unwrap().file["disabled"], true);
    assert_eq!(cache.value(ACCOUNT)["cooldown_reset_pending"], Value::Null);
}
#[tokio::test]
async fn an_operator_who_disables_through_orbit_during_the_reset_is_not_overridden() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    // What the toggle writes into the account's entry when it runs between the reset's disable and its enable.
    let edited = cache.clone();
    live.lock().unwrap().after_disable = Some(Box::new(move || {
        let mut record = edited.value(ACCOUNT);
        record["disabled"] = json!(true);
        record["cooldown_reset_pending"] = Value::Null;
        edited
            .0
            .lock()
            .unwrap()
            .insert(ACCOUNT.into(), record.to_string());
    }));
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true]);
    assert_eq!(live.lock().unwrap().file["disabled"], true);
    assert_eq!(
        collector.snapshot(1000.).await.unwrap()["accounts"][0]["status"],
        "disabled"
    );
}
#[tokio::test]
async fn a_toggle_after_an_interrupted_reset_keeps_the_account_disabled() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    live.lock().unwrap().disable = Disable::Lost;
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(cache.value(ACCOUNT)["cooldown_reset_pending"], true);
    live.lock().unwrap().disable = Disable::Applies;
    collector.toggle("account", true, 1050.).await.unwrap();
    assert_eq!(cache.value(ACCOUNT)["cooldown_reset_pending"], Value::Null);
    collector.collect(1100.).await.unwrap();
    // The operator's disable stands: no enable followed it.
    assert_eq!(live.lock().unwrap().patches, [true, true]);
    assert_eq!(live.lock().unwrap().file["disabled"], true);
}
#[tokio::test]
async fn an_interrupted_enable_is_finished_and_the_spacing_holds_from_the_attempt() {
    let cache = Memory::default();
    let live = live(json!({"status_message": "quota exhausted"}));
    live.lock().unwrap().fail_enable = 2;
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    // The disable went through and the enable failed twice: the account stays marked, with the time of the attempt.
    assert_eq!(live.lock().unwrap().patches, [true, false, false]);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["cooldown_reset_pending"], true);
    assert_eq!(account["cooldown_reset_at"], 1000.);
    assert_eq!(live.lock().unwrap().file["disabled"], true);
    collector.collect(1100.).await.unwrap();
    assert_eq!(live.lock().unwrap().file["disabled"], false);
    let account = cache.value(ACCOUNT);
    assert_eq!(account["status"], "active");
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    // Recovery counts as the end of the reset: the 15 minutes run from it, though the error returns and the quota shows headroom.
    live.lock().unwrap().file["status"] = json!("error");
    live.lock().unwrap().file["status_message"] = json!("quota exhausted");
    collector.collect(1400.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, [true, false, false, false]);
    collector.collect(2100.).await.unwrap();
    assert_eq!(
        live.lock().unwrap().patches,
        [true, false, false, false, true, false]
    );
}
#[tokio::test]
async fn a_reset_that_stopped_before_its_disable_keeps_its_attempt_time() {
    let cache = Memory::default();
    // The collector stopped after it wrote the record and before its disable: the account is enabled and in error still.
    cache.0.lock().unwrap().insert(
        ACCOUNT.into(),
        json!({"id": "account", "windows": [], "cooldown_reset_at": 1000., "cooldown_reset_pending": true}).to_string(),
    );
    let live = live(json!({"status_message": "quota exhausted"}));
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1100.).await.unwrap();
    // The record is ended without an enable, and the quota's headroom does not start a second reset within the 15 minutes.
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
    let account = cache.value(ACCOUNT);
    assert_eq!(account["cooldown_reset_pending"], Value::Null);
    assert_eq!(account["cooldown_reset_at"], 1000.);
    assert_eq!(account["windows"][0]["remaining_percent"], 79.);
}
#[tokio::test]
async fn an_operator_who_disables_an_account_is_not_overridden() {
    let cache = Memory::default();
    let live =
        live(json!({"status_message": "quota exhausted", "disabled": true, "status": "disabled"}));
    let collector = Collector::new(cache.clone(), proxy(&live));
    collector.collect(1000.).await.unwrap();
    assert_eq!(live.lock().unwrap().patches, Vec::<bool>::new());
    assert_eq!(
        collector.snapshot(1000.).await.unwrap()["accounts"][0]["status"],
        "disabled"
    );
}
