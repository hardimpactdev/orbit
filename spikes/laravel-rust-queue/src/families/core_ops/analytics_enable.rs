use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use laravel::http::client::reqwest::{self, Client, Method, Response, StatusCode, header};
use pcre2::bytes::Regex;
use serde_json::{Value, json};

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow},
    route_engine::{self, Outputs, Step, StepOutput, invalid, observation, text, valid_domain},
};

use super::route_caddy;

pub(crate) const KIND: &str = "analytics.enable";

const PLAUSIBLE: &str = "analytics.orbit";
const MAX_BODY: usize = 2 * 1024 * 1024;

fn publication(row: &OpRow) -> laravel::Result<Value> {
    let input: Value =
        serde_json::from_str(&row.input).map_err(|_| invalid("analytics.intent_changed"))?;
    let plan = input["analytics_publication"].clone();
    if !plan.is_object() {
        return Err(invalid("analytics.intent_changed"));
    }
    Ok(plan)
}

pub(crate) async fn assert_hold(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
) -> laravel::Result<()> {
    let plan = publication(row)?;
    let router = plan["site_nodes"][0]
        .as_i64()
        .ok_or_else(|| invalid("analytics.intent_changed"))?;
    let held = tx.query("select hold.node_id from route_publication_holds hold join operations operation on operation.id=hold.operation_id
        where hold.operation_id=? and hold.node_id=? and hold.lease_until is null and operation.target_type='instance'
        and operation.operation_version=1 and operation.parent_operation_id is null and operation.lock_key='instance_analytics:' || operation.target_id")
        .bind(row.id).bind(router).scalar::<i64>().await?;
    if held != Some(router) {
        return Err(invalid("analytics.publication_unconfirmed"));
    }
    Ok(())
}

fn graph(plan: &Value) -> laravel::Result<Vec<Step>> {
    let mut steps = crate::route_create::build_site(plan, true)?;
    for step in &mut steps {
        if step.after.is_empty() {
            step.after.push("plausible-site".into());
        }
    }
    let final_step = steps
        .last()
        .ok_or_else(|| invalid("analytics.intent_changed"))?
        .name
        .clone();
    steps.insert(
        0,
        Step::local("plausible-site", "analytics.site_verify", vec![], 20_000),
    );
    steps.push(Step::local(
        "probe-0",
        "analytics.tracking_verify",
        vec![final_step],
        20_000,
    ));
    Ok(steps)
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let row = engine::operation(&mut tx, id)
            .await?
            .ok_or_else(|| invalid("engine.operation_missing"))?;
        let mut state = engine::state_of(&row);
        if engine::TERMINAL.contains(&row.status.as_str())
            || !state["engine"]["finished_ms"].is_null()
        {
            return Ok(());
        }
        let receipt = &state["engine"]["receipt_plan"];
        if row.kind != KIND
            || state["engine"]["owner"] != "rust"
            || state["swamp_run_id"] != format!("engine-{id}")
            || receipt["kind"] != KIND
            || receipt["fence"].as_str().is_none()
            || receipt["fence"].as_str() != row.lock_key.as_deref()
        {
            return Err(invalid("analytics.intent_changed"));
        }
        assert_hold(&mut tx, &row).await?;
        if engine::steps(&mut tx, id).await?.is_empty() {
            let plan = publication(&row)?;
            let Ok(steps) = graph(&plan) else {
                let now = engine::now_ms();
                state["engine"]["started_ms"] = json!(now);
                state["engine"]["finished_ms"] = json!(now);
                state["engine"]["start_pending"] = json!(false);
                state["engine"]["receipt_outcome"] =
                    json!({"status":"failed","published":false,"failed_step":null});
                engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
                tx.commit().await?;
                return Ok(());
            };
            route_engine::bind_steps(&mut tx, id, &steps).await?;
            let specs = steps
                .iter()
                .map(|step| {
                    let mut spec = json!({"node":step.node_id,"action":step.action,"input":{}});
                    if matches!(step.action.as_str(), "account.read" | "file.read") {
                        spec["expect"] = json!({});
                        spec["capture"] = json!(true);
                    } else if step.action == "tls.ensure_csr" {
                        spec["receipt_expect"] = json!({"certificate_request":true});
                    }
                    (step.name.clone(), spec)
                })
                .collect::<serde_json::Map<_, _>>();
            state["engine"]["receipt_plan"]["steps"] = json!(specs);
            engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
        }
        tx.commit().await?;
    }
    super::super::receipt_plan::advance(id, deadline).await
}

