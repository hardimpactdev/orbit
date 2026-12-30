//! `orbit-hub hub-restore`: recreates the Hub's SQLite database on a new host from one encrypted
//! Hub backup in private S3.
//!
//! It runs before `Config::from_env`, so it needs no database, no running Hub and no NATS, and
//! never reaches Operation recovery. Every secret comes from the environment: the backup key
//! ([`hub_backup::KEY_ENV`]) and the read-only recovery credentials ([`ENDPOINT_ENV`] and the
//! variables beside it). None is accepted as an argument and none is printed.
//!
//! The command reads only the generation the operator selected (never falling back from `latest`
//! to `previous`), verifies it with [`hub_backup::restore::fetch`], writes it into a private
//! directory beside the target, requires `PRAGMA integrity_check` to answer `ok`, reconciles the
//! serving identity only as the operator names it, starts another epoch of the event counters, then flushes the file, renames it into place
//! and flushes the directory. It refuses to start when the database or its `-wal` or `-shm` file
//! exists, and leaves nothing behind when it fails.

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, bail, ensure};
use orbit_hub_core::access::WireGuardNetwork;
use orbit_hub_core::hub_backup::restore::{self, Selection};
use orbit_hub_core::hub_backup::{BackupKey, ObjectStore, ServingIdentity};
use orbit_hub_core::release_storage::config::{
    is_valid_bucket, is_valid_credential, is_valid_region, validate_https_origin,
};
use orbit_hub_core::release_storage::{S3Client, S3Credentials, S3Destination};
use orbit_hub_core::state::refuse_competing_database;
use rusqlite::Connection;
use zeroize::Zeroizing;

use crate::{app, db};

/// The subcommand name.
pub(crate) const COMMAND: &str = "hub-restore";
/// The S3 endpoint, a public HTTPS origin.
pub(crate) const ENDPOINT_ENV: &str = "ORBIT_HUB_BACKUP_S3_ENDPOINT";
/// The bucket that holds `hub-backups/`.
pub(crate) const BUCKET_ENV: &str = "ORBIT_HUB_BACKUP_S3_BUCKET";
/// The bucket's region.
pub(crate) const REGION_ENV: &str = "ORBIT_HUB_BACKUP_S3_REGION";
/// The read-only recovery access key ID.
pub(crate) const ACCESS_KEY_ID_ENV: &str = "ORBIT_HUB_BACKUP_S3_ACCESS_KEY_ID";
/// The read-only recovery secret access key.
pub(crate) const SECRET_ACCESS_KEY_ENV: &str = "ORBIT_HUB_BACKUP_S3_SECRET_ACCESS_KEY";

const USAGE: &str = "usage: orbit-hub hub-restore --generation <latest|previous|<id>> --database <path> [--serving-node <id> --serving-address <ip>]

Restores the Hub database from one encrypted Hub backup onto this host. It reads
ORBIT_HUB_BACKUP_KEY and the read-only recovery credentials ORBIT_HUB_BACKUP_S3_ENDPOINT,
ORBIT_HUB_BACKUP_S3_BUCKET, ORBIT_HUB_BACKUP_S3_REGION, ORBIT_HUB_BACKUP_S3_ACCESS_KEY_ID and
ORBIT_HUB_BACKUP_S3_SECRET_ACCESS_KEY from the environment, never from arguments.

  --generation       latest, previous or a backup ID; there is no fallback between them
  --database         the new Hub's ORBIT_DB; it, its -wal and its -shm must not exist,
                     nor gateway.db beside hub.db (or the reverse)
  --serving-node     the new serving host's node name (with --serving-address)
  --serving-address  the new serving host's WireGuard address (with --serving-node)
";

