use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use chrono::Utc;
use orbit_extension::Secret;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    aliases, grpc, quota,
    snapshot::{Account, AccountStatus, Model, Provider, Snapshot, Window},
};

/// The most a management API answer may hold: the account list and provider quota replies are small JSON.
const MANAGEMENT_BODY_LIMIT: usize = 4 * 1024 * 1024;

#[derive(PartialEq, Eq)]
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
        // A saved URL may end in either prefix. CLIProxyAPI retires `/v0/management` on 2027-01-01.
        let origin = self
            .config
            .url
            .trim_end_matches('/')
            .trim_end_matches("/v0/management")
            .trim_end_matches("/v8/management");
        self.http
            .request(method, format!("{origin}/v8/management/{path}"))
            .bearer_auth(self.config.management_key.expose())
            .header("Accept", "application/json")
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
        let mut accounts = Vec::new();
        let mut models = Vec::new();
        let mut model_ids = BTreeSet::new();
        let mut offered = BTreeMap::<_, BTreeSet<_>>::new();
        for file in files.iter().filter(|file| !file.name.is_empty()) {
            let provider = file.provider();
            let request = self
                .request(Method::GET, "credentials/models")
                .query(&[("name", &file.name)]);
            let FileModels {
                models: file_models,
            } = response(request).await?;
            let advertised: BTreeSet<_> =
                file_models.iter().map(|model| model.id.as_str()).collect();
            if let Some(provider) = provider.filter(|_| !file.disabled) {
                offered.entry(provider).or_default().extend(
                    advertised
                        .iter()
                        .filter(|id| !id.is_empty())
                        .map(|&id| id.to_owned()),
                );
            }
            for model in file_models.iter().filter(|model| !model.id.is_empty()) {
                let owner = nonempty(model.owned_by.as_deref());
                let owner = owner
                    .and_then(aliases::provider)
                    .map(Provider::as_str)
                    .or(owner)
                    .or_else(|| provider.map(Provider::as_str))
                    .or_else(|| nonempty(file.provider.as_deref()))
                    .or_else(|| nonempty(file.kind.as_deref()));
                if let Some(owner) = owner
                    && model_ids.insert(model.id.clone())
                {
                    let canonical_id = aliases::canonical_model(provider, &model.id)
                        .filter(|id| advertised.contains(id))
                        .map(str::to_owned);
                    models.push(Model {
                        id: model.id.clone(),
                        provider: owner.into(),
                        canonical_id,
                    });
                }
            }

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
        Ok(Snapshot::new(Utc::now(), accounts, models, offered))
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