fn outputs(steps: &[StepRow]) -> Outputs {
    steps
        .iter()
        .filter(|step| step.status == "done")
        .map(|step| {
            (
                step.name.clone(),
                StepOutput {
                    output: step.output.clone(),
                    done_ms: step.done_ms,
                },
            )
        })
        .collect()
}

fn host_input(row: &OpRow, step: &StepRow, steps: &[StepRow]) -> laravel::Result<Option<Value>> {
    let plan = publication(row)?;
    let spec = step.spec()?;
    let outputs = outputs(steps);
    if step.name.ends_with("-read-caddy") {
        return Ok(Some(route_caddy::read_input()));
    }
    if step.name.ends_with("-caddy") {
        let seen = observation(&outputs, &format!("site-{}-read-caddy", step.node_id))?;
        return route_caddy::publish_input(
            text(&plan["caddy"][0], "content")?,
            &seen,
            route_caddy::Replace::IfDifferent,
        )
        .map(Some);
    }
    crate::route_create::input(&plan, &spec, &outputs)
}

pub(crate) fn prepare_host(
    row: &OpRow,
    step: &StepRow,
    steps: &[StepRow],
    spec: Option<Value>,
) -> laravel::Result<Option<Value>> {
    let Some(mut spec) = spec else {
        return Ok(None);
    };
    let Some(input) = host_input(row, step, steps)? else {
        return Ok(None);
    };
    spec["input"] = input;
    Ok(Some(spec))
}

pub(crate) async fn fail_preparation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    step: i64,
    now: i64,
) -> laravel::Result<()> {
    engine::step_update(
        tx,
        step,
        "status='failed', done_ms=?, error_code='engine.order_invalid'",
        vec![json!(now)],
    )
    .await
}

async fn local_step(
    row: &OpRow,
    step: &StepRow,
    steps: &[StepRow],
) -> laravel::Result<Option<String>> {
    let plan = publication(row)?;
    match step.action.as_str() {
        "analytics.site_verify" => verify_site(&plan).await.map(|()| None),
        "analytics.tracking_verify" => verify_tracking(&plan).await.map(|()| None),
        _ => route_engine::local_step("route.create", &plan, &step.spec()?, &outputs(steps)).await,
    }
}

pub(crate) async fn execute_local(
    id: i64,
    row: &OpRow,
    step: &StepRow,
    steps: &[StepRow],
) -> laravel::Result<engine::receipt_bound::Receipt> {
    engine::schedule_deadline(
        id,
        &step.name,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    Ok(match local_step(row, step, steps).await {
        Ok(output) => engine::receipt_bound::Receipt::Done(output.unwrap_or_default()),
        Err(_) => engine::receipt_bound::Receipt::Failed {
            code: "analytics.verification_failed".into(),
        },
    })
}

pub(crate) fn csr_receipt(action: &str, body: &str) -> bool {
    action == "tls.ensure_csr"
        && body.len() <= 16_384
        && body
            .trim_start()
            .starts_with("-----BEGIN CERTIFICATE REQUEST-----")
        && body
            .trim_end()
            .ends_with("-----END CERTIFICATE REQUEST-----")
}

fn pinned_client(host: &str, address: &str, ca: &str) -> laravel::Result<Client> {
    let address = address
        .parse::<IpAddr>()
        .map_err(|_| invalid("route.probe_address_invalid"))?;
    let ca = reqwest::Certificate::from_pem(ca.as_bytes())
        .map_err(|_| invalid("analytics.ca_invalid"))?;
    Client::builder()
        .https_only(true)
        .tls_certs_only([ca])
        .no_proxy()
        .resolve(host, SocketAddr::new(address, 443))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| invalid("analytics.transport_unavailable"))
}

async fn bounded(mut response: Response) -> laravel::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| invalid("analytics.management_unreadable"))?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(invalid("analytics.management_unreadable"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn capture<'a>(pattern: &str, body: &'a [u8]) -> Option<&'a str> {
    let pattern = Regex::new(pattern).ok()?;
    std::str::from_utf8(pattern.captures(body).ok()??.get(1)?.as_bytes()).ok()
}

