//! `.env` routes: `env:update` (`PUT /instances/{instance}/environment/{key}`) and `env:sync`
//! (`POST /instances/{instance}/environment/sync`), at Orbit's paths.
//!
//! A production Instance syncs through its live release (`env.sync`, Orbit's production `env:sync`): the release gets
//! the `.env` the Gateway renders, its configuration cache again and a web server reload, and its running Processes
//! that restart on deploy restart. `env:update` of a production Instance stores the value and starts that sync; before
//! the first release the sync contacts no node and answers `release: pending`, and the first release renders the value.
//!
//! A development Instance:
//! `env:update` writes the one key's line into the Instance's `.env` and stores the value encrypted once the node wrote
//! it; a failed write stores nothing. `env:sync` writes every stored key. Both answer 202 with an
//! `instance.sync_environment` Operation ([`environment`]). Every other line of `.env` stays, so a key added by hand
//! survives; `env:sync` with `force: true` writes exactly the stored keys, as Orbit's `--force` replaces the file. A
//! value never shows in a reply, an Operation, Activity or a log. A sleeping Instance is refused (Orbit's
//! `process.target_inactive`): neither command wakes it.
//! The Instance's application `.env` is separate from the dev runtime's Orbit-managed `instance.env`.

use axum::{
    Json, extract::Path, extract::rejection::JsonRejection, http::StatusCode, response::Response,
};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::Value;

use super::attachments::settled_instance_tx;
use super::{find, status};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::instances as idb,
    operations::{self, environment, production},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("env:sync", "/instances/{instance}/environment/sync", sync);
    route.put(
        "env:update",
        "/instances/{instance}/environment/{key}",
        update,
    );
}

fn invalid(e: &environment::Invalid) -> ApiError {
    let key = e
        .key
        .as_deref()
        .map(|k| format!(", key {k}"))
        .unwrap_or_default();
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "env.configuration_invalid",
        format!(
            "the complete Instance environment configuration is invalid: rule {}{key}",
            e.rule
        ),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    value: String,
}

/// The body without echoing what it held: serde's messages may quote the value.
fn update_body(body: Result<Json<Value>, JsonRejection>) -> ApiResult<String> {
    let refused = || {
        ApiError::validation(
            "value",
            "the body must be a JSON object with one string `value`",
        )
    };
    let Json(body) = body.map_err(|_| refused())?;
    serde_json::from_value::<UpdateBody>(body)
        .map(|b| b.value)
        .map_err(|_| refused())
}

/// A production Instance whose values can change: active, with no other change running.
async fn production_settled(i: &idb::Instance) -> ApiResult<()> {
    if i.status != status::ACTIVE
        || crate::operations::instances::busy(i.id, &operations::instances::busy_kinds()).await
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            format!("instance {} is {} or busy", i.id, i.status),
        ));
    }
    Ok(())
}

/// A production Instance whose live release can take a sync: settled, with a live release.
async fn production_ready(i: &idb::Instance) -> ApiResult<()> {
    production_settled(i).await?;
    if i.release_live.is_none() {
        return Err(ApiError::conflict(
            "process.target_inactive",
            format!("instance {} has no live release", i.id),
        ));
    }
    Ok(())
}

