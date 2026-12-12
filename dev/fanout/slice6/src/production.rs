use std::{
    collections::BTreeMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures::{StreamExt, stream};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use crate::{DEV, Fleet, PROD, PROD_IP, admin, client, container, field, guest, number, pass};

const RELEASES: &str = "orbit-releases";
const INSTANCES: &str = "orbit-instances";
const CA: &str = "/var/lib/orbit/caddy/orbit-ca/root.crt";
const REPOSITORY: &str = "https://github.com/laravel/prompts.git";

// The fixture records only direct readiness requests. Caddy adds X-Forwarded-For,
// so a successful proxied /up also proves the three direct 200s happened first.
const BEFORE_STEP: &str = r#"mkdir -p public
printf '%s' "$(git rev-parse HEAD)" > public/release
cat > public/index.php <<'PHP'
<?php
$sha = file_get_contents(__DIR__ . '/release');
$file = sys_get_temp_dir() . '/slice6-probes-' . $sha;
$direct = empty($_SERVER['HTTP_X_FORWARDED_FOR']);
if ($direct && $_SERVER['REQUEST_URI'] === '/up') {
    file_put_contents($file, "200\n", FILE_APPEND | LOCK_EX);
}
$count = is_file($file) ? count(file($file)) : 0;
http_response_code(!$direct && $count < 3 ? 503 : 200);
header('Content-Type: text/plain');
echo "$sha $count";
PHP"#;

pub(crate) async fn candidate(fleet: &Fleet) -> Result<Value> {
    let project = fleet
        .write(
            Method::POST,
            "projects",
            json!({
                "slug": fleet.name, "type": "laravel-app", "repository_url": REPOSITORY,
                "default_branch": "main", "root": "public",
            }),
            201,
        )
        .await?;
    ensure!(
        project["slug"] == fleet.name,
        "Project fixture was not created"
    );
    let operation = fleet
        .succeeded(
            Method::POST,
            "instances",
            json!({
                "project": fleet.name, "node": DEV, "name": "default",
            }),
        )
        .await?;
    let instance_id = number(&operation.input, "/instance_id")?;
    fleet.get(&format!("instances/{instance_id}")).await
}

async fn web(domain: &str, port: u16) -> Result<Client> {
    let certificate = guest(PROD, &["cat", CA]).await?;
    Ok(client()
        .tls_certs_only([reqwest::Certificate::from_pem(certificate.as_bytes())?])
        .resolve(domain, SocketAddr::from((PROD_IP, port)))
        .pool_max_idle_per_host(0)
        .build()?)
}

async fn request(web: &Client, url: &str) -> Result<String> {
    let response = web.get(url).send().await?;
    ensure!(response.status() == 200, "HTTP {}", response.status());
    Ok(response.text().await?)
}

#[derive(Default)]
struct Requests {
    bodies: BTreeMap<String, usize>,
    failed: usize,
    first_error: Option<String>,
}

impl Requests {
    fn record(&mut self, response: Result<String>) {
        match response {
            Ok(body) => {
                *self
                    .bodies
                    .entry(body.split_whitespace().next().unwrap_or("").into())
                    .or_default() += 1;
            }
            Err(error) => {
                self.failed += 1;
                self.first_error.get_or_insert_with(|| error.to_string());
            }
        }
    }

    #[expect(
        clippy::print_stdout,
        reason = "record request counts even when the proof fails"
    )]
    fn verify(&self, label: &str, wanted: &[&str], min_requests: usize) -> Result<()> {
        let successes: usize = self.bodies.values().sum();
        println!(
            "REQUESTS {label} total={} failed={} responses={:?}",
            successes + self.failed,
            self.failed,
            self.bodies
        );
        ensure!(
            self.failed == 0,
            "{label}: {} failed requests ({:?})",
            self.failed,
            self.first_error
        );
        ensure!(
            successes >= min_requests
                && self.bodies.len() == wanted.len()
                && wanted.iter().all(|body| self.bodies.contains_key(*body)),
            "{label}: wrong response bodies or too few requests"
        );
        Ok(())
    }
}