fn csrf(body: &[u8]) -> laravel::Result<&str> {
    capture(r#"(?i)<meta\s+name="csrf-token"\s+content="([^"]+)""#, body)
        .or_else(|| {
            capture(
                r#"(?i)<input[^>]*name="_csrf_token"[^>]*value="([^"]+)""#,
                body,
            )
        })
        .filter(|value| value.len() <= 4096)
        .ok_or_else(|| invalid("analytics.management_unreadable"))
}

fn timezone(body: &[u8]) -> laravel::Result<&str> {
    let select = capture(
        r#"(?is)<select[^>]*name="site\[timezone\]"[^>]*>(.*?)</select>"#,
        body,
    )
    .ok_or_else(|| invalid("analytics.management_unreadable"))?;
    capture(
        r#"(?i)<option\b(?=[^>]*\bselected(?:="selected")?)(?=[^>]*\bvalue="([^"]+)")[^>]*>"#,
        select.as_bytes(),
    )
    .ok_or_else(|| invalid("analytics.management_unreadable"))
}

struct ManagementSession {
    client: Client,
    cookies: BTreeMap<String, String>,
    csrf: String,
}

impl ManagementSession {
    async fn request(
        &mut self,
        method: Method,
        path: &str,
        payload: Option<Value>,
        bearer: Option<&str>,
    ) -> laravel::Result<Response> {
        let mut request = self
            .client
            .request(method, format!("https://{PLAUSIBLE}{path}"))
            .header(
                header::ACCEPT,
                if bearer.is_some() {
                    "application/json"
                } else {
                    "text/html"
                },
            );
        if let Some(payload) = payload {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(payload.to_string());
            if let Some(key) = bearer {
                request = request.bearer_auth(key);
            } else {
                request = request.header("x-csrf-token", &self.csrf);
            }
        }
        if !self.cookies.is_empty() {
            request = request.header(
                header::COOKIE,
                self.cookies
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("; "),
            );
        }
        let response = request
            .send()
            .await
            .map_err(|_| invalid("analytics.management_unavailable"))?;
        for value in response.headers().get_all(header::SET_COOKIE) {
            let cookie = value
                .to_str()
                .map_err(|_| invalid("analytics.management_unreadable"))?;
            let mut parts = cookie.split(';');
            let Some((name, value)) = parts.next().and_then(|part| part.split_once('=')) else {
                return Err(invalid("analytics.management_unreadable"));
            };
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
                || value.len() > 4096
            {
                return Err(invalid("analytics.management_unreadable"));
            }
            if value.is_empty()
                || parts.any(|attribute| attribute.trim().eq_ignore_ascii_case("max-age=0"))
            {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.into(), value.into());
                if self.cookies.len() > 16 {
                    return Err(invalid("analytics.management_unreadable"));
                }
            }
        }
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) || (path != "/logout"
            && response
                .headers()
                .get(header::LOCATION)
                .is_some_and(|location| location.as_bytes().starts_with(b"/login")))
        {
            return Err(invalid("analytics.management_unauthorized"));
        }
        Ok(response)
    }

    async fn verify(
        &mut self,
        domain: &str,
        time_zone: &str,
        email: &str,
        password: &str,
        key: &str,
    ) -> laravel::Result<()> {
        let login = self.request(Method::GET, "/login", None, None).await?;
        if login.status() != StatusCode::OK {
            return Err(invalid("analytics.management_unavailable"));
        }
        self.csrf = csrf(&bounded(login).await?)?.into();
        let entered = self
            .request(
                Method::POST,
                "/login",
                Some(json!({"email":email,"password":password})),
                None,
            )
            .await?;
        if entered.status() != StatusCode::FOUND
            || entered
                .headers()
                .get(header::LOCATION)
                .is_none_or(|value| value != "/sites")
        {
            return Err(invalid("analytics.management_unauthorized"));
        }
        let path = format!("/{domain}/settings/general");
        for _ in 0..2 {
            let site = self.request(Method::GET, &path, None, None).await?;
            if site.status() != StatusCode::OK {
                return Err(invalid("analytics.site_unproven"));
            }
            let body = bounded(site).await?;
            self.csrf = csrf(&body)?.into();
            if timezone(&body)? != time_zone {
                return Err(invalid("analytics.site_unproven"));
            }
        }
        let stats = self
            .request(
                Method::POST,
                "/api/v2/query",
                Some(json!({"site_id":domain,"metrics":["visitors"],"date_range":"7d"})),
                Some(key),
            )
            .await?;
        if stats.status() != StatusCode::OK {
            return Err(invalid("analytics.stats_unauthorized"));
        }
        Ok(())
    }
}

