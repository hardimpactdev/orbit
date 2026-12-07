//! Signed apt repositories of Tools: publish one (`tool.apt_repository_add`, and each one a `tool.converge` names) and
//! remove one (`tool.apt_repository_remove`).
//!
//! Ported from Orbit's `swamp/ansible/tasks/node-converge-tool-repository.yml` and the removal in
//! `node-converge-tools.yml` (hardimpactdev/orbit `main`). The publication reads and verifies the signing key before it
//! writes anything, so a key that fails to fetch or verify leaves the preference, keyring and source as they were. It
//! then holds the repository's preference to the packages Orbit owns, writes the keyring and the `.sources` file, and
//! reads the repository's package index. Changes from the Ansible task: the key URL and any repository login reach
//! `curl` and apt only through standard input and a root-only `auth.conf.d` file, never an argument; a downloaded keyring
//! may hold more primary keys than the recorded one (a vendor publishes the next key next to the current one), and only
//! the recorded key is exported into the keyring apt trusts; and `Architectures` is written only when the Gateway names
//! them, so apt uses the node's own architecture otherwise.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use orbit_host::{System, apt_file_present, strings};
use orbit_proto::apt_repository::{self, DefinitionFields};
use serde::Deserialize;
use serde_json::{Value, json};

use super::apt::{Apt, first_line};
use super::{ToolError, write_file};

/// The most bytes a signing key download may have.
const MAX_KEY_BYTES: u64 = 1024 * 1024;

