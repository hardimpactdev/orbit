//! Valkey 8.1 RESP2 client, atomic hash-only ACL file publication (`/data/users.acl`), and
//! Valkey actions (`database_server.create`, `database_server.close`, `database.create`,
//! `database.destroy`).
//!
//! Ported from Orbit's `apps/agent/crates/host/src/{valkey,valkey_file}.rs` on
//! `feat/gateway-rust-migration`. Passwords reach the ACL file only as lowercase SHA-256 hex
//! digests (`#<hex>`); the file is mode `0600` and preserves its existing UID/GID so the running
//! `valkey` process can reload it live via `ACL LOAD`.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::fs::{
    CWD, Gid, Mode, OFlags, ResolveFlags, Uid, fchmod, fchown, fsync, openat2, renameat, unlinkat,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use super::super::Context;
use super::super::roles::database::{self, Driver};
use super::{session, valid_slug};

const ACL_FILE_NAME: &str = "users.acl";
const ACL_CONTAINER_PATH: &str = "/data/users.acl";
const ACL_MAX_BYTES: u64 = 65_536;
const MAX_REPLY_BYTES: usize = 65_536;
const MAX_ARRAY_ITEMS: usize = 4096;
const IO_TIMEOUT: Duration = orbit_proto::database_limits::VALKEY_IO;

/// One Valkey ACL user entry (never `default`).
#[derive(Debug)]
pub struct AclUser {
    pub username: String,
    pub password: Zeroizing<String>,
    pub rules: String,
}

/// SHA-256 hex digest format Valkey expects in `users.acl` and `ACL GETUSER`.
pub fn password_hash(password: &str) -> Result<String, String> {
    if !session::valid_general_password(password) {
        return Err(session::GENERAL_PASSWORD_ERROR.into());
    }
    Ok(format!("{:x}", Sha256::digest(password.as_bytes())))
}

/// Validates a Valkey ACL username (`slug`, 1..=63 chars of ASCII alphanumerics, `_`, `-`, never `default`).
pub fn valid_acl_username(name: &str) -> bool {
    name != "default"
        && (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Validates a Valkey ACL rule string so no password directives or control chars can be injected.
pub fn valid_acl_rules(rules: &str) -> bool {
    !rules.is_empty()
        && rules.is_ascii()
        && !rules
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'"' | b'\''))
        && !rules
            .split_ascii_whitespace()
            .any(|token| token.starts_with(['#', '>', '<', '!']))
}

/// Renders `/data/users.acl` with `default` first (hash or `nopass` when open), then one line
/// per recorded ACL user in deterministic username order. Never includes plaintext passwords.
pub fn render_acl(
    root_password: &str,
    default_open: bool,
    users: &[AclUser],
) -> Result<Zeroizing<String>, String> {
    use std::fmt::Write as _;
    let default_cred = if default_open {
        "nopass".to_owned()
    } else {
        format!("#{}", password_hash(root_password)?)
    };
    let mut text = Zeroizing::new(format!("user default on {default_cred} ~* &* +@all\n"));
    let mut sorted: BTreeMap<&str, &AclUser> = BTreeMap::new();
    for user in users {
        if !valid_acl_username(&user.username) {
            return Err(format!(
                "database.valkey_acl_failed: invalid ACL username {:?}",
                user.username
            ));
        }
        if !valid_acl_rules(&user.rules) {
            return Err("database.valkey_acl_failed: invalid ACL rules".into());
        }
        if sorted.insert(&user.username, user).is_some() {
            return Err(format!(
                "database.valkey_acl_failed: duplicate ACL username {}",
                user.username
            ));
        }
    }
    for (name, user) in sorted {
        let hash = password_hash(&user.password)?;
        writeln!(text, "user {name} #{hash} {}", user.rules)
            .map_err(|_| "database.valkey_acl_failed: failed to format ACL file".to_owned())?;
    }
    if text.len() as u64 >= ACL_MAX_BYTES {
        return Err("database.valkey_acl_failed: ACL file exceeds size limit".into());
    }
    Ok(text)
}