async fn during<T>(
    web: &Client,
    url: &str,
    label: &str,
    before: &str,
    after: &str,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    let (stop, mut stopped) = watch::channel(false);
    let (started, ready) = oneshot::channel();
    let web = web.clone();
    let url = url.to_owned();
    let traffic = tokio::spawn(async move {
        let mut counts = Requests::default();
        counts.record(request(&web, &url).await);
        let _ = started.send(());
        let mut ticks = tokio::time::interval(Duration::from_millis(45));
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                _ = ticks.tick() => counts.record(request(&web, &url).await),
            }
        }
        counts.record(request(&web, &url).await);
        counts
    });
    ready.await?;
    let result = operation.await;
    let _ = stop.send(true);
    traffic.await?.verify(label, &[before, after], 3)?;
    result
}

fn route_dials(config: &Value) -> Vec<&str> {
    fn collect<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
        match value {
            Value::Object(map) => {
                if let Some(dial) = map.get("dial").and_then(Value::as_str) {
                    found.push(dial);
                }
                for value in map.values() {
                    collect(value, found);
                }
            }
            Value::Array(values) => values.iter().for_each(|value| collect(value, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    collect(config, &mut found);
    found
}

async fn live_dial(route: i64) -> Result<String> {
    let config = admin(PROD, &format!("/id/route-{route}")).await?;
    let dials = route_dials(&config);
    ensure!(
        dials.len() == 1,
        "production Caddy route {route} has {} dials",
        dials.len()
    );
    Ok(dials[0].to_owned())
}

async fn capacity(prod_id: i64, live: &str) -> Result<()> {
    let pool: Value = serde_json::from_str(
        &guest(
            PROD,
            &["incus", "query", "/1.0/storage-pools/orbit-releases"],
        )
        .await?,
    )?;
    let resources: Value = serde_json::from_str(
        &guest(
            PROD,
            &[
                "incus",
                "query",
                "/1.0/storage-pools/orbit-releases/resources",
            ],
        )
        .await?,
    )?;
    let name = format!("instance-{prod_id}-{}", &live[..12]);
    let memory = guest(
        PROD,
        &[
            "cat",
            &format!("/sys/fs/cgroup/lxc.payload.{RELEASES}_{name}/memory.stat"),
        ],
    )
    .await?;
    let rss: u64 = memory
        .lines()
        .find_map(|line| line.strip_prefix("anon "))
        .context("missing live RSS")?
        .parse()?;
    let total = number(&resources, "/space/total")?;
    let used = number(&resources, "/space/used")?;
    ensure!(
        rss > 0 && total > used,
        "release capacity measurements are invalid"
    );
    pass(
        "instance:deploy:capacity-inputs",
        format_args!(
            "live_anon_bytes={rss} pool_driver={} pool_total_bytes={total} pool_used_bytes={used}",
            field(&pool, "/driver")?
        ),
    );
    Ok(())
}

pub(crate) async fn run(fleet: &Fleet) -> Result<()> {
    let dev = candidate(fleet)
        .await
        .context("create development candidate")?;
    let dev_id = number(&dev, "/id")?;
    let dev_container = field(&dev, "/container")?;
    let history = container(
        DEV,
        INSTANCES,
        dev_container,
        &[
            "git",
            "-c",
            "safe.directory=/srv/workspace",
            "-C",
            "/srv/workspace",
            "rev-list",
            "--first-parent",
            "-n",
            "2",
            "HEAD",
        ],
    )
    .await?;
    let commits: Vec<_> = history.lines().collect();
    ensure!(
        commits.len() == 2 && commits.iter().all(|sha| sha.len() == 40),
        "need two fixture commits"
    );
    let (first, second) = (commits[0], commits[1]);

    let domain = format!("{}.omega", fleet.name);
    let cloned = fleet
        .succeeded(
            Method::POST,
            &format!("instances/{dev_id}/clone"),
            json!({
                "node": PROD, "name": "production", "domain": domain,
            }),
        )
        .await?;
    let id = number(&cloned.input, "/instance_id")?;
    let path = format!("instances/{id}");
    let instance = fleet.get(&path).await?;
    ensure!(
        instance["candidate_instance_id"] == dev_id
            && instance["starting_commit"] == first
            && instance["node"] == PROD
            && instance["status"] == "active"
            && instance["release"]["live"].is_null(),
        "clone did not record the candidate, commit, and a release-free production Instance"
    );
    pass(
        "instance:clone",
        format_args!(
            "op={} candidate={dev_id} instance={id} commit={first}",
            cloned.id
        ),
    );

    let deploy_path = format!("{path}/deploy");
    let steps = format!("{path}/deploy-steps");
    fleet.write(Method::POST, &steps, json!({
        "name": "fixture-app", "phase": "before_activation", "command": "exit 42", "required": true,
    }), 201).await?;
    let refused = fleet
        .operation(Method::POST, &deploy_path, json!({}))
        .await?;
    ensure!(
        refused.status == "failed"
            && refused.error_code.as_deref() == Some("deployment.step_failed"),
        "required before-step expected deployment.step_failed, got {:?} ({:?})",
        refused.error_code,
        refused.error
    );
    ensure!(
        fleet.get(&path).await?["release"]["live"].is_null(),
        "failed before-step selected a release"
    );
    pass(
        "instance:deploy:before-step-refusal",
        format_args!("op={} deployment.step_failed", refused.id),
    );
    fleet
        .write(
            Method::PATCH,
            &format!("{steps}/fixture-app"),
            json!({"command": BEFORE_STEP}),
            200,
        )
        .await?;

    let deployed = fleet
        .succeeded(Method::POST, &deploy_path, json!({}))
        .await?;
    ensure!(
        deployed.result["live"] == first
            && deployed.result["phases"]["capacity"]["state"] == "done",
        "first deployment did not record the live commit or admission"
    );
    for phase in ["build", "ready", "switch", "public"] {
        ensure!(
            deployed.result["phases"][phase]["state"] == "done",
            "deployment did not complete {phase}"
        );
    }
    let release = format!("instance-{id}-{}", &first[..12]);
    let owners = container(
        PROD,
        RELEASES,
        &release,
        &[
            "stat",
            "-c",
            "%u",
            "/srv/workspace",
            "/srv/workspace/.git",
            "/srv/workspace/.git/HEAD",
            "/srv/workspace/public/index.php",
        ],
    )
    .await?;
    ensure!(
        owners.lines().eq(["2750"; 4]),
        "release checkout, Git metadata, and application must belong to UID 2750, got {owners:?}"
    );
    pass(
        "instance:deploy:release-copy-ownership",
        format_args!("uid=2750 checkout=true git=true app_file=true"),
    );
    let web = web(&domain, 443).await?;
    let url = format!("https://{domain}/up");
    let body = request(&web, &url).await?;
    let (sha, probes) = body
        .split_once(' ')
        .context("fixture response missing probe count")?;
    let probes: u32 = probes.parse()?;
    ensure!(
        sha == first && probes == 3,
        "expected three direct /up HTTP 200s before Caddy public check, got {body}"
    );
    pass(
        "instance:deploy:readiness-and-public",
        format_args!(
            "op={} readiness_200s={probes} public_status=200 commit={first}",
            deployed.id
        ),
    );

    let routes = fleet.get(&format!("routes?instance={id}")).await?;
    let route = routes
        .as_array()
        .context("missing Route list")?
        .iter()
        .find(|route| route["domain"] == domain)
        .context("production Route missing")?;
    let route_id = number(route, "/id")?;
    let original = live_dial(route_id).await?;
    capacity(id, first).await?;

    let switched = during(&web, &url, "release-switch", first, second, async {
        fleet
            .succeeded(Method::POST, &deploy_path, json!({"commit": second}))
            .await
    })
    .await?;
    let next = live_dial(route_id).await?;
    ensure!(
        next != original
            && switched.result["live"] == second
            && switched.result["old"] == first
            && switched.result["phases"]["capacity"]["state"] == "done",
        "second deploy did not switch Caddy and retain the prior release"
    );
    pass(
        "instance:deploy:atomic-switch",
        format_args!(
            "op={} route={route_id} dial={original}->{next}",
            switched.id
        ),
    );

    let enable = format!("{path}/auto-deploy/enable");
    let auto = fleet.write(Method::POST, &enable, json!({}), 200).await?;
    let before = number(&auto, "/auto_deploy/resumed_after")?;
    ensure!(
        auto["auto_deploy"]["enabled"] == true,
        "auto-deploy did not enable"
    );
    let rolled = during(&web, &url, "release-switch-back", second, first, async {
        fleet
            .succeeded(Method::POST, &format!("{path}/rollback"), json!({}))
            .await
    })
    .await?;
    ensure!(
        live_dial(route_id).await? == original
            && rolled.result["live"] == first
            && rolled.result["old"] == second,
        "rollback did not restore the original Caddy dial and release"
    );
    pass(
        "instance:rollback",
        format_args!("op={} route={route_id} dial={next}->{original}", rolled.id),
    );
    let history = fleet.get(&format!("{path}/deployments")).await?;
    let rollback_id = number(&history, "/0/id")?;
    ensure!(
        history[0]["kind"] == "rollback"
            && history[0]["status"] == "succeeded"
            && rollback_id > before
            && fleet.get(&path).await?["auto_deploy"]["resumed_after"] == before,
        "rollback did not establish the history pause"
    );
    let paused = automatic_state(fleet, &path, "paused").await?;
    ensure!(
        paused["pause"]["deployment_id"] == rollback_id && paused["pause"]["reason"] == "rollback",
        "auto-deploy did not identify this rollback as the pause"
    );
    let resumed = fleet.write(Method::POST, &enable, json!({}), 200).await?;
    ensure!(
        resumed["auto_deploy"]["resumed_after"] == rollback_id,
        "auto-deploy did not resume after rollback"
    );
    let automatic = automatic_state(fleet, &path, "up_to_date").await?;
    ensure!(
        automatic["head"] == first,
        "resumed auto-deploy did not evaluate the current branch head"
    );
    let disabled = fleet
        .write(
            Method::POST,
            &format!("{path}/auto-deploy/disable"),
            json!({}),
            200,
        )
        .await?;
    ensure!(
        disabled["auto_deploy"]["enabled"] == false,
        "auto-deploy did not disable"
    );
    pass(
        "instance:auto-deploy:pause-resume",
        format_args!(
            "before={before} rollback={rollback_id} paused=true resumed_after={rollback_id} up_to_date=true disabled=true"
        ),
    );

    let slept = fleet
        .succeeded(Method::POST, &format!("{path}/sleep"), json!({}))
        .await?;
    let asleep = live_dial(route_id).await?;
    ensure!(
        asleep == "unix//run/orbit/wake.sock" && fleet.get(&path).await?["power"] == "asleep",
        "sleep did not move Caddy to the same-node wake.sock (dial {asleep})"
    );
    let burst = stream::iter(0..24)
        .map(|_| request(&web, &url))
        .buffer_unordered(24);
    let mut counts = Requests::default();
    futures::pin_mut!(burst);
    while let Some(response) = burst.next().await {
        counts.record(response);
    }
    counts.verify("wake.sock-burst", &[first], 24)?;
    let ended = Instant::now() + Duration::from_secs(30);
    let mut ticks = tokio::time::interval(Duration::from_secs(1));
    loop {
        if fleet.get(&path).await?["power"] == "awake" {
            break;
        }
        ensure!(
            Instant::now() < ended,
            "Gateway did not record the local wake"
        );
        ticks.tick().await;
    }
    ensure!(
        live_dial(route_id).await? == original,
        "wake did not restore the live release upstream"
    );
    pass(
        "instance:production:sleep-and-local-wake",
        format_args!(
            "sleep_op={} wake.sock->{} gateway_power=awake",
            slept.id, original
        ),
    );
    Ok(())
}

async fn automatic_state(fleet: &Fleet, path: &str, wanted: &str) -> Result<Value> {
    let mut ticks = tokio::time::interval(Duration::from_secs(2));
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            ticks.tick().await;
            let state = fleet.get(path).await?["auto_deploy"]["last"].take();
            if state["result"] == wanted {
                return Ok(state);
            }
        }
    })
    .await
    .with_context(|| format!("auto-deploy did not report {wanted} after its scheduled tick"))?
}