/// One signed apt repository, as the Gateway records it.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub name: String,
    pub uris: Vec<String>,
    pub suites: Vec<String>,
    pub components: Vec<String>,
    #[serde(default)]
    pub architectures: Option<Vec<String>>,
    pub signing_key: SigningKey,
    /// A login for a private repository. Written to a root-only `auth.conf.d` file; never logged or echoed.
    #[serde(default)]
    pub auth: Option<Auth>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningKey {
    pub url: String,
    /// The primary key's fingerprint: 40 or 64 upper-case hex characters.
    pub fingerprint: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub login: String,
    pub password: String,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository")
            .field("name", &self.name)
            .field("uris", &self.uris)
            .field("suites", &self.suites)
            .field("components", &self.components)
            .field("architectures", &self.architectures)
            .field("signing_key", &self.signing_key)
            .field("auth", &self.auth.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Repository {
    /// Checks every field with the shared [`orbit_proto::apt_repository`] rules before any file or
    /// command sees it. Errors name the field, never a value that may be secret.
    pub fn validate(&self) -> Result<(), ToolError> {
        let fields = DefinitionFields {
            uris: &self.uris,
            suites: &self.suites,
            components: &self.components,
            architectures: self.architectures.as_deref(),
            signing_key_url: &self.signing_key.url,
            signing_key_fingerprint: &self.signing_key.fingerprint,
            auth: self
                .auth
                .as_ref()
                .map(|a| (a.login.as_str(), a.password.as_str())),
        };
        apt_repository::validate_repository(&self.name, fields)
            .map_err(|field| ToolError::new("tool.repository_invalid", field.to_owned()))
    }

    /// The `.sources` file (deb822).
    pub fn sources(&self, keyring: &Path) -> String {
        let mut text = format!(
            "Types: deb\nURIs: {}\nSuites: {}\nComponents: {}\n",
            self.uris.join(" "),
            self.suites.join(" "),
            self.components.join(" ")
        );
        if let Some(architectures) = &self.architectures
            && !architectures.is_empty()
        {
            text.push_str(&format!("Architectures: {}\n", architectures.join(" ")));
        }
        text.push_str(&format!("Signed-By: {}\n", keyring.display()));
        text
    }

    /// The `auth.conf.d` lines: one `machine` entry per URI, without its scheme.
    fn auth_conf(&self, auth: &Auth) -> String {
        self.uris
            .iter()
            .map(|uri| {
                let machine = uri.split_once("://").map_or(uri.as_str(), |(_, rest)| rest);
                format!(
                    "machine {machine} login {} password {}\n",
                    auth.login, auth.password
                )
            })
            .collect()
    }
}

/// The primary key fingerprints of `gpg --show-keys --with-colons` output: each `fpr` record right after a `pub` record.
pub fn primary_fingerprints(colons: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut after_pub = false;
    for line in colons.lines() {
        if line.starts_with("pub:") {
            after_pub = true;
            continue;
        }
        if after_pub
            && line.starts_with("fpr:")
            && let Some(fp) = line.split(':').nth(9).filter(|f| !f.is_empty())
        {
            found.push(fp.to_owned());
        }
        after_pub = false;
    }
    found
}

/// A private folder for the key candidate and gpg's home, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, ToolError> {
        let path = std::env::temp_dir().join(format!("orbit-apt-key-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| {
                ToolError::new("tool.repository_failed", format!("scratch folder: {e}"))
            })?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path.join("gnupg"))
            .map_err(|e| {
                ToolError::new("tool.repository_failed", format!("scratch folder: {e}"))
            })?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl<S: System> Apt<'_, S> {
    /// The primary fingerprints gpg reads from `keyring`; `None` when gpg runs and cannot read it.
    fn primaries(
        &self,
        scratch: &Scratch,
        keyring: &Path,
    ) -> Result<Option<Vec<String>>, ToolError> {
        let argv = vec![
            "/usr/bin/gpg".into(),
            "--batch".into(),
            "--homedir".into(),
            scratch.0.join("gnupg").display().to_string(),
            "--show-keys".into(),
            "--with-colons".into(),
            keyring.display().to_string(),
        ];
        let exit = self
            .system
            .exec(30, &argv, None)
            .map_err(|e| ToolError::new("tool.repository_failed", format!("gpg: {e}")))?;
        // `timeout` exits 127 when the program is missing.
        if exit.code == Some(127) {
            return Err(ToolError::new(
                "tool.repository_failed",
                "gpg is not installed; the node needs the gnupg package",
            ));
        }
        Ok(exit.success().then(|| primary_fingerprints(&exit.stdout())))
    }

    /// Exports the key with primary fingerprint `fingerprint` from `candidate` as a binary keyring that holds that key
    /// alone, so a key Orbit did not verify never signs packages. An armored candidate comes out binary too.
    fn export_only(
        &self,
        scratch: &Scratch,
        candidate: &Path,
        fingerprint: &str,
    ) -> Result<PathBuf, ToolError> {
        let home = scratch.0.join("gnupg").display().to_string();
        let out = scratch.0.join("verified.gpg");
        for argv in [
            vec![
                "/usr/bin/gpg".into(),
                "--batch".into(),
                "--homedir".into(),
                home.clone(),
                "--import".into(),
                candidate.display().to_string(),
            ],
            vec![
                "/usr/bin/gpg".into(),
                "--batch".into(),
                "--homedir".into(),
                home.clone(),
                "--yes".into(),
                "--output".into(),
                out.display().to_string(),
                "--export".into(),
                // A full fingerprint, without `!`, which would drop the subkeys that may sign the repository.
                fingerprint.to_owned(),
            ],
        ] {
            let exit = self
                .system
                .exec(30, &argv, None)
                .map_err(|e| ToolError::new("tool.repository_failed", format!("gpg: {e}")))?;
            if !exit.success() {
                return Err(ToolError::new(
                    "tool.repository_failed",
                    first_line(&exit.stderr()),
                ));
            }
        }
        let exported = self.primaries(scratch, &out)?.unwrap_or_default();
        if exported != [fingerprint] {
            return Err(ToolError::new(
                "tool.repository_key_mismatch",
                format!("the exported keyring holds {exported:?}, not only the recorded key"),
            ));
        }
        Ok(out)
    }

    /// Downloads the signing key into the scratch folder. The URL goes to `curl` on standard input.
    fn fetch_key(&self, scratch: &Scratch, url: &str) -> Result<PathBuf, ToolError> {
        let candidate = scratch.0.join("candidate");
        let config = format!(
            "url = \"{url}\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nmax-time = 30\nmax-filesize = {MAX_KEY_BYTES}\nproto = \"=https,http\"\n",
            candidate.display()
        );
        let exit = self
            .system
            .exec(
                60,
                &strings(&["/usr/bin/curl", "--config", "-"]),
                Some(config.as_bytes()),
            )
            .map_err(|e| ToolError::new("tool.repository_unavailable", format!("curl: {e}")))?;
        if !exit.success() {
            // Only the exit code: curl's message and the config can name a URL that holds a token.
            return Err(ToolError::new(
                "tool.repository_unavailable",
                format!(
                    "the signing key download failed (curl exit {:?})",
                    exit.code
                ),
            ));
        }
        Ok(candidate)
    }

    /// `tool.apt_repository_add`: publishes `repository` with a preference that prefers `packages`.
    pub fn publish(
        &self,
        repository: &Repository,
        packages: &[String],
    ) -> Result<Value, ToolError> {
        repository.validate()?;
        let name = &repository.name;
        let keyring = self.keyring(name);
        let wanted = vec![repository.signing_key.fingerprint.clone()];
        let scratch = Scratch::new()?;

        // Verify the existing keyring and source paths via openat2(NO_SYMLINKS) before reading or writing.
        let keyring_present =
            apt_file_present(self.system, &self.keyring_abs(name)).map_err(|f| {
                ToolError::new("tool.repository_failed", format!("keyring: {}", f.detail))
            })?;
        apt_file_present(self.system, &self.sources_abs(name)).map_err(|f| {
            ToolError::new("tool.repository_failed", format!("sources: {}", f.detail))
        })?;
        let current = if keyring_present {
            self.primaries(&scratch, &keyring)?.unwrap_or_default()
        } else {
            Vec::new()
        };
        let verified = if current == wanted {
            None
        } else {
            let candidate = self.fetch_key(&scratch, &repository.signing_key.url)?;
            let found = self.primaries(&scratch, &candidate)?.ok_or_else(|| {
                ToolError::new(
                    "tool.repository_key_mismatch",
                    "gpg cannot read the downloaded key",
                )
            })?;
            if !found.contains(&repository.signing_key.fingerprint) {
                return Err(ToolError::new(
                    "tool.repository_key_mismatch",
                    format!(
                        "the key's primary fingerprints are {found:?}, without the recorded one"
                    ),
                ));
            }
            let only =
                self.export_only(&scratch, &candidate, &repository.signing_key.fingerprint)?;
            Some(only)
        };

        // Hold the repository to the packages Orbit owns before its key and source are published.
        self.pin(repository, packages)?;
        let failed = |what: &str, e: std::io::Error| {
            ToolError::new("tool.repository_failed", format!("{what}: {e}"))
        };
        if let Some(candidate) = &verified {
            let folder = keyring.parent().unwrap_or(Path::new("/"));
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(folder)
                .map_err(|e| failed("keyrings folder", e))?;
            let binary = fs::read(candidate).map_err(|e| failed("verified key", e))?;
            write_file(&keyring, &binary, 0o644).map_err(|e| failed("keyring", e))?;
        }
        fs::set_permissions(&keyring, fs::Permissions::from_mode(0o644))
            .map_err(|e| failed("keyring mode", e))?;
        let sources_path = self.sources(name);
        let real_keyring =
            Path::new("/").join(keyring.strip_prefix(&self.root).unwrap_or(&keyring));
        write_file(
            &sources_path,
            repository.sources(&real_keyring).as_bytes(),
            0o644,
        )
        .map_err(|e| failed("sources", e))?;
        let auth_path = self.auth(name);
        match &repository.auth {
            Some(auth) => {
                if let Some(folder) = auth_path.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(folder)
                        .map_err(|e| failed("auth folder", e))?;
                }
                write_file(&auth_path, repository.auth_conf(auth).as_bytes(), 0o600)
                    .map_err(|e| failed("auth", e))?;
            }
            None => remove_if_present(&auth_path).map_err(|e| failed("auth", e))?,
        }
        self.refresh(Some(repository)).map_err(|e| {
            ToolError::new(
                "tool.repository_unavailable",
                format!("the package index does not read: {}", e.detail),
            )
        })?;
        Ok(json!({
            "name": name,
            "status": "ready",
            "key_changed": verified.is_some(),
            "sources": format!("/etc/apt/sources.list.d/{}-{name}.sources", self.prefix),
            "packages": packages,
        }))
    }

    /// `tool.apt_repository_remove`: removes the source, keyring, preference and login of `name`.
    pub fn unpublish(&self, name: &str) -> Result<Value, ToolError> {
        if !apt_repository::valid_name(name) {
            return Err(ToolError::new("tool.repository_invalid", "name"));
        }
        let mut removed = Vec::new();
        for path in [
            self.sources(name),
            self.keyring(name),
            self.preferences_file(name),
            self.auth(name),
        ] {
            let existed = path.exists();
            remove_if_present(&path).map_err(|e| {
                ToolError::new(
                    "tool.repository_remove_failed",
                    format!("{}: {e}", path.display()),
                )
            })?;
            if existed {
                removed.push(json!(
                    path.file_name().map(|n| n.to_string_lossy().into_owned())
                ));
            }
        }
        Ok(json!({"name": name, "status": "removed", "removed": removed}))
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn definition() -> Value {
        json!({
            "name": "rex",
            "uris": ["https://apt.example.com/rex"],
            "suites": ["stable"],
            "components": ["main"],
            "signing_key": {"url": "https://apt.example.com/rex.asc", "fingerprint": "AB".repeat(20)},
        })
    }

    fn with(field: &str, value: Value) -> Repository {
        let mut def = definition();
        def[field] = value;
        serde_json::from_value(def).unwrap()
    }

    #[test]
    fn primary_fingerprints_skip_subkeys() {
        let colons = "pub:-:4096:1:AAAA:1:::-:::scESC::::::23::0:\nfpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:\nuid:-::::1::X::Rex <rex@example.com>::::::::::0:\nsub:-:4096:1:BBBB:1::::::e::::::23:\nfpr:::::::::FEDCBA9876543210FEDCBA9876543210FEDCBA98:\n";
        assert_eq!(
            primary_fingerprints(colons),
            vec!["0123456789ABCDEF0123456789ABCDEF01234567".to_string()]
        );
        assert!(primary_fingerprints("").is_empty());
    }

    #[test]
    fn a_definition_outside_its_shape_refuses() {
        let ok: Repository = serde_json::from_value(definition()).unwrap();
        assert!(ok.validate().is_ok());
        for (field, value) in [
            ("name", json!("Rex")),
            ("name", json!("../x")),
            ("uris", json!([])),
            ("uris", json!(["ftp://x"])),
            ("uris", json!(["https://x y"])),
            ("suites", json!(["a b"])),
            ("components", json!([])),
            ("architectures", json!(["amd64;"])),
            (
                "signing_key",
                json!({"url": "https://x/k", "fingerprint": "abc"}),
            ),
            ("name", json!("caddy")),
            ("name", json!("php")),
            ("uris", json!(["http://apt.example.com/rex"])),
            ("uris", json!(["https://user:pass@apt.example.com/rex"])),
            ("uris", json!(["https://apt.example.com/a\"b"])),
            ("uris", json!(["https://apt.example.com/a\\b"])),
            ("architectures", json!([])),
            ("auth", json!({"login": "u", "password": "has space"})),
            ("auth", json!({"login": "u", "password": "p".repeat(1025)})),
            ("auth", json!({"login": "u".repeat(256), "password": "ok"})),
        ] {
            let error = with(field, value).validate().unwrap_err();
            assert_eq!(error.code, "tool.repository_invalid");
            assert!(
                !error.detail.contains("has space"),
                "errors never echo a password"
            );
        }
        // Matches Orbit's AptRepositoryRules: up to 16 URIs, 2048-byte URLs, 1024-byte passwords.
        let uris_16: Vec<String> = (0..16)
            .map(|i| format!("https://apt-{i}.example.com/rex"))
            .collect();
        let mut def = definition();
        def["uris"] = json!(uris_16);
        def["auth"] = json!({"login": "deploy", "password": "t".repeat(1024)});
        let ok: Repository = serde_json::from_value(def).unwrap();
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn sources_name_the_keyring_and_architectures_only_when_given() {
        let repo: Repository = serde_json::from_value(definition()).unwrap();
        assert_eq!(
            repo.sources(Path::new("/etc/apt/keyrings/orbit-rex.gpg")),
            "Types: deb\nURIs: https://apt.example.com/rex\nSuites: stable\nComponents: main\nSigned-By: /etc/apt/keyrings/orbit-rex.gpg\n"
        );
        let repo = with("architectures", json!(["amd64", "arm64"]));
        assert!(
            repo.sources(Path::new("/k"))
                .contains("Architectures: amd64 arm64\n")
        );
    }

    #[test]
    fn debug_output_never_shows_the_login() {
        let repo = with(
            "auth",
            json!({"login": "robot", "password": "s3cret-token"}),
        );
        let shown = format!("{repo:?}");
        assert!(
            !shown.contains("s3cret-token") && !shown.contains("robot"),
            "{shown}"
        );
        assert_eq!(
            repo.auth_conf(repo.auth.as_ref().unwrap()),
            "machine apt.example.com/rex login robot password s3cret-token\n"
        );
    }
}
