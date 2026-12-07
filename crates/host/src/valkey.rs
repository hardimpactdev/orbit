//! Typed Valkey RESP client and ACL verification helpers.
//!
//! Ported from Orbit's `apps/agent/crates/host/src/valkey.rs` (`feat/gateway-rust-migration`), without the signed-order
//! and journal plumbing. Connects directly over TCP to a Valkey server's published private endpoint to probe,
//! authenticate, verify ACL entries and read configuration without restarting the server.

use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::Failure;

/// The largest single RESP reply frame this client accepts.
const LIMIT: u64 = 65_536;
/// The longest password accepted for Valkey authentication.
const PASSWORD_MAX: usize = 1024;

/// Checks that a password is non-empty, single-line and within the length bound.
///
/// # Errors
///
/// Returns `host.input_invalid` when the password is empty, too long or contains NUL, CR or LF.
pub fn validate_password(password: &str) -> Result<(), Failure> {
    if password.is_empty() || password.len() > PASSWORD_MAX || password.contains(['\0', '\n', '\r'])
    {
        return Err(Failure::new(
            "host.input_invalid",
            "password must be one non-empty line of at most 1024 bytes",
        ));
    }
    Ok(())
}

/// Tests passwordless `PING` on a fresh TCP connection.
///
/// Returns `Ok(true)` when Valkey answered `-NOAUTH` (password required), `Ok(false)` when it answered `+PONG`
/// (passwordless default user is open).
///
/// # Errors
///
/// Fails with `valkey.request_failed` on connection error, timeout or any reply other than `PONG` or `NOAUTH`.
pub fn probe_endpoint(endpoint: SocketAddr, timeout: Duration) -> Result<bool, Failure> {
    let deadline = Instant::now() + timeout;
    let socket = TcpStream::connect_timeout(&endpoint, timeout).map_err(|_| failed())?;
    probe(socket, deadline)
}

/// Tests passwordless `PING` on an already-open socket within `deadline`.
///
/// # Errors
///
/// Fails with `valkey.request_failed` on I/O error or an unexpected reply.
pub fn probe(socket: TcpStream, deadline: Instant) -> Result<bool, Failure> {
    let mut client = Client {
        socket: BufReader::new(socket),
        deadline,
    };
    match client.command(&["PING"])? {
        Resp::Pong => Ok(false),
        Resp::NoAuth => Ok(true),
        _ => Err(failed()),
    }
}

/// A synchronous, deadline-bounded RESP client for one Valkey connection.
#[derive(Debug)]
pub struct Client {
    socket: BufReader<TcpStream>,
    deadline: Instant,
}

impl Client {
    /// Connects to `endpoint`, authenticates as `user` with `password` and checks `ACL WHOAMI`.
    ///
    /// Suitable for the `default` administrative login or any user allowed to call `ACL WHOAMI`.
    ///
    /// # Errors
    ///
    /// Returns `valkey.authentication_refused` on `WRONGPASS`, or `valkey.request_failed` on I/O or protocol failure.
    pub fn connect_admin(
        endpoint: SocketAddr,
        timeout: Duration,
        user: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        validate_password(password)?;
        let deadline = Instant::now() + timeout;
        let socket = TcpStream::connect_timeout(&endpoint, timeout).map_err(|_| failed())?;
        Self::authenticate(socket, deadline, user, password)
    }

    /// Connects to `endpoint`, authenticates as `user` with `password` and verifies `PING` -> `PONG`.
    ///
    /// Works for restricted application ACL users that may not hold `ACL WHOAMI`.
    ///
    /// # Errors
    ///
    /// Returns `valkey.authentication_refused` on `WRONGPASS`, or `valkey.request_failed` on I/O or protocol failure.
    pub fn connect_user(
        endpoint: SocketAddr,
        timeout: Duration,
        user: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        validate_password(password)?;
        let deadline = Instant::now() + timeout;
        let socket = TcpStream::connect_timeout(&endpoint, timeout).map_err(|_| failed())?;
        Self::authenticate_user(socket, deadline, user, password)
    }

