use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use orbit_extension::Secret;
use reqwest::{
    Client, Method, RequestBuilder, StatusCode,
    header::{ETAG, HeaderValue, IF_MATCH},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    aliases, grpc, quota,
    snapshot::{Account, AccountStatus, Metadata, Model, Provider, Snapshot, Window},
};

/// The router's client keys, below the management prefix. `config/api-keys` holds the upstream providers' keys instead.
const CLIENT_KEYS: &str = "config/access/api-keys";
/// How often a key change is read and written again after another writer changed the configuration.
const CLIENT_KEY_ATTEMPTS: usize = 5;

/// The most a management API answer may hold: the account list and provider quota replies are small JSON.
const MANAGEMENT_BODY_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) url: String,
    pub(crate) management_key: Secret,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FetchError {
    Request,
    Status(StatusCode),
    Response,
    NoQuota,
    AccountMissing,
}

#[derive(Clone, Copy)]
pub(crate) enum AccountSwitch {
    Enable,
    Disable,
}

impl AccountSwitch {
    pub(crate) fn disabled(self) -> bool {
        matches!(self, Self::Disable)
    }

    pub(crate) fn status(self) -> AccountStatus {
        match self {
            Self::Enable => AccountStatus::Enabled,
            Self::Disable => AccountStatus::Disabled,
        }
    }
}

/// The client keys in the router's whole configuration. Every other field, the providers' keys included, is dropped.
#[derive(Deserialize)]
struct ClientAccess {
    access: Option<AccessSection>,
}

#[derive(Deserialize)]
struct AccessSection {
    #[serde(rename = "api-keys")]
    api_keys: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AuthFiles {
    files: Vec<AuthFile>,
}

#[derive(Deserialize)]
struct AuthFile {
    name: String,
    auth_index: Option<String>,
    provider: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    account_type: Option<String>,
    email: Option<String>,
    label: Option<String>,
    status: Option<String>,
    #[serde(default)]
    unavailable: bool,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    success: u64,
    #[serde(default)]
    failed: u64,
    account_id: Option<String>,
    id_token: Option<CodexTokenInfo>,
    project_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexTokenInfo {
    chatgpt_account_id: Option<String>,
}

impl AuthFile {
    fn id(&self) -> &str {
        nonempty(self.auth_index.as_deref()).unwrap_or(&self.name)
    }

    fn private_values(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.name.as_str()),
            self.auth_index.as_deref(),
            self.email.as_deref(),
            self.label.as_deref(),
            self.account_id.as_deref(),
            self.project_id.as_deref(),
            self.id_token
                .as_ref()
                .and_then(|token| token.chatgpt_account_id.as_deref()),
        ]
        .into_iter()
        .flatten()
    }

    fn provider(&self) -> Option<Provider> {
        [&self.provider, &self.kind, &self.account_type]
            .into_iter()
            .filter_map(Option::as_deref)
            .find_map(aliases::provider)
    }

    fn account(&self, provider: Provider) -> Account {
        let label = nonempty(self.email.as_deref())
            .or_else(|| nonempty(self.label.as_deref()))
            .unwrap_or(&self.name);
        let status = if self.disabled {
            AccountStatus::Disabled
        } else {
            match self.status.as_deref() {
                Some("unavailable") => AccountStatus::Unavailable,
                Some("error") => AccountStatus::Error,
                Some("backoff") => AccountStatus::Backoff,
                _ if self.unavailable => AccountStatus::Unavailable,
                _ => AccountStatus::Enabled,
            }
        };
        Account {
            id: self.id().into(),
            auth_file: self.name.clone(),
            label: label.into(),
            provider,
            disabled: self.disabled,
            status,
            windows: Vec::new(),
            success: self.success,
            failed: self.failed,
        }
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

#[derive(Deserialize)]
struct FileModels {
    models: Vec<FileModel>,
}

#[derive(Serialize)]
struct AuthFileStatus<'a> {
    name: &'a str,
    disabled: bool,
}

#[derive(Deserialize)]
struct FileModel {
    id: String,
    owned_by: Option<String>,
    display_name: Option<String>,
}

/// `GET /v8/management/routing/model-definitions/<channel>`. Only the ID,
/// effort levels and context size are read. Every other field is dropped.
#[derive(Deserialize)]
struct Definitions {
    models: Vec<Definition>,
}

#[derive(Deserialize)]
struct Definition {
    id: String,
    #[serde(default)]
    thinking: Option<Thinking>,
    #[serde(default)]
    context_length: Option<u64>,
}

#[derive(Deserialize)]
struct Thinking {
    #[serde(default)]
    levels: Vec<String>,
}

#[derive(Default)]
struct Inventory {
    models: Vec<Model>,
    indices: BTreeMap<(String, String), usize>,
    offered: BTreeMap<Provider, BTreeSet<String>>,
}

impl Inventory {
    fn add(&mut self, file: &AuthFile, response: &FileModels, metadata: &Metadata<'_>) {
        let provider = file.provider();
        let advertised: BTreeSet<_> = response
            .models
            .iter()
            .map(|model| model.id.as_str())
            .filter(|id| metadata.model_id(id))
            .collect();
        if let Some(provider) = provider.filter(|_| !file.disabled) {
            self.offered
                .entry(provider)
                .or_default()
                .extend(advertised.iter().copied().map(str::to_owned));
        }
        for model in &response.models {
            if !advertised.contains(model.id.as_str()) {
                continue;
            }
            let owner = nonempty(model.owned_by.as_deref());
            let owner = owner
                .and_then(aliases::provider)
                .map(Provider::as_str)
                .or(owner)
                .or_else(|| provider.map(Provider::as_str))
                .or_else(|| nonempty(file.provider.as_deref()))
                .or_else(|| nonempty(file.kind.as_deref()));
            let Some(owner) = owner.filter(|s| metadata.provider_key(s)) else {
                continue;
            };
            let index = self
                .indices
                .entry((owner.to_owned(), model.id.clone()))
                .or_insert_with(|| {
                    self.models.push(Model {
                        id: model.id.clone(),
                        provider: owner.to_owned(),
                        canonical_id: None,
                        display_name: None,
                        effort_levels: None,
                        context_window: None,
                    });
                    self.models.len() - 1
                });
            let row = &mut self.models[*index];
            if let Some(target) = aliases::canonical_model(provider, &model.id)
                && advertised.contains(target)
            {
                row.canonical_id = Some(target.to_owned());
            }
            if let Some(name) = model
                .display_name
                .as_deref()
                .and_then(|name| metadata.display_name(name))
                && row.display_name.as_ref().is_none_or(|old| name < *old)
            {
                row.display_name = Some(name);
            }
        }
    }