/// Runs the command and maps the result to an exit code.
pub(crate) fn main(args: Vec<OsString>) -> ExitCode {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(args) {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let message = hub_backup_sanitize(&format!("{err:#}"));
            eprintln!("orbit-hub hub-restore: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Strips any secret value from the environment, URLs and presigned queries from a message.
fn hub_backup_sanitize(message: &str) -> String {
    let secrets: Vec<String> = [ACCESS_KEY_ID_ENV, SECRET_ACCESS_KEY_ENV]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .collect();
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    crate::hub_backup::sanitize(message, &secrets)
}

fn run(args: Vec<OsString>) -> anyhow::Result<String> {
    let mut args = Args::parse(args)?;
    args.network = wireguard_network()?;
    // Refuse before reading any secret or object.
    let target = Target::new(&args.database)?;
    if let Some(serving) = &mut args.serving
        && args.network.is_some()
    {
        serving.address = valid_address(&serving.address, args.network)
            .context("--serving-address must lie inside ORBIT_WIREGUARD_CIDR")?;
    }
    let key = BackupKey::from_env()?;
    let storage = RecoveryStorage::from_env()?;
    let host = HostIdentity::from_env()?;
    let http = orbit_hub_core::release_storage::http_client()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let store = storage.client(&http);
            restore_with(&store, &key, &args, &target, &host).await
        })
}

/// Parsed command-line arguments. They hold no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Args {
    pub(crate) generation: Selection,
    pub(crate) database: PathBuf,
    pub(crate) serving: Option<ServingIdentity>,
    /// The fleet's subnet, which only the environment names.
    pub(crate) network: Option<WireGuardNetwork>,
}

impl Args {
    pub(crate) fn parse(args: Vec<OsString>) -> anyhow::Result<Self> {
        let mut generation = None;
        let mut database = None;
        let mut node = None;
        let mut address = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let arg = arg
                .into_string()
                .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))?;
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => {
                    (name.to_owned(), Some(value.to_owned()))
                }
                _ => (arg, None),
            };
            let slot = match name.as_str() {
                "--generation" => &mut generation,
                "--database" => &mut database,
                "--serving-node" => &mut node,
                "--serving-address" => &mut address,
                other => bail!("unknown argument {other}\n\n{USAGE}"),
            };
            let value = match inline {
                Some(value) => value,
                None => args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .with_context(|| format!("{name} needs a value"))?,
            };
            ensure!(slot.is_none(), "{name} was given twice");
            *slot = Some(value);
        }
        let generation = Selection::parse(&generation.context("--generation is required")?)?;
        let database = PathBuf::from(database.context("--database is required")?);
        ensure!(
            !database.as_os_str().is_empty() && database.file_name().is_some(),
            "--database must name a file"
        );
        let serving = match (node, address) {
            (None, None) => None,
            (Some(node), Some(address)) => Some(ServingIdentity {
                node: valid_node(&node)?,
                address: valid_address(&address, None)?,
            }),
            _ => bail!("pass --serving-node and --serving-address together"),
        };
        Ok(Self {
            generation,
            database,
            serving,
            network: None,
        })
    }
}

fn valid_node(node: &str) -> anyhow::Result<String> {
    ensure!(
        orbit_hub_core::api::valid_node_name(node),
        "--serving-node must be 1 to 63 letters, digits, - or _"
    );
    Ok(node.to_owned())
}

/// Canonicalizes an address as the Hub stores `nodes.wireguard_ip`: a unicast host address,
/// inside `network` when one is configured.
fn valid_address(raw: &str, network: Option<WireGuardNetwork>) -> anyhow::Result<String> {
    let address = if let Some(network) = network {
        network.address(raw)
    } else {
        raw.trim()
            .parse::<IpAddr>()
            .ok()
            .map(|ip| ip.to_canonical())
            .filter(|ip| {
                !ip.is_unspecified()
                    && !ip.is_multicast()
                    && !ip.is_loopback()
                    && match ip {
                        IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_broadcast(),
                        IpAddr::V6(v6) => !v6.is_unicast_link_local(),
                    }
            })
    };
    address
        .map(|ip| ip.to_string())
        .with_context(|| format!("{raw} is not a unicast WireGuard host address"))
}

/// `ORBIT_WIREGUARD_CIDR`, when this host's environment sets it.
fn wireguard_network() -> anyhow::Result<Option<WireGuardNetwork>> {
    match std::env::var_os("ORBIT_WIREGUARD_CIDR") {
        Some(value) if !value.is_empty() => WireGuardNetwork::from_env().map(Some),
        _ => Ok(None),
    }
}

/// The serving identity this host's Hub environment already names, when it names one. Used
/// only to refuse a restore that would not match it, never to pick an identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HostIdentity(pub(crate) Option<ServingIdentity>);

