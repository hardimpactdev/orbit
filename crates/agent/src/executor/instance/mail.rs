//! Development mail in an Instance container: the mail path to a Mailpit ([`super::mail_target`]) and the stock `.env` mailer line.
//!
//! Ported from Orbit (hardimpactdev/orbit `main`):
//!
//! - The mail path is Orbit's two loopback socket proxies (`DevelopmentMail::units`): `<prefix>-mail-1025.socket` and
//!   `<prefix>-mail-2525.socket` listen on the container's `127.0.0.1`, and their `systemd-socket-proxyd` services
//!   forward to Mailpit's SMTP, over WireGuard when the fleet's runs on another node. [`proxy`] refuses a unit Orbit did not write
//!   (`mail_unit_conflict`) or a port another program holds
//!   (`mail_port_in_use`), records the units it must activate before it writes one (so a run cut short activates them
//!   next time), then writes, reloads, restarts the changed services and enables or starts the sockets.
//! - The mailer rule changes only the exact stock line `MAIL_MAILER=log` (bare, double- or single-quoted) to `smtp`.
//!   Any other mailer, a second `MAIL_MAILER`, or an ambiguous preceding line leaves the file as written
//!   ([`mailer_line`]).
//!
//! Left out: Orbit's staged `.env` publication that also kept ACLs and xattrs (the file is written through Incus with
//! its owner and mode, as `instance.connection_environment` writes it). The Incus NIC guard ACL admits exactly the target
//! in use.

use std::path::{Component, Path, PathBuf};

pub(super) use orbit_proto::DevelopmentMail as Mail;
use orbit_proto::{ActionError, MailTarget};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::incus::{self, exec, push_file};

/// The container ports the proxies listen on: Laravel's stock `MAIL_PORT` (2525) and Mailpit's own (1025).
pub const PORTS: [u16; 2] = [1025, 2525];
/// The first line of every unit Orbit writes for development mail.
pub const MARKER: &str = "# Managed by Orbit: development mail.\n";
const PROXYD: &str = "/usr/lib/systemd/systemd-socket-proxyd";
/// Where the links are that start the sockets at boot.
pub const WANTS: &str = "/etc/systemd/system/sockets.target.wants";

/// `<prefix>-mail-<port>`.
pub fn unit_base(prefix: &str, port: u16) -> String {
    format!("{prefix}-mail-{port}")
}

/// The socket and service of each port, as `(name, content)`: Orbit's `DevelopmentMail::units` with the agent's prefix.
pub fn units(prefix: &str, smtp: MailTarget) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for port in PORTS {
        let name = unit_base(prefix, port);
        files.push((
            format!("{name}.socket"),
            format!(
                "{MARKER}[Unit]\nDescription=Orbit development SMTP {port}\n[Socket]\nListenStream=127.0.0.1:{port}\n\
                 [Install]\nWantedBy=sockets.target\n"
            ),
        ));
        files.push((
            format!("{name}.service"),
            format!(
                "{MARKER}[Unit]\nDescription=Orbit development SMTP proxy {port}\nAfter=network.target\n[Service]\n\
                 ExecStart={PROXYD} {smtp}\nRestart=on-failure\nNoNewPrivileges=yes\n"
            ),
        ));
    }
    files
}

fn sockets(prefix: &str) -> Vec<String> {
    PORTS
        .iter()
        .map(|p| format!("{}.socket", unit_base(prefix, *p)))
        .collect()
}

/// The sockets and services of both ports.
fn all_units(prefix: &str) -> Vec<String> {
    PORTS
        .iter()
        .flat_map(|p| {
            let base = unit_base(prefix, *p);
            [format!("{base}.socket"), format!("{base}.service")]
        })
        .collect()
}

/// `systemctl show` of several units, by `Id`.
pub fn parse_show(
    output: &str,
) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> {
    output
        .trim()
        .split("\n\n")
        .filter_map(|block| {
            let row: std::collections::BTreeMap<String, String> = block
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            row.get("Id").cloned().map(|id| (id, row))
        })
        .collect()
}

type Rows = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

fn row<'a>(rows: &'a Rows, unit: &str, key: &str) -> Option<&'a str> {
    rows.get(unit).and_then(|r| r.get(key)).map(String::as_str)
}

/// The socket is active and listens on its port.
fn listens(rows: &Rows, prefix: &str, port: u16) -> bool {
    let socket = format!("{}.socket", unit_base(prefix, port));
    row(rows, &socket, "ActiveState") == Some("active")
        && row(rows, &socket, "Listen") == Some(&format!("127.0.0.1:{port} (Stream)"))
}

/// The proxy service runs. Once a connection started it, it holds the listening port too, even after its socket stops.
fn proxy_runs(rows: &Rows, prefix: &str, port: u16) -> bool {
    row(
        rows,
        &format!("{}.service", unit_base(prefix, port)),
        "ActiveState",
    ) == Some("active")
}

/// Orbit holds the port: its socket listens, or its proxy service runs with the port.
pub fn owns_listener(rows: &Rows, prefix: &str, port: u16) -> bool {
    listens(rows, prefix, port) || proxy_runs(rows, prefix, port)
}

/// The socket listens and is enabled.
pub fn ready(rows: &Rows, prefix: &str, port: u16) -> bool {
    listens(rows, prefix, port)
        && row(
            rows,
            &format!("{}.socket", unit_base(prefix, port)),
            "UnitFileState",
        ) == Some("enabled")
}

/// Whether an enablement link with this target names `/etc/systemd/system/<name>`, as systemd reads an absolute or a
/// relative link.
pub fn names_unit(target: &str, name: &str) -> bool {
    let joined = Path::new(WANTS).join(target);
    let mut normal = PathBuf::from("/");
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                normal.pop();
            }
            Component::Normal(p) => normal.push(p),
            _ => {}
        }
    }
    normal == Path::new("/etc/systemd/system").join(name)
}

/// Whether systemd reads `unit` from Orbit's file: loaded from `/etc/systemd/system/<unit>` with no drop-in of its own,
/// or not found yet (the branch's `owned_fragment`: a drop-in for the unit or another fragment is a unit Orbit did not
/// write). Type-wide drop-ins (`service.d/`, `socket.d/`) apply to every unit, such as the one Incus adds to every
/// service in a container; a type-wide change of a socket's address shows in its `Listen` instead ([`ready`]).
pub fn owned_fragment(rows: &Rows, unit: &str) -> bool {
    let own = format!("/{unit}.d/");
    let drop_ins = row(rows, unit, "DropInPaths").unwrap_or_default();
    let fragment = row(rows, unit, "FragmentPath").unwrap_or_default();
    !drop_ins.split_whitespace().any(|p| p.contains(&own))
        && match row(rows, unit, "LoadState") {
            Some("loaded") => fragment == format!("/etc/systemd/system/{unit}"),
            Some("not-found") | None => fragment.is_empty(),
            _ => false,
        }
}

/// What the socket's `sockets.target.wants` entry is.
#[derive(Debug, PartialEq, Eq)]
pub enum Enablement {
    Linked,
    Absent,
    /// A link to another file, or something that is not a link: Orbit did not make it.
    Foreign,
}

/// Reads the probe's answer: `absent`, `other`, or `link:<target>`.
pub fn enablement(found: &str, socket: &str) -> Enablement {
    match found.strip_prefix("link:") {
        Some(target) if names_unit(target, socket) => Enablement::Linked,
        _ if found == "absent" => Enablement::Absent,
        _ => Enablement::Foreign,
    }
}

/// A listening port in `ss -H -ltn` output that no Orbit socket owns.
pub fn port_in_use(ss: &str, rows: &Rows, prefix: &str) -> bool {
    ss.lines().any(|line| {
        let local = line.split_whitespace().nth(3).unwrap_or_default();
        let port = local.rsplit(':').next().unwrap_or_default();
        PORTS
            .iter()
            .any(|p| port == p.to_string() && !owns_listener(rows, prefix, *p))
    })
}

/// The node's record of the units a run must still activate, written before the first unit write.
fn pending(state: &str, id: u64) -> PathBuf {
    PathBuf::from(format!("{state}/mail/{id}/activation.json"))
}