    /// Native providers that own at least one row: one definitions read each.
    fn providers(&self) -> BTreeSet<Provider> {
        self.models
            .iter()
            .filter_map(|row| {
                aliases::provider(&row.provider).filter(|p| p.as_str() == row.provider)
            })
            .collect()
    }

    /// Attach what the router knows about each of the provider's rows. A row
    /// without a definition, or a definition without a field, stays unknown.
    fn describe(&mut self, provider: Provider, definitions: &Definitions, metadata: &Metadata<'_>) {
        let mut known: BTreeMap<&str, &Definition> = BTreeMap::new();
        for definition in &definitions.models {
            known.entry(definition.id.as_str()).or_insert(definition);
        }
        for row in &mut self.models {
            if row.provider != provider.as_str() {
                continue;
            }
            let Some(definition) = known.get(row.id.as_str()) else {
                continue;
            };
            row.effort_levels = definition
                .thinking
                .as_ref()
                .and_then(|thinking| metadata.effort_levels(&thinking.levels));
            row.context_window = definition.context_length.filter(|&tokens| tokens > 0);
        }
    }

    fn snapshot(self, accounts: Vec<Account>) -> Snapshot {
        Snapshot::new(Utc::now(), accounts, self.models, self.offered)
    }
}

#[derive(Serialize)]
struct ProxyCall<'a> {
    auth_index: &'a str,
    method: &'static str,
    url: &'static str,
    header: BTreeMap<&'static str, &'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

#[derive(Deserialize)]
struct ProxyResponse {
    status_code: u16,
    body: Value,
}

/// A new client key: 32 random bytes, named so the router's operator can tell what holds it.
pub(crate) fn random_key(name: &str) -> Result<Secret, FetchError> {
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut secret).map_err(|_| FetchError::Request)?;
    Ok(Secret::new(format!(
        "{name}-{}",
        URL_SAFE_NO_PAD.encode(secret)
    )))
}

/// The router's own base URL. A saved URL may end in either management prefix. `CLIProxyAPI` retires `/v0/management` on
/// 2027-01-01.
pub(crate) fn router_origin(url: &str) -> &str {
    url.trim_end_matches('/')
        .trim_end_matches("/v0/management")
        .trim_end_matches("/v8/management")
}

/// The host that a router's saved URL names, as [`orbit_extension::NodeExposure::node`] takes one, and its port. Nothing
/// else of the URL. None for an IPv6 host: no node has such an address.
pub(crate) fn router_endpoint(url: &str) -> Option<(String, u16)> {
    let url = url::Url::parse(url).ok()?;
    let host = match url.host()? {
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Domain(name) => format!("{}.", name.trim_end_matches('.')),
        url::Host::Ipv6(_) => return None,
    };
    Some((host, url.port_or_known_default()?))
}

/// Whether a router with these client keys lets everyone in: it ignores blank ones.
fn open(keys: &[String]) -> bool {
    keys.iter().all(|key| key.trim().is_empty())
}

pub(crate) struct Management<'a> {
    http: Client,
    config: &'a Config,
}