impl HostIdentity {
    fn from_env() -> anyhow::Result<Self> {
        let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
        let network = wireguard_network()?;
        Ok(Self(
            match (var("ORBIT_SERVING_NODE"), var("ORBIT_SERVING_ADDRESS")) {
                (Some(node), Some(address)) => Some(ServingIdentity {
                    node: valid_node(&node).context("ORBIT_SERVING_NODE")?,
                    address: valid_address(&address, network).context("ORBIT_SERVING_ADDRESS")?,
                }),
                _ => None,
            },
        ))
    }
}

/// The read-only recovery storage from the environment. Its `Debug` never shows a credential.
pub(crate) struct RecoveryStorage {
    pub(crate) destination: S3Destination,
    access_key_id: Zeroizing<String>,
    secret_access_key: Zeroizing<String>,
}

impl std::fmt::Debug for RecoveryStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoveryStorage")
            .field("destination", &self.destination)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

impl RecoveryStorage {
    fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// Validates with the same rules as release artifact storage. Errors name the variable,
    /// never its value.
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let required = |name: &str| {
            var(name)
                .filter(|value| !value.trim().is_empty())
                .with_context(|| format!("{name} is not set"))
        };
        let endpoint = validate_https_origin(&required(ENDPOINT_ENV)?)
            .map_err(|err| anyhow::anyhow!("{ENDPOINT_ENV}: {err}"))?;
        let bucket = required(BUCKET_ENV)?;
        ensure!(
            is_valid_bucket(&bucket),
            "{BUCKET_ENV} is not a valid S3 bucket name"
        );
        let region = required(REGION_ENV)?;
        ensure!(
            is_valid_region(&region),
            "{REGION_ENV} must be 1 to 63 visible ASCII characters"
        );
        let access_key_id = Zeroizing::new(required(ACCESS_KEY_ID_ENV)?);
        ensure!(
            is_valid_credential(&access_key_id),
            "{ACCESS_KEY_ID_ENV} must be 1 to 1024 bytes"
        );
        let secret_access_key = Zeroizing::new(required(SECRET_ACCESS_KEY_ENV)?);
        ensure!(
            is_valid_credential(&secret_access_key),
            "{SECRET_ACCESS_KEY_ENV} must be 1 to 1024 bytes"
        );
        Ok(Self {
            destination: S3Destination {
                endpoint,
                region,
                bucket,
            },
            access_key_id,
            secret_access_key,
        })
    }

    fn client<'a>(&'a self, http: &'a reqwest::Client) -> S3Client<'a> {
        S3Client::new(
            http,
            &self.destination,
            S3Credentials {
                access_key_id: &self.access_key_id,
                secret_access_key: &self.secret_access_key,
            },
        )
    }
}

/// The database path and its directory, checked to hold no database yet.
#[derive(Debug)]
pub(crate) struct Target {
    database: PathBuf,
    parent: PathBuf,
}

impl Target {
    pub(crate) fn new(database: &Path) -> anyhow::Result<Self> {
        let parent = database
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_owned);
        ensure!(
            parent.is_dir(),
            "the directory {} does not exist",
            parent.display()
        );
        let target = Self {
            database: database.to_owned(),
            parent,
        };
        target.refuse_existing()?;
        Ok(target)
    }

    fn sidecars(&self) -> [PathBuf; 3] {
        let with = |suffix: &str| {
            let mut name = self.database.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        [self.database.clone(), with("-wal"), with("-shm")]
    }

    /// Refuses when the database, its `-wal` or its `-shm` exists, even as a dangling link, or when
    /// the directory holds the Hub's database under its other name: the Hub would refuse to start.
    fn refuse_existing(&self) -> anyhow::Result<()> {
        for path in self.sidecars() {
            match fs::symlink_metadata(&path) {
                Ok(_) => bail!(
                    "{} already exists; hub-restore never overwrites a database. Move it away first",
                    path.display()
                ),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).context(format!("check {}", path.display())),
            }
        }
        refuse_competing_database(&self.database)
    }
}