    /// Authenticates on an open socket as `user` and checks `ACL WHOAMI`.
    ///
    /// # Errors
    ///
    /// Returns `valkey.authentication_refused` on `WRONGPASS`, or `valkey.request_failed` on protocol failure.
    pub fn authenticate(
        socket: TcpStream,
        deadline: Instant,
        user: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        let mut client = Self {
            socket: BufReader::new(socket),
            deadline,
        };
        let authentication = client.command(&["AUTH", user, password])?;
        if matches!(authentication, Resp::WrongPassword) {
            return Err(Failure::new(
                "valkey.authentication_refused",
                "the Valkey login was refused",
            ));
        }
        authentication.ok()?;
        let who = client.command(&["ACL", "WHOAMI"])?;
        if who.text()? != user {
            return Err(failed());
        }
        Ok(client)
    }

    /// Authenticates on an open socket as `user` and checks `PING` -> `PONG`.
    ///
    /// # Errors
    ///
    /// Returns `valkey.authentication_refused` on `WRONGPASS`, or `valkey.request_failed` on protocol failure.
    pub fn authenticate_user(
        socket: TcpStream,
        deadline: Instant,
        user: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        let mut client = Self {
            socket: BufReader::new(socket),
            deadline,
        };
        let authentication = client.command(&["AUTH", user, password])?;
        if matches!(authentication, Resp::WrongPassword) {
            return Err(Failure::new(
                "valkey.authentication_refused",
                "the Valkey login was refused",
            ));
        }
        authentication.ok()?;
        if !matches!(client.command(&["PING"])?, Resp::Pong) {
            return Err(failed());
        }
        Ok(client)
    }

    /// Sends one RESP array command and reads one reply within the client's deadline.
    ///
    /// # Errors
    ///
    /// Fails with `valkey.request_failed` on timeout, I/O error or malformed reply. Server error text is never copied
    /// into the failure detail.
    pub fn command(&mut self, args: &[&str]) -> Result<Resp, Failure> {
        let mut request = Zeroizing::new(format!("*{}\r\n", args.len()));
        for arg in args {
            use std::fmt::Write as _;
            write!(request, "${}\r\n{arg}\r\n", arg.len()).map_err(|_| failed())?;
        }
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(failed)?;
        let socket = self.socket.get_mut();
        socket.set_write_timeout(Some(left)).map_err(|_| failed())?;
        socket.write_all(request.as_bytes()).map_err(|_| failed())?;
        let reader = DeadlineRead {
            inner: &mut self.socket,
            deadline: self.deadline,
        };
        response(&mut reader.take(LIMIT), 0)
    }
}

struct DeadlineRead<'a> {
    inner: &'a mut BufReader<TcpStream>,
    deadline: Instant,
}

impl Read for DeadlineRead<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or(std::io::ErrorKind::TimedOut)?;
        self.inner.get_ref().set_read_timeout(Some(left))?;
        self.inner.read(bytes)
    }
}

/// One typed RESP reply frame.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resp {
    /// Simple string `+PONG`.
    Pong,
    /// Error starting with `NOAUTH `.
    NoAuth,
    /// Error for unsupported `ACL LOAD`.
    UnsupportedAclLoad,
    /// Error starting with `WRONGPASS `.
    WrongPassword,
    /// Any other server error (message intentionally dropped so server text never leaks).
    CommandError,
    /// Simple or bulk string text.
    Text(String),
    /// RESP integer.
    Integer(i64),
    /// RESP array.
    Array(Vec<Resp>),
}

impl Resp {
    /// Returns the string text of a `Text` or `Pong` reply.
    ///
    /// # Errors
    ///
    /// Returns `valkey.request_failed` for any other reply variant.
    pub fn text(&self) -> Result<&str, Failure> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Pong => Ok("PONG"),
            _ => Err(failed()),
        }
    }

    /// Returns the integer value of an `Integer` reply.
    ///
    /// # Errors
    ///
    /// Returns `valkey.request_failed` for any other reply variant.
    pub fn integer(&self) -> Result<i64, Failure> {
        match self {
            Self::Integer(value) => Ok(*value),
            _ => Err(failed()),
        }
    }

    /// Consumes an `Array` reply into its elements.
    ///
    /// # Errors
    ///
    /// Returns `valkey.request_failed` for any other reply variant.
    pub fn array(self) -> Result<Vec<Self>, Failure> {
        match self {
            Self::Array(values) => Ok(values),
            _ => Err(failed()),
        }
    }

    /// Borrows the elements of an `Array` reply.
    ///
    /// # Errors
    ///
    /// Returns `valkey.request_failed` for any other reply variant.
    pub fn as_array(&self) -> Result<&[Self], Failure> {
        match self {
            Self::Array(values) => Ok(values),
            _ => Err(failed()),
        }
    }

    /// Requires a `+OK` reply.
    ///
    /// # Errors
    ///
    /// Returns `valkey.request_failed` for any other reply.
    pub fn ok(&self) -> Result<(), Failure> {
        if self.text()? == "OK" {
            Ok(())
        } else {
            Err(failed())
        }
    }
}