impl<'a> Management<'a> {
    pub(crate) fn new(config: &'a Config) -> Result<Self, FetchError> {
        // The management key must never reach a host proxy or a redirect target.
        let http = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(10))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| FetchError::Request)?;
        Ok(Self { http, config })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let origin = router_origin(&self.config.url);
        self.http
            .request(method, format!("{origin}/v8/management/{path}"))
            .bearer_auth(self.config.management_key.expose())
            .header("Accept", "application/json")
    }

    /// Adds and removes node keys in the router's list, and leaves every other key as it is.
    ///
    /// A list without a key turns the router's client authentication off, and the first key turns it on. The Hub's own
    /// client key `own` goes along only then: it worked on the open router, so it keeps working. A closed
    /// list without it is its operator's decision, such as a key they revoked, and stays that way.
    pub(crate) async fn change_client_keys(
        &self,
        add: &[Secret],
        remove: &[Secret],
        own: Option<&Secret>,
    ) -> Result<(), FetchError> {
        self.edit_client_keys(|current| {
            let mut next: Vec<String> = current
                .iter()
                .filter(|key| !remove.iter().any(|gone| gone.expose() == *key))
                .cloned()
                .collect();
            if open(current) {
                next.extend(own.map(|key| key.expose().to_owned()));
            }
            for key in add {
                if !next.iter().any(|held| held == key.expose()) {
                    next.push(key.expose().to_owned());
                }
            }
            // Never leave the list open, also one that was open before. A key that nobody holds closes it.
            if open(&next) {
                next.push(random_key("orbit-closed")?.expose().to_owned());
            }
            Ok(next)
        })
        .await
    }

    /// Which of `keys` the router lists.
    pub(crate) async fn lists<const N: usize>(
        &self,
        keys: [&Secret; N],
    ) -> Result<[bool; N], FetchError> {
        let (listed, _) = self.client_keys().await?;
        Ok(keys.map(|key| listed.iter().any(|held| held == key.expose())))
    }

    /// Adds the client key `new`, which the operator gave the Hub in place of `old`, where the router lists `old`. An open
    /// router takes it already, and one that no longer lists `old` has an operator who decides what it takes.
    pub(crate) async fn succeed_client_key(
        &self,
        old: &Secret,
        new: &Secret,
    ) -> Result<(), FetchError> {
        self.edit_client_keys(|current| {
            let mut next = current.to_vec();
            let holds = |key: &Secret| current.iter().any(|held| held == key.expose());
            if holds(old) && !holds(new) {
                next.push(new.expose().to_owned());
            }
            Ok(next)
        })
        .await
    }

    /// Writes what `edit` makes of the router's list. The router replaces the list as a whole, so each write names the
    /// configuration it was read from and a concurrent change is read again.
    async fn edit_client_keys(
        &self,
        edit: impl Fn(&[String]) -> Result<Vec<String>, FetchError>,
    ) -> Result<(), FetchError> {
        for _ in 0..CLIENT_KEY_ATTEMPTS {
            let (current, etag) = self.client_keys().await?;
            let next = edit(&current)?;
            if next == current {
                return Ok(());
            }
            let written = checked(
                self.request(Method::PUT, CLIENT_KEYS)
                    .header(IF_MATCH, etag)
                    .json(&next),
            )
            .await;
            match written {
                Err(FetchError::Status(StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT)) => {
                }
                written => return written.map(drop),
            }
        }
        Err(FetchError::Status(StatusCode::CONFLICT))
    }

    /// The router's client keys and the version of the configuration that holds them.
    async fn client_keys(&self) -> Result<(Vec<String>, HeaderValue), FetchError> {
        let etag = |reply: &reqwest::Response| {
            reply
                .headers()
                .get(ETAG)
                .cloned()
                .ok_or(FetchError::Response)
        };
        match checked(self.request(Method::GET, CLIENT_KEYS)).await {
            Ok(reply) => {
                let etag = etag(&reply)?;
                let keys: Option<Vec<String>> =
                    orbit_http::read_bounded_json(reply, MANAGEMENT_BODY_LIMIT)
                        .await
                        .map_err(|_| FetchError::Response)?;
                Ok((keys.unwrap_or_default(), etag))
            }
            // A router without the list answers no version for it. Take both from the whole configuration: another writer
            // can have added the list by then.
            Err(FetchError::Status(StatusCode::NOT_FOUND)) => {
                let reply = checked(self.request(Method::GET, "config")).await?;
                let etag = etag(&reply)?;
                let config: ClientAccess =
                    orbit_http::read_bounded_json(reply, MANAGEMENT_BODY_LIMIT)
                        .await
                        .map_err(|_| FetchError::Response)?;
                let keys = config.access.and_then(|access| access.api_keys);
                Ok((keys.unwrap_or_default(), etag))
            }
            Err(error) => Err(error),
        }
    }

    async fn auth_files(&self) -> Result<AuthFiles, FetchError> {
        response(self.request(Method::GET, "credentials")).await
    }

    pub(crate) async fn switch_account(
        &self,
        account: &Account,
        switch: AccountSwitch,
    ) -> Result<(), FetchError> {
        let files = self.auth_files().await?;
        let file = files
            .files
            .iter()
            .find(|file| {
                !file.name.is_empty()
                    && file.id() == account.id
                    && file.provider() == Some(account.provider)
            })
            .ok_or(FetchError::AccountMissing)?;
        checked(
            self.request(Method::PATCH, "credentials/status")
                .json(&AuthFileStatus {
                    name: &file.name,
                    disabled: switch.disabled(),
                }),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            if matches!(error, FetchError::Status(StatusCode::NOT_FOUND)) {
                FetchError::AccountMissing
            } else {
                error
            }
        })
    }

    pub(crate) async fn collect(&self) -> Result<Snapshot, FetchError> {
        let AuthFiles { files } = self.auth_files().await?;
        let metadata = Metadata::new(
            files
                .iter()
                .flat_map(AuthFile::private_values)
                .chain(std::iter::once(self.config.management_key.expose())),
        );
        let mut accounts = Vec::new();
        let mut inventory = Inventory::default();
        for file in files.iter().filter(|file| !file.name.is_empty()) {
            let provider = file.provider();
            let request = self
                .request(Method::GET, "credentials/models")
                .query(&[("name", &file.name)]);
            inventory.add(file, &response(request).await?, &metadata);

            if let Some(provider) = provider {
                let mut account = file.account(provider);
                if !account.disabled {
                    match self.quota(file, &account.id, provider).await {
                        Ok(windows) => account.windows = windows,
                        Err(FetchError::Status(StatusCode::TOO_MANY_REQUESTS)) => {
                            account.status = AccountStatus::Backoff;
                        }
                        Err(_) => account.status = AccountStatus::Error,
                    }
                }
                accounts.push(account);
            }
        }
        // One read per provider, never per account. Any failed read fails the
        // whole collection so the last good snapshot and revision stay in place.
        for provider in inventory.providers() {
            let request = self.request(
                Method::GET,
                &format!("routing/model-definitions/{}", channel(provider)),
            );
            let definitions: Definitions = response(request).await?;
            inventory.describe(provider, &definitions, &metadata);
        }
        Ok(inventory.snapshot(accounts))
    }

    async fn quota(
        &self,
        file: &AuthFile,
        id: &str,
        provider: Provider,
    ) -> Result<Vec<Window>, FetchError> {
        let url = match provider {
            Provider::Claude => "https://api.anthropic.com/api/oauth/usage",
            Provider::Codex => "https://chatgpt.com/backend-api/wham/usage",
            Provider::Grok => "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
            Provider::Kimi => "https://api.kimi.com/coding/v1/usages",
            Provider::Antigravity => {
                "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary"
            }
        };
        let mut call = ProxyCall {
            auth_index: id,
            method: "GET",
            url,
            header: BTreeMap::from([
                ("Authorization", "Bearer $TOKEN$"),
                ("Accept", "application/json"),
            ]),
            data: None,
        };
        match provider {
            Provider::Claude => {
                call.header.insert("anthropic-beta", "oauth-2025-04-20");
                call.header.insert("Content-Type", "application/json");
            }
            Provider::Codex => {
                let upstream_id = nonempty(file.account_id.as_deref())
                    .or_else(|| file.id_token.as_ref()?.chatgpt_account_id.as_deref());
                if let Some(upstream_id) = upstream_id {
                    call.header.insert("ChatGPT-Account-Id", upstream_id);
                }
            }
            Provider::Grok => {
                call.header.insert("X-XAI-Token-Auth", "xai-grok-cli");
            }
            Provider::Antigravity => {
                let project = nonempty(file.project_id.as_deref()).ok_or(FetchError::NoQuota)?;
                call.method = "POST";
                call.header.insert("Content-Type", "application/json");
                call.header.insert(
                    "User-Agent",
                    "antigravity/cli/1.0.13 (aidev_client; os_type=darwin; arch=arm64)",
                );
                call.data = Some(serde_json::json!({"project": project}).to_string());
            }
            Provider::Kimi => (),
        }
        let body = self.proxy(&call).await?;
        let mut windows = quota::windows(provider, &body).map_err(|_| FetchError::Response)?;
        if windows.is_empty() && provider == Provider::Grok {
            windows = self.grok_billing(id).await?;
        }
        if windows.is_empty() {
            return Err(FetchError::NoQuota);
        }
        Ok(windows)
    }

    async fn grok_billing(&self, id: &str) -> Result<Vec<Window>, FetchError> {
        let call = ProxyCall {
            auth_index: id,
            method: "POST",
            url: "https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig",
            header: BTreeMap::from([
                ("Authorization", "Bearer $TOKEN$"),
                ("Content-Type", "application/grpc-web-text"),
                ("Accept", "application/grpc-web-text"),
                ("Origin", "https://grok.com"),
                ("Referer", "https://grok.com/?_s=usage"),
                ("User-Agent", "CodexBar"),
                ("x-grpc-web", "1"),
                ("x-user-agent", "connect-es/2.1.1"),
            ]),
            data: Some("AAAAAAA=".into()),
        };
        let body = self.proxy(&call).await?;
        let now = u64::try_from(Utc::now().timestamp()).map_err(|_| FetchError::Response)?;
        grpc::windows(&body, now).map_err(|_| FetchError::Response)
    }

    async fn proxy(&self, call: &ProxyCall<'_>) -> Result<Value, FetchError> {
        let reply: ProxyResponse =
            response(self.request(Method::POST, "requests/api-call").json(call)).await?;
        let status = StatusCode::from_u16(reply.status_code).map_err(|_| FetchError::Response)?;
        if !status.is_success() {
            return Err(FetchError::Status(status));
        }
        Ok(reply.body)
    }
}

