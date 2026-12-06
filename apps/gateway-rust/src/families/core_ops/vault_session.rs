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

/// The CLI's application ID is the device it logs in as. Each run has a fresh workspace, so without a seed every login would register
/// a new Vaultwarden device. The stored setup's `device_identifier` is seeded where the pinned CLI keeps it (its global
/// `applicationId` state), so every run logs in as the same device.
fn seed_device(home: &Path, configuration: &Value) -> Result<()> {
    let device = setting(configuration, "device_identifier")?;
    let device = uuid::Uuid::parse_str(device).map_err(|_| "vault.intent_changed")?;
    let data = serde_json::json!({"global_applicationId_appId": device.hyphenated().to_string()});
    private_write(&home.join("data.json"), data.to_string().as_bytes())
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

/// The pinned CLI from `ORBIT_RUST_VAULT_CLI`, or `vault.cli_unavailable` when the variable is unset, not an absolute path to
/// an executable file, or not version 2026.6.0. A passing check is kept per binary (path, size and modification time), so
/// admission and each run spawn `--version` only once per installed CLI.
pub(super) async fn cli() -> Result<PathBuf> {
    cli_at(std::env::var_os("ORBIT_RUST_VAULT_CLI")).await
}

async fn cli_at(configured: Option<std::ffi::OsString>) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    type Stamp = (PathBuf, u64, std::time::SystemTime);
    static CHECKED: std::sync::Mutex<Option<Stamp>> = std::sync::Mutex::new(None);
    fn unavailable<E>(_: E) -> &'static str {
        "vault.cli_unavailable"
    }
    let program = PathBuf::from(
        configured
            .filter(|value| !value.is_empty())
            .ok_or("vault.cli_unavailable")?,
    );
    if !program.is_absolute() {
        return Err("vault.cli_unavailable");
    }
    let metadata = std::fs::metadata(&program).map_err(unavailable)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err("vault.cli_unavailable");
    }
    let stamp = (
        program.clone(),
        metadata.len(),
        metadata.modified().map_err(unavailable)?,
    );
    if CHECKED
        .lock()
        .is_ok_and(|checked| checked.as_ref() == Some(&stamp))
    {
        return Ok(program);
    }
    let home = tempfile::tempdir().map_err(unavailable)?;
    let version = Command::new(&program)
        .arg("--version")
        .kill_on_drop(true)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", home.path())
        .env("BITWARDENCLI_APPDATA_DIR", home.path())
        .env("BW_NOINTERACTION", "true")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = tokio::time::timeout(Duration::from_secs(15), version)
        .await
        .map_err(unavailable)?
        .map_err(unavailable)?;
    if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != CLI_VERSION {
        return Err("vault.cli_unavailable");
    }
    if let Ok(mut checked) = CHECKED.lock() {
        *checked = Some(stamp);
    }
    Ok(program)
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
        let program = cli().await?;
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
        seed_device(folder.path(), configuration)?;
        let mut client = Self {
            program,
            folder,
            origin: url.origin().ascii_serialization(),
            session: String::new(),
        };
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

    fn fake_cli(directory: &Path, name: &str, version: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join(name);
        std::fs::write(&path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[tokio::test]
    async fn only_the_pinned_executable_cli_is_available() {
        let directory = tempfile::tempdir().unwrap();
        let pinned = fake_cli(directory.path(), "bw", CLI_VERSION, 0o755);
        let other = fake_cli(directory.path(), "bw-old", "2025.1.0", 0o755);
        let plain = fake_cli(directory.path(), "bw-plain", CLI_VERSION, 0o644);
        for configured in [
            None,
            Some(std::ffi::OsString::new()),
            Some("bw".into()),
            Some(directory.path().join("missing").into_os_string()),
            Some(directory.path().as_os_str().to_owned()),
            Some(other.clone().into_os_string()),
            Some(plain.into_os_string()),
        ] {
            assert_eq!(cli_at(configured).await, Err("vault.cli_unavailable"));
        }
        assert_eq!(
            cli_at(Some(pinned.clone().into_os_string())).await,
            Ok(pinned.clone())
        );
        // The cache is per binary: a replaced CLI is checked again.
        std::fs::write(&pinned, "#!/bin/sh\necho 2025.1.0 version\n").unwrap();
        assert_eq!(
            cli_at(Some(pinned.into_os_string())).await,
            Err("vault.cli_unavailable")
        );
    }

    #[test]
    fn every_run_logs_in_as_the_stored_device() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let device = "0F1E2D3C-4B5A-4978-8695-A4B3C2D1E0F9";
        seed_device(
            home.path(),
            &serde_json::json!({"device_identifier": device}),
        )
        .unwrap();
        let path = home.path().join("data.json");
        let data: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            data,
            serde_json::json!({"global_applicationId_appId": device.to_lowercase()})
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let other = tempfile::tempdir().unwrap();
        for configuration in [
            serde_json::json!({}),
            serde_json::json!({"device_identifier": ""}),
        ] {
            assert_eq!(
                seed_device(other.path(), &configuration),
                Err("vault.intent_missing")
            );
        }
        assert_eq!(
            seed_device(
                other.path(),
                &serde_json::json!({"device_identifier": "not-a-uuid"})
            ),
            Err("vault.intent_changed")
        );
        assert!(!other.path().join("data.json").exists());
    }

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
