//! Public Vault admission. The worker stores a sealed snapshot before uploading the Swamp copy.
use std::{net::SocketAddr, time::Duration};

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use orbit_gateway::swamp_vault::VaultTransport;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices, firewall_swamp,
    public_http::{CommandAudit, PublicInput, unique_json},
};

use super::vault_catalog;

const VAULT: &str = "orbit-control-inputs";
// The queued admission budget in OperationRunBudgets::AdmissionSeconds.
const ADMISSION_SECONDS: i64 = 600;

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Admission {
    Setup { setup: Setup },
    Sync,
    Teardown { keep_items: bool },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setup {
    url: String,
    client_id: String,
    client_secret: String,
    master_password: String,
    organization: String,
    collection: String,
}

impl Admission {
    fn kind(&self) -> &'static str {
        match self {
            Self::Setup { .. } => "vault.setup",
            Self::Sync => "vault.sync",
            Self::Teardown { .. } => "vault.teardown",
        }
    }

    fn workflow(&self) -> &'static str {
        match self {
            Self::Setup { .. } => "operation-vault-setup",
            Self::Sync => "operation-vault-sync",
            Self::Teardown { .. } => "operation-vault-teardown",
        }
    }
}

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    legacy: Option<Extension<PhpIngress>>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(legacy) = legacy
        && method == Method::DELETE
    {
        return match serde_json::from_slice(&body) {
            Ok(capture) => {
                super::vault_retention::retain(legacy, headers, laravel::axum::Json(capture)).await
            }
            Err(_) => activity_http::respond(
                StatusCode::UNPROCESSABLE_ENTITY,
                &activity_http::request_id(&headers),
                validation("body", "The request body must be a JSON object.").1,
            ),
        };
    }
    let id = activity_http::request_id(&headers);
    let response_id = id.clone();
    laravel::task::spawn(async move {
        let input = PublicInput::from_http(&headers, &uri, body);
        let command = match method {
            Method::PUT => "vault:setup",
            Method::DELETE => "vault:destroy",
            _ => "vault:sync",
        };
        let audit = match CommandAudit::start_method(
            command,
            method.as_str(),
            &id,
            peer,
            &uri,
            &input.fields,
        )
        .await
        {
            Ok(audit) => audit,
            Err(_) => {
                return activity_http::respond(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &id,
                    unavailable().1,
                );
            }
        };
        let (status, data, _) = prepare(peer, method, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Vault Activity completion failed");
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        activity_http::respond(
            StatusCode::SERVICE_UNAVAILABLE,
            &response_id,
            unavailable().1,
        )
    })
}

async fn prepare(
    peer: SocketAddr,
    method: Method,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let actor = match activity_http::active_peer(peer).await? {
        Ok(actor) => actor,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if !enabled().await? {
        return Ok(disabled());
    }
    let kind = match method {
        Method::PUT => "vault.setup",
        Method::DELETE => "vault.teardown",
        _ => "vault.sync",
    };
    let replay = match identity(headers, body, method == Method::PUT) {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    if let Some(replay) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = find_replay(&mut tx, kind, replay, id).await? {
            return Ok(answer);
        }
    }
    let input = match parse(method, body) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: actor.id,
        replay,
        operation: Operation::Vault { input },
    })
    .await
    .unwrap_or_else(unavailable))
}

fn identity(headers: &HeaderMap, body: &[u8], setup: bool) -> Result<Option<Replay>, Answer> {
    let mut keys = headers.get_all("idempotency-key").iter();
    let Some(key) = keys.next() else {
        return Ok(None);
    };
    let Some(key) = key.to_str().ok().filter(|key| {
        keys.next().is_none()
            && (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    }) else {
        return Err(validation(
            "Idempotency-Key",
            "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
        ));
    };
    use sha2::{Digest, Sha256};
    let body = match unique_json(body) {
        Some(mut value) => {
            if setup && let Some(fields) = value.as_object_mut() {
                fields.remove("client_secret");
                fields.remove("master_password");
            }
            crate::php_json::encode(&canonical(value))
        }
        None => format!("invalid-json:{}", hex::encode(Sha256::digest(body))),
    };
    // Laravel fingerprints the route parameter array before the canonical input.
    let fingerprint = hex::encode(Sha256::digest(format!(
        "{{\"target\":[],\"input\":{}}}",
        crate::php_json::encode(&json!(body))
    )));
    Ok(Some(Replay {
        key: key.to_owned(),
        fingerprint,
    }))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        value => value,
    }
}

