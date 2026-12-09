use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_redact::REDACTED;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use subprocess::{Exec, InputData, Redirection};
use tempfile::TempDir;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::item::{ApiKey, Collection, DatabaseItem, Item, ItemResponse, item_json};
use crate::{process, ram};

const MASTER_PASSWORD_ENV: &str = "ORBIT_BW_MASTER_PASSWORD";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OUTPUT: usize = 64 * 1024 * 1024;
const MAX_SESSION_OUTPUT: usize = 1024;

/// A Vaultwarden CLI failure. Child output and secret input are omitted in all formats.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The endpoint must be a URL without embedded credentials, query, or fragment.
    #[error("invalid Vaultwarden server URL")]
    InvalidServer,
    /// The Gateway is missing its deployment settings for the pinned CLI.
    #[error("configure ORBIT_BW_PATH and ORBIT_BW_SHA256 on the Gateway")]
    Deployment,
    /// The personal API key authenticated a different account.
    #[error("the Vaultwarden API key belongs to a different account")]
    AccountMismatch,
    /// The configured collection is not visible to the account.
    #[error("the Vaultwarden account cannot access the configured collection")]
    CollectionUnavailable,
    /// The installed CLI could not be opened or read.
    #[error("cannot read installed bw binary: {0:?}")]
    Binary(io::ErrorKind),
    /// The CLI at the configured path differs from the trusted pin.
    #[error("installed bw binary does not match the pinned SHA-256")]
    PinMismatch,
    /// A platform without a default needs an explicit RAM-backed directory.
    #[error("a RAM-backed base directory is required")]
    RamBaseRequired,
    /// The private run directory could not be created or opened.
    #[error("cannot open private bw directory: {0:?}")]
    Directory(io::ErrorKind),
    /// The private directory is on an unsupported backing store.
    #[error("bw directory is not on a RAM-backed filesystem")]
    NonRamDirectory,
    /// The backing store could not be verified.
    #[error("cannot verify the bw directory's RAM backing")]
    RamInspection,
    /// The private directory could not be removed.
    #[error("cannot remove private bw directory: {0:?}")]
    Wipe(io::ErrorKind),
    /// An operation requiring a session was called before unlock.
    #[error("the bw session is locked")]
    Locked,
    /// A typed item could not be encoded.
    #[error("cannot encode bw item")]
    Encode,
    /// The CLI could not be started or its I/O failed.
    #[error("bw {operation} I/O failed: {kind:?}")]
    CommandIo {
        /// CLI operation.
        operation: &'static str,
        /// I/O error kind.
        kind: io::ErrorKind,
    },
    /// The CLI exceeded the operation deadline.
    #[error("bw {0} timed out")]
    Timeout(&'static str),
    /// The CLI exceeded its output limit.
    #[error("bw {0} exceeded its output limit")]
    OutputLimit(&'static str),
    /// The CLI exited unsuccessfully.
    #[error("bw {operation} failed (exit {code:?}, output {REDACTED})")]
    CommandFailed {
        /// CLI operation.
        operation: &'static str,
        /// Exit code, if the process exited normally.
        code: Option<u32>,
    },
    /// The CLI returned data that did not match the operation's expected response.
    #[error("bw {0} returned invalid output {REDACTED}")]
    InvalidOutput(&'static str),
}

/// Operations available within one Vaultwarden run. This trait can be implemented by mocks.
pub trait Vaultwarden {
    /// Log in with a personal API key.
    ///
    /// # Errors
    ///
    /// Returns an error if the CLI cannot log in.
    fn login(&mut self, key: ApiKey<'_>) -> Result<(), Error>;

    /// Unlock the vault using the account's master password.
    ///
    /// # Errors
    ///
    /// Returns an error if unlock fails or the session key is missing.
    fn unlock(&mut self, master_password: &str) -> Result<(), Error>;

    /// Return the account email reported by the authenticated session.
    ///
    /// # Errors
    /// Returns an error if the session has no authenticated account.
    fn account_email(&mut self) -> Result<Zeroizing<String>, Error>;

    /// List visible organization collections.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot list collections.
    fn list_collections(&mut self) -> Result<Vec<Collection>, Error>;

    /// List active items in a collection.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot list items.
    fn list(&mut self, collection_id: Uuid) -> Result<Vec<Item>, Error>;

    /// List trashed items in a collection.
    ///
    /// # Errors
    /// Returns an error if the vault is locked or the CLI cannot list the trash.
    fn list_trash(&mut self, collection_id: Uuid) -> Result<Vec<Item>, Error>;

    /// Create a managed database item in an organization collection.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot create the item.
    fn create(&mut self, collection: Collection, item: &DatabaseItem<'_>) -> Result<Item, Error>;

    /// Replace the managed content of an existing database item in its organization.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot edit the item.
    fn edit(
        &mut self,
        id: Uuid,
        organization_id: Uuid,
        item: &DatabaseItem<'_>,
    ) -> Result<Item, Error>;

    /// Permanently delete a managed item by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot delete the item.
    fn delete(&mut self, id: Uuid) -> Result<(), Error>;

    /// Pull current data into this run's local vault.
    ///
    /// # Errors
    ///
    /// Returns an error if the vault is locked or the CLI cannot sync.
    fn sync(&mut self) -> Result<(), Error>;
}

/// Runs a deployment-pinned official Bitwarden CLI on the Gateway host.
pub struct BwRunner {
    binary: PathBuf,
    expected_sha256: [u8; 32],
    server: Url,
    ram_base: Option<PathBuf>,
    extra_ca_certs: Option<PathBuf>,
}

impl fmt::Debug for BwRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BwRunner").finish_non_exhaustive()
    }
}

impl BwRunner {
    /// Configure an installed CLI with its trusted SHA-256 digest and Vaultwarden URL.
    ///
    /// The deployer supplies the digest of the official executable and keeps the
    /// binary and its parent directories under trusted control. The digest is
    /// checked against the installed file before every command, including logout.
    ///
    /// # Errors
    ///
    /// Returns an error if the install path cannot be resolved or if the URL
    /// lacks an HTTP(S) host or carries user info, a query, or a fragment.
    pub fn new(binary: &Path, expected_sha256: [u8; 32], server: &str) -> Result<Self, Error> {
        let server = Url::parse(server).map_err(|_| Error::InvalidServer)?;
        if !matches!(server.scheme(), "http" | "https")
            || !server.has_host()
            || !server.username().is_empty()
            || server.password().is_some()
            || server.query().is_some()
            || server.fragment().is_some()
        {
            return Err(Error::InvalidServer);
        }
        let binary = binary
            .canonicalize()
            .map_err(|error| Error::Binary(error.kind()))?;
        Ok(Self {
            binary,
            expected_sha256,
            server,
            ram_base: ram::default_base().map(Path::to_path_buf),
            extra_ca_certs: None,
        })
    }

    /// Select a pre-mounted RAM-backed base directory for runs.
    ///
    /// Linux defaults to `/dev/shm`. On macOS, supply a mount on an Apple
    /// `ram://` disk image. The runner checks the actual backing store.
    #[must_use]
    pub fn with_ram_base(mut self, base: &Path) -> Self {
        self.ram_base = Some(base.to_path_buf());
        self
    }

    /// Supply an extra CA bundle via `NODE_EXTRA_CA_CERTS` for private-CA Vaultwarden endpoints.
    #[must_use]
    pub fn with_extra_ca_certs(mut self, path: &Path) -> Self {
        self.extra_ca_certs = Some(path.to_path_buf());
        self
    }

    /// Set up a fresh CLI run and execute the supplied work in that run.
    ///
    /// Logout and directory removal complete before this method returns or
    /// unwinds. Authentication is available through the scoped client.
    ///
    /// # Errors
    ///
    /// Returns a setup, operation, or cleanup error. When both the operation
    /// and cleanup fail, the operation error takes precedence.
    pub fn run<T>(
        &self,
        work: impl FnOnce(&mut dyn Vaultwarden) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.run_with(ram::create, work)
    }

    fn run_with<T>(
        &self,
        create_directory: impl FnOnce(&Path) -> Result<TempDir, Error>,
        work: impl FnOnce(&mut dyn Vaultwarden) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.verify_binary()?;
        let base = self.ram_base.as_deref().ok_or(Error::RamBaseRequired)?;
        let mut session = Session {
            runner: self,
            directory: Some(create_directory(base)?),
            key: None,
        };
        let result = session
            .invoke("config", &["server", self.server.as_str()], &[], None, 0)
            .and_then(|_| work(&mut session));
        let cleanup = session.cleanup();
        match result {
            Ok(value) => cleanup.map(|()| value),
            Err(error) => {
                report_cleanup(cleanup);
                Err(error)
            }
        }
    }

    fn verify_binary(&self) -> Result<(), Error> {
        let binary_error = |error: io::Error| Error::Binary(error.kind());
        let mut file = File::open(&self.binary).map_err(binary_error)?;
        if !file.metadata().map_err(binary_error)?.is_file() {
            return Err(Error::Binary(io::ErrorKind::InvalidInput));
        }
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest).map_err(binary_error)?;
        let sha256: [u8; 32] = digest.finalize().into();
        if sha256 == self.expected_sha256 {
            Ok(())
        } else {
            Err(Error::PinMismatch)
        }
    }

    fn command(&self, directory: &Path, operation: &str) -> Exec {
        let mut command = Exec::cmd(&self.binary)
            .env_clear()
            .env("BITWARDENCLI_APPDATA_DIR", directory)
            .env("HOME", directory)
            .env("TMPDIR", directory)
            .env("XDG_RUNTIME_DIR", directory);
        if let Some(ca_certs) = &self.extra_ca_certs {
            command = command.env("NODE_EXTRA_CA_CERTS", ca_certs);
        }
        command
            .cwd(directory)
            .args(["--nointeraction", "--raw", operation])
            .stdin(Redirection::Null)
    }
}

struct Session<'a> {
    runner: &'a BwRunner,
    directory: Option<TempDir>,
    key: Option<Zeroizing<String>>,
}

