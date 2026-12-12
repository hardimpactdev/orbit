//! Opt-in Slice 6 integration proofs for disposable Orbit fan-out clones.

mod github;
mod production;
mod services;

use std::{
    net::Ipv4Addr,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

const API_LISTEN: &str = "10.232.2.1:18080";
const API: &str = "http://10.232.2.1:18080/api/v1";
const PROD: &str = "app-prod";
const PROD_IP: Ipv4Addr = Ipv4Addr::new(10, 232, 2, 13);
const DEV: &str = "app-dev";
const DEV_IP: Ipv4Addr = Ipv4Addr::new(10, 232, 2, 12);
const ADMIN: &str = "/run/orbit-caddy/admin.sock";

struct Fleet {
    client: Client,
    name: String,
}

fn client() -> reqwest::ClientBuilder {
    #[expect(
        clippy::disallowed_methods,
        reason = "dev fanout proof helper configures no_proxy, no redirects, and 30s timeout"
    )]
    let builder = Client::builder();
    builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
}

async fn incus(args: &[&str]) -> Result<String> {
    let output = Command::new("incus")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("run clone's Incus client")?;
    ensure!(
        output.status.success(),
        "Incus {} failed: {}",
        args.first().copied().unwrap_or_default(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn guest(node: &str, args: &[&str]) -> Result<String> {
    let mut command = vec!["exec", node, "--"];
    command.extend(args);
    incus(&command)
        .await
        .with_context(|| format!("guest {node}"))
}

async fn container(node: &str, project: &str, name: &str, args: &[&str]) -> Result<String> {
    let mut command = vec!["incus", "exec", "--project", project, name, "--"];
    command.extend(args);
    guest(node, &command).await
}

async fn admin(node: &str, path: &str) -> Result<Value> {
    let body = guest(
        node,
        &[
            "curl",
            "--unix-socket",
            ADMIN,
            "-fsS",
            "--max-time",
            "5",
            &format!("http://localhost{path}"),
        ],
    )
    .await
    .with_context(|| format!("read Caddy admin.sock {path}"))?;
    Ok(serde_json::from_str(&body)?)
}

fn field<'a>(value: &'a Value, path: &str) -> Result<&'a str> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string {path}"))
}

fn number(value: &Value, path: &str) -> Result<i64> {
    value
        .pointer(path)
        .and_then(Value::as_i64)
        .with_context(|| format!("missing integer {path}"))
}

#[expect(
    clippy::print_stdout,
    reason = "fan-out records the proof verdict from stdout"
)]
fn pass(case: &str, evidence: impl std::fmt::Display) {
    println!("PASS {case} {evidence}");
}

#[derive(Deserialize)]
struct Operation {
    id: Value,
    kind: String,
    status: String,
    poll_after_seconds: Option<u64>,
    error_code: Option<String>,
    error: Option<String>,
    input: Value,
    result: Value,
}

impl Fleet {
    async fn connect() -> Result<Self> {
        let marker = std::fs::read_to_string("/etc/orbit/omega-fanout")
            .context("run only inside a dedicated Slice 6 fan-out clone")?;
        let hostname = std::fs::read_to_string("/etc/hostname")?;
        let hostname = hostname.trim();
        ensure!(
            hostname.starts_with("omega-s6-proof")
                && marker
                    .lines()
                    .any(|line| line.strip_prefix("FANOUT_CONTAINER=") == Some(hostname))
                && marker.lines().any(|line| line == "FANOUT_HOST=beast"),
            "refusing to run outside a named Slice 6 fan-out clone"
        );
        let devices: Value =
            serde_json::from_str(&incus(&["query", "/1.0/instances/gateway"]).await?)?;
        let proxy = json!({
            "type": "proxy", "listen": format!("tcp:{API_LISTEN}"),
            "connect": "tcp:10.232.2.11:8080"
        });
        if let Some(device) = devices.pointer("/devices/slice6-proof-api") {
            ensure!(*device == proxy, "unexpected existing Gateway proof proxy");
        } else {
            incus(&[
                "config",
                "device",
                "add",
                "gateway",
                "slice6-proof-api",
                "proxy",
                &format!("listen=tcp:{API_LISTEN}"),
                "connect=tcp:10.232.2.11:8080",
            ])
            .await?;
        }
        let fleet = Self {
            client: client().build()?,
            name: format!(
                "s6-proof-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..10]
            ),
        };
        let status = fleet.get("gateway/status").await?;
        ensure!(
            status["database_ok"] == true && status["nats_connected"] == true,
            "isolated Gateway is not ready"
        );
        Ok(fleet)
    }