fn parse(method: Method, body: &[u8]) -> Result<Admission, Answer> {
    if method == Method::POST {
        return Ok(Admission::Sync);
    }
    if method == Method::DELETE {
        if matches!(
            std::str::from_utf8(body).unwrap_or_default().trim(),
            "" | "[]" | "{}"
        ) {
            return Ok(Admission::Teardown { keep_items: false });
        }
        let fields = object(body, &["keep_items"])?;
        let keep_items = match fields.get("keep_items") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(validation(
                    "keep_items",
                    "The keep items field must be true or false.",
                ));
            }
        };
        return Ok(Admission::Teardown { keep_items });
    }
    let keys = [
        "url",
        "client_id",
        "client_secret",
        "master_password",
        "organization",
        "collection",
    ];
    let fields = object(body, &keys)?;
    let mut errors = serde_json::Map::new();
    for (field, limit) in keys.into_iter().zip([2048, 255, 1024, 1024, 255, 255]) {
        let label = field.replace('_', " ");
        let message = match fields.get(field) {
            None | Some(Value::Null) => Some(format!("The {label} field is required.")),
            Some(Value::String(value)) if value.trim().is_empty() => {
                Some(format!("The {label} field is required."))
            }
            Some(Value::String(value)) if value.chars().count() > limit => Some(format!(
                "The {label} field must not be greater than {limit} characters."
            )),
            Some(Value::String(value)) if field == "url" && !valid_origin(value) => Some(
                "The url must be an HTTPS origin on a .orbit host, such as https://vault.orbit."
                    .to_owned(),
            ),
            Some(Value::String(_)) => None,
            Some(_) => Some(format!("The {label} field must be a string.")),
        };
        if let Some(message) = message {
            errors.insert(field.to_owned(), json!([message]));
        }
    }
    if !errors.is_empty() {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    let setup = serde_json::from_value(Value::Object(fields)).map_err(|_| {
        validation(
            "body",
            "The request body contains missing or invalid fields.",
        )
    })?;
    Ok(Admission::Setup { setup })
}

fn object(body: &[u8], allowed: &[&str]) -> Result<serde_json::Map<String, Value>, Answer> {
    crate::families::database::object(body, allowed).map_err(|message| validation("body", message))
}

fn valid_origin(value: &str) -> bool {
    value.starts_with("https://")
        && !value.bytes().any(|byte| {
            byte.is_ascii_whitespace() || byte.is_ascii_control() || matches!(byte, b'@' | b'\\')
        })
        && reqwest::Url::parse(value).is_ok_and(|url| {
            url.host_str().is_some_and(|host| host.ends_with(".orbit"))
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(
                    value[8..].split_once('/').map(|(_, suffix)| suffix),
                    None | Some("")
                )
        })
}

fn reject(status: StatusCode, code: &'static str, message: &str, details: Value) -> Answer {
    activity_http::error(status, code, message, details)
}

fn validation(field: &str, message: &str) -> Answer {
    reject(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field:[message]}),
    )
}

fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "vault.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

fn disabled() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "extension.disabled",
        "The vault extension is disabled.",
        json!({}),
    )
}

async fn enabled() -> laravel::Result<bool> {
    Ok(gateway_db()?.query("select value from settings where scope_type='gateway' and scope_id=0 and key='extension.vault.enabled'")
        .scalar::<String>().await?.as_deref() == Some("1"))
}

#[derive(laravel::db::FromRow)]
struct StoredConfiguration {
    value: String,
    is_secret: bool,
}