/// Extracts the single value for `key` from a `CONFIG GET <key>` two-element RESP array.
///
/// # Errors
///
/// Returns `valkey.request_failed` when the array does not match `[key, value]`.
pub fn config_value<'a>(values: &'a [Resp], key: &str) -> Result<&'a str, Failure> {
    match values {
        [name, value] if name.text()? == key => value.text(),
        _ => Err(failed()),
    }
}

/// Extracts the `flags` and `passwords` arrays from an `ACL GETUSER` reply.
///
/// # Errors
///
/// Returns `valkey.request_failed` when either field is missing, repeated or malformed.
pub fn acl_fields(fields: &[Resp]) -> Result<(&[Resp], &[Resp]), Failure> {
    let mut flags = None;
    let mut passwords = None;
    let (pairs, remainder) = fields.as_chunks::<2>();
    for pair in pairs {
        match pair[0].text()? {
            "flags" if flags.is_none() => flags = Some(pair[1].as_array()?),
            "passwords" if passwords.is_none() => passwords = Some(pair[1].as_array()?),
            "flags" | "passwords" => return Err(failed()),
            _ => {}
        }
    }
    if !remainder.is_empty() {
        return Err(failed());
    }
    flags.zip(passwords).ok_or_else(failed)
}

/// Whether `values` contains a text entry equal to `value`.
pub fn has_text(values: &[Resp], value: &str) -> bool {
    values
        .iter()
        .any(|entry| entry.text().is_ok_and(|entry| entry == value))
}

/// Whether `flags` and `passwords` from `ACL GETUSER` represent an active user protected by `hash`.
///
/// # Errors
///
/// Returns `valkey.request_failed` when a password entry is not text.
pub fn closed_password(flags: &[Resp], passwords: &[Resp], hash: &str) -> Result<bool, Failure> {
    Ok(has_text(flags, "on")
        && !has_text(flags, "nopass")
        && matches!(passwords, [password] if password.text()? == hash))
}

/// Whether `sessions` (the text of `CLIENT LIST`) has only `own_id` using the `default` user.
pub fn is_drained(sessions: &str, own_id: i64) -> bool {
    let mut seen_self = false;
    for line in sessions.lines() {
        let fields = line.split_ascii_whitespace();
        let user = fields.clone().find_map(|field| field.strip_prefix("user="));
        let id = fields
            .clone()
            .find_map(|field| field.strip_prefix("id="))
            .and_then(|id| id.parse::<i64>().ok());
        match (user, id) {
            (Some("default"), Some(id)) if id == own_id && !seen_self => seen_self = true,
            (Some(user), Some(id)) if user != "default" && id != own_id => {}
            _ => return false,
        }
    }
    seen_self
}

/// Whether `path` is a canonical absolute ACL file path with safe path components.
pub fn acl_path(path: &str) -> bool {
    path.len() <= 4096
        && path.strip_prefix('/').is_some_and(|suffix| {
            suffix.split('/').all(|part| {
                !part.is_empty()
                    && part.len() <= 255
                    && !matches!(part, "." | "..")
                    && part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
        })
}

/// Whether `text` (an ACL file) has exactly one `user default` line matching `hash` (`None` means `nopass`).
pub fn saved_user(text: &str, hash: Option<&str>) -> bool {
    let mut entries = text.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some("user") && fields.next() == Some("default")).then_some(fields)
    });
    let Some(fields) = entries.next() else {
        return false;
    };
    let mut hashes = fields.clone().filter_map(|field| field.strip_prefix('#'));
    let password_matches = hashes.next() == hash
        && hashes.next().is_none()
        && fields.clone().any(|field| field == "nopass") == hash.is_none();
    password_matches
        && fields.clone().any(|field| field == "on")
        && !fields.clone().any(|field| {
            matches!(field, "off" | "reset" | "resetpass") || field.starts_with(['>', '<', '!'])
        })
        && entries.next().is_none()
}