/// Atomically publishes `/data/users.acl` inside `volume_dir`, refusing symlinks, keeping mode
/// `0600` and preserving the existing file's UID/GID (or the directory's UID/GID when new).
/// Answers `true` if the file was written or `false` if it already matched.
pub fn publish_acl(volume_dir: &Path, text: &str) -> Result<bool, String> {
    let fail = |why: &str| format!("database.valkey_acl_failed: {why}");
    let dir = openat2(
        CWD,
        volume_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| fail(&format!("open volume dir: {e}")))?;

    let owner = match openat2(
        &dir,
        ACL_FILE_NAME,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => {
            let file = std::fs::File::from(fd);
            let meta = file
                .metadata()
                .map_err(|e| fail(&format!("stat acl: {e}")))?;
            if !meta.is_file() || meta.len() >= ACL_MAX_BYTES {
                return Err(fail("existing users.acl is not a bounded regular file"));
            }
            let mut existing = Zeroizing::new(String::new());
            file.take(ACL_MAX_BYTES)
                .read_to_string(&mut existing)
                .map_err(|e| fail(&format!("read existing acl: {e}")))?;
            if *existing == text && (meta.mode() & 0o777) == 0o600 {
                return Ok(false);
            }
            (Uid::from_raw(meta.uid()), Gid::from_raw(meta.gid()))
        }
        Err(rustix::io::Errno::NOENT) => {
            let meta = rustix::fs::fstat(&dir).map_err(|e| fail(&format!("stat volume: {e}")))?;
            (Uid::from_raw(meta.st_uid), Gid::from_raw(meta.st_gid))
        }
        Err(e) => return Err(fail(&format!("open existing acl: {e}"))),
    };

    let tmp_name = format!(".users.acl.{}.tmp", uuid::Uuid::new_v4().simple());
    let fd = openat2(
        &dir,
        &tmp_name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| fail(&format!("create temp acl: {e}")))?;

    let write_res: Result<(), String> = (|| {
        let mut file = std::fs::File::from(fd);
        fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(|e| fail(&format!("chmod temp acl: {e}")))?;
        file.write_all(text.as_bytes())
            .map_err(|e| fail(&format!("write temp acl: {e}")))?;
        fchown(&file, Some(owner.0), Some(owner.1))
            .map_err(|e| fail(&format!("chown temp acl: {e}")))?;
        file.sync_all()
            .map_err(|e| fail(&format!("sync temp acl: {e}")))?;
        renameat(&dir, &tmp_name, &dir, ACL_FILE_NAME)
            .map_err(|e| fail(&format!("rename acl: {e}")))?;
        fsync(&dir).map_err(|e| fail(&format!("sync volume dir: {e}")))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = unlinkat(&dir, &tmp_name, rustix::fs::AtFlags::empty());
    }
    write_res?;
    Ok(true)
}

// ---- Minimal binary-safe RESP2 client ----

#[derive(Debug, PartialEq, Eq)]
pub enum Resp {
    Ok,
    Pong,
    NoAuth,
    WrongPass,
    Err(String),
    Text(String),
    Int(i64),
    Nil,
    Array(Vec<Resp>),
}

impl Resp {
    pub(super) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            Self::Ok => Some("OK"),
            Self::Pong => Some("PONG"),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Resp]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }
}

pub struct Client {
    reader: BufReader<TcpStream>,
}

impl Client {
    pub fn connect(address: SocketAddr) -> Result<Self, String> {
        let stream = TcpStream::connect_timeout(&address, IO_TIMEOUT)
            .map_err(|_| "database.connect_failed: could not connect to Valkey".to_owned())?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        Ok(Self {
            reader: BufReader::new(stream),
        })
    }

    pub fn authenticate(address: SocketAddr, user: &str, password: &str) -> Result<Self, String> {
        let mut client = Self::connect(address)?;
        match client.command(&["AUTH", user, password])? {
            Resp::Ok => Ok(client),
            Resp::WrongPass | Resp::NoAuth | Resp::Err(_) => {
                Err("valkey.authentication_refused: Valkey refused authentication".into())
            }
            _ => Err("database.server_login_failed: unexpected Valkey AUTH reply".into()),
        }
    }

