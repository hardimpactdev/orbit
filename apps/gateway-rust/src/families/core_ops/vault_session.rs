use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use laravel::http::client::reqwest::Url;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const CLI_VERSION: &str = "2026.6.0";
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
pub(super) type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Session {
    program: PathBuf,
    folder: tempfile::TempDir,
    origin: String,
    session: String,
}

fn setting<'a>(configuration: &'a Value, field: &str) -> Result<&'a str> {
    configuration[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or("vault.intent_missing")
}

fn private_write(path: &std::path::Path, value: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(value))
        .map_err(|_| "vault.custody_failed")
}

fn workspace(ca_file: &Path, operation: i64) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let home = ca_file
        .parent()
        .and_then(Path::parent)
        .ok_or("vault.custody_failed")?;
    let root = home.join("vault-workspaces");
    match std::fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("vault.custody_failed"),
    }
    let private_directory = |path: &Path| {
        std::fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0)
    };
    if !private_directory(&root) {
        return Err("vault.custody_failed");
    }
    let prefix = format!("operation-{operation}-");
    for entry in std::fs::read_dir(&root).map_err(|_| "vault.custody_failed")? {
        let entry = entry.map_err(|_| "vault.custody_failed")?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            let path = entry.path();
            if !private_directory(&path) {
                return Err("vault.custody_failed");
            }
            std::fs::remove_dir_all(path).map_err(|_| "vault.custody_failed")?;
        }
    }
    tempfile::Builder::new()
        .prefix(&prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|_| "vault.custody_failed")
}

impl Session {
    pub(super) fn discard(configuration: &Value, operation: i64) -> Result<()> {
        workspace(Path::new(setting(configuration, "ca_file")?), operation)?
            .close()
            .map_err(|_| "vault.custody_failed")
    }