impl Session<'_> {
    fn invoke(
        &self,
        operation: &'static str,
        args: &[&str],
        env: &[(&str, &str)],
        input: Option<InputData>,
        limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        self.runner.verify_binary()?;
        let directory = self
            .directory
            .as_ref()
            .expect("only a live session can invoke a command");
        let mut command = self
            .runner
            .command(directory.path(), operation)
            .args(args)
            .env_extend(env.iter().copied());
        if let Some(input) = input {
            command = command.stdin(input);
        }
        process::run(command, COMMAND_TIMEOUT, limit).map_err(|err| command_error(operation, err))
    }

    fn unlocked(
        &self,
        operation: &'static str,
        args: &[&str],
        input: Option<InputData>,
        limit: usize,
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        let key = self.key.as_deref().ok_or(Error::Locked)?;
        self.invoke(operation, args, &[("BW_SESSION", key)], input, limit)
    }

    fn list_items(&self, args: &[&str]) -> Result<Vec<Item>, Error> {
        let output = self.unlocked("list", args, None, MAX_OUTPUT)?;
        let items: Vec<ItemResponse> = decode(&output, "list")?;
        Ok(items.into_iter().map(Item::from).collect())
    }

    fn write_item(
        &self,
        operation: &'static str,
        args: &[&str],
        organization_id: Uuid,
        collection_id: Option<Uuid>,
        item: &DatabaseItem<'_>,
    ) -> Result<Item, Error> {
        let json = item_json(organization_id, collection_id, item).map_err(|_| Error::Encode)?;
        let mut encoded = Zeroizing::new(String::new());
        STANDARD.encode_string(&json, &mut encoded);
        let result = self.unlocked(
            operation,
            args,
            Some(InputData::from_bytes(encoded)),
            MAX_OUTPUT,
        )?;
        decode::<ItemResponse>(&result, operation).map(Item::from)
    }

    fn cleanup(&mut self) -> Result<(), Error> {
        let Some(directory) = self.directory.take() else {
            return Ok(());
        };
        self.key = None;
        let logout = self.runner.verify_binary().and_then(|()| {
            let command = self.runner.command(directory.path(), "logout");
            process::run(command, LOGOUT_TIMEOUT, 0)
                .map(|_| ())
                .map_err(|error| command_error("logout", error))
        });
        directory
            .close()
            .map_err(|error| Error::Wipe(error.kind()))?;
        logout
    }
}