async fn find_replay(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    replay: &Replay,
    id: &str,
) -> laravel::Result<Option<Answer>> {
    let existing = tx
        .query(
            "select id,idempotency_fingerprint from operations
        where kind=? and idempotency_key=? union all select operation_id,fingerprint
        from operation_idempotency_aliases where kind=? and key=? limit 1",
        )
        .bind(kind)
        .bind(&replay.key)
        .bind(kind)
        .bind(&replay.key)
        .select_one_as::<(i64, Option<String>)>()
        .await?;
    match existing {
        Some((operation, fingerprint)) if fingerprint.as_deref() == Some(&replay.fingerprint) => {
            Ok(Some(accepted(
                firewall::operation_data(tx, operation, false).await?,
                id,
            )))
        }
        Some(_) => Ok(Some(reject(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
            json!({}),
        ))),
        None => Ok(None),
    }
}

fn accepted(data: Value, id: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":id}}),
        None,
    )
}

async fn configuration(tx: &mut AnyTransaction<'_>) -> laravel::Result<Option<Value>> {
    let Some(row) = tx
        .query(
            "select value,is_secret from settings where scope_type='gateway' and scope_id=0
        and key='vault.configuration' and value is not null",
        )
        .select_one_as::<StoredConfiguration>()
        .await?
    else {
        return Ok(None);
    };
    let value = if row.is_secret {
        laravel::crypt::decrypt_string(&row.value)?
    } else {
        row.value
    };
    let Ok(value) = serde_json::from_str::<Value>(&value) else {
        return Ok(None);
    };
    let keys = [
        "url",
        "client_id",
        "client_secret",
        "master_password",
        "device_identifier",
        "email",
        "organization_id",
        "organization_name",
        "collection_id",
        "collection_name",
    ];
    Ok(keys
        .iter()
        .all(|key| value[*key].as_str().is_some_and(|value| !value.is_empty()))
        .then(|| {
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.to_owned(), value[key].clone()))
                    .collect(),
            )
        }))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    input: Admission,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update settings set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(reject(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!({}),
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if !enabled().await? {
        return Ok(disabled());
    }
    let kind = input.kind();
    if let Some(replay) = &replay
        && let Some(answer) = find_replay(&mut tx, kind, replay, id).await?
    {
        return Ok(answer);
    }
    let Some(gateway) = tx
        .query(
            "select n.id from nodes n join node_roles r on r.node_id=n.id
        where n.status='active' and r.role='gateway' and r.status='active' order by n.id limit 1",
        )
        .scalar::<i64>()
        .await?
    else {
        return Ok(reject(
            StatusCode::CONFLICT,
            "vault.gateway_missing",
            "Vault needs one active Gateway Node.",
            json!({}),
        ));
    };
    let lock = format!("vault:{gateway}");
    if tx
        .query("select id from operations where lock_key=?")
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "vault.sync_busy",
            "Another setup, sync or teardown is running.",
            json!({}),
        ));
    }
    let existing = configuration(&mut tx).await?;
    if !matches!(input, Admission::Setup { .. }) && existing.is_none() {
        let message = if matches!(input, Admission::Sync) {
            "Vaultwarden is not set up. Run vault:setup first."
        } else {
            "Vaultwarden is not set up."
        };
        return Ok(reject(
            StatusCode::CONFLICT,
            "vault.not_configured",
            message,
            json!({}),
        ));
    }
    let workflow = input.workflow();
    let keep = matches!(input, Admission::Teardown { keep_items: true });
    if !keep && laravel::resolve::<VaultTransport>().await.is_err() {
        return Ok(unavailable());
    }
    let now = engine::now();
    let (intent, secret) = match input {
        Admission::Setup { setup } => {
            if !valid_origin(&setup.url) {
                return Ok(validation(
                    "url",
                    "The url must be an HTTPS origin on a .orbit host, such as https://vault.orbit.",
                ));
            }
            let previous = existing.as_ref().map(|value| json!({"organization_id": value["organization_id"], "collection_id": value["collection_id"]}));
            let published = tx
                .query("select id from vault_items limit 1")
                .scalar::<i64>()
                .await?
                .is_some();
            let device = existing
                .as_ref()
                .and_then(|value| value["device_identifier"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let url = setup.url.trim_end_matches('/');
            let mut intent = json!({"url":url,"client_id":setup.client_id,"organization":setup.organization,"collection":setup.collection,"published":published});
            if let Some(previous) = &previous {
                intent["previous"] = previous.clone();
            }
            let mut secret = intent.clone();
            secret["previous"] = json!(previous);
            secret["client_secret"] = json!(setup.client_secret);
            secret["master_password"] = json!(setup.master_password);
            secret["device_identifier"] = json!(device);
            (intent, Some(secret))
        }
        Admission::Teardown { keep_items: true } => (json!({"keep_items":true}), None),
        Admission::Sync | Admission::Teardown { keep_items: false } => {
            let mut secret = existing.unwrap_or_default();
            let ledger = vault_catalog::ledger(&mut tx).await?;
            let wanted = if matches!(input, Admission::Sync) {
                vault_catalog::wanted(&mut tx, &secret).await?
            } else {
                Vec::new()
            };
            let intent = json!({"url":secret["url"],"client_id":secret["client_id"],
                "organization_id":secret["organization_id"],"collection_id":secret["collection_id"],"ledger":ledger,
                "wanted":wanted.iter().map(|item| json!({"source":item.source,"fingerprint":item.fingerprint})).collect::<Vec<_>>()});
            secret["ledger"] = json!(ledger);
            if matches!(input, Admission::Sync) {
                secret["wanted"] = json!(wanted);
            } else {
                secret["keep_items"] = json!(false);
            }
            (intent, Some(secret))
        }
    };
    let mut public = json!({"intent":intent});
    let state = if secret.is_some() {
        let key = format!("{kind}-{}", uuid::Uuid::new_v4()).replace('.', "-");
        public["intent"]["ca_file"] = json!("/usr/local/share/ca-certificates/orbit-root.crt");
        public["execution_secrets"] = json!({"configuration":{"vault":VAULT,"key":key}});
        json!({"vault_copy_pending":workflow})
    } else {
        json!([])
    };
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
        input,state,child_versions,status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'vault',?,?,?, ?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(kind).bind(gateway).bind(gateway).bind(&lock)
        .bind(public.to_string()).bind(state.to_string())
        .bind(id).bind(replay.as_ref().map(|v| v.key.as_str())).bind(replay.as_ref().map(|v| v.fingerprint.as_str()))
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("Vault admission did not create an Operation"))?;
    firewall_notices::committed_operation(&mut tx, operation, true, true).await?;
    if let Some(secret) = secret {
        let sealed = laravel::crypt::encrypt_string(&secret.to_string())?;
        tx.query(
            "insert into settings (scope_type,scope_id,key,is_secret,value,created_at,updated_at)
            values ('gateway',0,?,1,?,?,?)",
        )
        .bind(format!("vault.operation.{operation}"))
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .statement()
        .await?;
    } else {
        tx.query("delete from vault_items").statement().await?;
        tx.query("delete from settings where scope_type='gateway' and scope_id=0 and
            key in ('vault.configuration','vault.last_synced_at','vault.last_verified_at','vault.last_error')")
            .statement().await?;
        tx.query("update operations set status='succeeded', sequence=2, lock_key=null,
            result='{\"outcome\":\"succeeded\",\"data\":{\"backend\":\"absent\"}}',started_at=?,finished_at=?,updated_at=? where id=?")
            .bind(&now).bind(&now).bind(&now).bind(operation).statement().await?;
        firewall_notices::committed_operation(&mut tx, operation, false, true).await?;
    }
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(accepted(data, id))
}

#[derive(laravel::db::FromRow)]
struct Pending {
    id: i64,
    node: i64,
    workflow: String,
    key: String,
    sealed: String,
    expired: bool,
}

pub(crate) async fn drain_copies() {
    let Ok(transport) = laravel::resolve::<VaultTransport>().await else {
        return;
    };
    loop {
        if drain_one(&transport).await.is_err() {
            tracing::warn!("Swamp Vault execution copy remains pending");
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

async fn drain_one(transport: &VaultTransport) -> laravel::Result<()> {
    let Some(pending) = gateway_db()?.query("select o.id,o.node_id as node,
        json_extract(o.state,'$.vault_copy_pending') as workflow,
        json_extract(o.input,'$.execution_secrets.configuration.key') as key,s.value as sealed,
        (unixepoch('now') - unixepoch(o.created_at) >= ?) as expired
        from operations o join settings s on s.scope_type='gateway' and s.scope_id=0 and s.is_secret
          and s.key='vault.operation.' || o.id
        where o.status='queued' and o.cancel_requested_at is null and o.kind in ('vault.setup','vault.sync','vault.teardown')
          and json_type(o.state,'$.vault_copy_pending')='text' order by o.id limit 1")
        .bind(ADMISSION_SECONDS).select_one_as::<Pending>().await?
    else { return Ok(()) };
    if !pending.expired {
        let secret = laravel::crypt::decrypt_string(&pending.sealed)?;
        transport
            .put(VAULT, &pending.key, &secret)
            .await
            .map_err(|_| std::io::Error::other("Swamp execution copy unavailable"))?;
    }
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set id=id where 0")
        .statement()
        .await?;
    if tx.query("select id from operations where id=? and status='queued' and cancel_requested_at is null
        and json_extract(state,'$.vault_copy_pending')=?")
        .bind(pending.id).bind(&pending.workflow).scalar::<i64>().await?.is_some()
    {
        if pending.expired {
            let at = engine::now();
            tx.query("update operations set status='failed',sequence=sequence+1,finished_at=?,updated_at=?,
                state='[]',lock_key=null,error_code='swamp.vault_sync_unavailable',
                result='{\"error_code\":\"swamp.vault_sync_unavailable\"}' where id=?")
                .bind(&at).bind(&at).bind(pending.id).statement().await?;
            tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key=?")
                .bind(format!("vault.operation.{}", pending.id)).statement().await?;
            firewall_notices::committed_operation(&mut tx, pending.id, false, true).await?;
        } else {
            firewall_swamp::start(&mut tx, pending.id, pending.node, Some(&pending.workflow)).await?;
        }
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_https_orbit_origin_is_valid() {
        for origin in ["https://vault.orbit", "https://Vault.orbit:8443/"] {
            assert!(valid_origin(origin));
        }
        for origin in [
            "http://vault.orbit",
            "https://vault.orbit.attacker.invalid",
            "https://attacker.invalid@vault.orbit",
            "https://vault.orbit@attacker.invalid",
            "https://vault.orbit/private/..",
            "https://vault.orbit/?",
            "https://vault.orbit/#",
            "https://vault.orbit\\attacker.invalid",
        ] {
            assert!(!valid_origin(origin));
        }
    }

    #[test]
    fn setup_fingerprint_omits_passwords_and_keeps_php_empty_route_parameters() {
        let headers = HeaderMap::from_iter([(
            laravel::axum::http::HeaderName::from_static("idempotency-key"),
            laravel::axum::http::HeaderValue::from_static("vault-proof"),
        )]);
        let request =
            br#"{"url":"https://vault.orbit","client_secret":"one","master_password":"two"}"#;
        let replay = identity(&headers, request, true).unwrap().unwrap();
        assert_eq!(
            replay.fingerprint,
            identity(
                &headers,
                br#"{"master_password":"next","url":"https://vault.orbit"}"#,
                true
            )
            .unwrap()
            .unwrap()
            .fingerprint
        );
        use sha2::{Digest, Sha256};
        assert_eq!(
            replay.fingerprint,
            hex::encode(Sha256::digest(
                br#"{"target":[],"input":"{\"url\":\"https:\\/\\/vault.orbit\"}"}"#
            ))
        );
    }
}