    pub(super) async fn open(configuration: &Value, operation: i64) -> Result<Self> {
        let url = Url::parse(setting(configuration, "url")?).map_err(|_| "vault.intent_changed")?;
        if url.scheme() != "https"
            || !url.host_str().is_some_and(|host| host.ends_with(".orbit"))
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("vault.intent_changed");
        }
        let program =
            PathBuf::from(std::env::var_os("ORBIT_RUST_VAULT_CLI").ok_or("vault.cli_unavailable")?);
        if !program.is_absolute() {
            return Err("vault.cli_unavailable");
        }
        let ca_file = Path::new(setting(configuration, "ca_file")?);
        let folder = workspace(ca_file, operation)?;
        let ca = std::fs::File::open(ca_file).map_err(|_| "vault.unreachable")?;
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(ca, 131_073), &mut contents)
            .map_err(|_| "vault.unreachable")?;
        if contents.is_empty() || contents.len() > 131_072 {
            return Err("vault.unreachable");
        }
        private_write(&folder.path().join("root.pem"), &contents)?;
        private_write(
            &folder.path().join("origin.cjs"),
            include_bytes!("vault_origin.cjs"),
        )?;
        let mut client = Self {
            program,
            folder,
            origin: url.origin().ascii_serialization(),
            session: String::new(),
        };
        let version = client
            .run(&["--version"], &[], None)
            .await
            .map_err(|_| "vault.cli_unavailable")?;
        if version.trim() != CLI_VERSION {
            return Err("vault.cli_unavailable");
        }
        let opened = client.log_in(configuration).await;
        if opened.is_err() {
            let _ = client.run(&["logout"], &[], None).await;
        }
        opened?;
        Ok(client)
    }

    async fn log_in(&mut self, configuration: &Value) -> Result<()> {
        self.run(&["config", "server", &self.origin], &[], None)
            .await?;
        self.run(
            &["login", "--apikey"],
            &[
                ("BW_CLIENTID", setting(configuration, "client_id")?),
                ("BW_CLIENTSECRET", setting(configuration, "client_secret")?),
            ],
            None,
        )
        .await?;
        let session = self
            .run(
                &["unlock", "--passwordenv", "BW_PASSWORD", "--raw"],
                &[("BW_PASSWORD", setting(configuration, "master_password")?)],
                None,
            )
            .await?;
        self.session = session.trim().to_owned();
        if self.session.is_empty() || self.session.len() > 4096 {
            return Err("vault.login_failed");
        }
        Ok(())
    }

    async fn run(
        &self,
        arguments: &[&str],
        environment: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> Result<String> {
        let home = self.folder.path();
        let mut command = Command::new(&self.program);
        command
            .args(arguments)
            .kill_on_drop(true)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("HOME", home)
            .env("BITWARDENCLI_APPDATA_DIR", home)
            .env("XDG_DATA_HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("BW_NOINTERACTION", "true")
            .env("UV_THREADPOOL_SIZE", "2")
            .env("ORBIT_VAULT_ORIGIN", &self.origin)
            .env("ORBIT_VAULT_CA", home.join("root.pem"))
            .env(
                "NODE_OPTIONS",
                format!("--require={}", home.join("origin.cjs").display()),
            )
            .envs(environment.iter().copied())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if !self.session.is_empty() {
            command.env("BW_SESSION", &self.session);
        }
        let mut child = command.spawn().map_err(|_| "vault.cli_unavailable")?;
        let work = async {
            if let Some(input) = input {
                child
                    .stdin
                    .take()
                    .ok_or("vault.custody_failed")?
                    .write_all(input)
                    .await
                    .map_err(|_| "vault.cli_failed")?;
            }
            let stdout = child.stdout.take().ok_or("vault.custody_failed")?;
            let mut output = Vec::new();
            stdout
                .take(MAX_OUTPUT + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| "vault.cli_failed")?;
            if output.len() as u64 > MAX_OUTPUT
                || !child
                    .wait()
                    .await
                    .map_err(|_| "vault.cli_failed")?
                    .success()
            {
                return Err("vault.cli_failed");
            }
            String::from_utf8(output).map_err(|_| "vault.cli_failed")
        };
        tokio::time::timeout(Duration::from_secs(15), work)
            .await
            .map_err(|_| "vault.cli_timeout")?
    }

    pub(super) async fn json(&self, arguments: &[&str]) -> Result<Value> {
        let output = self.run(arguments, &[], None).await?;
        serde_json::from_str(&output).map_err(|_| "vault.result_invalid")
    }

    pub(super) async fn command(&self, arguments: &[&str]) -> Result<()> {
        self.run(arguments, &[], None).await.map(drop)
    }

    pub(super) async fn write(&self, arguments: &[&str], item: &Value) -> Result<Value> {
        use base64::Engine as _;
        let payload = serde_json::to_vec(item).map_err(|_| "vault.result_invalid")?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        let output = self.run(arguments, &[], Some(encoded.as_bytes())).await?;
        serde_json::from_str(&output).map_err(|_| "vault.result_invalid")
    }

    pub(super) async fn email(&self) -> Result<String> {
        let status = self.json(&["status"]).await?;
        let id = setting(&status, "userId")?;
        let data = std::fs::read(self.folder.path().join("data.json"))
            .map_err(|_| "vault.result_invalid")?;
        if data.len() as u64 > MAX_OUTPUT {
            return Err("vault.result_invalid");
        }
        let data: Value = serde_json::from_slice(&data).map_err(|_| "vault.result_invalid")?;
        let key = format!("user_{id}_kdfConfig_kdfConfig");
        let kdf = &data[key];
        if kdf["kdfType"] != 0
            || !kdf["iterations"]
                .as_u64()
                .is_some_and(|n| (1..=2_000_000).contains(&n))
        {
            return Err("vault.kdf_unsupported");
        }
        Ok(setting(&status, "userEmail")?.to_owned())
    }

    pub(super) async fn close(self) -> Result<()> {
        let result = self
            .command(&["logout"])
            .await
            .map_err(|_| "vault.logout_failed");
        self.folder.close().map_err(|_| "vault.custody_failed")?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recovered_operation_removes_only_its_own_scratch() {
        let home = tempfile::tempdir().unwrap();
        let ca_file = home.path().join("ca/root.pem");
        let stale = workspace(&ca_file, 7).unwrap().keep();
        let independent = workspace(&ca_file, 8).unwrap();
        private_write(&stale.join("fixture-state"), b"fixture").unwrap();
        let replacement = workspace(&ca_file, 7).unwrap();
        assert!(!stale.exists());
        assert!(independent.path().exists());
        assert!(replacement.path().exists());
    }
}