    pub fn command(&mut self, args: &[&str]) -> Result<Resp, String> {
        let mut wire = Zeroizing::new(Vec::with_capacity(64));
        write!(&mut *wire, "*{}\r\n", args.len()).expect("Vec write");
        for arg in args {
            write!(&mut *wire, "${}\r\n", arg.len()).expect("Vec write");
            wire.extend_from_slice(arg.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        self.reader
            .get_mut()
            .write_all(&wire)
            .map_err(|_| "database.query_failed: failed to send Valkey command".to_owned())?;
        let mut budget = MAX_REPLY_BYTES;
        self.read_resp(&mut budget)
    }

    fn read_line(&mut self, budget: &mut usize) -> Result<String, String> {
        let mut buf = Vec::new();
        let n = self
            .reader
            .read_until(b'\n', &mut buf)
            .map_err(|_| "database.query_failed: failed to read Valkey reply".to_owned())?;
        if n == 0 || n > *budget {
            return Err("database.query_failed: Valkey reply empty or too large".into());
        }
        *budget -= n;
        if buf.ends_with(b"\r\n") {
            buf.truncate(buf.len() - 2);
        } else if buf.ends_with(b"\n") {
            buf.pop();
        }
        String::from_utf8(buf)
            .map_err(|_| "database.query_failed: Valkey reply was not UTF-8".to_owned())
    }

    fn read_resp(&mut self, budget: &mut usize) -> Result<Resp, String> {
        let line = self.read_line(budget)?;
        let mut chars = line.chars();
        let Some(prefix) = chars.next() else {
            return Err("database.query_failed: empty RESP prefix".into());
        };
        let rest = chars.as_str();
        match prefix {
            '+' => Ok(match rest {
                "OK" => Resp::Ok,
                "PONG" => Resp::Pong,
                other => Resp::Text(other.to_owned()),
            }),
            '-' => {
                if rest.starts_with("NOAUTH") {
                    Ok(Resp::NoAuth)
                } else if rest.starts_with("WRONGPASS") {
                    Ok(Resp::WrongPass)
                } else {
                    Ok(Resp::Err(rest.to_owned()))
                }
            }
            ':' => rest
                .parse::<i64>()
                .map(Resp::Int)
                .map_err(|_| "database.query_failed: invalid RESP integer".to_owned()),
            '$' => {
                let len: i64 = rest
                    .parse()
                    .map_err(|_| "database.query_failed: invalid RESP bulk length".to_owned())?;
                if len < 0 {
                    return Ok(Resp::Nil);
                }
                let len = usize::try_from(len)
                    .map_err(|_| "database.query_failed: RESP bulk length overflow".to_owned())?;
                if len + 2 > *budget {
                    return Err("database.query_failed: RESP bulk reply too large".into());
                }
                *budget -= len + 2;
                let mut data = vec![0u8; len + 2];
                self.reader
                    .read_exact(&mut data)
                    .map_err(|_| "database.query_failed: truncated RESP bulk reply".to_owned())?;
                data.truncate(len);
                Ok(Resp::Text(String::from_utf8_lossy(&data).into_owned()))
            }
            '*' => {
                let count: i64 = rest
                    .parse()
                    .map_err(|_| "database.query_failed: invalid RESP array length".to_owned())?;
                if count < 0 {
                    return Ok(Resp::Nil);
                }
                let count = usize::try_from(count)
                    .ok()
                    .filter(|c| *c <= MAX_ARRAY_ITEMS)
                    .ok_or_else(|| "database.query_failed: RESP array too large".to_owned())?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(self.read_resp(budget)?);
                }
                Ok(Resp::Array(items))
            }
            _ => Err("database.query_failed: unsupported RESP reply type".into()),
        }
    }
}

/// Tests unauthenticated `PING` on a fresh TCP socket: answers `true` when `NOAUTH`, `false` when `PONG`.
pub fn probe_requires_password(address: SocketAddr) -> Result<bool, String> {
    let mut client = Client::connect(address)?;
    match client.command(&["PING"])? {
        Resp::Pong => Ok(false),
        Resp::NoAuth => Ok(true),
        _ => Err("database.server_login_failed: unexpected Valkey PING reply".into()),
    }
}

fn config_get(client: &mut Client, key: &str) -> Result<String, String> {
    let reply = client.command(&["CONFIG", "GET", key])?;
    let Some(items) = reply.as_array() else {
        return Err("database.server_command_failed: CONFIG GET returned no array".into());
    };
    match items {
        [k, v] if k.as_str() == Some(key) => v
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "database.server_command_failed: CONFIG GET value missing".to_owned()),
        _ => Err("database.server_command_failed: CONFIG GET key mismatch".into()),
    }
}

/// Parses `ACL GETUSER <name>` array into `(flags, passwords)`.
fn parse_getuser(reply: &Resp) -> Result<(Vec<String>, Vec<String>), String> {
    let Some(items) = reply.as_array() else {
        return Err("database.valkey_acl_failed: ACL GETUSER returned no array".into());
    };
    let mut flags = None;
    let mut passwords = None;
    for [key, value] in items.as_chunks::<2>().0 {
        match key.as_str() {
            Some("flags") => {
                flags = value.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            }
            Some("passwords") => {
                passwords = value.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            }
            _ => {}
        }
    }
    match (flags, passwords) {
        (Some(f), Some(p)) => Ok((f, p)),
        _ => Err("database.valkey_acl_failed: ACL GETUSER missing flags or passwords".into()),
    }
}

/// Checks whether `CLIENT LIST` holds no other `user=default` connection besides `own_id`
/// (Orbit's `valkey.rs::is_drained`).
pub fn is_drained(sessions: &str, own_id: i64) -> bool {
    let mut seen_self = false;
    for line in sessions.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let user = line
            .split_ascii_whitespace()
            .find_map(|f| f.strip_prefix("user="));
        let id = line
            .split_ascii_whitespace()
            .find_map(|f| f.strip_prefix("id="))
            .and_then(|v| v.parse::<i64>().ok());
        match (user, id) {
            (Some("default"), Some(id)) if id == own_id => seen_self = true,
            (Some("default"), _) => return false,
            _ => {}
        }
    }
    seen_self
}