/// Replaces the password of the `default` user in an ACL file while keeping its rules and all other users.
///
/// # Errors
///
/// Returns `valkey.request_failed` when `saved` does not contain exactly one clean `user default` entry.
pub fn replace_default_password(saved: &str, hash: &str) -> Result<String, Failure> {
    let mut matches = 0;
    let mut output = String::new();
    for line in saved.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("user") || fields.next() != Some("default") {
            output.push_str(line);
        } else {
            matches += 1;
            output.push_str("user default on #");
            output.push_str(hash);
            for field in fields {
                if matches!(field, "reset" | "resetpass") || field.starts_with(['>', '<', '!']) {
                    return Err(failed());
                }
                if !matches!(field, "on" | "off" | "nopass") && !field.starts_with('#') {
                    output.push(' ');
                    output.push_str(field);
                }
            }
        }
        output.push('\n');
    }
    if matches != 1 {
        return Err(failed());
    }
    Ok(output)
}

fn response(reader: &mut impl Read, depth: u8) -> Result<Resp, Failure> {
    if depth > 4 {
        return Err(failed());
    }
    let mut marker = [0];
    reader.read_exact(&mut marker).map_err(|_| failed())?;
    let mut line = String::new();
    BufReader::with_capacity(1, &mut *reader)
        .take(256)
        .read_line(&mut line)
        .map_err(|_| failed())?;
    let line = line.strip_suffix("\r\n").ok_or_else(failed)?;
    match marker[0] {
        b'+' if line == "PONG" => Ok(Resp::Pong),
        b'+' => Ok(Resp::Text(line.to_owned())),
        b'-' if line.starts_with("NOAUTH ") => Ok(Resp::NoAuth),
        b'-' if line
            .starts_with("ERR Unknown subcommand or wrong number of arguments for 'LOAD'") =>
        {
            Ok(Resp::UnsupportedAclLoad)
        }
        b'-' if line.starts_with("WRONGPASS ") => Ok(Resp::WrongPassword),
        b'-' => Ok(Resp::CommandError),
        b':' => line.parse().map(Resp::Integer).map_err(|_| failed()),
        b'$' => {
            let size = line
                .parse::<u64>()
                .ok()
                .filter(|size| *size < LIMIT)
                .ok_or_else(failed)?;
            let size = usize::try_from(size).map_err(|_| failed())?;
            let mut raw = vec![0; size + 2];
            reader.read_exact(&mut raw).map_err(|_| failed())?;
            if !raw.ends_with(b"\r\n") {
                return Err(failed());
            }
            raw.truncate(size);
            String::from_utf8(raw).map(Resp::Text).map_err(|_| failed())
        }
        b'*' => {
            let size = line
                .parse::<usize>()
                .ok()
                .filter(|size| *size <= 1024)
                .ok_or_else(failed)?;
            (0..size)
                .map(|_| response(reader, depth + 1))
                .collect::<Result<_, _>>()
                .map(Resp::Array)
        }
        _ => Err(failed()),
    }
}

