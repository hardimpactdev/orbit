use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    time::Duration,
};

use orbit_host::{FileMode, NodeSystem, file_publish, lock_exclusive};
use orbit_proto::pki::sha256_hex;
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};

use super::{Files, Host, RequireSuccess, SetupError, run};

const DIRECTORY: &str = "/usr/local/share/ca-certificates";
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
const LOCK: &str = "/run/orbit-fleet-root-ca.lock";
const REFRESH_TIMEOUT_SECS: u64 = 120;
const MODE: u32 = 0o644;
const MAX_PEM_BYTES: usize = 16 * 1024;
const STAGE: &str = "fleet-root-ca";

/// The public Fleet Root CA PEM and its parsed certificate.
#[derive(Debug, Clone)]
pub(crate) struct FleetRootCa {
    pem: String,
    der: CertificateDer<'static>,
}

impl FleetRootCa {
    pub(crate) fn parse(pem: &str) -> Result<Self, SetupError> {
        let invalid = || {
            SetupError::Invalid(
                "params.fleet_root_ca must be one PEM certificate of at most 16384 bytes".into(),
            )
        };
        if pem.len() > MAX_PEM_BYTES || pem.as_bytes().contains(&0) {
            return Err(invalid());
        }
        let trimmed = pem.trim_ascii();
        let body = trimmed
            .strip_prefix("-----BEGIN CERTIFICATE-----")
            .and_then(|s| s.strip_suffix("-----END CERTIFICATE-----"));
        if body.is_none_or(|s| s.contains('-')) {
            return Err(invalid());
        }
        let der = CertificateDer::from_pem_slice(trimmed.as_bytes()).map_err(|_| invalid())?;
        RootCertStore::empty()
            .add(der.clone())
            .map_err(|_| invalid())?;
        Ok(Self {
            pem: pem.to_owned(),
            der,
        })
    }

    /// Checks the certificate path before setup starts installing packages.
    pub(super) fn preflight(&self, files: &Files, prefix: &str) -> Result<(), SetupError> {
        checked_path(files, prefix).map(|_| ())
    }

    /// Publishes the certificate and loads it into the system trust store under the role lock.
    pub(crate) fn install(
        &self,
        files: &Files,
        host: &mut impl Host,
        prefix: &str,
    ) -> Result<(), SetupError> {
        // Different Orbit prefixes share the same trust bundle.
        let lock_path = files.path(LOCK);
        let _lock = lock_exclusive(
            &NodeSystem::new(),
            &lock_path.to_string_lossy(),
            Duration::from_secs(REFRESH_TIMEOUT_SECS),
        )
        .map_err(|error| SetupError::failed(STAGE, format!("{}: {}", error.code, error.detail)))?;
        let (path, metadata) = checked_path(files, prefix)?;
        let prior = metadata
            .as_ref()
            .map(|_| fs::read(&path))
            .transpose()
            .map_err(|e| SetupError::failed(STAGE, format!("read {}: {e}", path.display())))?;
        let bytes = self.pem.as_bytes();
        let same_bytes = prior.as_deref() == Some(bytes);
        let same_metadata = metadata.as_ref().is_some_and(|meta| {
            meta.uid() == files.uid && meta.gid() == files.gid && meta.mode() & 0o7777 == MODE
        });

        if !same_bytes || !same_metadata {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(files.path(DIRECTORY))
                .and_then(|()| {
                    file_publish(
                        &path,
                        bytes,
                        FileMode {
                            owner: Some((files.uid, files.gid)),
                            mode: MODE,
                        },
                    )
                })
                .map_err(|e| {
                    SetupError::failed(STAGE, format!("publish {}: {e}", path.display()))
                })?;
        }

        if same_bytes && self.in_bundle(files) {
            return Ok(());
        }
        // Rehash the trust directory when replacing a certificate whose symlink name stays the same.
        let mut args = vec!["/usr/sbin/update-ca-certificates"];
        if prior.is_some() && !same_bytes {
            args.push("--fresh");
        }
        let refresh = run(
            host,
            &args,
            REFRESH_TIMEOUT_SECS,
            STAGE,
            RequireSuccess::Yes,
        )
        .and_then(|_| {
            if self.in_bundle(files) {
                Ok(())
            } else {
                Err(SetupError::failed(
                    STAGE,
                    "certificate missing from the system trust bundle",
                ))
            }
        });
        if let Err(error) = refresh {
            // Keep a failed publication visible as file drift so the next converge can retry.
            if !same_bytes {
                let restored = match (prior, metadata) {
                    (Some(prior), Some(meta)) => file_publish(
                        &path,
                        &prior,
                        FileMode {
                            owner: Some((meta.uid(), meta.gid())),
                            mode: meta.mode() & 0o7777,
                        },
                    ),
                    _ => fs::remove_file(&path),
                };
                restored.map_err(|e| {
                    SetupError::failed(
                        STAGE,
                        format!("{error}. Could not restore {} ({e})", path.display()),
                    )
                })?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn in_bundle(&self, files: &Files) -> bool {
        CertificateDer::pem_file_iter(files.path(BUNDLE))
            .is_ok_and(|mut certs| certs.any(|cert| cert.is_ok_and(|cert| cert == self.der)))
    }
}

/// Observes the same PEM bytes the Gateway hashes, without following a symlink.
pub(crate) fn observed_sha256(files: &Files, prefix: &str) -> String {
    checked_path(files, prefix)
        .ok()
        .and_then(|(path, meta)| meta.and_then(|_| fs::read(path).ok()))
        .map_or_else(|| "missing".into(), |bytes| sha256_hex(&bytes))
}

fn checked_path(
    files: &Files,
    prefix: &str,
) -> Result<(PathBuf, Option<fs::Metadata>), SetupError> {
    if !orbit_proto::is_name_prefix(prefix) {
        return Err(SetupError::Invalid("invalid name prefix".into()));
    }
    // A real directory owned by root with no group or world write access keeps the
    // path stable between pre-flight, reading the target and publishing its replacement.
    for dir in ["/usr", "/usr/local", "/usr/local/share", DIRECTORY] {
        let path = files.path(dir);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && meta.uid() == files.uid && meta.mode() & 0o022 == 0 => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            _ => return Err(SetupError::unsafe_path(&path)),
        }
    }
    let path = files.path(&format!("{DIRECTORY}/{prefix}-fleet-root.crt"));
    let metadata = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        _ => return Err(SetupError::unsafe_path(&path)),
    };
    Ok((path, metadata))
}