/// Whether a run of [`proxy`] was cut off after it wrote units: they may name a target the running proxies do not use.
pub fn unfinished(state: &str, id: u64) -> bool {
    pending(state, id).exists()
}

/// The ports a first installation took: no unit was there before, and no proxy there ever greeted.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct First {
    ports: Vec<u16>,
    /// Those whose socket had its boot link already, without the unit: [`give_back`] leaves it.
    linked: Vec<u16>,
}

/// The node's record of [`First`].
fn first(state: &str, id: u64) -> PathBuf {
    PathBuf::from(format!("{state}/mail/{id}/first.json"))
}

fn first_installed(state: &str, id: u64) -> First {
    std::fs::read(first(state, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Where an Instance's mail units and the agent's record of them are.
pub struct Place<'a> {
    pub prefix: &'a str,
    /// The agent's state folder.
    pub state: &'a str,
    pub instance_id: u64,
}

/// Where systemd reads the units Orbit writes.
const UNITS: &str = "/etc/systemd/system";

/// Prints `<port> free` or `<port> linked` for each port without a unit file. One whose boot entry leads to another
/// file is not Orbit's to take, as [`Enablement::Foreign`] says.
const CLAIM: &str = r#"
set -eu
dir=$1 prefix=$2; shift 2
for port in "$@"; do
    base="$prefix-mail-$port"
    entry="$dir/sockets.target.wants/$base.socket"
    found=free
    if [ -L "$entry" ]; then
        case $(readlink -- "$entry") in
            "../$base.socket" | "/etc/systemd/system/$base.socket") found=linked ;;
            *) continue ;;
        esac
    elif [ -e "$entry" ]; then continue
    fi
    for unit in "$base.socket" "$base.service"; do
        if [ -e "$dir/$unit" ] || [ -L "$dir/$unit" ]; then continue 2; fi
    done
    printf '%s %s\n' "$port" "$found"
done
"#;

/// Removes Orbit's units of the ports, each after it stopped, and the boot link of a socket among them. The arguments
/// before the ports: the ports whose link stays, as ` 1025 2525 `. A link goes first and only with its unit file there,
/// which [`proxy`] wrote before systemd made the link: a run cut off here leaves what the next one needs.
const GIVE_BACK: &str = r#"
set -eu
dir=$1 prefix=$2 marker=$3 linked=$4; shift 4
removed=
for port in "$@"; do
    base="$prefix-mail-$port"
    for unit in "$base.socket" "$base.service"; do
        if [ -L "$dir/$unit" ]; then continue 2; fi
        if [ -e "$dir/$unit" ] && [ "$(head -n 1 -- "$dir/$unit")" != "$marker" ]; then continue 2; fi
    done
    link="$base.socket"
    entry="$dir/sockets.target.wants/$link"
    if [ -e "$dir/$link" ] && [ -L "$entry" ]; then
        case "$linked" in
            *" $port "*) ;;
            *)
                case $(readlink -- "$entry") in
                    "../$link" | "/etc/systemd/system/$link")
                        rm -f -- "${dir:?}/sockets.target.wants/${link:?}" ;;
                esac
                ;;
        esac
    fi
    for unit in "$base.socket" "$base.service"; do
        if [ -e "$dir/$unit" ]; then
            systemctl stop -- "$unit"
            rm -f -- "${dir:?}/${unit:?}"
            removed=1
        fi
    done
done
if [ -n "$removed" ]; then systemctl daemon-reload; fi
"#;

/// Records the ports of the running container that have no unit yet, before [`proxy`] installs there: [`give_back`]
/// takes them again. Ports an earlier run recorded stay on record as it found them, as nothing there ever greeted.
pub fn claim(project: &str, name: &str, t: &Place) -> Result<(), String> {
    claim_with(t, |argv| exec(project, name, 120, argv))
}

fn claim_with(
    t: &Place,
    run: impl FnOnce(&[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let found = run(&argv(CLAIM, &[UNITS, t.prefix], &strings(&PORTS)))?;
    let mut record = first_installed(t.state, t.instance_id);
    for (port, entry) in found.lines().filter_map(|line| line.split_once(' ')) {
        let Ok(port) = port.parse() else { continue };
        if !record.ports.contains(&port) {
            record.ports.push(port);
            if entry == "linked" {
                record.linked.push(port);
            }
        }
    }
    if record.ports.is_empty() {
        return Ok(());
    }
    write_record(&first(t.state, t.instance_id), &record)
}

/// The proxies greeted: the ports are the Instance's from now on.
pub fn keep(state: &str, id: u64) -> Result<(), String> {
    remove_record(&first(state, id))
}

/// Closes the ports [`claim`] recorded and removes what [`proxy`] put there. A port where a unit is not Orbit's stays,
/// and so does a boot entry that was there before or leads to another file. Answers whether any port was on record.
/// After a failure the record stays, so the next run finishes.
pub fn give_back(project: &str, name: &str, t: &Place) -> Result<bool, String> {
    give_back_with(t, |argv| exec(project, name, 120, argv))
}

fn give_back_with(
    t: &Place,
    run: impl FnOnce(&[&str]) -> Result<String, String>,
) -> Result<bool, String> {
    let record = first_installed(t.state, t.instance_id);
    if record.ports.is_empty() {
        return Ok(false);
    }
    let linked = format!(" {} ", strings(&record.linked).join(" "));
    let fixed = [UNITS, t.prefix, MARKER.trim_end(), &linked];
    run(&argv(GIVE_BACK, &fixed, &strings(&record.ports)))?;
    // What an earlier run still has to activate on the other ports stays on record.
    let activation = pending(t.state, t.instance_id);
    let mut units = activation_units(&activation);
    units.retain(|unit| {
        !record.ports.iter().any(|port| {
            unit.strip_prefix(&unit_base(t.prefix, *port))
                .is_some_and(|kind| kind.starts_with('.'))
        })
    });
    if units.is_empty() {
        remove_record(&activation)?;
    } else {
        write_record(&activation, &units)?;
    }
    remove_record(&first(t.state, t.instance_id))?;
    Ok(true)
}

fn strings(ports: &[u16]) -> Vec<String> {
    ports.iter().map(u16::to_string).collect()
}

/// `script` with the `fixed` arguments, then the ports.
fn argv<'a>(script: &'a str, fixed: &[&'a str], ports: &'a [String]) -> Vec<&'a str> {
    let mut argv = vec!["sh", "-c", script, "sh"];
    argv.extend(fixed);
    argv.extend(ports.iter().map(String::as_str));
    argv
}

/// The units a cut-off run left to activate.
fn activation_units(record: &Path) -> Vec<String> {
    std::fs::read(record)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_record(path: &Path, record: &impl Serialize) -> Result<(), String> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))
        .map_err(|e| format!("mail state: {e}"))?;
    let bytes = serde_json::to_vec(record).map_err(|e| format!("mail state: {e}"))?;
    orbit_agent_tools::write_file(path, &bytes, 0o600).map_err(|e| format!("mail state: {e}"))
}

fn remove_record(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("mail state: {e}")),
        _ => Ok(()),
    }
}

