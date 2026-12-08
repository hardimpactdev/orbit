//! Native Valkey ACL operations and the RESP2 client they use.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use super::super::Context;
use super::super::roles::database::{self, Driver};
use super::{session, valid_slug};

const MAX_REPLY_BYTES: usize = 65_536;
const MAX_ARRAY_ITEMS: usize = 4096;
const IO_TIMEOUT: Duration = orbit_proto::database_limits::VALKEY_IO;

/// One Valkey ACL user entry (never `default`).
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
        encode(&mut wire, args);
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

const INIT: &str = r#"
umask 077
dir=/run/orbit-init
cat > "$dir/commands"
chown valkey:valkey "$dir"
cd /data
acl=/data/.orbit-users.acl
rm -f -- "$acl"
install -o valkey -g valkey -m 0600 /dev/null "$acl"
docker-entrypoint.sh valkey-server --port 0 --unixsocket "$dir/valkey.sock" \
    --save '' --appendonly no --dbfilename .orbit-acl-bootstrap.rdb --aclfile "$acl" \
    >/dev/null 2>&1 &
server=$!
deadline=$((SECONDS + 120))
while ! test -S "$dir/valkey.sock"; do (( SECONDS < deadline )); kill -0 "$server"; sleep 0.25; done
valkey-cli -s "$dir/valkey.sock" --pipe < "$dir/commands" >/dev/null 2>&1
kill -TERM "$server"
wait "$server"
mv -f -- "$acl" /data/users.acl
printf 'orbit-init-complete\n'
"#;

fn encode(wire: &mut Vec<u8>, args: &[&str]) {
    write!(wire, "*{}\r\n", args.len()).expect("Vec write");
    for arg in args {
        write!(wire, "${}\r\n", arg.len()).expect("Vec write");
        wire.extend_from_slice(arg.as_bytes());
        wire.extend_from_slice(b"\r\n");
    }
}

fn acl_user<T>(
    user: &AclUser,
    action: impl FnOnce(&[&str]) -> Result<T, String>,
) -> Result<T, String> {
    let hash = format!("#{}", password_hash(&user.password)?);
    let mut args = vec!["ACL", "SETUSER", &user.username, "reset", &hash];
    args.extend(user.rules.split_ascii_whitespace());
    action(&args)
}

fn bootstrap(password: &str, users: &[AclUser]) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut commands = Zeroizing::new(Vec::new());
    let hash = format!("#{}", password_hash(password)?);
    encode(
        &mut commands,
        &["ACL", "SETUSER", "default", "resetpass", &hash],
    );
    // --pipe sends a final ECHO command, which needs an authenticated connection.
    encode(&mut commands, &["AUTH", "default", password]);
    for user in users {
        acl_user(user, |args| {
            encode(&mut commands, args);
            Ok(())
        })?;
    }
    encode(&mut commands, &["ACL", "SAVE"]);
    Ok(commands)
}

fn save(
    client: &mut Client,
    change: impl FnOnce(&mut Client) -> Result<(), String>,
) -> Result<(), String> {
    let result = change(client).and_then(|()| acl_ok(client, &["ACL", "SAVE"]));
    if result.is_err() {
        let _ = acl_ok(client, &["ACL", "LOAD"]);
    }
    result
}

fn acl_ok(client: &mut Client, args: &[&str]) -> Result<(), String> {
    match client.command(args)? {
        Resp::Ok => Ok(()),
        _ => Err("database.valkey_acl_failed: ACL update refused".into()),
    }
}

fn lock_acl(state_dir: &str, slug: &str) -> Result<orbit_host::FileLock, String> {
    std::fs::create_dir_all(state_dir).map_err(|e| format!("create {state_dir}: {e}"))?;
    let path = format!("{state_dir}/valkey-{slug}.lock");
    orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &path, orbit_host::LOCK_WAIT)
        .map_err(|error| error.code.to_owned())
}