pub(crate) async fn ingress(fleet: &Fleet) -> Result<()> {
    ensure!(
        fleet.get("instances?node=app-prod").await? == json!([]),
        "ingress fixture requires an empty app-prod guest"
    );
    if !fleet.role_active(PROD, "ingress").await? {
        fleet
            .succeeded(
                Method::POST,
                "nodes/app-prod/roles",
                json!({"role": "ingress"}),
            )
            .await?;
    }
    if fleet.role_active(PROD, "app-prod").await? {
        fleet
            .succeeded(
                Method::DELETE,
                "nodes/app-prod/roles/app-prod",
                json!({"force": true}),
            )
            .await?;
    }
    ingress_ports(fleet, 8480, 8443).await?;
    ingress_switch(fleet).await
}

async fn ingress_ports(fleet: &Fleet, http: u16, https: u16) -> Result<()> {
    let body = json!({"settings":{"caddy_http_port":http,"caddy_https_port":https}});
    fleet
        .write(Method::PATCH, "nodes/app-prod", body, 200)
        .await?;
    let converge = fleet
        .succeeded(Method::POST, "nodes/app-prod/converge", json!({}))
        .await?;
    let config = admin(PROD, "/config/apps/http").await?;
    ensure!(
        config["http_port"] == http && config["https_port"] == https,
        "Caddy admin.sock did not report :{http}/:{https}"
    );
    pass(
        "ingress:listener-settings",
        format_args!("op={} http={http} https={https}", converge.id),
    );
    Ok(())
}

