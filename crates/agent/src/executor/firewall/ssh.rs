//! The TCP ports `sshd` listens on for others, read from its configuration as `sshd` reads it: `sshd_config`, and only
//! the files that one includes. A file beside them that nothing includes says nothing about SSH.

use std::ffi::{CStr, CString, OsStr};
use std::net::IpAddr;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use super::*;

/// How deep `sshd` follows `Include`.
const INCLUDES: usize = 16;

/// Each port, and what names it.
pub(super) type Ports = BTreeMap<u16, Vec<String>>;

/// One line that decides where `sshd` listens.
#[derive(Debug, PartialEq, Eq)]
enum Directive {
    Port(u16),
    /// `ListenAddress` with a port of its own, or none when it listens on every `Port`.
    Listen(Option<u16>),
    Include(Vec<String>),
    /// What follows counts for some connections only, and `sshd` takes none of the above there.
    Match,
}

/// The words of a line as `sshd` splits it: the keyword up to a blank or one `=`, then the arguments up to a comment.
/// None for a line that it refuses, since a quote never ends.
fn words(line: &str) -> Option<Vec<String>> {
    const BLANK: [char; 4] = [' ', '\t', '\r', '\n'];
    let line = line
        .trim_start_matches(BLANK)
        .trim_end_matches(|c| BLANK.contains(&c) || c == '\u{c}');
    if line.starts_with('#') {
        return Some(Vec::new());
    }
    let (keyword, rest) = match line.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?,
        None => line.split_at(
            line.find(|c| BLANK.contains(&c) || c == '=')
                .unwrap_or(line.len()),
        ),
    };
    let rest = rest.trim_start_matches(BLANK);
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    let mut words = vec![keyword.to_owned()];
    words.extend(arguments(rest)?);
    Some(words)
}

/// OpenSSH's `argv_split`: words end at a blank outside quotes. Quotes group anywhere in a word and are not part of it. A
/// backslash takes a quote, another backslash and, outside quotes, a blank as they are, and stands for itself before
/// anything else.
fn arguments(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&first) = chars.peek() {
        if matches!(first, ' ' | '\t') {
            chars.next();
            continue;
        }
        if first == '#' {
            break;
        }
        let mut word = String::new();
        let mut quote = None;
        while let Some(c) = chars.next_if(|&c| quote.is_some() || !matches!(c, ' ' | '\t')) {
            match (c, quote) {
                ('\\', _) => {
                    let escaped = chars.next_if(|&next| {
                        matches!(next, '\'' | '"' | '\\') || (next == ' ' && quote.is_none())
                    });
                    word.push(escaped.unwrap_or(c));
                }
                ('\'' | '"', None) => quote = Some(c),
                (_, Some(open)) if c == open => quote = None,
                _ => word.push(c),
            }
        }
        if quote.is_some() {
            return None;
        }
        words.push(word);
    }
    Some(words)
}

fn port(text: &str) -> Option<u16> {
    text.parse().ok().filter(|&port| port > 0)
}

fn directive(line: &str) -> Option<Directive> {
    let words = words(line)?;
    let (keyword, values) = words.split_first()?;
    match keyword.to_ascii_lowercase().as_str() {
        "port" => port(values.first()?).map(Directive::Port),
        "listenaddress" => listen(values.first()?).map(Directive::Listen),
        "include" => Some(Directive::Include(values.to_vec())),
        "match" => Some(Directive::Match),
        _ => None,
    }
}

/// `host`, `host:port`, `[address]` or `[address]:port`; an IPv6 address without brackets names no port. None for the
/// node's own loopback, which nobody else reaches, and for a port that is none.
fn listen(address: &str) -> Option<Option<u16>> {
    let (host, own) = match address.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match address.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, Some(port)),
            _ => (address, None),
        },
    };
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback {
        return None;
    }
    own.map_or(Some(None), |own| port(own).map(Some))
}

/// The files an `Include` names, relative to `etc_ssh`, in the order `sshd` reads them. It expands them with `glob(3)`,
/// and so does this.
fn included(etc_ssh: &Path, pattern: &str) -> Vec<PathBuf> {
    let Ok(pattern) = CString::new(etc_ssh.join(pattern).into_os_string().into_vec()) else {
        return Vec::new();
    };
    // SAFETY: `glob_t` is a C struct of counts and pointers, for which zero is the state `glob` starts from.
    let mut found: libc::glob_t = unsafe { std::mem::zeroed() };
    // SAFETY: the pattern ends with a zero byte, there is no callback, and `found` lives until `globfree`.
    let paths = if unsafe { libc::glob(pattern.as_ptr(), 0, None, &raw mut found) } == 0 {
        (0..found.gl_pathc)
            .map(|at| {
                // SAFETY: after success `gl_pathv` holds `gl_pathc` strings that end with a zero byte.
                let path = unsafe { CStr::from_ptr(*found.gl_pathv.add(at)) };
                PathBuf::from(OsStr::from_bytes(path.to_bytes()))
            })
            .collect()
    } else {
        Vec::new()
    };
    // SAFETY: `glob` filled `found`, also when it failed, and nothing borrows from it any more.
    unsafe { libc::globfree(&raw mut found) };
    paths
}

