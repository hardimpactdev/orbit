//! Keeps the Metrics role fence across preparation, Gateway signing, and publication.

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use laravel::{db::AnyTransaction, http::client::reqwest};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, WRITER, receipt_bound},
    families::{EngineHandler, receipt_plan},
};

use super::{
    metrics_credentials_reset::{GatewayGrafana, Grafana, Login},
    metrics_credentials_worker::{ACTIVE_KEY, protected_setting},
};

const KIND: &str = "metrics.enable";
const CSR: &str = "metrics-csr";
const DIRECTORY: &str = "/etc/caddy/orbit-metrics-cert-current";
static PUBLICATION: Mutex<()> = Mutex::const_new(());

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

#[derive(Deserialize)]
struct Publication {
    node: i64,
    address: IpAddr,
    domain: String,
    root: String,
    root_hash: String,
    key: String,
    password_sha256: String,
    steps: Value,
}

fn admitted(row: &OpRow, state: &Value) -> bool {
    row.kind == KIND
        && row.status == "running"
        && row.lock_key.as_deref() == Some("metrics:role")
        && state["engine"]["owner"] == "rust"
        && state["engine"]["receipt_plan"]["kind"] == KIND
        && state["swamp_run_id"] == format!("engine-{}", row.id)
}

fn invalid() -> laravel::Error {
    engine::fail("metrics.enable_binding_invalid")
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    record_csr(id, None).await?;
    receipt_plan::advance(id, deadline).await?;
    finish_phase(id).await
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, step)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    if step == CSR {
        record_csr(id, Some((node, line))).await?;
        receipt_plan::advance(id, false).await?;
    } else {
        receipt_plan::on_receipt(node, line).await?;
    }
    finish_phase(id).await
}

/// CSR receipts carry public PEM, while the shared receipt graph compares structured JSON output.
async fn record_csr(id: i64, delivery: Option<(i64, Value)>) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(row) = engine::operation(&mut tx, id).await? else {
        return Ok(());
    };
    let state = engine::state_of(&row);
    if !admitted(&row, &state) || state["engine"]["metrics_enable_phase"] != "prepare" {
        return Ok(());
    }
    if state["engine"]["receipt_plan"]["steps"][CSR]["receipt_expect"]["format"] != "pem-csr" {
        return Ok(());
    }
    let steps = engine::steps(&mut tx, id).await?;
    let Some(step) = steps
        .iter()
        .find(|step| step.name == CSR && step.status == "sent" && step.action == "tls.ensure_csr")
    else {
        return Ok(());
    };
    let journal = &state["engine"]["receipt_journal"];
    let published = &state["engine"]["receipt_publication"];
    let line = match &delivery {
        Some((node, line)) if *node == step.node_id => line,
        None if published["step"] == CSR
            && journal["publication"] == *published
            && journal["result"].is_object() =>
        {
            &journal["result"]
        }
        _ => return Ok(()),
    };
    if let Some(result) =
        receipt_bound::result(step, line, &format!("{id}:{CSR}"), "output", |pem| {
            pem.len() <= 16_384
                && pem.starts_with("-----BEGIN CERTIFICATE REQUEST-----")
                && pem
                    .trim_end()
                    .ends_with("-----END CERTIFICATE REQUEST-----")
        })
    {
        receipt_bound::record(&mut tx, step, result).await?;
    }
    tx.commit().await
}