async fn setting(name: &str, must_protect: bool) -> laravel::Result<String> {
    let value = gateway_db()?.query("select value from settings where scope_type='gateway' and scope_id=0 and key=? and is_secret=1 and value is not null")
        .bind(name).scalar::<String>().await?;
    let value = match value {
        Some(encrypted) => laravel::crypt::decrypt_string(&encrypted).map_err(|_| invalid("analytics.credentials_missing"))?,
        None if !must_protect => gateway_db()?.query("select value from settings where scope_type='gateway' and scope_id=0 and key=? and is_secret=0 and value is not null")
            .bind(name).scalar::<String>().await?.ok_or_else(|| invalid("analytics.credentials_missing"))?,
        None => return Err(invalid("analytics.credentials_missing")),
    };
    if value.is_empty() || value.len() > 4096 || value.contains('\0') {
        return Err(invalid("analytics.credentials_missing"));
    }
    Ok(value)
}

pub(crate) async fn verify_site(plan: &Value) -> laravel::Result<()> {
    let site = &plan["analytics_site"];
    let domain = text(site, "domain")?;
    if !valid_domain(domain) || site["goals"] != json!([]) {
        return Err(invalid("analytics.intent_changed"));
    }
    let email = setting("analytics.management_email", false).await?;
    let password = setting("analytics.management_password", true).await?;
    let key = setting("analytics.stats_api_key", true).await?;
    let client = pinned_client(
        PLAUSIBLE,
        text(site, "address")?,
        text(plan, "root_certificate")?,
    )?;
    let mut session = ManagementSession {
        client,
        cookies: BTreeMap::new(),
        csrf: String::new(),
    };
    let result = session
        .verify(domain, text(site, "timezone")?, &email, &password, &key)
        .await;
    let logout = if session.cookies.is_empty() {
        Ok(())
    } else {
        match session.request(Method::GET, "/logout", None, None).await {
            Ok(response) if matches!(response.status(), StatusCode::OK | StatusCode::FOUND) => {
                Ok(())
            }
            _ => Err(invalid("analytics.logout_failed")),
        }
    };
    result.and(logout)
}

pub(crate) async fn verify_tracking(plan: &Value) -> laravel::Result<()> {
    let probe = &plan["analytics_probe"];
    let domain = text(probe, "domain")?;
    if !valid_domain(domain) || !domain.ends_with(".orbit") {
        return Err(invalid("route.domain_invalid"));
    }
    let client = pinned_client(
        domain,
        text(probe, "address")?,
        text(plan, "root_certificate")?,
    )?;
    let response = client
        .get(format!("https://{domain}/js/script.js"))
        .send()
        .await
        .map_err(|_| invalid("route.probe_failed"))?;
    if response.status() != StatusCode::OK
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("javascript"))
        || bounded(response).await?.is_empty()
    {
        return Err(invalid("route.probe_failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analytics_wraps_the_reused_route_graph_with_provider_and_tracking_checks() {
        let plan = json!({"site_nodes":[7],"nodes":{"7":{"account":"orbit"}},"trust":[7],
            "leaves":[{"node_id":7}],"caddy":[{"node_id":7}],"lan":[],"ingress_ports":[],"env_files":[],
            "ingress":[],"dns":[],"awake":[],"acl":[],"links":[],"php_files":[],"php_tests":[],"php_reloads":[],"url_lines":[],"probes":[]});
        let steps = graph(&plan).unwrap();
        assert_eq!(steps[0].action, "analytics.site_verify");
        assert!(steps[1..].iter().all(|step| !step.after.is_empty()));
        let last = steps.last().unwrap();
        assert_eq!(last.action, "analytics.tracking_verify");
        assert_eq!(last.after, ["site-7-caddy"]);
        assert!(!steps.iter().any(|step| step.name == "site-7-unlink-caddy"));
        assert!(route_engine::validate(&steps).is_ok());
    }

    #[test]
    fn reads_only_the_selected_site_timezone_and_csrf_field() {
        let page = br#"<meta name="csrf-token" content="fixture-token"><select name="site[timezone]"><option value="UTC">UTC</option><option value="Europe/Amsterdam" selected="selected">Amsterdam</option></select>"#;
        assert_eq!(csrf(page).unwrap(), "fixture-token");
        assert_eq!(timezone(page).unwrap(), "Europe/Amsterdam");
        assert!(
            timezone(
                br#"<select name="another"><option value="UTC" selected>UTC</option></select>"#
            )
            .is_err()
        );
    }
}