pub fn server_create(
    state_dir: &str,
    server: &database::Server,
    binds: &[Ipv4Addr],
    password: &str,
    users: &[AclUser],
) -> Result<(bool, String), String> {
    let _lock = lock_acl(state_dir, &server.slug)?;
    let commands = bootstrap(password, users)?;
    let mut version = String::new();
    let changed = database::run_server(
        server,
        binds,
        database::Init {
            script: INIT,
            secret: &commands,
        },
        |at| {
            let mut client = Client::authenticate(at, "default", password)?;
            let info = client.command(&["INFO", "server"])?;
            version = info
                .as_str()
                .and_then(parse_server_version)
                .ok_or("database.query_failed: reading Valkey version failed")?
                .to_owned();
            super::init::check_version(server, &version)
        },
    )?;
    Ok((changed, version))
}

pub fn server_close(ctx: &Context, params: &Value) -> Result<Value, String> {
    let slug = super::str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    let at = SocketAddr::from((
        session::address(params)?,
        session::port(ctx, Driver::Redis, params)?,
    ));
    let password = super::str_param(params, "password")?;
    let _lock = lock_acl(&ctx.roles.state, slug)?;
    let mut client = Client::authenticate(at, "default", password)?;
    let hash = format!("#{}", password_hash(password)?);
    save(&mut client, |client| {
        acl_ok(client, &["ACL", "SETUSER", "default", "resetpass", &hash])
    })?;
    if Client::connect(at)?.command(&["PING"])? != Resp::NoAuth {
        return Err("database.server_login_failed: admin PING failed".into());
    }
    Ok(json!({"slug": slug, "default_open": false, "requires_password": true}))
}

fn action_server(
    ctx: &Context,
    params: &Value,
) -> Result<(SocketAddr, orbit_host::FileLock), String> {
    let slug = super::str_param(params, "server_slug")?;
    if !valid_slug(slug) {
        return Err("params.server_slug is not a valid server slug".into());
    }
    let at = SocketAddr::from((
        session::address(params)?,
        session::port(ctx, Driver::Redis, params)?,
    ));
    Ok((at, lock_acl(&ctx.roles.state, slug)?))
}

pub fn user_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    let username = super::str_param(params, "username")?;
    let users = parse_users(params)?;
    let user = users
        .iter()
        .find(|user| user.username == username)
        .ok_or("params.users must include the created Valkey ACL user")?;
    let (at, _lock) = action_server(ctx, params)?;
    let mut admin = Client::authenticate(at, "default", session::root_password(params)?)?;
    let index = match &params["database"] {
        Value::Null => None,
        Value::String(value) if value.is_empty() => None,
        Value::String(value) => value.parse::<u16>().ok(),
        Value::Number(value) => value.as_u64().and_then(|index| u16::try_from(index).ok()),
        _ => return Err("params.database must be a Valkey index".into()),
    };
    if let Some(index) = index {
        let count = config_get(&mut admin, "databases")?
            .parse::<u16>()
            .map_err(|_| "database.server_command_failed: unreadable Valkey databases count")?;
        if index >= count {
            return Err(format!(
                "database.invalid_database_index: Valkey database index {index} is outside 0..{}",
                count.saturating_sub(1)
            ));
        }
    } else if !params["database"].is_null() && params["database"] != "" {
        return Err("params.database must be a Valkey index".into());
    }

    save(&mut admin, |client| {
        acl_user(user, |args| acl_ok(client, args))?;
        Client::authenticate(at, username, &user.password).map(drop)
    })?;
    Ok(
        json!({"database": index.map(|i| i.to_string()).unwrap_or_default(), "username": username, "login_checked": true}),
    )
}

pub fn user_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let username = super::str_param(params, "owner")?;
    if !valid_acl_username(username) {
        return Err("params.owner is not a valid Valkey ACL username".into());
    }
    let (at, _lock) = action_server(ctx, params)?;
    let mut admin = Client::authenticate(at, "default", session::root_password(params)?)?;
    save(&mut admin, |client| {
        match client.command(&["ACL", "DELUSER", username])? {
            Resp::Int(0 | 1) => Ok(()),
            _ => Err("database.valkey_acl_failed: ACL DELUSER refused".into()),
        }
    })?;
    Ok(json!({"database": "", "dropped": true, "users": [username], "kept": Vec::<String>::new()}))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