impl Vaultwarden for Session<'_> {
    fn login(&mut self, key: ApiKey<'_>) -> Result<(), Error> {
        self.key = None;
        self.invoke(
            "login",
            &["--apikey"],
            &[
                ("BW_CLIENTID", key.client_id),
                ("BW_CLIENTSECRET", key.client_secret),
            ],
            None,
            0,
        )?;
        Ok(())
    }

    fn unlock(&mut self, master_password: &str) -> Result<(), Error> {
        self.key = None;
        let output = self.invoke(
            "unlock",
            &["--passwordenv", MASTER_PASSWORD_ENV],
            &[(MASTER_PASSWORD_ENV, master_password)],
            None,
            MAX_SESSION_OUTPUT,
        )?;
        let key = std::str::from_utf8(&output)
            .map_err(|_| Error::InvalidOutput("unlock"))?
            .trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return Err(Error::InvalidOutput("unlock"));
        }
        self.key = Some(Zeroizing::new(key.to_owned()));
        Ok(())
    }

    fn list_collections(&mut self) -> Result<Vec<Collection>, Error> {
        let output = self.unlocked("list", &["collections"], None, MAX_OUTPUT)?;
        decode(&output, "list")
    }

    fn account_email(&mut self) -> Result<Zeroizing<String>, Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Status {
            user_email: String,
        }
        let output = self.unlocked("status", &[], None, MAX_SESSION_OUTPUT)?;
        let status: Status = decode(&output, "status")?;
        Ok(Zeroizing::new(status.user_email))
    }

    fn list(&mut self, collection_id: Uuid) -> Result<Vec<Item>, Error> {
        self.list_items(&["items", "--collectionid", &collection_id.to_string()])
    }

    fn list_trash(&mut self, collection_id: Uuid) -> Result<Vec<Item>, Error> {
        self.list_items(&[
            "items",
            "--collectionid",
            &collection_id.to_string(),
            "--trash",
        ])
    }

    fn create(&mut self, collection: Collection, item: &DatabaseItem<'_>) -> Result<Item, Error> {
        self.write_item(
            "create",
            &["item"],
            collection.organization_id,
            Some(collection.id),
            item,
        )
    }

    fn edit(
        &mut self,
        id: Uuid,
        organization_id: Uuid,
        item: &DatabaseItem<'_>,
    ) -> Result<Item, Error> {
        self.write_item(
            "edit",
            &["item", &id.to_string()],
            organization_id,
            None,
            item,
        )
    }

    fn delete(&mut self, id: Uuid) -> Result<(), Error> {
        self.unlocked("delete", &["item", &id.to_string(), "--permanent"], None, 0)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<(), Error> {
        self.unlocked("sync", &["--force"], None, 0)?;
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        report_cleanup(self.cleanup());
    }
}

fn report_cleanup(result: Result<(), Error>) {
    if let Err(error) = result {
        tracing::warn!(%error, "bw cleanup failed");
    }
}

fn decode<T: DeserializeOwned>(output: &[u8], operation: &'static str) -> Result<T, Error> {
    // Parse errors may quote unexpected values from decrypted vault data.
    serde_json::from_slice(output).map_err(|_| Error::InvalidOutput(operation))
}

fn command_error(operation: &'static str, error: process::Failure) -> Error {
    match error {
        process::Failure::Io(kind) => Error::CommandIo { operation, kind },
        process::Failure::Timeout => Error::Timeout(operation),
        process::Failure::OutputLimit => Error::OutputLimit(operation),
        process::Failure::Exit(code) => Error::CommandFailed { operation, code },
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