/// The router's own provider name, which keys its definitions.
fn channel(provider: Provider) -> &'static str {
    match provider {
        Provider::Grok => "xai",
        other => other.as_str(),
    }
}

async fn response<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, FetchError> {
    orbit_http::read_bounded_json(checked(request).await?, MANAGEMENT_BODY_LIMIT)
        .await
        .map_err(|_| FetchError::Response)
}

async fn checked(request: RequestBuilder) -> Result<reqwest::Response, FetchError> {
    let response = request.send().await.map_err(|_| FetchError::Request)?;
    if !response.status().is_success() {
        return Err(FetchError::Status(response.status()));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::Models,
        catalog::{Catalog, Pin, Release},
    };
    use serde_json::json;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    fn add(inventory: &mut Inventory, provider: &str, status: AccountStatus, rows: Value) {
        let file: AuthFile = serde_json::from_value(json!({
            "name": "private-file.json", "email": "private@example.test", "label": "Personal Account",
            "access_token": "fixture-token", "provider": provider, "disabled": matches!(status, AccountStatus::Disabled),
        }))
        .unwrap();
        let models = serde_json::from_value(Value::Object(serde_json::Map::from_iter([(
            "models".to_owned(),
            rows,
        )])))
        .unwrap();
        inventory.add(&file, &models, &Metadata::new(file.private_values()));
    }

    /// Collects `next` on a Hub that stored `previous`.
    fn follow(next: &mut Snapshot, previous: &Snapshot) {
        next.refresh_catalog(&previous.catalog, previous.released.clone())
            .unwrap();
    }

    /// A Hub that has released the newest offered model of every family.
    fn release_newest(snapshot: &mut Snapshot) {
        let newest = snapshot.catalog.newest();
        snapshot
            .refresh_catalog(&Catalog::default(), Some(newest))
            .unwrap();
    }

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../../contracts/ai-router-models.json")).unwrap()
    }

    /// `CLIProxyAPI` 8.1.36 definitions answers, keyed by channel.
    fn definitions() -> Value {
        serde_json::from_str(include_str!("../testdata/model-definitions.json")).unwrap()
    }

    fn describe(inventory: &mut Inventory) {
        let answers = definitions();
        let metadata = Metadata::new([
            "private-file.json",
            "private@example.test",
            "Personal Account",
        ]);
        for provider in inventory.providers() {
            let answer = serde_json::from_value(answers[channel(provider)].clone()).unwrap();
            inventory.describe(provider, &answer, &metadata);
        }
    }

    #[test]
    fn model_family_collector_matches_public_contract_without_private_fields() {
        let mut inventory = Inventory::default();
        add(
            &mut inventory,
            "antigravity",
            AccountStatus::Enabled,
            json!([
                {"id":"gemini-4-neon", "display_name":"Gemini 4 Neon"},
                {"id":"gemini-4-neon-xhigh", "display_name":"Gemini 4 Neon XHigh"},
                {"id":"gemini-helium", "display_name":"Gemini Helium"}
            ]),
        );
        add(
            &mut inventory,
            "anthropic",
            AccountStatus::Enabled,
            json!([
                {"id":"claude-opus-5-5", "display_name":"Claude Opus 5.5"}
            ]),
        );
        add(
            &mut inventory,
            "OpenAI",
            AccountStatus::Enabled,
            json!([
                {"id":"gpt-6.3-astra", "display_name":"GPT-6.3 Astra", "account":"private@example.test"},
                {"id":"gpt-6.10-astra", "display_name":" GPT-6.10 Astra "},
                {"id":"gpt-image-1", "display_name":"Bearer fixture-token"},
                {"id":"gpt-image-1", "display_name":"Personal Account"},
                {"id":"gpt-6.10-astra", "display_name":"private@example.test"},
                {"id":"fixture-secret"}, {"id":"private@example.test"},
                {"id":"ghp_abcdefghijklmnopqrstuvwxyz0123456789"}
            ]),
        );
        add(
            &mut inventory,
            "xai",
            AccountStatus::Enabled,
            json!([
                {"id":"grok-4.7", "display_name":"Grok 4.7"}
            ]),
        );
        describe(&mut inventory);
        let mut snapshot = inventory.snapshot(vec![]);
        release_newest(&mut snapshot);
        let mut expected = fixture()["list"]["answer"].clone();
        expected["catalog"]["revision"] = json!(1);
        assert_eq!(
            serde_json::to_value(Models::from(Some(snapshot))).unwrap(),
            expected
        );
    }

    #[test]
    fn model_family_metadata_excludes_account_values_and_embedded_credentials() {
        let file: AuthFile = serde_json::from_value(json!({
            "name": "private-file", "auth_index": "private-index", "provider": "codex",
            "account_id": "private-account", "label": "private-label", "project_id": "private-project",
            "id_token": {"chatgpt_account_id": "private-upstream"}
        })).unwrap();
        let models = serde_json::from_value(json!({"models": [
            {"id":"private-account"}, {"id":"prefix-private-upstream"},
            {"id":"other", "owned_by":"private-project"},
            {"id":"private-file"}, {"id":"other", "owned_by":"private-label"},
            {"id":"other", "owned_by":"private-index"},
            {"id":"gpt-6-astra", "display_name":"Astra sk-ant-synthetic"},
            {"id":"extra-sk-ant-synthetic"}, {"id":"other", "owned_by":"owner-sk-ant-synthetic"}
        ]}))
        .unwrap();
        let mut inventory = Inventory::default();
        inventory.add(&file, &models, &Metadata::new(file.private_values()));
        let answer = serde_json::to_value(Models::from(Some(inventory.snapshot(vec![])))).unwrap();
        let public = answer.to_string();
        assert!(!public.contains("private"));
        assert!(!public.contains("synthetic"));
        assert_eq!(
            answer["data"],
            json!([{"id":"gpt-6-astra","provider":"codex"}])
        );
        assert_eq!(answer["catalog"]["families"][0]["latest"], "gpt-6-astra");
    }

    #[test]
    fn model_family_account_rename_preserves_offered_pin_and_clear() {
        const PINNED: &str = "claude-haiku-4-5-20251001";
        const NEWER: &str = "claude-haiku-4-6";
        let collect = |label: &str| {
            let file: AuthFile = serde_json::from_value(json!({
                "provider":"claude", "name":"private.json", "label":label
            }))
            .unwrap();
            let models = serde_json::from_value(json!({"models":[
                {"id":PINNED}, {"id":NEWER, "display_name":label},
                {"id":"other", "owned_by":format!("owner-{label}")},
                {"id":format!("unmapped-{label}")}
            ]}))
            .unwrap();
            let mut inventory = Inventory::default();
            inventory.add(&file, &models, &Metadata::new(file.private_values()));
            inventory.snapshot(vec![file.account(Provider::Claude)])
        };
        let mut pin = Pin {
            provider: "claude".into(),
            family: "haiku".into(),
            model: Some(PINNED.into()),
        };
        let mut first = collect("personal");
        release_newest(&mut first);
        assert!(first.change_pin(&pin).unwrap());
        let mut renamed = collect("claude");
        follow(&mut renamed, &first);
        let payload = crate::snapshot::encode(&renamed).unwrap();
        let mut loaded = crate::snapshot::decode(&payload).unwrap();
        assert_eq!(loaded.catalog, renamed.catalog);
        assert_eq!(loaded.catalog, first.catalog);
        assert_eq!(loaded.models.len(), 2);
        let catalog = serde_json::to_value(&loaded.catalog).unwrap();
        assert_eq!(catalog["families"][0]["effective"], PINNED);
        assert_eq!(catalog["families"][0]["pin"], PINNED);
        assert!(
            catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m.get("display_name").is_none())
        );
        pin.model = None;
        assert!(loaded.change_pin(&pin).unwrap());
        let cleared = crate::snapshot::decode(&crate::snapshot::encode(&loaded).unwrap()).unwrap();
        let catalog = serde_json::to_value(cleared.catalog).unwrap();
        assert!(catalog["families"][0]["pin"].is_null());
        assert_eq!(catalog["families"][0]["effective"], NEWER);
    }

    #[test]
    fn model_family_exact_pin_survives_preferred_spelling() {
        const DATED: &str = "claude-haiku-4-5-20251001";
        const BASE: &str = "claude-haiku-4-5";
        let collect = |ids: &[&str]| {
            let mut inventory = Inventory::default();
            let rows = ids.iter().map(|id| json!({"id": id})).collect();
            add(&mut inventory, "claude", AccountStatus::Enabled, rows);
            inventory.snapshot(vec![])
        };
        let mut pin = Pin {
            provider: "claude".into(),
            family: "haiku".into(),
            model: Some(DATED.into()),
        };
        let mut first = collect(&[DATED]);
        release_newest(&mut first);
        assert!(first.change_pin(&pin).unwrap());
        let mut both = collect(&[DATED, BASE]);
        follow(&mut both, &first);
        let selection = |s: &Snapshot| {
            let catalog = serde_json::to_value(&s.catalog).unwrap();
            let row = &catalog["families"][0];
            assert_eq!(row["latest"], BASE);
            let active: Vec<_> = catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["legacy"] == false)
                .collect();
            if row["effective"].is_null() {
                assert_eq!(active.len(), 0);
            } else {
                assert_eq!(active.len(), 1);
                assert_eq!(active[0]["id"], row["effective"]);
                assert_eq!(active[0]["family"], "haiku");
            }
            row.clone()
        };
        assert_eq!(selection(&both)["effective"], DATED);
        assert!(!both.change_pin(&pin).unwrap());
        let mut absent = collect(&[BASE]);
        follow(&mut absent, &both);
        assert_eq!(selection(&absent)["pin"], DATED);
        assert!(selection(&absent)["effective"].is_null());
        let mut restored = collect(&[BASE, DATED]);
        follow(&mut restored, &absent);
        assert_eq!(selection(&restored)["effective"], DATED);
        pin.model = None;
        // The released ID is exact too: the preferred spelling takes over only by a release.
        assert!(restored.change_pin(&pin).unwrap());
        assert_eq!(selection(&restored)["effective"], DATED);
        let base = Release {
            provider: "claude".into(),
            family: "haiku".into(),
            model: BASE.into(),
        };
        assert!(restored.change_release(&base).unwrap());
        assert_eq!(selection(&restored)["effective"], BASE);
        pin.model = Some(DATED.into());
        assert!(restored.change_pin(&pin).is_err());
    }

    #[test]
    fn model_family_release_under_a_pin_leaves_the_catalog_for_either_spelling() {
        const DATED: &str = "claude-haiku-4-5-20251001";
        const BASE: &str = "claude-haiku-4-5";
        let collect = |ids: &[&str]| {
            let mut inventory = Inventory::default();
            let rows = ids.iter().map(|id| json!({"id": id})).collect();
            add(&mut inventory, "claude", AccountStatus::Enabled, rows);
            inventory.snapshot(vec![])
        };
        let pin = |model: Option<&str>| Pin {
            provider: "claude".into(),
            family: "haiku".into(),
            model: model.map(Into::into),
        };
        let release = |model: &str| Release {
            provider: "claude".into(),
            family: "haiku".into(),
            model: model.into(),
        };
        let reload =
            |s: &Snapshot| crate::snapshot::decode(&crate::snapshot::encode(s).unwrap()).unwrap();
        let mut first = collect(&[DATED]);
        release_newest(&mut first);
        let mut hub = collect(&[DATED, BASE]);
        follow(&mut hub, &first);

        // The dated ID is released and in effect. Each round pins one spelling, repeats the
        // current release, then releases the others.
        for (pinned, repeat, releases) in
            [(DATED, DATED, &[BASE, DATED][..]), (BASE, DATED, &[BASE])]
        {
            assert!(hub.change_pin(&pin(Some(pinned))).unwrap());
            let catalog = reload(&hub).catalog;
            assert!(!hub.change_release(&release(repeat)).unwrap());
            for id in releases {
                assert!(hub.change_release(&release(id)).unwrap());
                assert_eq!(hub.catalog, catalog, "{id} under a pin to {pinned}");
                hub = reload(&hub);
                assert_eq!(
                    hub.catalog, catalog,
                    "{id} under a pin to {pinned}, reloaded"
                );
            }
            assert!(hub.change_pin(&pin(None)).unwrap());
            let released = releases.last().unwrap();
            assert_eq!(hub.effective("claude", "haiku").unwrap(), *released);
        }
    }

    #[test]
    fn model_family_repeated_release_is_refused_once_the_model_has_another_owner() {
        const ASTRA: &str = "gpt-5.9-astra";
        let collect = |row: Value| {
            let mut inventory = Inventory::default();
            add(
                &mut inventory,
                "codex",
                AccountStatus::Enabled,
                json!([row]),
            );
            inventory.snapshot(vec![])
        };
        let release = Release {
            provider: "codex".into(),
            family: "astra".into(),
            model: ASTRA.into(),
        };
        let mut owned = collect(json!({"id":ASTRA}));
        assert!(owned.change_release(&release).unwrap());
        assert!(!owned.change_release(&release).unwrap());

        // The Codex credential still lists the ID, now as a Claude model.
        let mut moved = collect(json!({"id":ASTRA, "owned_by":"claude"}));
        follow(&mut moved, &owned);
        assert!(moved.effective("codex", "astra").is_err());
        let before = crate::snapshot::encode(&moved).unwrap();
        let refusal = moved.change_release(&release).unwrap_err();
        assert_eq!(refusal.code, "validation.failed");
        assert_eq!(crate::snapshot::encode(&moved).unwrap(), before);

        let mut returned = collect(json!({"id":ASTRA}));
        follow(&mut returned, &moved);
        assert_eq!(returned.effective("codex", "astra").unwrap(), ASTRA);
        assert!(!returned.change_release(&release).unwrap());
    }

    #[test]
    fn model_family_numeric_promotion_and_search_only_rows() {
        let mut inventory = Inventory::default();
        for (provider, ids) in [
            (
                "claude",
                &[
                    "claude-fable-5-9-20261222",
                    "claude-fable-5-10",
                    "claude-fable-5.10",
                    "claude-fable-5-10-2026-10-10",
                    "claude-sonnet-4-5-20250929",
                    "claude-haiku-4-5",
                    "claude-opus-5-5",
                    "gpt-9-astra",
                ][..],
            ),
            (
                "codex",
                &[
                    "gpt-5.9-astra",
                    "gpt-5.10-astra",
                    "gpt-5.10-astra-high",
                    "gpt-5.6-terra",
                    "gpt-6.1-sol",
                    "gpt-6-luna",
                    "gpt-image-1",
                    "codex-auto-review",
                    "gpt-7-astra-voice",
                    "claude-opus-6-0",
                    "gpt-5.10-astra",
                ],
            ),
            (
                "antigravity",
                &[
                    "gemini-4-carbon",
                    "gemini-4-carbon-high",
                    "gemini-4-neon",
                    "gemini-4-hydrogen",
                    "gemini-4-argon",
                    "gemini-3.8-flash",
                    "gemini-helium",
                ],
            ),
            (
                "grok",
                &["grok-4.7", "grok-5-voice", "grok-5-video", "grok-imagine"],
            ),
        ] {
            let rows = ids.iter().map(|id| json!({"id":id})).collect();
            add(
                &mut inventory,
                provider,
                if provider == "grok" {
                    AccountStatus::Disabled
                } else {
                    AccountStatus::Enabled
                },
                rows,
            );
        }
        let mut snapshot = inventory.snapshot(vec![]);
        release_newest(&mut snapshot);
        let catalog = serde_json::to_value(snapshot.catalog).unwrap();
        let effective: Vec<_> = catalog["families"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["effective"].as_str().unwrap())
            .collect();
        assert_eq!(
            effective,
            [
                "gemini-4-carbon",
                "gemini-helium",
                "gemini-4-neon",
                "claude-fable-5-10",
                "claude-haiku-4-5",
                "claude-opus-5-5",
                "claude-sonnet-4-5-20250929",
                "gpt-5.10-astra",
                "gpt-6-luna",
                "gpt-6.1-sol",
                "gpt-5.6-terra"
            ]
        );
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 29);
        for row in models {
            let id = row["id"].as_str().unwrap();
            let selected = effective.contains(&id);
            assert_eq!(row["legacy"], !selected, "{id}");
            assert_eq!(
                row.get("family").is_some(),
                selected || matches!(id, "claude-fable-5-9-20261222" | "gpt-5.9-astra"),
                "{id}"
            );
        }
        let sonnet = models.iter().find(|m| m["family"] == "sonnet").unwrap();
        assert_eq!(sonnet["version"], "4.5");
    }

    #[test]
    fn model_family_pin_survives_storage_loss_of_member_and_restoration() {
        let cases = fixture();
        let pin = |case: &str| Pin::parse(cases[case]["request"].to_string().as_bytes()).unwrap();
        let collect = |older: bool| {
            let mut inventory = Inventory::default();
            let mut rows = vec![json!({"id":"gpt-6.10-astra", "display_name":"GPT-6.10 Astra"})];
            if older {
                rows.insert(
                    0,
                    json!({"id":"gpt-6.3-astra", "display_name":"GPT-6.3 Astra"}),
                );
            }
            add(
                &mut inventory,
                "codex",
                AccountStatus::Enabled,
                Value::Array(rows),
            );
            inventory.snapshot(vec![])
        };
        let mut snapshot = collect(true);
        let mut prior = cases["pin"]["answer"]["catalog"].clone();
        prior["revision"] = json!(10);
        prior["families"] = json!([]);
        let newest = snapshot.catalog.newest();
        snapshot
            .refresh_catalog(&serde_json::from_value(prior).unwrap(), Some(newest))
            .unwrap();
        assert!(snapshot.change_pin(&pin("pin")).unwrap());
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let mut restarted: Snapshot = serde_json::from_slice(&bytes).unwrap();
        assert!(!restarted.change_pin(&pin("pin")).unwrap());
        let error = restarted.change_pin(&pin("invalid")).unwrap_err();
        assert_eq!(error.body(), cases["invalid"]["answer"]);
        assert_eq!(serde_json::to_vec(&restarted).unwrap(), bytes);
        assert_eq!(
            serde_json::to_value(Models::from(Some(snapshot))).unwrap(),
            cases["pin"]["answer"]
        );

        let mut missing = collect(false);
        follow(&mut missing, &restarted);
        assert_eq!(
            serde_json::to_value(&missing.catalog).unwrap(),
            cases["unavailable"]["answer"]["catalog"]
        );
        assert!(missing.change_pin(&pin("pin")).is_err());
        let mut restored = collect(true);
        follow(&mut restored, &missing);
        assert_eq!(
            serde_json::to_value(restored.catalog).unwrap()["families"],
            cases["pin"]["answer"]["catalog"]["families"]
        );
        let mut empty = Inventory::default().snapshot(vec![]);
        follow(&mut empty, &missing);
        let value = serde_json::to_value(&empty.catalog).unwrap();
        assert!(value["families"][0]["latest"].is_null());
        assert_eq!(value["families"][0]["pin"], "gpt-6.3-astra");
        assert!(empty.change_pin(&pin("clear")).unwrap());
        // The released version keeps the family listed, and unavailable.
        assert_eq!(
            serde_json::to_value(empty.catalog).unwrap()["families"],
            json!([{"provider":"codex", "family":"astra", "label":"Astra",
                "latest":null, "effective":null, "pin":null}])
        );
        assert!(missing.change_pin(&pin("clear")).unwrap());
        assert!(!missing.change_pin(&pin("clear")).unwrap());
        assert_eq!(
            serde_json::to_value(Models::from(Some(missing))).unwrap(),
            cases["clear"]["answer"]
        );
    }

    #[test]
    fn model_definitions_attach_only_known_levels_and_context() {
        let mut inventory = Inventory::default();
        add(
            &mut inventory,
            "codex",
            AccountStatus::Enabled,
            json!([{"id":"gpt-6.10-astra"}, {"id":"gpt-6.3-astra"}, {"id":"gpt-image-1"}, {"id":"gpt-6.4-astra"}]),
        );
        add(
            &mut inventory,
            "claude",
            AccountStatus::Enabled,
            json!([{"id":"claude-haiku-4-5-20251001"}]),
        );
        add(
            &mut inventory,
            "custom",
            AccountStatus::Enabled,
            json!([{"id":"gpt-6.10-astra"}]),
        );
        assert_eq!(
            inventory.providers().into_iter().collect::<Vec<_>>(),
            [Provider::Claude, Provider::Codex]
        );
        describe(&mut inventory);
        let row = |provider: &str, id: &str| {
            let row = inventory
                .models
                .iter()
                .find(|m| m.provider == provider && m.id == id)
                .unwrap();
            (row.effort_levels.clone(), row.context_window)
        };
        let levels = |names: &[&str]| Some(names.iter().map(|&s| s.to_owned()).collect::<Vec<_>>());
        assert_eq!(
            row("codex", "gpt-6.10-astra"),
            (
                levels(&["low", "medium", "high", "xhigh", "max"]),
                Some(272_000)
            )
        );
        // The first of two rows wins. A row with levels only keeps no guessed context.
        assert_eq!(
            row("codex", "gpt-6.3-astra"),
            (levels(&["low", "medium", "high", "xhigh"]), None)
        );
        // A zero context and a list with one unreadable level are both unknown,
        // as is a model the router does not define.
        assert_eq!(row("codex", "gpt-image-1"), (None, None));
        assert_eq!(row("codex", "gpt-6.4-astra"), (None, None));
        // A token budget without discrete levels is not an effort list.
        assert_eq!(
            row("claude", "claude-haiku-4-5-20251001"),
            (None, Some(200_000))
        );
        assert_eq!(row("custom", "gpt-6.10-astra"), (None, None));
        let public = serde_json::to_string(&inventory.snapshot(vec![]).catalog).unwrap();
        assert!(!public.contains("synthetic"));
        assert!(!public.contains("override_header"));
    }

    struct FakeRouter {
        url: String,
        definition_reads: Arc<Mutex<Vec<String>>>,
        fail_definitions: Arc<AtomicBool>,
    }

    async fn fake_router() -> FakeRouter {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            http::{HeaderMap, StatusCode as Status},
            routing::{get, post},
        };
        const KEY: &str = "synthetic-management-key";
        let files = json!({"files": [
            {"name":"codex-a.json", "provider":"codex", "email":"one@example.test"},
            {"name":"codex-b.json", "provider":"codex", "email":"two@example.test"},
            {"name":"claude.json", "provider":"claude"},
            {"name":"antigravity.json", "provider":"antigravity"},
            {"name":"xai.json", "provider":"xai"}
        ]});
        let models = |name: &str| match name {
            "codex-a.json" | "codex-b.json" => json!([
                {"id":"gpt-6.10-astra"}, {"id":"gpt-6.3-astra"}, {"id":"gpt-image-1"}
            ]),
            "claude.json" => json!([{"id":"claude-opus-5-5"}]),
            "antigravity.json" => json!([
                {"id":"gemini-4-neon"}, {"id":"gemini-4-neon-xhigh"}, {"id":"gemini-helium"}
            ]),
            _ => json!([{"id":"grok-4.7"}]),
        };
        let reads = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let authorized = |headers: &HeaderMap| headers["authorization"] == format!("Bearer {KEY}");
        let router = Router::new()
            .route(
                "/v8/management/credentials",
                get(move |headers: HeaderMap| async move {
                    assert!(authorized(&headers));
                    Json(files)
                }),
            )
            .route(
                "/v8/management/credentials/models",
                get(
                    move |Query(query): Query<BTreeMap<String, String>>| async move {
                        Json(json!({"models": models(&query["name"])}))
                    },
                ),
            )
            .route(
                "/v8/management/requests/api-call",
                post(|| async { Json(json!({"status_code":500, "body":{}})) }),
            )
            .route(
                "/v8/management/routing/model-definitions/{channel}",
                get({
                    let (reads, fail) = (Arc::clone(&reads), Arc::clone(&fail));
                    move |headers: HeaderMap, Path(channel): Path<String>| async move {
                        assert!(authorized(&headers));
                        reads.lock().unwrap().push(channel.clone());
                        if fail.load(Ordering::SeqCst) && channel == "codex" {
                            return (
                                Status::SERVICE_UNAVAILABLE,
                                Json(json!({"error":"synthetic"})),
                            );
                        }
                        (Status::OK, Json(definitions()[&channel].clone()))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v8/management", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        FakeRouter {
            url,
            definition_reads: reads,
            fail_definitions: fail,
        }
    }

    #[tokio::test]
    async fn model_definitions_one_read_per_provider_and_failure_keeps_last_snapshot() {
        let router = fake_router().await;
        let config = Config {
            url: router.url.clone(),
            management_key: Secret::new("synthetic-management-key"),
        };
        let management = Management::new(&config).unwrap();
        let mut first = management.collect().await.unwrap();
        // Two Codex accounts still mean one Codex read.
        assert_eq!(
            std::mem::take(&mut *router.definition_reads.lock().unwrap()),
            ["antigravity", "claude", "codex", "xai"]
        );
        first.refresh_catalog(&Catalog::default(), None).unwrap();
        let catalog = serde_json::to_value(&first.catalog).unwrap();
        assert_eq!(catalog["revision"], 1);
        let row = |id: &str| {
            catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap()
                .clone()
        };
        for (id, levels, context) in [
            (
                "claude-opus-5-5",
                json!(["low", "medium", "high", "xhigh", "max"]),
                json!(1_000_000),
            ),
            (
                "gpt-6.10-astra",
                json!(["low", "medium", "high", "xhigh", "max"]),
                json!(272_000),
            ),
            (
                "gemini-4-neon",
                json!(["low", "medium", "high"]),
                json!(1_048_576),
            ),
            (
                "grok-4.7",
                json!(["low", "medium", "high", "xhigh"]),
                json!(500_000),
            ),
            (
                "gpt-6.3-astra",
                json!(["low", "medium", "high", "xhigh"]),
                Value::Null,
            ),
            ("gemini-helium", Value::Null, json!(1_048_576)),
            ("gemini-4-neon-xhigh", Value::Null, Value::Null),
            ("gpt-image-1", Value::Null, Value::Null),
        ] {
            assert_eq!(
                row(id).get("effort_levels").cloned().unwrap_or_default(),
                levels,
                "{id}"
            );
            assert_eq!(
                row(id).get("context_window").cloned().unwrap_or_default(),
                context,
                "{id}"
            );
        }
        let public = catalog.to_string();
        assert!(!public.contains("synthetic") && !public.contains("example.test"));

        // The stored snapshot keeps the fields, and an unchanged collection keeps the revision.
        let stored = crate::snapshot::decode(&crate::snapshot::encode(&first).unwrap()).unwrap();
        assert_eq!(stored.catalog, first.catalog);
        let mut again = management.collect().await.unwrap();
        follow(&mut again, &stored);
        assert_eq!(again.catalog, first.catalog);

        // A failed definitions read fails the collection, so nothing replaces the last snapshot.
        router.fail_definitions.store(true, Ordering::SeqCst);
        let error = management.collect().await.err().unwrap();
        assert!(matches!(
            error,
            FetchError::Status(StatusCode::SERVICE_UNAVAILABLE)
        ));
        assert!(!format!("{error:?}").contains("synthetic"));
    }
}