async fn ingress_switch(fleet: &Fleet) -> Result<()> {
    let source = "10.232.2.1:18084";
    let target = "10.232.2.1:18085";
    let mut tasks = tokio::task::JoinSet::new();
    for (address, body) in [(source, "source"), (target, "target")] {
        let listener = tokio::net::TcpListener::bind(address).await?;
        let router = axum::Router::new().fallback(move || async move { body });
        tasks.spawn(async move { axum::serve(listener, router).await });
    }
    let domain = format!("ingress-{}.omega", fleet.name);
    let created = fleet
        .succeeded(
            Method::POST,
            "routes",
            json!({
                "domain": domain, "node": PROD, "upstream": format!("http://{source}"),
            }),
        )
        .await?;
    let id = number(&created.input, "/route_id")?;
    let route = format!("routes/{id}");
    let coexist = web(&domain, 8443).await?;
    let url = format!("https://{domain}:8443/up");
    ensure!(
        request(&coexist, &url).await? == "source",
        "initial coexistence ingress route did not serve"
    );
    ensure!(live_dial(id).await? == source, "source Caddy dial is wrong");
    for (before, after, dial) in [("source", "target", target), ("target", "source", source)] {
        let updated = during(
            &coexist,
            &url,
            &format!("ingress-{before}-to-{after}"),
            before,
            after,
            async {
                fleet
                    .succeeded(
                        Method::PATCH,
                        &route,
                        json!({"upstream": format!("http://{dial}")}),
                    )
                    .await
            },
        )
        .await?;
        ensure!(
            live_dial(id).await? == dial && updated.result["caddy"]["applied"] == "patched",
            "Caddy did not switch ingress upstream"
        );
        pass(
            "ingress:atomic-switch",
            format_args!("op={} route={id} upstream={dial}", updated.id),
        );
    }
    ingress_ports(fleet, 80, 443).await?;
    ensure!(
        request(&web(&domain, 443).await?, &format!("https://{domain}/up")).await? == "source",
        "managed Caddy did not serve the restored upstream on :443"
    );
    pass(
        "ingress:standard-listener",
        format_args!("route={id} TLS verified HTTP 200 on :443"),
    );
    fleet.succeeded(Method::DELETE, &route, json!({})).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_dials_finds_nested_dials_only() {
        let config = json!({
            "handle": [{"upstreams": [{"dial": "10.0.0.1:80"}, {"other": "x"}]}],
            "dial": "10.0.0.2:80",
            "note": {"dial": 7}
        });
        let mut dials = route_dials(&config);
        dials.sort_unstable();
        assert_eq!(dials, ["10.0.0.1:80", "10.0.0.2:80"], "string dials only");
    }
}
