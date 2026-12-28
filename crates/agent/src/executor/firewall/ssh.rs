//! The TCP ports `sshd` listens on for others, read from its configuration as `sshd` reads it: `sshd_config`, and only
//! the files that one includes. A file beside them that nothing includes says nothing about SSH.

use std::net::IpAddr;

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

/// The words of a line as `sshd` splits it: at blanks and at the `=` after the keyword, with quotes kept together, up to
/// a comment.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = line.trim_start();
    while let Some(first) = rest.chars().next() {
        if first == '#' {
            break;
        }
        let (word, after) = if matches!(first, '"' | '\'') {
            rest[1..].split_once(first).unwrap_or((&rest[1..], ""))
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || (c == '=' && words.is_empty()))
                .unwrap_or(rest.len());
            rest.split_at(end)
        };
        words.push(word.to_owned());
        rest = after.trim_start();
        if words.len() == 1 {
            rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
        }
    }
    words
}

fn port(text: &str) -> Option<u16> {
    text.parse().ok().filter(|&port| port > 0)
}

fn directive(line: &str) -> Option<Directive> {
    let words = words(line);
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

/// Whether `name` matches `pattern` as `sshd` matches it: `*` stands for any text, `?` for one character and `[...]` for
/// one of its characters.
fn matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern, name) {
        ([], []) => true,
        ([b'*', rest @ ..], _) => {
            matches(rest, name) || (!name.is_empty() && matches(pattern, &name[1..]))
        }
        ([b'?', rest @ ..], [_, name @ ..]) => matches(rest, name),
        ([b'[', class @ ..], [one, name @ ..]) => match one_of(class, *one) {
            Some((found, rest)) => found && matches(rest, name),
            None => *one == b'[' && matches(class, name),
        },
        ([a, rest @ ..], [b, name @ ..]) => a == b && matches(rest, name),
        _ => false,
    }
}

/// Whether the class that starts after its `[` holds `one`, and what follows it. None when it never ends.
fn one_of(class: &[u8], one: u8) -> Option<(bool, &[u8])> {
    let (negated, class) = match class {
        [b'!' | b'^', class @ ..] => (true, class),
        class => (false, class),
    };
    // A `]` that comes first is one of the characters.
    let end = 1 + class.iter().skip(1).position(|&byte| byte == b']')?;
    let (mut set, rest) = (&class[..end], &class[end + 1..]);
    let mut found = false;
    while let [first, after @ ..] = set {
        if let [b'-', last, after @ ..] = after {
            found |= (*first..=*last).contains(&one);
            set = after;
        } else {
            found |= *first == one;
            set = after;
        }
    }
    Some((found != negated, rest))
}

/// The files an `Include` names, relative to `etc_ssh`, in the order `sshd` reads them.
fn included(etc_ssh: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut found = vec![if pattern.starts_with('/') {
        PathBuf::from("/")
    } else {
        etc_ssh.to_owned()
    }];
    for part in pattern.split('/').filter(|part| !part.is_empty()) {
        if !part.contains(['*', '?', '[']) {
            found.iter_mut().for_each(|path| path.push(part));
            continue;
        }
        found = found
            .iter()
            .filter_map(|folder| fs::read_dir(folder).ok())
            .flat_map(|entries| {
                let mut paths: Vec<_> = entries
                    .flatten()
                    .filter(|entry| {
                        let name = entry.file_name();
                        let name = name.as_encoded_bytes();
                        // As in a shell, a hidden file has to be named.
                        !name.starts_with(b".") && matches(part.as_bytes(), name)
                    })
                    .map(|entry| entry.path())
                    .collect();
                paths.sort();
                paths
            })
            .collect();
    }
    found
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
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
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
                        .first()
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