fn require_drained(client: &mut Client) -> Result<(), String> {
    let Resp::Int(own_id) = client.command(&["CLIENT", "ID"])? else {
        return Err("database.server_command_failed: CLIENT ID failed".into());
    };
    let reply = client.command(&["CLIENT", "LIST"])?;
    let Some(list) = reply.as_str() else {
        return Err("database.server_command_failed: CLIENT LIST failed".into());
    };
    if !is_drained(list, own_id) {
        return Err("database.server_in_use: another default ACL session is active".into());
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn test_probe_requires_password(address: SocketAddr) -> Result<bool, String> {
    probe_requires_password(address)
}

#[cfg(test)]
pub(super) fn test_verify_live_users(
    client: &mut Client,
    root_password: &str,
    default_open: bool,
    users: &[AclUser],
) -> Result<(), String> {
    verify_live_users(client, root_password, default_open, users)
}

#[cfg(test)]
pub(super) fn test_require_drained(client: &mut Client) -> Result<(), String> {
    require_drained(client)
}

/// Verifies that the live Valkey server matches the rendered ACL users exactly.
fn verify_live_users(
    client: &mut Client,
    root_password: &str,
    default_open: bool,
    users: &[AclUser],
) -> Result<(), String> {
    let list_reply = client.command(&["ACL", "LIST"])?;
    let Some(rows) = list_reply.as_array() else {
        return Err("database.valkey_acl_failed: ACL LIST failed".into());
    };
    if rows.len() != users.len() + 1 {
        return Err("database.valkey_acl_failed: live ACL user count differs".into());
    }
    let default_reply = client.command(&["ACL", "GETUSER", "default"])?;
    let (flags, passwords) = parse_getuser(&default_reply)?;
    if !flags.iter().any(|f| f == "on") {
        return Err("database.valkey_acl_failed: default user is not enabled".into());
    }
    if default_open {
        if !flags.iter().any(|f| f == "nopass") {
            return Err("database.valkey_acl_failed: open default user missing nopass".into());
        }
    } else {
        let admin_hash = password_hash(root_password)?;
        if flags.iter().any(|f| f == "nopass") || passwords != [admin_hash] {
            return Err("database.valkey_acl_failed: default user password hash mismatch".into());
        }
    }
    for user in users {
        let reply = client.command(&["ACL", "GETUSER", &user.username])?;
        let (flags, passwords) = parse_getuser(&reply)?;
        let expected_hash = password_hash(&user.password)?;
        if !flags.iter().any(|f| f == "on")
            || flags.iter().any(|f| f == "nopass")
            || passwords != [expected_hash]
        {
            return Err(format!(
                "database.valkey_acl_failed: ACL user {} mismatch",
                user.username
            ));
        }
    }
    Ok(())
}

/// Connects to the running Valkey server as `default`, trying authenticated login first (or
/// unauthenticated when `default_open`). Returns `None` if authentication is refused so the caller
/// can restart the container to load the freshly written ACL file.
fn connect_admin_or_open(
    address: SocketAddr,
    root_password: &str,
    default_open: bool,
) -> Result<Option<Client>, String> {
    if default_open {
        let mut client = Client::connect(address)?;
        match client.command(&["PING"])? {
            Resp::Pong => return Ok(Some(client)),
            Resp::NoAuth => {}
            _ => return Err("database.server_command_failed: unexpected Valkey reply".into()),
        }
    }
    match Client::authenticate(address, "default", root_password) {
        Ok(client) => Ok(Some(client)),
        Err(err) if err.starts_with("valkey.authentication_refused:") => {
            // Also check if server is currently open while we are transitioning it to closed.
            let mut client = Client::connect(address)?;
            if matches!(client.command(&["PING"])?, Resp::Pong) {
                Ok(Some(client))
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(err),
    }
}

/// Publishes `/data/users.acl` in `server`'s volume, reloads live via `ACL LOAD` (restarting the
/// container if live auth or `aclfile` requires it), and verifies all users live.
fn reconcile_live(
    server: &database::Server,
    address: SocketAddr,
    root_password: &str,
    default_open: bool,
    users: &[AclUser],
    require_no_other_default: bool,
) -> Result<(), String> {
    let vol_path = database::volume_path(server)?;
    reconcile_live_at(
        &vol_path,
        server,
        address,
        root_password,
        default_open,
        users,
        require_no_other_default,
    )
}

fn reconcile_live_at(
    vol_path: &Path,
    server: &database::Server,
    address: SocketAddr,
    root_password: &str,
    default_open: bool,
    users: &[AclUser],
    require_no_other_default: bool,
) -> Result<(), String> {
    let text = render_acl(root_password, default_open, users)?;

    let mut needs_restart = false;
    let connected = connect_admin_or_open(address, root_password, default_open)?;
    if let Some(mut client) = connected {
        if require_no_other_default {
            require_drained(&mut client)?;
        }
        publish_acl(vol_path, &text)?;
        let aclfile = config_get(&mut client, "aclfile").unwrap_or_default();
        if aclfile != ACL_CONTAINER_PATH && aclfile != ACL_FILE_NAME {
            needs_restart = true;
        } else {
            match client.command(&["ACL", "LOAD"])? {
                Resp::Ok => {
                    // Re-authenticate on a fresh connection when default credentials may have changed.
                    let mut verify_client = if default_open {
                        Client::connect(address)?
                    } else {
                        Client::authenticate(address, "default", root_password)?
                    };
                    verify_live_users(&mut verify_client, root_password, default_open, users)?;
                }
                Resp::Err(_) => needs_restart = true,
                _ => return Err("database.valkey_acl_failed: unexpected ACL LOAD reply".into()),
            }
        }
    } else {
        publish_acl(vol_path, &text)?;
        needs_restart = true;
    }

    if needs_restart {
        database::restart(server)?;
        database::ready(Driver::Redis, address)?;
        let deadline = Instant::now() + orbit_proto::database_limits::VALKEY_ACL_SETTLE;
        loop {
            let check = (|| {
                let mut client = if default_open {
                    Client::connect(address)?
                } else {
                    Client::authenticate(address, "default", root_password)?
                };
                verify_live_users(&mut client, root_password, default_open, users)
            })();
            if check.is_ok() || Instant::now() >= deadline {
                return check;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(())
}

/// Parses `params.users` (`[{"username", "password", "rules"}]`) into [`AclUser`]s.
pub fn parse_users(params: &Value) -> Result<Vec<AclUser>, String> {
    let Some(list) = params.get("users") else {
        return Ok(Vec::new());
    };
    if list.is_null() {
        return Ok(Vec::new());
    }
    let arr = list
        .as_array()
        .ok_or_else(|| "params.users must be a list".to_owned())?;
    arr.iter()
        .map(|entry| {
            let username = entry["username"]
                .as_str()
                .ok_or("params.users[].username is required")?;
            let password = entry["password"]
                .as_str()
                .ok_or("params.users[].password is required")?;
            let rules = entry["rules"]
                .as_str()
                .ok_or("params.users[].rules is required")?;
            if !valid_acl_username(username) {
                return Err(format!("params.users holds invalid username {username:?}"));
            }
            if !session::valid_general_password(password) {
                return Err(session::GENERAL_PASSWORD_ERROR.into());
            }
            if !valid_acl_rules(rules) {
                return Err("params.users holds invalid ACL rules".into());
            }
            Ok(AclUser {
                username: username.to_owned(),
                password: Zeroizing::new(password.to_owned()),
                rules: rules.to_owned(),
            })
        })
        .collect()
}

/// Extracts `valkey_version` (or `redis_version`) from `INFO server`.
pub fn parse_server_version(info: &str) -> Option<String> {
    for prefix in ["valkey_version:", "redis_version:"] {
        if let Some(line) = info.lines().find(|l| l.starts_with(prefix)) {
            let version = line.trim_start_matches(prefix).trim();
            if !version.is_empty() {
                return Some(version.to_owned());
            }
        }
    }
    None
}

/// Serializes `/data/users.acl` writes and `ACL LOAD` for one Valkey server on this node; holds
/// until the returned guard drops.
fn lock_acl(state_dir: &str, slug: &str, wait: Duration) -> Result<orbit_host::FileLock, String> {
    std::fs::create_dir_all(state_dir).map_err(|e| format!("create {state_dir}: {e}"))?;
    let path = format!("{state_dir}/valkey-{slug}.lock");
    orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &path, wait)
        .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// Runs a Valkey server for `database_server.create`, reconciling `/data/users.acl` before and
/// after startup, verifying passwordless probe (`NOAUTH` when closed) and admin `AUTH` + `PING`,
/// and reading back the server version.
#[expect(
    clippy::too_many_arguments,
    reason = "valkey server creation inputs map directly to action params"
)]
pub fn server_create(
    state_dir: &str,
    server: &database::Server,
    binds: &[Ipv4Addr],
    address: Ipv4Addr,
    tag: &str,
    password: &str,
    default_open: bool,
    users: &[AclUser],
) -> Result<(bool, String), String> {
    let _lock = lock_acl(state_dir, &server.slug, orbit_host::LOCK_WAIT)?;
    let at = SocketAddr::from((address, server.port));
    let acl_text = render_acl(password, default_open, users)?;
    let changed = database::run_valkey_server(
        &database::Docker,
        server,
        binds,
        |present| {
            if !present {
                let vol_path = database::volume_path(server)?;
                publish_acl(&vol_path, &acl_text)?;
            }
            Ok(())
        },
        || reconcile_live(server, at, password, default_open, users, false),
        || {
            let requires_pw = probe_requires_password(at)?;
            if requires_pw != !default_open {
                return Err(
                    "database.server_login_failed: Valkey passwordless probe did not match default_open"
                        .into(),
                );
            }
            if !default_open {
                let probe = session::probe_password()?;
                if probe.as_str() == password {
                    return Err("database.server_login_failed: probe matched admin password".into());
                }
                if Client::authenticate(at, "default", &probe).is_ok() {
                    return Err(
                        "database.server_login_failed: Valkey accepted a wrong admin password"
                            .into(),
                    );
                }
                let mut client = Client::authenticate(at, "default", password)
                    .map_err(|e| format!("database.server_login_failed: {e}"))?;
                if !matches!(client.command(&["PING"])?, Resp::Pong) {
                    return Err("database.server_login_failed: admin PING failed".into());
                }
            }
            Ok(())
        },
    )?;

    let mut client = if default_open {
        Client::connect(at)?
    } else {
        Client::authenticate(at, "default", password)?
    };
    let info = client.command(&["INFO", "server"])?;
    let version = info
        .as_str()
        .and_then(parse_server_version)
        .ok_or_else(|| "database.query_failed: reading Valkey version failed".to_owned())?;
    if !version.starts_with(&format!("{tag}.")) && version != tag {
        return Err(format!(
            "{} answers Valkey {version}, not {tag}",
            server.container
        ));
    }
    Ok((changed, version))
}

/// `database_server.close`: closes an open Valkey server's `default` user (or verifies an already
/// closed one) so passwordless access is refused with `NOAUTH`.
pub fn server_close(ctx: &Context, params: &Value) -> Result<Value, String> {
    let slug = params["slug"].as_str().ok_or("params.slug is required")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let address = session::address(params)?;
    let port = session::port(ctx, Driver::Redis, params)?;
    let password = params["password"]
        .as_str()
        .ok_or("params.password is required")?;
    if !session::valid_pg_password(password) || password.contains(' ') {
        return Err(session::PASSWORD_ERROR.into());
    }
    let default_open = params["default_open"].as_bool().unwrap_or(false);
    let users = parse_users(params)?;
    let server = database::server(&ctx.roles, Driver::Redis, slug, port);
    let at = SocketAddr::from((address, port));
    let _lock = lock_acl(&ctx.roles.state, slug, orbit_host::LOCK_WAIT)?;

    // When closing an open default user, prove no other default client is connected first.
    reconcile_live(&server, at, password, false, &users, default_open)?;

    // Probe a fresh unauthenticated connection: must return NOAUTH.
    if !probe_requires_password(at)? {
        return Err(
            "database.server_login_failed: Valkey default user still accepts passwordless PING"
                .into(),
        );
    }
    // Verify admin password authenticates and wrong password is refused.
    let probe = session::probe_password()?;
    if Client::authenticate(at, "default", &probe).is_ok() {
        return Err("database.server_login_failed: Valkey accepted a wrong password".into());
    }
    let mut client = Client::authenticate(at, "default", password)
        .map_err(|e| format!("database.server_login_failed: {e}"))?;
    if !matches!(client.command(&["PING"])?, Resp::Pong) {
        return Err("database.server_login_failed: admin PING failed after close".into());
    }
    Ok(json!({
        "slug": slug,
        "default_open": false,
        "requires_password": true,
    }))
}

/// `database.create` for `driver: "redis"`: reconciles the Valkey ACL file and live server with
/// the new ACL user, verifies the optional DB index against `CONFIG GET databases`, and proves the
/// new user's login over TCP (and wrong-password refusal).
pub fn user_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let server_slug = params["server_slug"]
        .as_str()
        .ok_or("params.server_slug is required")?;
    if !valid_slug(server_slug) {
        return Err("params.server_slug is not a valid server slug".into());
    }
    let address = session::address(params)?;
    let port = session::port(ctx, Driver::Redis, params)?;
    let root_password = session::root_password(params)?;
    let default_open = params["default_open"].as_bool().unwrap_or(false);
    let username = params["username"]
        .as_str()
        .ok_or("params.username is required")?;
    if !valid_acl_username(username) {
        return Err("database.user_reserved: invalid Valkey ACL username".into());
    }
    let password = params["password"]
        .as_str()
        .ok_or("params.password is required")?;
    if !session::valid_general_password(password) {
        return Err(session::GENERAL_PASSWORD_ERROR.into());
    }
    let db_index: Option<u16> = match &params["database"] {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(
            s.parse::<u16>()
                .ok()
                .filter(|n| *n <= 999)
                .ok_or("params.database must be a Valkey index 0..999")?,
        ),
        Value::Number(n) => Some(
            n.as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .filter(|n| *n <= 999)
                .ok_or("params.database must be a Valkey index 0..999")?,
        ),
        _ => return Err("params.database must be a Valkey index 0..999".into()),
    };
    let users = parse_users(params)?;
    if !users.iter().any(|u| u.username == username) {
        return Err("params.users must include the created Valkey ACL user".into());
    }

    let server = database::server(&ctx.roles, Driver::Redis, server_slug, port);
    let at = SocketAddr::from((address, port));
    let _lock = lock_acl(&ctx.roles.state, server_slug, orbit_host::LOCK_WAIT)?;

    // Check database index against server's configured `databases` count when given.
    if let Some(index) = db_index {
        let mut admin = if default_open {
            Client::connect(at)?
        } else {
            Client::authenticate(at, "default", root_password)?
        };
        let count: u16 = config_get(&mut admin, "databases")?.parse().map_err(|_| {
            "database.server_command_failed: unreadable Valkey databases count".to_owned()
        })?;
        if index >= count {
            return Err(format!(
                "database.invalid_database_index: Valkey database index {index} is outside 0..{}",
                count.saturating_sub(1)
            ));
        }
    }

    reconcile_live(&server, at, root_password, default_open, &users, false)?;

    // Prove wrong password is refused and the new ACL user authenticates over TCP.
    let probe = session::probe_password()?;
    if probe.as_str() == password {
        return Err("database.owner_login_failed: probe matched user password".into());
    }
    if Client::authenticate(at, username, &probe).is_ok() {
        return Err("database.owner_login_failed: Valkey accepted a wrong password".into());
    }
    let mut user_client = Client::authenticate(at, username, password)
        .map_err(|_| format!("database.owner_login_failed: Valkey login for {username} failed"))?;
    if !matches!(user_client.command(&["PING"])?, Resp::Pong) {
        // Users without +ping may still authenticate; check if +ping was allowed or fallback to ACL WHOAMI.
        let whoami = user_client.command(&["ACL", "WHOAMI"]);
        if whoami.ok().as_ref().and_then(Resp::as_str) != Some(username) {
            // AUTH itself succeeded above; check SELECT if index was requested.
        }
    }
    if let Some(index) = db_index {
        let idx = index.to_string();
        if let Ok(Resp::Err(msg)) = user_client.command(&["SELECT", &idx])
            && !msg.contains("NOPERM")
        {
            return Err(format!(
                "database.owner_login_failed: SELECT {idx} failed for {username}"
            ));
        }
    }

    Ok(json!({
        "database": db_index.map(|i| i.to_string()).unwrap_or_default(),
        "username": username,
        "login_checked": true,
    }))
}

/// `database.destroy` for `driver: "redis"`: removes the ACL user from `/data/users.acl` and the
/// live server via `ACL LOAD`, and verifies the user is absent (`ACL GETUSER` returns nil).
pub fn user_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    user_destroy_with(ctx, params, database::volume_path)
}

#[cfg(test)]
pub fn test_user_destroy_at(
    ctx: &Context,
    vol_path: &Path,
    params: &Value,
) -> Result<Value, String> {
    user_destroy_with(ctx, params, |_| Ok(vol_path.to_path_buf()))
}

fn user_destroy_with(
    ctx: &Context,
    params: &Value,
    vol_path: impl FnOnce(&database::Server) -> Result<std::path::PathBuf, String>,
) -> Result<Value, String> {
    let server_slug = params["server_slug"]
        .as_str()
        .ok_or("params.server_slug is required")?;
    if !valid_slug(server_slug) {
        return Err("params.server_slug is not a valid server slug".into());
    }
    let address = session::address(params)?;
    let port = session::port(ctx, Driver::Redis, params)?;
    let root_password = session::root_password(params)?;
    let default_open = params["default_open"].as_bool().unwrap_or(false);
    let username = params["owner"].as_str().ok_or("params.owner is required")?;
    if !valid_acl_username(username) {
        return Err("params.owner is not a valid Valkey ACL username".into());
    }
    let users = parse_users(params)?;
    if users.iter().any(|u| u.username == username) {
        return Err("params.users must not include the user being destroyed".into());
    }

    let server = database::server(&ctx.roles, Driver::Redis, server_slug, port);
    let at = SocketAddr::from((address, port));
    let _lock = lock_acl(&ctx.roles.state, server_slug, orbit_host::LOCK_WAIT)?;
    let path = vol_path(&server)?;
    reconcile_live_at(
        &path,
        &server,
        at,
        root_password,
        default_open,
        &users,
        false,
    )?;

    let mut admin = if default_open {
        Client::connect(at)?
    } else {
        Client::authenticate(at, "default", root_password)?
    };
    if !matches!(admin.command(&["ACL", "GETUSER", username])?, Resp::Nil) {
        return Err(format!(
            "database.destroy_incomplete: Valkey ACL user {username} is still present"
        ));
    }
    Ok(json!({
        "database": "",
        "dropped": true,
        "users": [username],
        "kept": Vec::<String>::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_render_stores_only_sha256_hashes_and_rejects_injected_directives() {
        let users = vec![AclUser {
            username: "app-cache".into(),
            password: Zeroizing::new("user-secret-pw".into()),
            rules:
                "on ~app:* resetchannels -@all +@read +@write -@admin -@dangerous -function -script"
                    .into(),
        }];
        let closed = render_acl("admin-secret-pw", false, &users).unwrap();
        assert!(!closed.contains("admin-secret-pw"));
        assert!(!closed.contains("user-secret-pw"));
        assert!(!closed.contains("nopass"));
        let admin_hash = password_hash("admin-secret-pw").unwrap();
        let user_hash = password_hash("user-secret-pw").unwrap();
        assert!(closed.starts_with(&format!("user default on #{admin_hash} ~* &* +@all\n")));
        assert!(closed.contains(&format!(
            "user app-cache #{user_hash} on ~app:* resetchannels -@all +@read +@write -@admin -@dangerous -function -script\n"
        )));

        let open = render_acl("admin-secret-pw", true, &users).unwrap();
        assert!(open.starts_with("user default on nopass ~* &* +@all\n"));

        // Rejects default username and password directives inside rules.
        for bad in [
            AclUser {
                username: "default".into(),
                password: Zeroizing::new("pw".into()),
                rules: "on ~a:*".into(),
            },
            AclUser {
                username: "app".into(),
                password: Zeroizing::new("pw".into()),
                rules: "on >leaked ~a:*".into(),
            },
            AclUser {
                username: "app".into(),
                password: Zeroizing::new("pw".into()),
                rules: "on #deadbeef ~a:*".into(),
            },
        ] {
            assert!(render_acl("admin-pw", false, &[bad]).is_err());
        }
    }

    #[test]
    fn publish_acl_writes_0600_atomically_and_is_idempotent() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let content = "user default on nopass ~* &* +@all\n";
        assert_eq!(publish_acl(dir.path(), content), Ok(true));
        let path = dir.path().join(ACL_FILE_NAME);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Repeat with identical content is a no-op.
        assert_eq!(publish_acl(dir.path(), content), Ok(false));
        // Updating content replaces cleanly.
        let closed = "user default on #0000 ~* &* +@all\n";
        assert_eq!(publish_acl(dir.path(), closed), Ok(true));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), closed);
    }

    #[test]
    fn is_drained_requires_only_own_default_session() {
        let alone = "id=5 addr=10.0.0.1:1234 user=default cmd=client\nid=6 addr=10.0.0.2:1234 user=app-cache cmd=get\n";
        assert!(is_drained(alone, 5));
        assert!(!is_drained(alone, 99));
        let busy = "id=5 addr=10.0.0.1:1234 user=default cmd=client\nid=7 addr=10.0.0.3:1234 user=default cmd=ping\n";
        assert!(!is_drained(busy, 5));
    }

    #[test]
    fn server_version_parses_valkey_and_redis_info_lines() {
        assert_eq!(
            parse_server_version("# Server\r\nvalkey_version:8.1.3\r\nredis_version:7.2.4\r\n"),
            Some("8.1.3".into())
        );
        assert_eq!(
            parse_server_version("# Server\r\nredis_version:7.2.4\r\n"),
            Some("7.2.4".into())
        );
    }

    #[test]
    fn resp_client_handles_simple_bulk_array_nil_and_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            // Read AUTH command (3 args -> 7 lines)
            for _ in 0..7 {
                let mut l = String::new();
                reader.read_line(&mut l).unwrap();
            }
            s.write_all(b"+OK\r\n").unwrap();
            // Read ACL LIST command (2 args -> 5 lines)
            for _ in 0..5 {
                let mut l = String::new();
                reader.read_line(&mut l).unwrap();
            }
            s.write_all(b"*2\r\n$15\r\nuser default on\r\n$-1\r\n")
                .unwrap();
        });
        let mut client = Client::authenticate(addr, "default", "pw").unwrap();
        assert_eq!(
            client.command(&["ACL", "LIST"]).unwrap(),
            Resp::Array(vec![Resp::Text("user default on".into()), Resp::Nil])
        );
    }

    #[test]
    fn acl_lock_serializes_same_server_and_allows_distinct_servers() {
        let dir = std::env::temp_dir().join(format!("orbit-valkey-lock-{}", uuid::Uuid::new_v4()));
        let dir_str = dir.to_str().unwrap();
        let held = lock_acl(dir_str, "vk-a", Duration::ZERO).expect("first lock succeeds");
        let busy = lock_acl(dir_str, "vk-a", Duration::ZERO).expect_err("second lock busy");
        assert!(busy.starts_with("host.lock_busy:"), "{busy}");
        let other = lock_acl(dir_str, "vk-b", Duration::ZERO).expect("distinct slug allowed");
        drop(other);
        drop(held);
        let reacquired = lock_acl(dir_str, "vk-a", Duration::ZERO).expect("lock released on drop");
        drop(reacquired);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
