use std::path::Path;

use laravel::container::Inject;
use orbit_extension::{HostResult, Refusal};
use serde::Deserialize;
use url::Url;
use uuid::Uuid;

use crate::{ApiKey, BwRunner, Collection, Error, Vaultwarden};

/// Opens a scoped Vaultwarden session. The Gateway uses the pinned CLI in production.
pub trait BwAdapter: Send + Sync + 'static {
    /// Calls `work` once with a fresh session and cleans up before returning.
    ///
    /// # Errors
    /// Returns session, callback, or cleanup failures.
    fn run(
        &self,
        server: &str,
        work: &mut dyn FnMut(&mut dyn Vaultwarden) -> Result<(), Error>,
    ) -> Result<(), Error>;
}

pub(super) struct SystemBw;

impl BwAdapter for SystemBw {
    fn run(
        &self,
        server: &str,
        work: &mut dyn FnMut(&mut dyn Vaultwarden) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let path = std::env::var_os("ORBIT_BW_PATH").ok_or(Error::Deployment)?;
        let pin = std::env::var("ORBIT_BW_SHA256").map_err(|_| Error::Deployment)?;
        let mut digest = [0; 32];
        if pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Deployment);
        }
        for (byte, offset) in digest.iter_mut().zip((0..64).step_by(2)) {
            *byte =
                u8::from_str_radix(&pin[offset..offset + 2], 16).map_err(|_| Error::Deployment)?;
        }
        let mut runner = BwRunner::new(Path::new(&path), digest, server)?;
        if let Some(base) = std::env::var_os("ORBIT_BW_RAM_BASE") {
            runner = runner.with_ram_base(Path::new(&base));
        }
        if let Some(ca_certs) = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|v| !v.is_empty()) {
            runner = runner.with_extra_ca_certs(Path::new(&ca_certs));
        } else {
            #[cfg(target_os = "linux")]
            {
                let system_ca = Path::new("/etc/ssl/certs/ca-certificates.crt");
                if system_ca.is_file() {
                    runner = runner.with_extra_ca_certs(system_ca);
                }
            }
        }
        runner.run(work)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Setup {
    pub(super) url: String,
    pub(super) account: String,
    pub(super) client_id: String,
    pub(super) client_secret: String,
    pub(super) master_password: String,
    pub(super) collection_id: Uuid,
}

impl Setup {
    pub(super) fn parse(body: &[u8]) -> HostResult<Self> {
        let mut input: Self = serde_json::from_slice(body).map_err(|_| {
            invalid("Send url, account, client_id, client_secret, master_password, and a collection_id UUID.")
        })?;
        for (name, value) in [
            ("url", &input.url),
            ("account", &input.account),
            ("client_id", &input.client_id),
            ("client_secret", &input.client_secret),
            ("master_password", &input.master_password),
        ] {
            if value.trim().is_empty() || value.len() > 4096 || value.contains(['\0', '\n', '\r']) {
                return Err(invalid(format!(
                    "{name} must be 1 to 4096 bytes without line breaks or NUL characters."
                )));
            }
        }
        let url = Url::parse(&input.url)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| {
                invalid(
                    "url must be an HTTP or HTTPS URL without user info, a query, or a fragment.",
                )
            })?;
        url.as_str()
            .trim_end_matches('/')
            .clone_into(&mut input.url);
        if input.collection_id.is_nil() {
            return Err(invalid("collection_id must be a non-nil UUID."));
        }
        Ok(input)
    }

    fn open(&self, bw: &mut dyn Vaultwarden) -> Result<Collection, Error> {
        bw.login(ApiKey {
            client_id: &self.client_id,
            client_secret: &self.client_secret,
        })?;
        bw.unlock(&self.master_password)?;
        if !bw.account_email()?.eq_ignore_ascii_case(&self.account) {
            return Err(Error::AccountMismatch);
        }
        bw.sync()?;
        bw.list_collections()?
            .into_iter()
            .find(|collection| collection.id == self.collection_id)
            .ok_or(Error::CollectionUnavailable)
    }

    pub(super) async fn run<T: Send + 'static>(
        self,
        adapter: Inject<dyn BwAdapter>,
        work: impl FnOnce(&mut dyn Vaultwarden, Collection) -> Result<T, Error> + Send + 'static,
    ) -> HostResult<(Self, T)> {
        tokio::task::spawn_blocking(move || {
            let mut work = Some(work);
            let mut result = None;
            adapter.run(&self.url, &mut |bw| {
                let collection = self.open(bw)?;
                let work = work.take().ok_or(Error::InvalidOutput("session"))?;
                result = Some(work(bw, collection)?);
                Ok(())
            })?;
            Ok((self, result.ok_or(Error::InvalidOutput("session"))?))
        })
        .await
        .map_err(|_| {
            Refusal::new(
                500,
                "vault.worker_failed",
                "The Vault worker did not finish.",
            )
        })?
        .map_err(|error| remote_error(&error))
    }
}

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation.failed", message)
}

fn remote_error(error: &Error) -> Refusal {
    match error {
        Error::Deployment
        | Error::Binary(_)
        | Error::PinMismatch
        | Error::RamBaseRequired
        | Error::Directory(_)
        | Error::NonRamDirectory
        | Error::RamInspection => Refusal::new(503, "vault.bw_unavailable", error.to_string()),
        Error::AccountMismatch => Refusal::new(422, "vault.account_mismatch", error.to_string()),
        Error::CollectionUnavailable => {
            Refusal::new(422, "vault.collection_missing", error.to_string())
        }
        _ => Refusal::new(502, "vault.bw_failed", error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_normalizes_the_url_and_rejects_embedded_secrets_without_echoing_them() {
        let body = |url: &str| {
            serde_json::json!({
                "url": url, "account": "service@example.test",
                "client_id": "client", "client_secret": "fixture secret",
                "master_password": "fixture password", "collection_id": Uuid::from_u128(1),
            })
        };
        let valid = body("https://vault.example.test/");
        let setup = Setup::parse(valid.to_string().as_bytes()).expect("valid input");
        assert_eq!(setup.url, "https://vault.example.test");
        let invalid = body("https://user:fixture-secret@vault.example.test/");
        let error = Setup::parse(invalid.to_string().as_bytes())
            .err()
            .expect("invalid URL");
        assert_eq!(error.code, "validation.failed");
        assert!(!error.message.contains("fixture"));
    }
}