/// What one read of the configuration found.
#[derive(Default)]
struct Found {
    /// The `Port`s.
    ports: Ports,
    /// The ports that a `ListenAddress` names itself.
    own: Ports,
    /// Whether there is any `ListenAddress`, and whether one of them listens on the `Port`s.
    addresses: bool,
    on_ports: bool,
    read: BTreeSet<PathBuf>,
}

fn name(ports: &mut Ports, port: u16, source: &Path) {
    let sources = ports.entry(port).or_default();
    let source = source.display().to_string();
    if !sources.contains(&source) {
        sources.push(source);
    }
}

impl Found {
    fn file<E>(
        &mut self,
        etc_ssh: &Path,
        path: PathBuf,
        depth: usize,
        on_err: &mut impl FnMut(&Path, io::Error) -> Result<(), E>,
    ) -> Result<(), E> {
        if depth > INCLUDES || !self.read.insert(path.clone()) {
            return Ok(());
        }
        // A comment can be in any encoding.
        let text = match fs::read(&path) {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return on_err(&path, err),
        };
        for line in text.lines() {
            match directive(line) {
                Some(Directive::Port(port)) => name(&mut self.ports, port, &path),
                Some(Directive::Listen(own)) => {
                    self.addresses = true;
                    match own {
                        Some(port) => name(&mut self.own, port, &path),
                        None => self.on_ports = true,
                    }
                }
                Some(Directive::Include(patterns)) => {
                    for file in patterns.iter().flat_map(|p| included(etc_ssh, p)) {
                        self.file(etc_ssh, file, depth + 1, on_err)?;
                    }
                }
                Some(Directive::Match) => break,
                // An address of the loopback is one all the same: `sshd` then listens on no other by itself.
                None => {
                    self.addresses |= words(line)
                        .and_then(|words| words.into_iter().next())
                        .is_some_and(|word| word.eq_ignore_ascii_case("listenaddress"));
                }
            }
        }
        Ok(())
    }
}

/// The ports on which others reach `sshd`, with the files that name them. Without a `Port` it is 22.
pub(super) fn listening<E>(
    etc_ssh: &Path,
    mut on_err: impl FnMut(&Path, io::Error) -> Result<(), E>,
) -> Result<Ports, E> {
    let mut found = Found::default();
    found.file(etc_ssh, etc_ssh.join("sshd_config"), 0, &mut on_err)?;
    let mut ports = found.own;
    if found.on_ports || !found.addresses {
        if found.ports.is_empty() {
            found.ports.insert(22, vec!["default".into()]);
        }
        for (port, sources) in found.ports {
            ports.entry(port).or_default().extend(sources);
        }
    }
    Ok(ports)
}

/// The SSH ports of the host floor, with their sources: 22 always, an optional `ORBIT_SSH_PORT`, and those `sshd` listens
/// on.
pub(super) fn floor<E>(
    etc_ssh: &Path,
    declared: Option<u16>,
    on_err: impl FnMut(&Path, io::Error) -> Result<(), E>,
) -> Result<Ports, E> {
    let mut ports = Ports::from([(22, vec!["default".into()])]);
    if let Some(port) = declared.filter(|&p| p > 0) {
        ports.entry(port).or_default().push("ORBIT_SSH_PORT".into());
    }
    for (port, sources) in listening(etc_ssh, on_err)? {
        let known = ports.entry(port).or_default();
        for source in sources {
            if !known.contains(&source) {
                known.push(source);
            }
        }
    }
    Ok(ports)
}

/// The ports of [`floor`], from what can be read.
pub(super) fn floor_ports(etc_ssh: &Path, declared: Option<u16>) -> Vec<u16> {
    let Ok(ports) = floor::<std::convert::Infallible>(etc_ssh, declared, |_, _| Ok(()));
    ports.into_keys().collect()
}

/// The ports an emergency opening admits: those `sshd` listens on, and the one the node's installation declares. The
/// opening goes ahead of an operator's rules, so it takes no port that is not SSH's.
pub(super) fn emergency_ports(etc_ssh: &Path, declared: Option<u16>) -> Vec<u16> {
    let Ok(ports) = listening::<std::convert::Infallible>(etc_ssh, |_, _| Ok(()));
    let ports: BTreeSet<u16> = ports
        .into_keys()
        .chain(declared.filter(|&p| p > 0))
        .collect();
    ports.into_iter().collect()
}

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;