    async fn response(&self, method: Method, path: &str, body: Option<Value>) -> Result<Response> {
        let request = self.client.request(method.clone(), format!("{API}/{path}"));
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        request
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("{method} {}", path.split('?').next().unwrap_or(path)))
    }

    async fn expect(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        status: u16,
    ) -> Result<Value> {
        let response = self.response(method.clone(), path, body).await?;
        let actual = response.status().as_u16();
        let data: Value = response
            .json()
            .await
            .with_context(|| format!("{method} {path} returned HTTP {actual} without JSON"))?;
        ensure!(
            actual == status,
            "{method} {path} expected HTTP {status}, got {actual} ({})",
            data["error"]["code"]
        );
        Ok(data)
    }

    async fn get(&self, path: &str) -> Result<Value> {
        Ok(self.expect(Method::GET, path, None, 200).await?["data"].take())
    }

    async fn role_active(&self, node: &str, role: &str) -> Result<bool> {
        let shown = self.get(&format!("nodes/{node}")).await?;
        Ok(shown["roles"]
            .as_array()
            .context("missing Node roles")?
            .iter()
            .any(|value| value["role"] == role && value["status"] == "active"))
    }

    async fn write(&self, method: Method, path: &str, body: Value, status: u16) -> Result<Value> {
        Ok(self.expect(method, path, Some(body), status).await?["data"].take())
    }

    async fn operation(&self, method: Method, path: &str, body: Value) -> Result<Operation> {
        let reply = self.write(method, path, body, 202).await?;
        let mut operation: Operation = serde_json::from_value(reply)?;
        let input = std::mem::take(&mut operation.input);
        let id = operation
            .id
            .as_str()
            .context("missing Operation ID")?
            .to_owned();
        let deadline = Instant::now() + Duration::from_mins(15);
        while let Some(delay) = operation.poll_after_seconds {
            ensure!(
                Instant::now() < deadline,
                "{} {id} timed out",
                operation.kind
            );
            // Follow the public Operation API's server-provided retry interval.
            tokio::time::sleep(Duration::from_secs(delay)).await;
            operation = serde_json::from_value(self.get(&format!("operations/{id}")).await?)?;
        }
        operation.input = input;
        Ok(operation)
    }

    async fn succeeded(&self, method: Method, path: &str, body: Value) -> Result<Operation> {
        let operation = self.operation(method, path, body).await?;
        ensure!(
            operation.status == "succeeded",
            "{} {} {} ({:?}): {}",
            operation.kind,
            operation.id,
            operation.status,
            operation.error_code,
            operation.error.as_deref().unwrap_or_default()
        );
        Ok(operation)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    #[expect(
        deprecated,
        reason = "use the same ring TLS provider as the fan-out runtime"
    )]
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("could not install TLS provider"))?;
    let case = std::env::args()
        .nth(1)
        .context("usage: orbit-slice6-proof production|ingress|services|github")?;
    let fleet = Fleet::connect().await?;
    let result = match case.as_str() {
        "production" => production::run(&fleet).await,
        "ingress" => production::ingress(&fleet).await,
        "services" => services::run(&fleet).await,
        "github" => github::run(&fleet).await,
        _ => bail!("unknown Slice 6 case group {case}"),
    };
    result.with_context(|| format!("FAIL {case}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_and_number_read_typed_pointers() {
        let value = json!({"a": {"name": "x", "count": 3}});
        assert_eq!(field(&value, "/a/name").expect("string present"), "x");
        assert_eq!(number(&value, "/a/count").expect("integer present"), 3);
        assert!(
            field(&value, "/a/count").is_err(),
            "integer is not a string"
        );
        assert!(
            number(&value, "/a/missing").is_err(),
            "missing pointer fails"
        );
    }
}
