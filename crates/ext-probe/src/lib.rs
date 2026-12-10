//! A test-only extension that exercises the Gateway's extension switch and hooks.

use axum::{Extension as RequestExtension, Json};
use futures::future::BoxFuture;
use laravel::{
    container::Inject,
    db::{Connection, Migrations},
};
use orbit_extension::{
    Api, Caller, EncryptedColumn, EncryptedTable, Extension, Host, HostResult, Refusal, Registry,
    ToolInput,
    live::{self, Audience, LiveEvent, RecordId},
};
use serde::Serialize;
use serde_json::{Map, Value, json};

/// The probe's switch slug.
pub const SLUG: &str = "probe";
const SETTING: &str = "probe_setting";

laravel::db::migrations!(fn probe_migrations = "database/migrations");

#[derive(Debug)]
struct Probe;

#[derive(Serialize)]
struct SettingChanged<'a> {
    value: &'a str,
}

impl Extension for Probe {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "A test extension that exercises the switch and Gateway hooks."
    }

    fn routes(&self, route: &mut Api<'_>) {
        const PING: &str = "probe:ping";
        const CALLER: &str = "probe:caller";

        route.get(PING, "/probe", async || {
            Json(json!({"data": {"pong": true}}))
        });
        route.get(
            CALLER,
            "/probe/caller",
            async |host: Inject<dyn Host>, RequestExtension(caller): RequestExtension<Caller>| {
                describe_caller(&*host, caller).await.map(Json)
            },
        );
        // The API document leaves test-only routes out, so the probe supplies its own MCP input.
        for name in [PING, CALLER] {
            route.tool_input(
                name,
                ToolInput {
                    path: &[],
                    query: &[],
                    body: None,
                    schema: no_arguments,
                },
            );
        }
    }

    fn migrations(&self) -> Migrations {
        probe_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "probe_secrets",
                &[
                    EncryptedColumn::Text("secret"),
                    EncryptedColumn::Json("settings"),
                ],
            )]
        }
    }

    fn project_settings(&self) -> &'static [&'static str] {
        &[SETTING]
    }

    fn show_project_settings(
        &self,
        project_id: i64,
    ) -> BoxFuture<'_, HostResult<Map<String, Value>>> {
        Box::pin(async move {
            let value = database()
                .await?
                .query("SELECT value FROM probe_project_settings WHERE project_id = ?1")
                .bind(project_id)
                .scalar::<String>()
                .await
                .map_err(database_error)?;
            Ok(Map::from_iter([(SETTING.into(), json!(value))]))
        })
    }

    fn update_project_settings(
        &self,
        project_id: i64,
        changes: Map<String, Value>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let value = changes
                .get(SETTING)
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    refusal("probe.invalid_setting", "Expected a string.", project_id)
                })?;
            database()
                .await?
                .query(
                    "INSERT INTO probe_project_settings (project_id, value) VALUES (?1, ?2)
                            ON CONFLICT (project_id) DO UPDATE SET value = excluded.value",
                )
                .bind(project_id)
                .bind(value)
                .statement()
                .await
                .map_err(database_error)?;

            live::publish(LiveEvent {
                kind: "probe.setting_changed",
                id: RecordId::Number(project_id),
                audience: if value == "profile" {
                    Audience::Profile(project_id)
                } else {
                    Audience::Fleet
                },
                data: SettingChanged { value },
            })
            .await?;

            if value == "reject" {
                return Err(refusal(
                    "probe.setting_refused",
                    "The probe refused this setting.",
                    project_id,
                ));
            }
            Ok(())
        })
    }

    fn destroying_project(&self, project_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let previous = database()
                .await?
                .query("DELETE FROM probe_project_settings WHERE project_id = ?1 RETURNING value")
                .bind(project_id)
                .scalar::<String>()
                .await
                .map_err(database_error)?;
            if previous.as_deref() == Some("held") {
                return Err(refusal(
                    "probe.project_held",
                    "The probe still uses this Project.",
                    project_id,
                ));
            }
            Ok(())
        })
    }
}

fn no_arguments() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

async fn describe_caller(host: &dyn Host, caller: Caller) -> HostResult<Value> {
    let name = caller.node().ok_or_else(|| {
        Refusal::new(
            403,
            "probe.caller_unknown",
            "A registered calling node is required.",
        )
        .with_details(json!({"identity": "unidentified"}))
    })?;
    let node = host
        .node(name)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", "The calling node disappeared."))?;
    Ok(json!({"data": {"node": node.name, "online": node.online}}))
}

async fn database() -> HostResult<Connection> {
    laravel::container::resolve::<dyn Host>()
        .await
        .map_err(database_error)?
        .database()
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "probe.database_failed",
        "The probe could not access its records.",
    )
}

fn refusal(code: &'static str, message: &'static str, project_id: i64) -> Refusal {
    Refusal::conflict(code, message).with_details(json!({"project_id": project_id}))
}

/// Adds the probe to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Probe);
}