async fn finish_phase(id: i64) -> laravel::Result<()> {
    let _publication = PUBLICATION.lock().await;
    let db = gateway_db()?;
    let writer = WRITER.lock().await;
    let mut tx = db.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(row) = engine::operation(&mut tx, id).await? else {
        return Ok(());
    };
    let before = engine::state_of(&row);
    if !admitted(&row, &before) || before["engine"]["receipt_outcome"]["status"] != "succeeded" {
        return Ok(());
    }
    let phase = before["engine"]["metrics_enable_phase"]
        .as_str()
        .ok_or_else(invalid)?;
    if phase == "settled" {
        return Ok(());
    }
    let publication: Publication =
        serde_json::from_value(before["metrics_publication"].clone()).map_err(|_| invalid())?;
    let deadline = before["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(invalid)?;
    let prepare = phase == "prepare";
    let steps = engine::steps(&mut tx, id).await?;
    let (generation, request) = if prepare {
        let csr = steps
            .iter()
            .find(|step| {
                step.name == CSR && step.status == "done" && step.node_id == publication.node
            })
            .ok_or_else(invalid)?;
        (
            protected_setting(&mut tx, publication.node, ACTIVE_KEY).await?,
            csr.output.clone(),
        )
    } else {
        (None, None)
    };
    tx.commit().await?;
    drop(writer);

    let outcome = if row.cancel_requested_at.is_some() || engine::now_ms() >= deadline {
        None
    } else if prepare {
        let request = request.as_deref().ok_or_else(invalid)?;
        prepare_site(
            &publication,
            generation.as_ref().map(|(_, secret)| secret.as_str()),
            request,
        )
        .await
        .ok()
    } else if phase == "publish" && site_answers(&publication).await {
        Some(Vec::new())
    } else {
        None
    };

    let writer = WRITER.lock().await;
    let mut tx = db.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(current) = engine::operation(&mut tx, id).await? else {
        return Ok(());
    };
    let mut state = engine::state_of(&current);
    if !admitted(&current, &state) || state != before {
        return Ok(());
    }
    let cancelled = current.cancel_requested_at.is_some();
    let now = engine::now_ms();
    let expired = now >= deadline;
    let continue_publication = match outcome {
        Some(next) if !cancelled && !expired && !next.is_empty() => {
            let specs = append_steps(&mut tx, id, publication.node, next).await?;
            state["engine"]["receipt_plan"]["steps"] = specs;
            state["engine"]["metrics_enable_phase"] = json!("publish");
            state["engine"]["receipt_outcome"] = Value::Null;
            state["engine"]["finished_ms"] = Value::Null;
            true
        }
        settled => {
            if cancelled || expired || settled.is_none() {
                state["engine"]["receipt_outcome"]["status"] = json!(if cancelled && !expired {
                    "cancelled"
                } else {
                    "failed"
                });
                state["engine"]["receipt_outcome"]["timed_out"] = json!(expired);
                state["engine"]["receipt_outcome"]["failed_step"] = json!(if prepare {
                    "metrics-sign-site"
                } else {
                    "metrics-verify-site"
                });
            }
            state["engine"]["finished_ms"] = json!(now);
            state["engine"]["metrics_enable_phase"] = json!("settled");
            state["metrics_publication"] = Value::Null;
            false
        }
    };
    engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
    tx.commit().await?;
    drop(writer);

    if continue_publication {
        receipt_plan::advance(id, false).await?;
    }
    Ok(())
}

type Steps = Vec<(&'static str, Value)>;

async fn prepare_site(
    publication: &Publication,
    secret: Option<&str>,
    request: &str,
) -> laravel::Result<Steps> {
    let secret = secret.ok_or_else(invalid)?;
    if publication.domain != "metrics.orbit"
        || !publication.address.is_ipv4()
        || hex::encode(Sha256::digest(secret.as_bytes())) != publication.password_sha256
        || hex::encode(Sha256::digest(publication.root.as_bytes())) != publication.root_hash
    {
        return Err(invalid());
    }
    let mut grafana = GatewayGrafana {
        source: publication.address,
        target: SocketAddr::new(publication.address, 3000),
        active: secret,
        pending: secret,
    };
    if !matches!(grafana.pending_login().await, Login::Admin) {
        return Err(engine::fail("metrics.grafana_login_unconfirmed"));
    }
    let leaf = crate::route_publication::sign_leaf(&publication.domain, request, &publication.root)
        .await?;
    let owner = |mode: &str| json!({"user":"root", "group":"caddy", "mode":mode});
    let file = |name: &str, content: &str| {
        json!({
            "action":"file.create_if_absent", "input":{
                "path": format!("{DIRECTORY}/{name}"),
                "content":{"blob":{"content":content}}, "owner":owner("0640")
            }
        })
    };
    Ok(vec![
        (
            "metrics-certificate-directory",
            json!({
                "action":"file.ensure", "input":{"state":"directory","path":DIRECTORY,"owner":owner("0750")}
            }),
        ),
        (
            "metrics-install-key",
            json!({
                "action":"file.ensure", "input":{"state":"file","path":format!("{DIRECTORY}/metrics.key"),
                "source_path":publication.key,"owner":owner("0640")}
            }),
        ),
        ("metrics-install-cert", file("metrics.pem", &leaf)),
        ("metrics-install-ca", file("root-ca.pem", &publication.root)),
        (
            "metrics-allow-gateway",
            publication.steps["metrics-allow-gateway"].clone(),
        ),
        (
            "metrics-publish-site",
            publication.steps["metrics-publish-site"].clone(),
        ),
    ])
}

async fn append_steps(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    steps: Steps,
) -> laravel::Result<Value> {
    let mut after = CSR;
    let mut specs = serde_json::Map::new();
    for (name, mut spec) in steps {
        let action = spec["action"].as_str().ok_or_else(invalid)?;
        tx.query(
            r#"insert into operation_engine_steps (operation_id, name, node_id, action, target, "after", status, sends, budget_ms, resend_ms, optional, on_failure, success)
             values (?, ?, ?, ?, ?, ?, 'pending', 0, 180000, 10000, 0, 0, 'applied')"#,
        )
        .bind(id).bind(name).bind(node).bind(action).bind(node.to_string()).bind(json!([after]).to_string()).statement().await?;
        spec["node"] = json!(node);
        specs.insert(name.to_owned(), spec);
        after = name;
    }
    Ok(Value::Object(specs))
}

async fn site_answers(publication: &Publication) -> bool {
    let endpoint = SocketAddr::new(publication.address, 443);
    let Ok(root) = reqwest::Certificate::from_pem(publication.root.as_bytes()) else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .tls_certs_only([root])
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(&publication.domain, endpoint)
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let url = format!("https://{}/", publication.domain);
    for attempt in 0..3 {
        if client.get(&url).send().await.is_ok() {
            return true;
        }
        if attempt != 2 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(laravel::db::FromRow)]
    struct Inserted {
        name: String,
        target: String,
        predecessor: String,
    }

    #[tokio::test]
    async fn publication_steps_retain_the_original_operation_target_and_predecessor() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query(r#"create table operation_engine_steps (
                operation_id integer, name text, node_id integer, action text, target text, "after" text,
                status text, sends integer, budget_ms integer, resend_ms integer,
                optional integer, on_failure integer, success text
            )"#).statement().await.unwrap();
            let mut tx = db.begin().await.unwrap();
            let plan = append_steps(&mut tx, 23, 7, vec![
                ("metrics-install-cert", json!({"action":"file.create_if_absent","input":{"path":"/cert"}})),
                ("metrics-publish-site", json!({"action":"config.apply","input":{"lock":"/lock"}})),
            ]).await.unwrap();
            tx.commit().await.unwrap();

            let stored: Vec<Inserted> = db.query(r#"select name, target, "after" as predecessor
                from operation_engine_steps where operation_id=23 and node_id=7 order by rowid"#)
                .select_as().await.unwrap();
            assert_eq!(stored.len(), 2);
            assert_eq!(stored[0].name, "metrics-install-cert");
            assert_eq!(stored[0].target, "7");
            assert_eq!(stored[0].predecessor, json!([CSR]).to_string());
            assert_eq!(stored[1].name, "metrics-publish-site");
            assert_eq!(stored[1].predecessor, json!(["metrics-install-cert"]).to_string());
            assert_eq!(plan["metrics-install-cert"]["node"], 7);
            assert_eq!(plan["metrics-publish-site"]["node"], 7);
        }).await;
    }
}