/// Downloads, verifies, reconciles and installs the selected generation; returns the report.
pub(crate) async fn restore_with(
    store: &impl ObjectStore,
    key: &BackupKey,
    args: &Args,
    target: &Target,
    host: &HostIdentity,
) -> anyhow::Result<String> {
    target.refuse_existing()?;
    let fetched = restore::fetch(store, key, &args.generation).await?;
    let manifest = &fetched.manifest;
    let change = plan_serving(manifest.serving.as_ref(), args.serving.as_ref(), host)?;

    // A private directory beside the database: the same filesystem, so the rename is atomic, and
    // every staged file, including SQLite's own, goes with it on failure.
    let stage = tempfile::Builder::new()
        .prefix(".orbit-hub-restore-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&target.parent)
        .with_context(|| format!("create a private directory in {}", target.parent.display()))?;
    let staged = stage.path().join("hub.db");
    {
        use std::io::Write as _;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)
            .context("create the staged database")?;
        file.write_all(&fetched.database)
            .context("write the staged database")?;
        file.sync_all().context("flush the staged database")?;
    }
    drop(fetched.database);
    integrity_check(&staged).await?;

    if let Serving::Rewrite { from, to } = &change {
        rewrite_serving(&staged, from, to, args.network).await?;
    }
    start_counter_epoch(&staged)?;
    integrity_check(&staged).await?;
    settle(&staged)?;
    fs::File::open(&staged)
        .and_then(|file| file.sync_all())
        .context("flush the staged database")?;

    target.refuse_existing()?;
    fs::rename(&staged, &target.database)
        .with_context(|| format!("install {}", target.database.display()))?;
    fs::File::open(&target.parent)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("flush {}", target.parent.display()))?;
    drop(stage);

    let mut report = String::new();
    let _ = writeln!(
        report,
        "restored backup {} taken {} by orbit-hub {} to {}",
        manifest.generation,
        manifest.created_at.to_rfc3339(),
        manifest.hub_version,
        target.database.display()
    );
    match &change {
        Serving::Keep(Some(identity)) => {
            let _ = writeln!(
                report,
                "serving host unchanged: {identity}. Set ORBIT_SERVING_NODE={} and ORBIT_SERVING_ADDRESS={}",
                identity.node, identity.address
            );
        }
        Serving::Keep(None) => {
            let _ = writeln!(
                report,
                "the backup records no serving host; its serving record is unchanged"
            );
        }
        Serving::Rewrite { from, to } => {
            let _ = writeln!(report, "serving host old: {from}");
            let _ = writeln!(report, "serving host new: {to}");
            let _ = writeln!(
                report,
                "Set ORBIT_SERVING_NODE={} and ORBIT_SERVING_ADDRESS={}",
                to.node, to.address
            );
        }
    }
    let _ = writeln!(
        report,
        "Reapply every revocation, grant change and credential rotation made after {} before reopening access.",
        manifest.created_at.to_rfc3339()
    );
    Ok(report)
}

/// What happens to the serving record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Serving {
    /// The record stays as the backup holds it.
    Keep(Option<ServingIdentity>),
    /// The operator named a different identity.
    Rewrite {
        from: ServingIdentity,
        to: ServingIdentity,
    },
}

/// Decides the serving record from the backup's identity and the operator's flags only. The host
/// environment can refuse a plan but never supplies an identity.
pub(crate) fn plan_serving(
    backup: Option<&ServingIdentity>,
    flags: Option<&ServingIdentity>,
    host: &HostIdentity,
) -> anyhow::Result<Serving> {
    let plan = match (backup, flags) {
        (None, None) => Serving::Keep(None),
        (None, Some(_)) => bail!(
            "the backup records no serving host, so there is no serving record to rewrite; restore without --serving-node and --serving-address"
        ),
        (Some(old), None) => Serving::Keep(Some(old.clone())),
        (Some(old), Some(new)) if old == new => Serving::Keep(Some(old.clone())),
        (Some(old), Some(new)) => Serving::Rewrite {
            from: old.clone(),
            to: new.clone(),
        },
    };
    let result = match &plan {
        Serving::Keep(Some(identity)) | Serving::Rewrite { to: identity, .. } => Some(identity),
        Serving::Keep(None) => None,
    };
    if let (Some(host), Some(result)) = (&host.0, result)
        && host != result
    {
        if flags.is_none() {
            bail!(
                "the backup's serving host is {result}, but this host's ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS name {host}; pass --serving-node and --serving-address to rewrite it"
            );
        }
        bail!(
            "--serving-node and --serving-address name {result}, but this host's ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS name {host}"
        );
    }
    Ok(plan)
}