fn failed() -> Failure {
    Failure::new("valkey.request_failed", "the guarded Valkey request failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn published_probe_sends_only_ping_and_requires_a_definitive_reply() {
        for (reply, expected) in [
            ("+PONG\r\n", Some(false)),
            ("-NOAUTH Authentication required.\r\n", Some(true)),
            ("-NOPERM permission denied\r\n", None),
            ("-NOAUTHENTICATION unexpected\r\n", None),
            ("$4\r\nPONG\r\n", None),
            ("", None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let socket = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().expect("accept");
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("timeout");
                let mut ping = [0; 14];
                socket.read_exact(&mut ping).expect("read ping");
                assert_eq!(&ping, b"*1\r\n$4\r\nPING\r\n");
                socket.write_all(reply.as_bytes()).expect("write reply");
            });
            assert_eq!(
                probe(socket, Instant::now() + Duration::from_secs(2)).ok(),
                expected
            );
            server.join().expect("server");
        }
    }

    #[test]
    fn authenticate_user_verifies_auth_and_ping_without_acl_whoami() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).expect("read auth");
            assert_eq!(
                &buf[..n],
                b"*3\r\n$4\r\nAUTH\r\n$6\r\nhauzer\r\n$6\r\nsecret\r\n"
            );
            s.write_all(b"+OK\r\n").expect("ok");
            let n = s.read(&mut buf).expect("read ping");
            assert_eq!(&buf[..n], b"*1\r\n$4\r\nPING\r\n");
            s.write_all(b"+PONG\r\n").expect("pong");
        });
        let client = Client::connect_user(addr, Duration::from_secs(2), "hauzer", "secret");
        assert!(client.is_ok());
        server.join().expect("server");
    }

    #[test]
    fn authenticate_user_rejects_wrongpass() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 64];
            let _ = s.read(&mut buf);
            s.write_all(b"-WRONGPASS invalid username-password pair\r\n")
                .expect("wrongpass");
        });
        let err = Client::connect_user(addr, Duration::from_secs(2), "hauzer", "wrong")
            .expect_err("wrong password must fail");
        assert_eq!(err.code, "valkey.authentication_refused");
        server.join().expect("server");
    }

    #[test]
    fn config_is_one_typed_key() {
        let wire = b"*2\r\n$9\r\ndatabases\r\n$2\r\n16\r\n";
        let reply = response(&mut wire.as_slice(), 0)
            .expect("RESP")
            .array()
            .expect("array");
        assert_eq!(
            config_value(&reply, "databases").expect("database count"),
            "16"
        );
        assert!(config_value(&reply, "aclfile").is_err());
    }

    #[test]
    fn failure_does_not_repeat_server_text() {
        let reply = response(&mut b"-ERR sensitive inline credential\r\n".as_slice(), 0)
            .expect("typed command error");
        assert!(matches!(reply, Resp::CommandError));
        for error in [
            reply.text().expect_err("command error has no text"),
            reply.ok().expect_err("command failed"),
        ] {
            assert_eq!(error.code, "valkey.request_failed");
            assert_eq!(error.detail, "the guarded Valkey request failed");
        }
        assert!(response(&mut b"$65536\r\n".as_slice(), 0).is_err());
    }

    #[test]
    fn drain_guard_requires_exactly_one_default_session() {
        let own = "id=4 name= user=default\nid=7 name= user=app";
        assert!(is_drained(own, 4));
        assert!(!is_drained(&format!("{own}\nid=8 user=default"), 4));
        assert!(!is_drained("id=4 name=user=default", 4));
        assert!(!is_drained("id=7 user=app", 4));
    }

    #[test]
    fn persistence_requires_one_closed_default_entry() {
        let saved = "user default on #wanted ~* +@all\nuser sibling on #other ~test*";
        assert!(saved_user(saved, Some("wanted")));
        assert!(!saved_user(saved, Some("other")));
        assert!(!saved_user(
            "user default on nopass #wanted",
            Some("wanted")
        ));
        assert!(!saved_user(
            "user default on #wanted #other",
            Some("wanted")
        ));
        assert!(!saved_user(
            &format!("{saved}\nuser default on #wanted"),
            Some("wanted")
        ));
        assert!(saved_user("user default on nopass ~* +@all", None));
        assert!(!saved_user("user default on nopass >credential", None));
        assert!(acl_path("/data/users.acl"));
        assert!(!acl_path("/data/../users.acl"));
        assert!(!acl_path("/data//users.acl"));
    }

    #[test]
    fn repair_keeps_the_default_rules_and_other_users() {
        let saved = "user default on nopass ~* &* +@all\nuser sibling on #other ~test*";
        let fixed = replace_default_password(saved, "wanted").expect("replace");
        assert_eq!(
            fixed,
            "user default on #wanted ~* &* +@all\nuser sibling on #other ~test*\n"
        );
        assert!(saved_user(&fixed, Some("wanted")));
        assert!(replace_default_password("user sibling on #other", "wanted").is_err());
    }

    #[test]
    fn live_acl_requires_both_flags_and_passwords() {
        let wire = b"*4\r\n$5\r\nflags\r\n*2\r\n+on\r\n+nopass\r\n$9\r\npasswords\r\n*0\r\n";
        let reply = response(&mut wire.as_slice(), 0)
            .expect("RESP")
            .array()
            .expect("array");
        let (flags, passwords) = acl_fields(&reply).expect("an ACL entry");
        assert_eq!(flags.len(), 2);
        assert_eq!(passwords, []);
        assert!(acl_fields(&reply[..2]).is_err());
    }
}