async fn update(
    state: Inject<AppState>,
    Path((id, key)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let value = update_body(body)?;
    let found = find(&id).await?;
    if !found.is_production() {
        super::wait_for_processes(&state, found.id).await?;
    }
    if found.is_production() {
        let (instance_id, op) = crate::api::transaction(async || {
            let i = find(&id).await?;
            // Before the first release the value is only stored: the sync finds no release and the release renders it.
            production_settled(&i).await?;
            let mut after = i.environment.clone();
            after.insert(key.clone(), Value::String(value.clone()));
            environment::validate(&after).map_err(|e| invalid(&e))?;
            idb::put_environment(i.id, &key, &after[&key]).await?;
            let op = operations::record(
                &i.node,
                production::ENV_SYNC,
                serde_json::json!({"instance_id": i.id}),
            )
            .await?;
            Ok((i.id, op))
        })
        .await?;
        operations::run(&state, op.clone(), move |s| {
            production::sync_environment(s, instance_id)
        });
        return Ok(accepted(op));
    }
    let keys = vec![key];
    let (instance_id, op, set) = crate::api::transaction(async || {
        let (i, _) = settled_instance_tx(&state, &id).await?;
        let mut after = i.environment.clone();
        after.insert(keys[0].clone(), Value::String(value.clone()));
        environment::validate(&after).map_err(|e| invalid(&e))?;
        let input = environment::input(i.id, "update", &keys, false);
        let op = operations::record(&i.node, environment::KIND, input).await?;
        // The value is stored only once the node wrote it; until then only the Operation's task holds it.
        let set = serde_json::Map::from_iter([(keys[0].clone(), after[&keys[0]].clone())]);
        Ok((i.id, op, set))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| {
        environment::update(s, instance_id, set)
    });
    Ok(accepted(op))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SyncBody {
    /// Write exactly the stored keys, dropping every other line.
    #[serde(default)]
    force: bool,
}

async fn sync(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let SyncBody { force } = crate::api::optional_json(&body).map_err(|_| {
        ApiError::validation(
            "body",
            "the body must be empty or a JSON object with optional boolean `force`",
        )
    })?;
    let found = find(&id).await?;
    if found.is_production() {
        let (instance_id, op) = crate::api::transaction(async || {
            let i = find(&id).await?;
            production_ready(&i).await?;
            let op = operations::record(
                &i.node,
                production::ENV_SYNC,
                serde_json::json!({"instance_id": i.id}),
            )
            .await?;
            Ok((i.id, op))
        })
        .await?;
        operations::run(&state, op.clone(), move |s| {
            production::sync_environment(s, instance_id)
        });
        return Ok(accepted(op));
    }
    super::wait_for_processes(&state, found.id).await?;
    let (instance_id, keys, op) = crate::api::transaction(async || {
        let (i, _) = settled_instance_tx(&state, &id).await?;
        if i.environment.is_empty() {
            return Err(ApiError::conflict(
                "env.configuration_missing",
                format!("instance {} stores no environment configuration", i.id),
            ));
        }
        let keys: Vec<String> = i.environment.keys().cloned().collect();
        let op = operations::record(
            &i.node,
            environment::KIND,
            environment::input(i.id, "sync", &keys, force),
        )
        .await?;
        Ok((i.id, keys, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| {
        environment::job(s, instance_id, "sync".into(), keys, force)
    });
    Ok(accepted(op))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex, OnceLock};

    use axum::http::Method;
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::action;
    use serde_json::{Value, json};

    use super::*;
    use crate::api::instances::tests::instance_on;
    use crate::api::tests::{assert_operations_hold_none_of, call, finished, state};
    use crate::bus::fake::{Agent, Run};
    use crate::db;

    const SECRET: &str = "s3cret-Value-4711";

    /// Every log line the process writes, at every level, from the first test that asks.
    fn logs() -> Arc<Mutex<Vec<u8>>> {
        static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
        LOGS.get_or_init(|| {
            let buffer = Arc::new(Mutex::new(Vec::new()));
            #[derive(Clone)]
            struct Sink(Arc<Mutex<Vec<u8>>>);
            impl Write for Sink {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let sink = Sink(Arc::clone(&buffer));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || sink.clone())
                .finish();
            tracing::subscriber::set_global_default(subscriber).expect("install env log capture");
            buffer
        })
        .clone()
    }

    fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        assert_eq!(kind, action::INSTANCE_SYNC_ENVIRONMENT);
        let keys: Vec<&str> = params["set"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["key"].as_str().unwrap())
            .collect();
        Ok(
            json!({"environment": {"status": "changed", "written": keys, "added": [], "kept": [],
            "unchanged": [], "removed": []}, "restarted": ["orbit-omega-frankenphp.service"]}),
        )
    }

    fn with_agent() -> Application {
        crate::app::testing_with(|s| {
            s.bus = Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                    .with_agent(Agent::new(answer)),
            );
        })
    }

    fn keeping_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|kind, params| {
                let mut out = answer(kind, params)?;
                let written = out["environment"]["written"].as_array_mut().unwrap();
                written.retain(|key| key != "MAIL_FROM_ADDRESS");
                if written.is_empty() {
                    out["environment"]["status"] = json!("unchanged");
                    out["restarted"] = json!([]);
                }
                // The node kept MAIL_FROM_ADDRESS="hello@${APP_DOMAIN}".
                out["environment"]["kept"] = json!(["MAIL_FROM_ADDRESS"]);
                Ok(out)
            });
            s.bus =
                Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    /// Node `dev` online with the fake agent's seal key, and an active Instance on it storing `APP_KEY=k`.
    async fn fleet(s: &crate::api::tests::TestState) -> i64 {
        db::insert_node("dev", "10.0.0.7", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", Utc::now())
            .await
            .unwrap();
        instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await
    }

    fn runs(s: &crate::api::tests::TestState) -> Vec<Run> {
        s.bus.agent().unwrap().runs()
    }

    fn set(run: &Run) -> Vec<(String, String)> {
        run.params["set"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["key"].as_str().unwrap().to_owned(),
                    p["value"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[laravel::test(app = with_agent)]
    async fn update_stores_the_value_encrypted_and_writes_only_its_line(app: Application) {
        let logs = logs();
        let s = state(&app).await;
        let id = fleet(&s).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{id}/environment/MAIL_PASSWORD"),
            Some(json!({"value": SECRET})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.sync_environment");
        assert_eq!(
            res["data"]["input"],
            json!({"instance_id": id, "operation": "update", "keys": ["MAIL_PASSWORD"], "force": false})
        );
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["keys"], json!(["MAIL_PASSWORD"]));
        assert_eq!(done["result"]["key_count"], 2);
        assert_eq!(done["result"]["changed"], true);

        // The node got that one key and nothing else.
        let runs = runs(&s);
        assert_eq!(runs.len(), 1);
        assert_eq!(set(&runs[0]), [("MAIL_PASSWORD".into(), SECRET.into())]);
        assert_eq!(runs[0].params["application"], "/srv/workspace");

        // Stored encrypted: the column holds no plain text, the store reads it back.
        let column: String = db::sql(
            "SELECT value FROM instance_environment WHERE instance_id = ?1 AND key = 'MAIL_PASSWORD'",
        )
        .unwrap()
        .bind(id)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert!(!column.contains(SECRET));
        let stored = idb::get(id).await.unwrap().unwrap().environment;
        assert_eq!(stored["MAIL_PASSWORD"], SECRET);
        assert_eq!(stored["APP_KEY"], "k");

        // No reply, Operation or log line holds the value.
        let (_, show) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
        let (_, list) = call(&s, Method::GET, "/api/v1/operations", None).await;
        for text in [
            res.to_string(),
            done.to_string(),
            show.to_string(),
            list.to_string(),
        ] {
            assert!(!text.contains(SECRET), "{text}");
        }
        assert_operations_hold_none_of(&[SECRET]).await;
        let audit = db::activities::list(
            &db::activities::Filter {
                command: Some("env:update"),
                ..Default::default()
            },
            1,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
        assert_eq!(audit.status, "succeeded");
        assert!(audit.properties["input"].is_null());
        assert!(!serde_json::to_string(&audit).unwrap().contains(SECRET));
        let logged = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        assert!(!logged.contains(SECRET), "a log line holds the value");
    }

    #[laravel::test(app = with_agent)]
    async fn sync_writes_every_stored_key(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        let mut env = idb::get(id).await.unwrap().unwrap().environment;
        env.insert("MAIL_PASSWORD".into(), json!("two words"));
        idb::set_environment(id, &env, Utc::now()).await.unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(
            res["data"]["input"],
            json!({"instance_id": id, "operation": "sync", "keys": ["APP_KEY", "MAIL_PASSWORD"],
                "force": false})
        );
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["operation"], "sync");
        assert_eq!(
            set(&runs(&s)[0]),
            [
                ("APP_KEY".into(), "k".into()),
                ("MAIL_PASSWORD".into(), "\"two words\"".into())
            ]
        );
        assert!(!done.to_string().contains("two words"));
        assert_eq!(runs(&s)[0].params["replace"], false);
        // Without a body it runs as well.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        finished(&s, res["data"]["id"].as_str().unwrap()).await;
        // `force` makes the file hold exactly the stored keys.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["force"], true);
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(runs(&s)[2].params["replace"], true);
    }

    #[laravel::test(app = keeping_agent)]
    async fn a_kept_reference_fails_update_without_changing_the_store(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        idb::put_environment(id, "MAIL_FROM_ADDRESS", &json!("hello@shop.test"))
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{id}/environment/MAIL_FROM_ADDRESS"),
            Some(json!({"value": SECRET})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("MAIL_FROM_ADDRESS"));
        assert!(!done.to_string().contains(SECRET));
        let stored = idb::get(id).await.unwrap().unwrap().environment;
        assert_eq!(stored["MAIL_FROM_ADDRESS"], "hello@shop.test");
    }

    #[laravel::test(app = keeping_agent)]
    async fn sync_reports_a_kept_reference_outside_the_applied_keys(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        idb::put_environment(id, "MAIL_FROM_ADDRESS", &json!(SECRET))
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["keys"], json!(["APP_KEY"]));
        assert_eq!(
            done["result"]["environment"]["kept"],
            json!(["MAIL_FROM_ADDRESS"])
        );
        assert!(!done.to_string().contains(SECRET));
    }

    #[laravel::test(app = with_agent)]
    async fn environment_changes_hold_the_instance_until_completion(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(action::INSTANCE_SYNC_ENVIRONMENT);
        let path = format!("/api/v1/instances/{id}/environment");
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("{path}/APP_URL"),
            Some(json!({"value": "https://app.test"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        agent.wait_for_held_receipt().await;
        let key = operations::instances::instance_key(id);
        assert!(s.locks.held_by(&key, &[environment::KIND]));
        for (method, suffix, body) in [
            (Method::PUT, "APP_KEY", Some(json!({"value": SECRET}))),
            (Method::POST, "sync", None),
        ] {
            let (status, res) = call(&s, method, &format!("{path}/{suffix}"), body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "instance.lifecycle_busy");
        }
        s.bus.release_held();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(
            s.locks
                .wait_free(
                    &key,
                    &[environment::KIND],
                    std::time::Duration::from_secs(5)
                )
                .await
        );
        let orders = runs(&s);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].kind, action::INSTANCE_SYNC_ENVIRONMENT);
        assert_eq!(
            set(&orders[0]),
            [("APP_URL".into(), "https://app.test".into())]
        );
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().environment["APP_URL"],
            "https://app.test"
        );
    }

    fn failing_agent() -> Application {
        crate::app::testing_with(|s| {
            s.bus = Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Agent::new(
                    |_, _| {
                        Err(orbit_proto::ActionError::coded(
                            "instance.env_write_failed",
                            ".env is read-only",
                        ))
                    },
                )),
            );
        })
    }

    /// The node's write fails: the value is not stored, so the store never holds what `.env` lacks, and the Operation
    /// keeps no copy of it.
    #[laravel::test(app = failing_agent)]
    async fn a_failed_update_stores_nothing(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{id}/environment/APP_KEY"),
            Some(json!({"value": SECRET})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op = res["data"]["id"].as_str().unwrap();
        let done = finished(&s, op).await;
        assert_eq!(done["status"], "failed", "{done}");
        let stored = idb::get(id).await.unwrap().unwrap().environment;
        assert_eq!(
            stored["APP_KEY"], "k",
            "a failed write changed the stored value"
        );
        assert_eq!(stored.len(), 1);
        assert_operations_hold_none_of(&[SECRET]).await;
    }

    /// A sleeping development Instance refuses `env:update` and `env:sync` with Orbit's `process.target_inactive`:
    /// neither wakes it, and nothing is stored.
    #[laravel::test(app = with_agent)]
    async fn a_sleeping_instance_refuses_env_changes(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{id}/environment/MAIL_PASSWORD"),
            Some(json!({"value": SECRET})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "process.target_inactive");
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "process.target_inactive");
        assert_eq!(idb::get(id).await.unwrap().unwrap().environment.len(), 1);
        assert!(runs(&s).is_empty());
    }

    #[laravel::test(app = with_agent)]
    async fn refusals_store_nothing_and_name_no_value(app: Application) {
        let s = state(&app).await;
        let id = fleet(&s).await;
        let put = |key: &str| format!("/api/v1/instances/{id}/environment/{key}");
        for (uri, body, code) in [
            (
                put("1BAD"),
                json!({"value": SECRET}),
                "env.configuration_invalid",
            ),
            (
                put("GOOD"),
                json!({"value": format!("{SECRET}\nX=1")}),
                "env.configuration_invalid",
            ),
            (put("GOOD"), json!({"value": 7}), "validation.failed"),
            (put("GOOD"), json!({}), "validation.failed"),
            (
                put("GOOD"),
                json!({"value": SECRET, "x": SECRET}),
                "validation.failed",
            ),
        ] {
            let (status, res) = call(&s, Method::PUT, &uri, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
            assert_eq!(res["error"]["code"], code, "{res}");
            assert!(!res.to_string().contains(SECRET), "{res}");
        }
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/environment/sync"),
            Some(json!({"force": SECRET})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "validation.failed");
        assert!(!res.to_string().contains(SECRET));
        let (status, _) = call(
            &s,
            Method::PUT,
            "/api/v1/instances/99/environment/GOOD",
            Some(json!({"value": "v"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let creating = instance_on("dev", "blog", "laravel-app", idb::status::CREATING).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{creating}/environment/GOOD"),
            Some(json!({"value": "v"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "env.owner_unavailable");
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().environment.len(),
            1,
            "a refused update stored a key"
        );
        assert!(runs(&s).is_empty());

        let audits = db::activities::list(
            &db::activities::Filter {
                command: Some("env:update"),
                ..Default::default()
            },
            20,
        )
        .await
        .unwrap();
        assert_eq!(audits.len(), 7);
        for audit in audits {
            assert!(audit.properties["input"].is_null());
            assert!(!serde_json::to_string(&audit).unwrap().contains(SECRET));
        }
    }
}