/// Removes Instance `id`'s mail state on the node.
pub fn forget(state: &str, id: u64) -> std::io::Result<()> {
    match std::fs::remove_dir_all(format!("{state}/mail/{id}")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Where the proxies point and where the agent keeps its record.
pub struct Target<'a> {
    pub prefix: &'a str,
    /// Mailpit's SMTP listener.
    pub smtp: MailTarget,
    /// The agent's state folder.
    pub state: &'a str,
    pub instance_id: u64,
}

/// A first install has no activation to recover and nothing to restart. A missing
/// or unexpected systemd row keeps the normal recovery path.
fn first_activation(rows: &Rows, units: &[String], record: &Path) -> bool {
    matches!(record.try_exists(), Ok(false))
        && units.iter().all(|u| {
            row(rows, u, "LoadState") == Some("not-found")
                && row(rows, u, "ActiveState") == Some("inactive")
        })
}

/// Stage beside the units and publish all four with one guest exec. Each hard
/// link installs a complete inode and refuses to replace a racing destination.
/// The pending record covers partial success, as it does with individual writes.
fn install_new_units(project: &str, name: &str, units: &[(String, String)]) -> Result<(), String> {
    use orbit_incus::{FileOwner, FilePath, Local};
    use std::time::{Duration, Instant};

    let local = Local::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let stage = format!("{UNITS}/.orbit-mail-{}", uuid::Uuid::new_v4());
    let dir = FilePath::new(project, name, &stage).map_err(incus::incus_error)?;
    let root = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o700,
    };
    local
        .make_dir(dir, root, deadline)
        .map_err(incus::incus_error)?;
    let install = || {
        let mut paths = Vec::new();
        for (unit, content) in units {
            if unit.contains('/') {
                return Err("invalid unit name".to_owned());
            }
            let path = format!("{stage}/{unit}");
            let file = FilePath::new(project, name, &path).map_err(incus::incus_error)?;
            let owner = FileOwner {
                mode: 0o644,
                ..root
            };
            let length = u64::try_from(content.len()).map_err(|e| e.to_string())?;
            local
                .put_file(file, owner, length, content.as_bytes(), deadline)
                .map_err(incus::incus_error)?;
            if !incus::pull_file(project, name, &path)?.is_some_and(|(bytes, info)| {
                bytes == content.as_bytes() && info.uid == 0 && info.gid == 0 && info.mode == "0644"
            }) {
                return Err(format!("mail unit {unit} failed read-back"));
            }
            paths.push(path);
        }
        let mut argv = vec!["ln", "-t", UNITS, "--"];
        argv.extend(paths.iter().map(String::as_str));
        exec(project, name, 60, &argv).map(drop)
    };
    let result = install();
    let cleanup = local.delete_tree(dir, Instant::now() + Duration::from_secs(30));
    result.and(cleanup.map(drop).map_err(incus::incus_error))
}

/// Sets up the mail path in a running container. Answers `{status, units}`: `applied` or `unchanged` with the units it
/// wrote, or `skipped` with a `reason` (`mail_unit_conflict`, `mail_port_in_use`) and nothing changed.
pub fn proxy(project: &str, name: &str, t: &Target) -> Result<Value, ActionError> {
    let wanted = units(t.prefix, t.smtp);
    let mut empty = true;
    let mut changed = Vec::new();
    for (unit, content) in &wanted {
        let path = format!("/etc/systemd/system/{unit}");
        if let Some((bytes, owner)) = incus::pull_file(project, name, &path)? {
            empty = false;
            if !bytes.starts_with(MARKER.as_bytes()) {
                return Ok(
                    json!({"status": "skipped", "reason": "mail_unit_conflict", "units": []}),
                );
            }
            if bytes == content.as_bytes()
                && owner.uid == 0
                && owner.gid == 0
                && owner.mode == "0644"
            {
                continue;
            }
        }
        changed.push(unit.clone());
    }
    let names = sockets(t.prefix);
    let show = |names: &[String]| -> Result<Rows, String> {
        let mut argv = vec![
            "systemctl",
            "show",
            "--property=Id",
            "--property=ActiveState",
            "--property=Listen",
            "--property=UnitFileState",
            "--property=LoadState",
            "--property=FragmentPath",
            "--property=DropInPaths",
            "--",
        ];
        argv.extend(names.iter().map(String::as_str));
        Ok(parse_show(&exec(project, name, 30, &argv)?))
    };
    let every = all_units(t.prefix);
    // Run the 5 read-only guest checks (proxyd presence, systemctl show, ss, and both socket enablement links) in one
    // exec so an already-configured container needs only one round-trip.
    let probe_script = r#"
set -eu
proxyd=$1 wants=$2 s1=$3 s2=$4
shift 4
if [ ! -x "$proxyd" ]; then
    printf 'NO_PROXYD\n'
    exit 0
fi
printf 'OK_PROXYD\n'
systemctl show --property=Id --property=ActiveState --property=Listen --property=UnitFileState --property=LoadState --property=FragmentPath --property=DropInPaths -- "$@"
printf '\n===ORBIT_MAIL_SS===\n'
ss -H -ltn '( sport = :1025 or sport = :2525 )'
printf '\n===ORBIT_MAIL_LINKS===\n'
for sock in "$s1" "$s2"; do
    p="$wants/$sock"
    if [ -L "$p" ]; then printf 'link:%s\n' "$(readlink -- "$p")"
    elif [ -e "$p" ]; then printf 'other\n'
    else printf 'absent\n'; fi
done
"#;
    let mut probe_argv = vec![
        "sh",
        "-c",
        probe_script,
        "sh",
        PROXYD,
        WANTS,
        names[0].as_str(),
        names[1].as_str(),
    ];
    probe_argv.extend(every.iter().map(String::as_str));
    let probed = exec(project, name, 30, &probe_argv)?;
    let Some((first_line, rest)) = probed.split_once('\n') else {
        return Err(ActionError::coded(
            "instance.host_unavailable",
            format_args!("{name} mail probe returned unexpected output"),
        ));
    };
    if first_line.trim() == "NO_PROXYD" {
        return Err(ActionError::coded(
            "instance.host_unavailable",
            format_args!("{name} has no {PROXYD}"),
        ));
    }
    let (show_out, after_show) = rest
        .split_once("\n===ORBIT_MAIL_SS===\n")
        .ok_or_else(|| ActionError::from("mail probe missing ss section"))?;
    let (ss, links_out) = after_show
        .split_once("\n===ORBIT_MAIL_LINKS===\n")
        .ok_or_else(|| ActionError::from("mail probe missing links section"))?;
    let rows = parse_show(show_out);
    if every.iter().any(|u| !owned_fragment(&rows, u)) {
        return Ok(json!({"status": "skipped", "reason": "mail_unit_conflict", "units": []}));
    }
    if port_in_use(ss, &rows, t.prefix) {
        return Ok(json!({"status": "skipped", "reason": "mail_port_in_use", "units": []}));
    }
    let link_lines: Vec<&str> = links_out.lines().collect();
    if link_lines.len() != names.len() {
        return Err(ActionError::from(format!(
            "mail probe returned {} link states for {} sockets",
            link_lines.len(),
            names.len()
        )));
    }
    let mut unlinked = Vec::new();
    for (socket, found) in names.iter().zip(link_lines) {
        match enablement(found, socket) {
            Enablement::Linked => {}
            Enablement::Absent => unlinked.push(socket.clone()),
            Enablement::Foreign => {
                return Ok(
                    json!({"status": "skipped", "reason": "mail_unit_conflict", "units": []}),
                );
            }
        }
    }

    // The units to activate: this run's changes and any an earlier, unfinished run wrote.
    let record = pending(t.state, t.instance_id);
    let fresh = empty && unlinked == names && first_activation(&rows, &every, &record);
    let mut activation = activation_units(&record);
    activation.extend(changed.iter().cloned());
    activation.retain(|u| wanted.iter().any(|(w, _)| w == u));
    activation.sort();
    activation.dedup();
    if !activation.is_empty() {
        write_record(&record, &activation)?;
    }
    // A socket that changed, is not enabled or does not listen gets its proxy service stopped first: a running proxy
    // holds the port, so the socket could not bind it again. The service starts on the next connection.
    let touched: Vec<u16> = names
        .iter()
        .zip(PORTS)
        .filter(|(s, p)| {
            activation.contains(s) || unlinked.contains(s) || !ready(&rows, t.prefix, *p)
        })
        .map(|(_, p)| p)
        .collect();
    if !activation.is_empty() || !touched.is_empty() {
        let running: Vec<String> = touched
            .iter()
            .filter(|p| proxy_runs(&rows, t.prefix, **p))
            .map(|p| format!("{}.service", unit_base(t.prefix, *p)))
            .collect();
        if !running.is_empty() {
            let mut argv = vec!["systemctl", "stop", "--"];
            argv.extend(running.iter().map(String::as_str));
            exec(project, name, 60, &argv)?;
        }
        if fresh {
            // Grouped enable --now reloads systemd before starting both new sockets.
            install_new_units(project, name, &wanted)?;
        } else if !activation.is_empty() {
            for (unit, content) in &wanted {
                if changed.contains(unit) {
                    push_file(
                        project,
                        name,
                        &format!("/etc/systemd/system/{unit}"),
                        0,
                        0,
                        "0644",
                        content.as_bytes(),
                    )?;
                }
            }
            exec(project, name, 60, &["systemctl", "daemon-reload"])?;
            let services: Vec<&str> = activation
                .iter()
                .filter(|u| u.ends_with(".service"))
                .map(String::as_str)
                .collect();
            if !services.is_empty() {
                let mut argv = vec!["systemctl", "try-restart", "--"];
                argv.extend(services);
                exec(project, name, 60, &argv)?;
            }
        }
        if !unlinked.is_empty() {
            let mut argv = vec!["systemctl", "enable", "--now", "--"];
            argv.extend(unlinked.iter().map(String::as_str));
            exec(project, name, 60, &argv)?;
        }
        // A running socket reads its changed file only when it starts again.
        let changed_sockets: Vec<&str> = names
            .iter()
            .filter(|s| activation.contains(s) && !unlinked.contains(s))
            .map(String::as_str)
            .collect();
        if !changed_sockets.is_empty() {
            let mut argv = vec!["systemctl", "restart", "--"];
            argv.extend(changed_sockets);
            exec(project, name, 60, &argv)?;
        }
        let mut now = show(&names)?;
        let start: Vec<&str> = names
            .iter()
            .zip(PORTS)
            .filter(|(_, p)| !ready(&now, t.prefix, *p))
            .map(|(s, _)| s.as_str())
            .collect();
        if !start.is_empty() {
            let mut argv = vec!["systemctl", "start", "--"];
            argv.extend(start);
            exec(project, name, 60, &argv)?;
            now = show(&names)?;
        }
        if !PORTS.iter().all(|p| ready(&now, t.prefix, *p)) {
            return Err(ActionError::coded(
                "process.target_inactive",
                format_args!("the mail sockets of {name} do not listen"),
            ));
        }
    }
    let _ = std::fs::remove_file(&record);
    let applied = !activation.is_empty() || !unlinked.is_empty();
    Ok(json!({
        "status": if applied { "applied" } else { "unchanged" },
        "units": changed,
    }))
}

