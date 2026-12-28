//! The TCP ports `sshd` is configured to listen on, read from its files as `sshd` reads them: `Port`, a `ListenAddress`
//! that names its own port, and `Include`.

use std::collections::VecDeque;

use super::*;

/// How deep `sshd` follows `Include`.
const INCLUDES: usize = 16;

/// One line that says something about the ports.
#[derive(Debug, PartialEq, Eq)]
enum Directive {
    Port(u16),
    Include(Vec<String>),
}

fn directive(line: &str) -> Option<Directive> {
    let line = line.split('#').next()?.trim();
    let (keyword, rest) = line.split_once(|c: char| c.is_whitespace() || c == '=')?;
    // `Port 22`, `Port=22` and `Port = 22` are one directive.
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
    let mut values = rest.split_whitespace().map(|value| value.trim_matches('"'));
    let port = |text: &str| text.parse().ok().filter(|&port| port > 0);
    match keyword.to_ascii_lowercase().as_str() {
        "port" => port(values.next()?).map(Directive::Port),
        "listenaddress" => port(own_port(values.next()?)?).map(Directive::Port),
        "include" => Some(Directive::Include(values.map(str::to_owned).collect())),
        _ => None,
    }
}

/// The port of `host:port` or `[address]:port`. An address alone listens on the `Port`s, and an IPv6 address without
/// brackets names none.
fn own_port(address: &str) -> Option<&str> {
    match address.strip_prefix('[') {
        Some(bracketed) => bracketed.split_once("]:").map(|(_, port)| port),
        None => address
            .split_once(':')
            .map(|(_, port)| port)
            .filter(|port| !port.contains(':')),
    }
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

/// Reads SSH ports and their sources from `etc_ssh/sshd_config`, `etc_ssh/sshd_config.d/*.conf`, the files they include,
/// and an optional `ORBIT_SSH_PORT` value, always including port 22.
pub(super) fn collect_ssh_ports<E>(
    etc_ssh: &Path,
    ssh_port_env: Option<u16>,
    mut on_err: impl FnMut(&Path, io::Error) -> Result<(), E>,
) -> Result<BTreeMap<u16, Vec<String>>, E> {
    let mut ports: BTreeMap<u16, Vec<String>> = BTreeMap::from([(22, vec!["default".into()])]);
    if let Some(port) = ssh_port_env.filter(|&p| p > 0) {
        ports.entry(port).or_default().push("ORBIT_SSH_PORT".into());
    }
    let mut files = VecDeque::from([(etc_ssh.join("sshd_config"), 0)]);
    let drop_in = etc_ssh.join("sshd_config.d");
    match fs::read_dir(&drop_in) {
        Ok(_) => files.extend(
            included(etc_ssh, "sshd_config.d/*.conf")
                .into_iter()
                .map(|path| (path, 1)),
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => on_err(&drop_in, err)?,
    }
    let mut read = BTreeSet::new();
    while let Some((path, depth)) = files.pop_front() {
        if !read.insert(path.clone()) {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                on_err(&path, err)?;
                continue;
            }
        };
        for found in text.lines().filter_map(directive) {
            match found {
                Directive::Port(port) => {
                    let sources = ports.entry(port).or_default();
                    let source = path.display().to_string();
                    if !sources.contains(&source) {
                        sources.push(source);
                    }
                }
                Directive::Include(patterns) if depth < INCLUDES => files.extend(
                    patterns
                        .iter()
                        .flat_map(|pattern| included(etc_ssh, pattern))
                        .map(|path| (path, depth + 1)),
                ),
                Directive::Include(_) => {}
            }
        }
    }
    Ok(ports)
}

/// [`collect_ssh_ports`] without the sources, from what can be read.
pub(super) fn ssh_ports_from_disk(etc_ssh: &Path, ssh_port_env: Option<u16>) -> Vec<u16> {
    let Ok(ports) =
        collect_ssh_ports::<std::convert::Infallible>(etc_ssh, ssh_port_env, |_, _| Ok(()));
    ports.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_come_from_port_and_from_a_listen_address_that_names_one() {
        let ports = |config: &str| -> Vec<u16> {
            config
                .lines()
                .filter_map(directive)
                .map(|found| match found {
                    Directive::Port(port) => port,
                    Directive::Include(_) => panic!("{found:?}"),
                })
                .collect()
        };
        assert_eq!(
            ports(
                "# Port 9999\nPort 2222\n  port   2200 # custom\nPort=2201\nPort = \"2202\"\n\
                 PermitRootLogin no\nPort 0\nPort invalid\nPort"
            ),
            [2222, 2200, 2201, 2202]
        );
        assert_eq!(
            ports(
                "ListenAddress 0.0.0.0:2222\nlistenaddress [::]:2223\nListenAddress [2001:db8::1]:2224 rdomain x\n\
                 ListenAddress ssh.example:2225\nListenAddress=192.0.2.1:2226\n\
                 ListenAddress 0.0.0.0\nListenAddress ::\nListenAddress 2001:db8::1\nListenAddress [::1]\n\
                 ListenAddress 0.0.0.0:0"
            ),
            [2222, 2223, 2224, 2225, 2226]
        );
    }

    #[test]
    fn included_files_count_once_and_a_loop_ends() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "sshd_config",
            &format!(
                "Include site/*/ssh-?.conf {}/absolute missing/*\nInclude sshd_config\nInclude class/[0-8]?-[!x].conf\n",
                dir.path().display()
            ),
        );
        write("site/a/ssh-1.conf", "ListenAddress 0.0.0.0:2301\n");
        write("site/b/ssh-2.conf", "Port 2302\nInclude nested\n");
        write("site/b/ssh-22.conf", "Port 2399\n");
        write("site/b/.ssh-3.conf", "Port 2398\n");
        write("nested", "Port 2303\n");
        write("absolute", "Port 2304\n");
        write("class/10-a.conf", "Port 2307\n");
        write("class/90-a.conf", "Port 2396\n");
        write("class/10-x.conf", "Port 2395\n");
        write("sshd_config.d/10-port.conf", "Port 2305\n");
        write("sshd_config.d/ignored", "Port 2397\n");
        assert_eq!(
            ssh_ports_from_disk(dir.path(), Some(2306)),
            [22, 2301, 2302, 2303, 2304, 2305, 2306, 2307]
        );
    }
}