/// Opens `path` alone and requires `PRAGMA integrity_check` to answer exactly `ok`.
async fn integrity_check(path: &Path) -> anyhow::Result<()> {
    crate::hub_backup::check_integrity(path)
        .await
        .map_err(|err| anyhow::anyhow!("{}", err.message))
}

fn holds_node_ids(database: &Path) -> anyhow::Result<bool> {
    Connection::open(database)
        .context("open the staged database")?
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('nodes') WHERE name = 'id')",
            [],
            |row| row.get(0),
        )
        .context("read the staged database")
}

/// Moves the serving record from `from` to `to` in the staged copy, as one transaction: the node
/// keeps its grants, roles and records under the new name and takes the new address.
async fn rewrite_serving(
    staged: &Path,
    from: &ServingIdentity,
    to: &ServingIdentity,
    network: Option<WireGuardNetwork>,
) -> anyhow::Result<()> {
    // A backup from before the nodes had identities names each of them in many records. The Hub upgrades it anyway.
    let upgrades = !holds_node_ids(staged)?;
    let app = if upgrades {
        let path = staged.to_str().context("the staged path is not UTF-8")?;
        let network = network.context(
            "the backup is from before nodes had identities: set ORBIT_WIREGUARD_CIDR so that it can be upgraded",
        )?;
        app::tool(path, network)
    } else {
        app::offline_tool(staged, false)
    };
    let (from, to) = (from.clone(), to.clone());
    app.scope(async move || {
        // The records below are read and written as this release keeps them.
        if upgrades {
            app::migrate().await?;
        } else {
            app::migrate_pending().await?;
        }
        let result = db::transaction(async |_| {
            let old = db::get_node(&from.node).await?;
            let Some(old) = old else {
                return Err(laravel::Error::msg(format!(
                    "the backup's database has no node {}, the serving host its manifest names",
                    from.node
                )));
            };
            if old.wireguard_ip.as_deref() != Some(from.address.as_str()) {
                return Err(laravel::Error::msg(format!(
                    "node {} has address {} in the backup's database, not {}",
                    from.node,
                    old.wireguard_ip.as_deref().unwrap_or("(none)"),
                    from.address
                )));
            }
            if to.node != from.node && db::get_node(&to.node).await?.is_some() {
                return Err(laravel::Error::msg(format!(
                    "node {} already exists in the backup; choose another --serving-node",
                    to.node
                )));
            }
            if let Some(holder) = db::access::node_at(&to.address).await?
                && holder.name != from.node
            {
                return Err(laravel::Error::msg(format!(
                    "address {} belongs to node {} in the backup; choose another --serving-address",
                    to.address, holder.name
                )));
            }
            db::address_waits::refuse_held(&to.address, &from.node).await?;
            if to.node != from.node {
                db::node_settings::rename(old.id, &to.node).await?;
            }
            db::access::set_address(&to.node, Some(&to.address)).await
        })
        .await;
        laravel::db::default_connection()?.close().await;
        result
    })
    .await
    .map_err(|err| anyhow::anyhow!("rewrite the serving record: {err}"))
}

/// Starts another epoch of the event counters in the staged copy, as one transaction.
fn start_counter_epoch(staged: &Path) -> anyhow::Result<()> {
    let mut conn = Connection::open(staged).context("open the staged database")?;
    let tx = conn.transaction()?;
    crate::hub_release::backup::start_counter_epoch(&tx)
        .context("start another epoch of the event counters")?;
    tx.commit()
        .context("start another epoch of the event counters")
}

/// Folds any write-ahead log into the staged file and leaves it in rollback-journal mode, so the
/// single renamed file is the whole database. The Hub switches it to WAL when it opens it.
fn settle(staged: &Path) -> anyhow::Result<()> {
    let conn = Connection::open(staged).context("open the staged database")?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .context("checkpoint the staged database")?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .context("set the staged journal mode")?;
    ensure!(
        mode.eq_ignore_ascii_case("delete"),
        "the staged database stayed in {mode} mode"
    );
    drop(conn);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = staged.as_os_str().to_owned();
        name.push(suffix);
        ensure!(
            !Path::new(&name).exists(),
            "the staged database still has a {suffix} file"
        );
    }
    Ok(())
}