/// Checks that each proxy reaches an SMTP server: its greeting starts with `220`. Retries for up to `secs` seconds, so a
/// Mailpit that just started has time to listen.
pub fn check(project: &str, name: &str, secs: u64) -> Result<(), ActionError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    for port in PORTS {
        while !greets(project, name, "127.0.0.1", port) {
            if std::time::Instant::now() >= deadline {
                return Err(ActionError::coded(
                    "instance.mail_unreachable",
                    format_args!("127.0.0.1:{port} in {name} does not reach Mailpit"),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    Ok(())
}

/// Whether an SMTP server at `host:port` greets a connection made inside the container.
pub fn greets(project: &str, name: &str, host: &str, port: u16) -> bool {
    exec(
        project,
        name,
        15,
        &[
            "timeout",
            "5",
            "bash",
            "-c",
            "exec 3<>/dev/tcp/$0/$1 && head -c 3 <&3",
            host,
            &port.to_string(),
        ],
    )
    .is_ok_and(|greeting| greeting.starts_with("220"))
}

/// Where Orbit's mail proxies in the container forward to, running or not; `None` when a service is missing or not
/// Orbit's.
pub fn installed(project: &str, name: &str, prefix: &str) -> Result<Option<MailTarget>, String> {
    let mut target = None;
    for port in PORTS {
        let path = format!("/etc/systemd/system/{}.service", unit_base(prefix, port));
        let Some((bytes, _)) = incus::pull_file(project, name, &path)? else {
            return Ok(None);
        };
        target = proxy_target(&bytes);
        if target.is_none() {
            return Ok(None);
        }
    }
    Ok(target)
}

/// The target in one of Orbit's proxy services.
fn proxy_target(service: &[u8]) -> Option<MailTarget> {
    let text = std::str::from_utf8(service).ok()?;
    let address: std::net::SocketAddrV4 = text
        .strip_prefix(MARKER)?
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart=")?.strip_prefix(PROXYD))?
        .trim()
        .parse()
        .ok()?;
    Some(MailTarget {
        address: *address.ip(),
        port: address.port(),
    })
}

// ---- the mailer line ----

const KEY: &[u8] = b"MAIL_MAILER";

/// What [`mailer_line`] found. `lines` are the 1-based numbers of the lines that hold `MAIL_MAILER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    NotPresent,
    LeftAsWritten {
        lines: Vec<usize>,
        guard_line: Option<usize>,
    },
    AlreadySmtp,
    Changed {
        content: Vec<u8>,
        lines: Vec<usize>,
    },
}

impl Line {
    /// The public report, never a value.
    pub fn report(&self) -> Value {
        match self {
            Line::NotPresent => json!({"status": "not_present"}),
            Line::AlreadySmtp => json!({"status": "already_smtp"}),
            Line::LeftAsWritten { lines, guard_line } => {
                let mut v = json!({"status": "left_as_written", "lines": lines});
                if let Some(g) = guard_line {
                    v["guard_line"] = json!(g);
                }
                v
            }
            Line::Changed { lines, .. } => json!({"status": "changed", "lines": lines}),
        }
    }
}

fn blank_or_comment(line: &[u8]) -> bool {
    let rest: &[u8] = {
        let start = line.iter().position(|b| *b != b' ' && *b != b'\t');
        match start {
            None => return true,
            Some(i) => &line[i..],
        }
    };
    rest[0] == b'#' && !rest.iter().any(|b| matches!(b, b'\'' | b'"' | b'\\'))
}

fn assignment_value(line: &[u8]) -> Option<&[u8]> {
    let eq = line.iter().position(|b| *b == b'=')?;
    let name = &line[..eq];
    let first = *name.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if !name
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
    {
        return None;
    }
    Some(&line[eq + 1..])
}

/// The first line above the candidate whose shape Orbit cannot read for certain (Orbit's `prefix_guard_line`): only
/// blank lines, comments without quotes or backslashes, and single-line `KEY=value` assignments pass.
pub fn prefix_guard_line(lines: &[&[u8]]) -> Option<usize> {
    for (i, raw) in lines.iter().enumerate() {
        let number = i + 1;
        let mut line: &[u8] = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.contains(&b'\r') {
            return Some(number);
        }
        if number == 1 {
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if blank_or_comment(line) {
            continue;
        }
        let Some(value) = assignment_value(line) else {
            return Some(number);
        };
        if !value
            .iter()
            .any(|b| matches!(b, b'\'' | b'"' | b'\\' | b'#' | 0x0b) || b.is_ascii_whitespace())
        {
            continue;
        }
        if value.len() >= 2
            && value[0] == value[value.len() - 1]
            && matches!(value[0], b'\'' | b'"')
        {
            let quote = value[0];
            let inside = &value[1..value.len() - 1];
            if !inside.contains(&quote) && !inside.contains(&b'\\') {
                // phpdotenv's raw-line grouping also sees this marker inside single quotes.
                if quote != b'\'' || !inside.windows(2).any(|w| w == b"=\"") {
                    continue;
                }
            }
        }
        return Some(number);
    }
    None
}

/// Orbit's exact mailer-line rule on `.env`'s bytes.
pub fn mailer_line(data: &[u8]) -> Line {
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    let count = data.windows(KEY.len()).filter(|w| *w == KEY).count();
    if count == 0 {
        return Line::NotPresent;
    }
    let numbers: Vec<usize> = lines
        .iter()
        .enumerate()
        .flat_map(|(i, l)| {
            let n = l.windows(KEY.len()).filter(|w| *w == KEY).count();
            std::iter::repeat_n(i + 1, n)
        })
        .collect();
    if count != 1 {
        return Line::LeftAsWritten {
            lines: numbers,
            guard_line: None,
        };
    }
    let index = numbers[0] - 1;
    let line = lines[index];
    let body = if index < lines.len() - 1 {
        line.strip_suffix(b"\r").unwrap_or(line)
    } else {
        line
    };
    if let Some(guard) = prefix_guard_line(&lines[..index]) {
        return Line::LeftAsWritten {
            lines: numbers,
            guard_line: Some(guard),
        };
    }
    let replacement: &[u8] = match body {
        b"MAIL_MAILER=log" => b"MAIL_MAILER=smtp",
        b"MAIL_MAILER=\"log\"" => b"MAIL_MAILER=\"smtp\"",
        b"MAIL_MAILER='log'" => b"MAIL_MAILER='smtp'",
        b"MAIL_MAILER=smtp" | b"MAIL_MAILER=\"smtp\"" | b"MAIL_MAILER='smtp'" => {
            return Line::AlreadySmtp;
        }
        _ => {
            return Line::LeftAsWritten {
                lines: numbers,
                guard_line: None,
            };
        }
    };
    let mut out = Vec::with_capacity(data.len() + 1);
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        if i == index {
            out.extend_from_slice(replacement);
            out.extend_from_slice(&l[body.len()..]);
        } else {
            out.extend_from_slice(l);
        }
    }
    Line::Changed {
        content: out,
        lines: numbers,
    }
}

/// What is at a path in the container, without following a link (Orbit's `INSPECT`).
const INSPECT: &str = "if [ -L \"$1\" ]; then printf link; elif [ ! -e \"$1\" ]; then printf absent; elif [ -f \"$1\" ]; then printf file; else printf other; fi";

/// Applies [`mailer_line`] to `<application>/.env` in the container, keeping its owner and mode. Answers the report and
/// whether the file changed. No content enters an argument, a log or an error.
pub fn apply_mailer(
    project: &str,
    name: &str,
    application: &str,
) -> Result<(Value, bool), ActionError> {
    let path = format!("{application}/.env");
    let failed = |verb| {
        ActionError::coded(
            "env.configuration_invalid",
            format_args!("cannot {verb} {path}"),
        )
    };
    let kind = exec(project, name, 30, &["sh", "-c", INSPECT, "sh", &path])
        .map_err(|_| failed("inspect"))?;
    match kind.as_str() {
        "absent" => return Ok((Line::NotPresent.report(), false)),
        "file" => {}
        _ => {
            return Ok((
                Line::LeftAsWritten {
                    lines: vec![],
                    guard_line: None,
                }
                .report(),
                false,
            ));
        }
    }
    let Some((bytes, owner)) =
        incus::pull_file(project, name, &path).map_err(|_| failed("read"))?
    else {
        return Ok((Line::NotPresent.report(), false));
    };
    let line = mailer_line(&bytes);
    if let Line::Changed { content, .. } = &line {
        push_file(
            project,
            name,
            &path,
            owner.uid,
            owner.gid,
            &owner.mode,
            content,
        )
        .map_err(|_| failed("write"))?;
        return Ok((line.report(), true));
    }
    Ok((line.report(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(data: &str) -> String {
        match mailer_line(data.as_bytes()) {
            Line::Changed { content, .. } => String::from_utf8(content).unwrap(),
            other => panic!("not changed: {other:?}"),
        }
    }

    #[test]
    fn only_a_first_activation_can_rely_on_enable_to_reload() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("pending");
        let units = all_units("orbit");
        let mut rows = Rows::new();
        assert!(!first_activation(&rows, &units, &record));
        for unit in &units {
            rows.insert(
                unit.clone(),
                [
                    ("LoadState".into(), "not-found".into()),
                    ("ActiveState".into(), "inactive".into()),
                ]
                .into(),
            );
        }
        assert!(first_activation(&rows, &units, &record));
        let service = &units[1];
        rows.get_mut(service)
            .unwrap()
            .insert("ActiveState".into(), "active".into());
        assert!(!first_activation(&rows, &units, &record));
        rows.get_mut(service)
            .unwrap()
            .insert("ActiveState".into(), "inactive".into());
        write_record(&record, &units).unwrap();
        assert!(!first_activation(&rows, &units, &record));
    }

    #[test]
    fn a_proxy_service_names_its_target_only_when_orbit_wrote_it() {
        let target = crate::executor::roles::mailpit::tests::target("10.44.0.17", 1025);
        for (unit, content) in units("orbit", target) {
            let found = unit.ends_with(".service").then_some(target);
            assert_eq!(proxy_target(content.as_bytes()), found, "{unit}");
            let foreign = content.replace(MARKER, "");
            assert_eq!(proxy_target(foreign.as_bytes()), None);
        }
    }

    /// Against a running container without mail units: `ORBIT_MAIL_PROOF=<project>/<container>`.
    #[test]
    #[ignore = "needs a running Incus container named in ORBIT_MAIL_PROOF"]
    fn a_real_first_installation_that_does_not_greet_is_taken_back() {
        let container = std::env::var("ORBIT_MAIL_PROOF").unwrap();
        let (project, name) = container.split_once('/').unwrap();
        let state = tempfile::tempdir().unwrap();
        let state = state.path().to_str().unwrap();
        let place = Place {
            prefix: "orbit",
            state,
            instance_id: 7,
        };
        let target = Target {
            prefix: "orbit",
            // Nothing listens there.
            smtp: MailTarget {
                address: std::net::Ipv4Addr::LOCALHOST,
                port: 9,
            },
            state,
            instance_id: 7,
        };
        let sh = |script: &str| exec(project, name, 60, &["sh", "-c", script]).unwrap();
        let listening = || sh("ss -H -ltn '( sport = :1025 or sport = :2525 )' | wc -l");
        let left = || sh("find /etc/systemd/system -name 'orbit-mail-*' | sort");
        assert_eq!((listening().trim(), left().trim()), ("0", ""));

        claim(project, name, &place).unwrap();
        assert_eq!(first_installed(state, 7).ports, PORTS);
        assert_eq!(proxy(project, name, &target).unwrap()["status"], "applied");
        assert_eq!(listening().trim(), "2");
        assert!(check(project, name, 1).is_err());
        assert_eq!(give_back(project, name, &place), Ok(true));
        assert_eq!((listening().trim(), left().trim()), ("0", ""));
        assert_eq!(give_back(project, name, &place), Ok(false));

        // A unit the Project wrote meanwhile stays, and one that greeted is not on record.
        claim(project, name, &place).unwrap();
        proxy(project, name, &target).unwrap();
        let own = "/etc/systemd/system/orbit-mail-2525.service";
        sh(&format!("sed -i 1d {own}"));
        assert_eq!(give_back(project, name, &place), Ok(true));
        assert!(left().contains(own) && !left().contains("orbit-mail-1025"));
        claim(project, name, &place).unwrap();
        assert_eq!(first_installed(state, 7).ports, [1025]);
        keep(state, 7).unwrap();
        assert_eq!(give_back(project, name, &place), Ok(false));
    }

    /// Against a running container without mail units, as above: a package brings its own units and enables its socket.
    #[test]
    #[ignore = "needs a running Incus container named in ORBIT_MAIL_PROOF"]
    fn a_real_package_keeps_its_socket_when_the_installation_is_skipped() {
        let container = std::env::var("ORBIT_MAIL_PROOF").unwrap();
        let (project, name) = container.split_once('/').unwrap();
        let state = tempfile::tempdir().unwrap();
        let state = state.path().to_str().unwrap();
        let (prefix, instance_id) = ("orbit", 8);
        let sh = |script: &str| exec(project, name, 60, &["sh", "-c", script]).unwrap();
        let write = |unit: &str, content: &str| {
            let path = format!("/usr/lib/systemd/system/{unit}");
            push_file(project, name, &path, 0, 0, "0644", content.as_bytes()).unwrap();
        };
        write(
            "orbit-mail-1025.socket",
            "[Socket]\nListenStream=127.0.0.1:1025\n[Install]\nWantedBy=sockets.target\n",
        );
        write(
            "orbit-mail-1025.service",
            "[Service]\nExecStart=/bin/sleep 60\n",
        );
        sh("systemctl daemon-reload && systemctl enable --now orbit-mail-1025.socket");
        let look = || {
            sh(
                "readlink /etc/systemd/system/sockets.target.wants/orbit-mail-1025.socket; \
                systemctl is-enabled orbit-mail-1025.socket; systemctl is-active orbit-mail-1025.socket; \
                find /etc/systemd/system -name 'orbit-mail-*'",
            )
        };
        let before = look();
        assert!(before.contains("enabled\nactive\n"), "{before}");

        let place = Place {
            prefix,
            state,
            instance_id,
        };
        let target = Target {
            prefix,
            smtp: MailTarget {
                address: std::net::Ipv4Addr::LOCALHOST,
                port: 9,
            },
            state,
            instance_id,
        };
        claim(project, name, &place).unwrap();
        let skipped = proxy(project, name, &target).unwrap();
        assert_eq!(skipped["reason"], "mail_unit_conflict");
        give_back(project, name, &place).unwrap();
        assert_eq!(look(), before);
    }

    /// A container's unit folder, on which the scripts of [`claim`] and [`give_back`] run as they are. Its `systemctl`
    /// only writes down what it is asked.
    struct Guest {
        dir: tempfile::TempDir,
    }

    impl Guest {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let guest = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir_all(guest.at("sockets.target.wants")).unwrap();
            std::fs::create_dir(guest.at("bin")).unwrap();
            let log = guest.at("asked");
            let stub = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display());
            std::fs::write(guest.at("bin/systemctl"), stub).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(guest.at("bin/systemctl"), mode).unwrap();
            guest
        }

        fn at(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        fn place(&self) -> Place<'_> {
            Place {
                prefix: "orbit",
                state: self.dir.path().to_str().unwrap(),
                instance_id: 7,
            }
        }

        fn run(&self, argv: &[&str]) -> Result<String, String> {
            let folder = self.dir.path().to_str().unwrap();
            let argv = argv.iter().map(|a| if *a == UNITS { folder } else { a });
            let path = format!("{}:/usr/bin:/bin", self.at("bin").display());
            let out = std::process::Command::new("env")
                .arg(format!("PATH={path}"))
                .args(argv)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            Ok(String::from_utf8(out.stdout).unwrap())
        }

        fn claim(&self) -> First {
            claim_with(&self.place(), |argv| self.run(argv)).unwrap();
            first_installed(self.place().state, 7)
        }

        fn give_back(&self) -> bool {
            give_back_with(&self.place(), |argv| self.run(argv)).unwrap()
        }

        fn link(&self, port: u16, to: &str) {
            std::os::unix::fs::symlink(to, self.entry(port)).unwrap();
        }

        fn entry(&self, port: u16) -> PathBuf {
            self.at(&format!("sockets.target.wants/orbit-mail-{port}.socket"))
        }

        /// The boot link of the port's socket as [`proxy`] judges it.
        fn enablement(&self, port: u16) -> Enablement {
            let found = std::fs::read_link(self.entry(port)).map_or_else(
                |_| "absent".to_owned(),
                |to| format!("link:{}", to.display()),
            );
            enablement(&found, &format!("orbit-mail-{port}.socket"))
        }

        /// Writes the port's units and enables its socket, as [`proxy`] does.
        fn install(&self, port: u16) {
            let target = crate::executor::roles::mailpit::tests::target("10.44.0.17", 1025);
            for (unit, content) in units("orbit", target) {
                if unit.contains(&port.to_string()) {
                    std::fs::write(self.at(&unit), content).unwrap();
                }
            }
            if self.enablement(port) == Enablement::Absent {
                self.link(
                    port,
                    &format!("/etc/systemd/system/orbit-mail-{port}.socket"),
                );
            }
        }

        fn units(&self) -> Vec<String> {
            let mut all: Vec<String> = std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("orbit-mail-"))
                .collect();
            all.sort();
            all
        }

        fn asked(&self) -> String {
            std::fs::read_to_string(self.at("asked")).unwrap_or_default()
        }
    }

    /// A package of the Project brings `orbit-mail-1025` under `/lib` and enabled its socket: the installation is
    /// skipped, and taking it back touches neither the link nor the units.
    #[test]
    fn a_skipped_installation_keeps_the_boot_link_of_a_projects_own_socket() {
        let theirs = "/lib/systemd/system/orbit-mail-1025.socket";
        let guest = Guest::new();
        guest.link(1025, theirs);
        assert_eq!(guest.claim().ports, [2525], "1025 is not Orbit's to take");
        assert_eq!(guest.enablement(1025), Enablement::Foreign, "skipped");
        assert!(guest.give_back());
        assert_eq!(
            std::fs::read_link(guest.entry(1025)).unwrap(),
            Path::new(theirs)
        );
        assert_eq!(guest.asked(), "");

        // The same when the package came after the port was recorded.
        let guest = Guest::new();
        assert_eq!(guest.claim().ports, PORTS);
        guest.link(1025, theirs);
        assert!(guest.give_back());
        assert_eq!(
            std::fs::read_link(guest.entry(1025)).unwrap(),
            Path::new(theirs)
        );
        assert_eq!(guest.asked(), "");
    }

    #[test]
    fn taking_back_removes_only_what_the_installation_made() {
        let guest = Guest::new();
        // This link names Orbit's unit, which is gone: it was there before.
        guest.link(2525, "../orbit-mail-2525.socket");
        let claimed = First {
            ports: PORTS.to_vec(),
            linked: vec![2525],
        };
        assert_eq!(guest.claim(), claimed);
        for port in PORTS {
            guest.install(port);
        }
        assert_eq!(
            guest.claim(),
            claimed,
            "a retry keeps what the first run found"
        );
        assert!(guest.give_back());
        assert_eq!(guest.units(), Vec::<String>::new());
        assert_eq!(guest.enablement(1025), Enablement::Absent);
        assert_eq!(guest.enablement(2525), Enablement::Linked);
        assert_eq!(
            guest.asked(),
            "stop -- orbit-mail-1025.socket\nstop -- orbit-mail-1025.service\n\
             stop -- orbit-mail-2525.socket\nstop -- orbit-mail-2525.service\ndaemon-reload\n"
        );
        assert!(!guest.give_back(), "nothing is on record any more");

        // An Instance that had one port already keeps it, and what is left to activate there.
        let guest = Guest::new();
        guest.install(1025);
        assert_eq!(guest.claim().ports, [2525]);
        guest.install(2525);
        let activation = pending(guest.place().state, 7);
        write_record(
            &activation,
            &["orbit-mail-1025.service", "orbit-mail-2525.service"],
        )
        .unwrap();
        assert!(guest.give_back());
        assert_eq!(
            guest.units(),
            ["orbit-mail-1025.service", "orbit-mail-1025.socket"]
        );
        assert_eq!(guest.enablement(1025), Enablement::Linked);
        assert_eq!(activation_units(&activation), ["orbit-mail-1025.service"]);
    }

    #[test]
    fn units_follow_orbit_with_the_prefix() {
        let u = units(
            "orbit-alt",
            crate::executor::roles::mailpit::tests::target("10.44.0.17", 1025),
        );
        let names: Vec<&str> = u.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "orbit-alt-mail-1025.socket",
                "orbit-alt-mail-1025.service",
                "orbit-alt-mail-2525.socket",
                "orbit-alt-mail-2525.service"
            ]
        );
        assert_eq!(
            u[0].1,
            "# Managed by Orbit: development mail.\n[Unit]\nDescription=Orbit development SMTP 1025\n[Socket]\n\
             ListenStream=127.0.0.1:1025\n[Install]\nWantedBy=sockets.target\n"
        );
        assert_eq!(
            u[3].1,
            "# Managed by Orbit: development mail.\n[Unit]\nDescription=Orbit development SMTP proxy 2525\n\
             After=network.target\n[Service]\nExecStart=/usr/lib/systemd/systemd-socket-proxyd 10.44.0.17:1025\n\
             Restart=on-failure\nNoNewPrivileges=yes\n"
        );
    }

    #[test]
    fn socket_rows_ready_and_port_owners() {
        let show = "Id=orbit-mail-1025.socket\nActiveState=active\nListen=127.0.0.1:1025 (Stream)\nUnitFileState=enabled\n\n\
                    Id=orbit-mail-2525.socket\nActiveState=inactive\nListen=127.0.0.1:2525 (Stream)\nUnitFileState=disabled\n";
        let rows = parse_show(show);
        assert!(ready(&rows, "orbit", 1025));
        assert!(!ready(&rows, "orbit", 2525));
        let ss = "LISTEN 0 4096 127.0.0.1:1025 0.0.0.0:*\n";
        assert!(!port_in_use(ss, &rows, "orbit"));
        let ss = "LISTEN 0 4096 0.0.0.0:2525 0.0.0.0:*\n";
        assert!(port_in_use(ss, &rows, "orbit"));
        assert!(!port_in_use("", &rows, "orbit"));
        // A proxy service a connection started still holds 2525 after its socket stopped: that is Orbit's own listener.
        let running = format!("{show}\nId=orbit-mail-2525.service\nActiveState=active\n");
        let rows = parse_show(&running);
        assert!(!port_in_use(
            "LISTEN 0 4096 127.0.0.1:2525 0.0.0.0:*\n",
            &rows,
            "orbit"
        ));
        assert!(!ready(&rows, "orbit", 2525));
    }

    #[test]
    fn a_drop_in_another_fragment_or_a_foreign_link_is_a_conflict() {
        let ours = parse_show(
            "Id=orbit-mail-1025.service\nLoadState=loaded\nFragmentPath=/etc/systemd/system/orbit-mail-1025.service\nDropInPaths=\n\n\
             Id=orbit-mail-2525.service\nLoadState=not-found\nFragmentPath=\nDropInPaths=\n",
        );
        assert!(owned_fragment(&ours, "orbit-mail-1025.service"));
        assert!(owned_fragment(&ours, "orbit-mail-2525.service"));
        // Incus gives every service in a container a type-wide drop-in.
        let container = parse_show(
            "Id=orbit-mail-1025.service\nLoadState=loaded\nFragmentPath=/etc/systemd/system/orbit-mail-1025.service\n\
             DropInPaths=/run/systemd/system/service.d/zzz-lxc-service.conf\n",
        );
        assert!(owned_fragment(&container, "orbit-mail-1025.service"));
        let theirs = parse_show(
            "Id=orbit-mail-1025.service\nLoadState=loaded\nFragmentPath=/etc/systemd/system/orbit-mail-1025.service\n\
             DropInPaths=/etc/systemd/system/orbit-mail-1025.service.d/x.conf\n\n\
             Id=orbit-mail-2525.service\nLoadState=loaded\nFragmentPath=/usr/lib/systemd/system/orbit-mail-2525.service\nDropInPaths=\n",
        );
        assert!(!owned_fragment(&theirs, "orbit-mail-1025.service"));
        assert!(!owned_fragment(&theirs, "orbit-mail-2525.service"));
        let s = "orbit-mail-1025.socket";
        assert_eq!(
            enablement("link:../orbit-mail-1025.socket", s),
            Enablement::Linked
        );
        assert_eq!(enablement("absent", s), Enablement::Absent);
        assert_eq!(
            enablement("link:/lib/systemd/system/orbit-mail-1025.socket", s),
            Enablement::Foreign
        );
        assert_eq!(enablement("other", s), Enablement::Foreign);
    }

    #[test]
    fn enablement_links_read_as_systemd_reads_them() {
        assert!(names_unit(
            "../orbit-mail-1025.socket",
            "orbit-mail-1025.socket"
        ));
        assert!(names_unit(
            "/etc/systemd/system/orbit-mail-1025.socket",
            "orbit-mail-1025.socket"
        ));
        assert!(!names_unit(
            "/lib/systemd/system/orbit-mail-1025.socket",
            "orbit-mail-1025.socket"
        ));
        assert!(!names_unit(
            "orbit-mail-1025.socket",
            "orbit-mail-1025.socket"
        ));
    }

    #[test]
    fn only_the_exact_stock_line_changes() {
        let stock =
            "APP_NAME=Laravel\n# Mail\nMAIL_MAILER=log\nMAIL_HOST=127.0.0.1\nMAIL_PORT=2525\n";
        assert_eq!(
            changed(stock),
            "APP_NAME=Laravel\n# Mail\nMAIL_MAILER=smtp\nMAIL_HOST=127.0.0.1\nMAIL_PORT=2525\n"
        );
        assert_eq!(
            changed("MAIL_MAILER=\"log\"\r\nX=1\n"),
            "MAIL_MAILER=\"smtp\"\r\nX=1\n"
        );
        assert_eq!(changed("MAIL_MAILER='log'"), "MAIL_MAILER='smtp'");
        assert_eq!(mailer_line(b"MAIL_MAILER=smtp\n"), Line::AlreadySmtp);
        assert_eq!(mailer_line(b"APP_NAME=x\n"), Line::NotPresent);
        // A mailer the Project set itself stays.
        for own in [
            "MAIL_MAILER=ses\n",
            "MAIL_MAILER=log # keep\n",
            " MAIL_MAILER=log\n",
        ] {
            assert!(
                matches!(
                    mailer_line(own.as_bytes()),
                    Line::LeftAsWritten {
                        guard_line: None,
                        ..
                    }
                ),
                "{own:?}"
            );
        }
        // A second MAIL_MAILER anywhere leaves the file alone.
        assert_eq!(
            mailer_line(b"MAIL_MAILER=log\n# MAIL_MAILER=smtp\n"),
            Line::LeftAsWritten {
                lines: vec![1, 2],
                guard_line: None
            }
        );
    }

    #[test]
    fn a_line_above_that_orbit_cannot_read_for_certain_guards_the_mailer() {
        assert_eq!(
            mailer_line(b"A=\"multi\nline\"\nMAIL_MAILER=log\n"),
            Line::LeftAsWritten {
                lines: vec![3],
                guard_line: Some(1)
            }
        );
        assert_eq!(prefix_guard_line(&[b"export A=1"]), Some(1));
        assert_eq!(prefix_guard_line(&[b"# it's"]), Some(1));
        assert_eq!(prefix_guard_line(&[b"A='x=\"y'"]), Some(1));
        assert_eq!(
            prefix_guard_line(&[
                b"\xef\xbb\xbfA=1",
                b"",
                b"  # note",
                b"B=\"two words\"",
                b"C='x'"
            ]),
            None
        );
        assert_eq!(prefix_guard_line(&[b"A=1", b"B=x\ry"]), Some(2));
        assert_eq!(prefix_guard_line(&[b"A=two words"]), Some(1));
    }

    fn left(lines: &[usize], guard: Option<usize>) -> Value {
        let mut v = json!({"status": "left_as_written", "lines": lines});
        if let Some(g) = guard {
            v["guard_line"] = json!(g);
        }
        v
    }

    fn swap(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
        let at = data.windows(from.len()).position(|w| w == from).unwrap();
        [&data[..at], to, &data[at + from.len()..]].concat()
    }

    #[test]
    fn orbit_exact_lf_crlf_and_no_final_newline_keep_every_other_byte() {
        for quote in [&b""[..], b"\"", b"'"] {
            for ending in [&b"\n"[..], b"\r\n", b""] {
                let exact = [&b"MAIL_MAILER="[..], quote, b"log", quote].concat();
                let tail: &[u8] = if ending.is_empty() {
                    b""
                } else {
                    b"# last comment\nODD=last"
                };
                let before = [
                    &b"\xef\xbb\xbf# fixture\r\n\r\nAPP_URL=hand-choice\nDB_HOST=hand-choice\nVITE_APP_NAME=\"${APP_NAME}\"\nMAIL_PASSWORD=\"quoted\"\n"[..],
                    &exact, ending, tail,
                ]
                .concat();
                let smtp = [&b"MAIL_MAILER="[..], quote, b"smtp", quote].concat();
                match mailer_line(&before) {
                    Line::Changed { content, lines } => {
                        assert_eq!(content, swap(&before, &exact, &smtp));
                        assert_eq!(lines, [7]);
                    }
                    other => panic!("{quote:?} {ending:?}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn orbit_nonexact_forms_duplicates_and_multiline_guards_are_left() {
        let mut cases: Vec<(Vec<u8>, Vec<usize>, Option<usize>)> = [
            (&b" MAIL_MAILER=log"[..], &[1][..], None),
            (b"MAIL_MAILER=log ", &[1], None),
            (b"export MAIL_MAILER=log", &[1], None),
            (b"MAIL_MAILER=\"log'", &[1], None),
            (b"MAIL_MAILER='log\"", &[1], None),
            (b"MAIL_MAILER=log # comment", &[1], None),
            (b"MAIL_MAILER=LOG", &[1], None),
            (b"MAIL_MAILER = log", &[1], None),
            (b"\"MAIL_MAILER\"=log", &[1], None),
            (b"MAIL_MAILER=log\nMAIL_MAILER=log", &[1, 2], None),
            (b"MAIL_MAILER=log\nexport MAIL_MAILER=smtp", &[1, 2], None),
            (b"MAIL_MAILER=log\n\"MAIL_MAILER\"=smtp", &[1, 2], None),
            (b"OTHER.KEY=\"first\nMAIL_MAILER=log\nlast\"", &[2], Some(1)),
            (
                b"\xef\xbb\xbf\"OTHER\"=\"first\nMAIL_MAILER=log\nlast\"",
                &[2],
                Some(1),
            ),
            (b"OTHER='first\nMAIL_MAILER=log\nlast'", &[2], Some(1)),
            (b"\xef\xbb\xbfMAIL_MAILER=log", &[1], None),
            (b"MAIL_MAILER=log\r", &[1], None),
            (b"MAIL_MAILER=log\n\x0bMAIL_MAILER=ses\n", &[1, 2], None),
            (b"\x0bMAIL_MAILER=ses\nMAIL_MAILER=log\n", &[1, 2], None),
            (b"MAIL_MAILER=log\n\x00MAIL_MAILER=ses\n", &[1, 2], None),
            (b"MAIL_MAILER=log\n\rMAIL_MAILER=ses\n", &[1, 2], None),
            (
                b"MAIL_MAILER=log\nexport\x0cMAIL_MAILER=ses\n",
                &[1, 2],
                None,
            ),
            (b"# mentions MAIL_MAILER\nMAIL_MAILER=log\n", &[1, 2], None),
            (b"OTHER=MAIL_MAILER\nMAIL_MAILER=log\n", &[1, 2], None),
            (b"OTHER=MAIL_MAILER-MAIL_MAILER\n", &[1, 1], None),
            (b"# MAIL_MAILER=log\nDB_HOST=hand-choice", &[1], None),
        ]
        .iter()
        .map(|(d, l, g)| (d.to_vec(), l.to_vec(), *g))
        .collect();
        for quote in [&b"\""[..], b"'"] {
            let exact = [&b"MAIL_MAILER="[..], quote, b"log", quote].concat();
            cases.extend([
                ([&b" "[..], &exact].concat(), vec![1], None),
                ([&exact[..], b" "].concat(), vec![1], None),
                ([&b"export "[..], &exact].concat(), vec![1], None),
                ([&exact[..], b" # comment"].concat(), vec![1], None),
                (
                    [&b"MAIL_MAILER="[..], quote, b"LOG", quote].concat(),
                    vec![1],
                    None,
                ),
                (
                    [&b"OTHER=\"unclosed\n"[..], &exact].concat(),
                    vec![2],
                    Some(1),
                ),
                (
                    [&exact[..], b"\n# MAIL_MAILER mentioned"].concat(),
                    vec![1, 2],
                    None,
                ),
            ]);
        }
        for (data, lines, guard) in cases {
            assert_eq!(
                mailer_line(&data).report(),
                left(&lines, guard),
                "{:?}",
                String::from_utf8_lossy(&data)
            );
        }
    }

    #[test]
    fn orbit_prefix_whitelist_accepts_only_safe_whole_lines_and_names_the_first_refusal() {
        let allowed: [&[u8]; 10] = [
            b"",
            b" \t",
            b"# NOTE=no quotes",
            b"  # comment",
            b"EMPTY=",
            b"BARE=https://fixture.test",
            b"APP_NAME=\"Nick's App\"",
            b"APP_NAME='Nick \"App\"'",
            b"EMPTY=\"\"",
            b"EMPTY=''",
        ];
        for ending in [&b"\n"[..], b"\r\n"] {
            for earlier in allowed {
                let before = [earlier, ending, b"MAIL_MAILER=\"log\"", ending].concat();
                assert_eq!(
                    mailer_line(&before).report(),
                    json!({"status": "changed", "lines": [2]}),
                    "{earlier:?}"
                );
            }
        }
        let refused: [&[u8]; 20] = [
            b"APP_NAME=\"My \\\"App\\\"\"",
            b"# NOTE=one \" quote",
            b"  # NOTE=one ' quote",
            b"# NOTE=back\\slash",
            b"OTHER=\"unclosed",
            b"OTHER='unclosed",
            b"OTHER=\"it's still open",
            b"OTHER=\"escaped \\\"",
            b"OTHER=value # comment",
            b"OTHER=value space",
            b"OTHER= value",
            b"OTHER=value ",
            b" OTHER=value",
            b"export OTHER=value",
            b"OTHER =value",
            b"OTHER='=\"'",
            b"OTHER=\"bad'quote",
            b"X=it's\rY=\"a'",
            b"X=bare\"\rY=\"a",
            b"X='=\"'#",
        ];
        for earlier in refused {
            let before = [&b"# safe first\n"[..], earlier, b"\nMAIL_MAILER=log\nb\"\n"].concat();
            assert_eq!(
                mailer_line(&before).report(),
                left(&[3], Some(2)),
                "{:?}",
                String::from_utf8_lossy(earlier)
            );
        }
        for mail_line in [19, 28] {
            let before: Vec<u8> = (1..=30)
                .map(|line| match line {
                    1 => b"APP_NAME=\"Nick's App\"".to_vec(),
                    l if l == mail_line => b"MAIL_MAILER=\"log\"".to_vec(),
                    l => format!("KEY{l}=\"value{l}\"").into_bytes(),
                })
                .collect::<Vec<_>>()
                .join(&b"\n"[..]);
            assert_eq!(
                mailer_line(&before).report(),
                json!({"status": "changed", "lines": [mail_line]})
            );
        }
        // A later opener cannot put an earlier assignment inside a value.
        assert_eq!(
            mailer_line(b"MAIL_MAILER=log\nLATER=\"unclosed\rtext\n").report(),
            json!({"status": "changed", "lines": [1]})
        );
        assert_eq!(mailer_line(b"MAIL_MAILER=smtp\r\n"), Line::AlreadySmtp);
    }

    #[test]
    fn reports_carry_no_value() {
        let line = mailer_line(b"SECRET=hunter2\nMAIL_MAILER=log\n");
        let report = line.report();
        assert_eq!(report, json!({"lines": [2], "status": "changed"}));
        assert!(!report.to_string().contains("hunter2"));
    }

    #[test]
    fn the_mail_setting_reads_mailpit_or_project() {
        assert_eq!(
            serde_json::from_value::<Mail>(json!("mailpit")).unwrap(),
            Mail::Mailpit
        );
        assert_eq!(
            serde_json::from_value::<Mail>(json!("project")).unwrap(),
            Mail::Project
        );
        assert!(serde_json::from_value::<Mail>(json!("log")).is_err());
        assert_eq!(Mail::default(), Mail::Mailpit);
    }

    #[test]
    fn forgetting_removes_only_this_instance_state() {
        let dir = std::env::temp_dir().join(format!("orbit-mail-{}", std::process::id()));
        let state = dir.to_string_lossy().into_owned();
        for id in [7, 70] {
            std::fs::create_dir_all(format!("{state}/mail/{id}")).unwrap();
            std::fs::write(pending(&state, id), "[]").unwrap();
        }
        forget(&state, 7).unwrap();
        forget(&state, 7).unwrap();
        assert!(!dir.join("mail/7").exists());
        assert!(dir.join("mail/70/activation.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
