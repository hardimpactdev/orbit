//! Read-only Linux host time synchronization observation for Node state, Doctor, and UpCloud
//! UDP-return validation. Never writes config files, steps the clock, or starts/restarts services.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};
use orbit_proto::state::{ObservedUdpEndpoint, TimeObservation, TimeSourceKind, is_public_ip};

use crate::executor::node_setup::{CommandOutput, Files, Host, Invocation, SystemHost};

const CMD_TIMEOUT_SECS: u64 = 5;
const PROC_SELF_STATUS: &str = "/proc/self/status";
const LOCAL_PORT_RANGE_PATH: &str = "/proc/sys/net/ipv4/ip_local_port_range";
const CHRONY_CONF_PATH: &str = "/etc/chrony/chrony.conf";
const DEFAULT_NTP_PORT: u16 = 123;
const CAP_SYS_TIME_BIT: u32 = 25;
const MAX_CONFIG_DEPTH: usize = 4;
const MAX_CONFIG_FILES: usize = 64;
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

const CHRONY_SERVICE: &str = "chrony.service";
const TIMESYNCD_SERVICE: &str = "systemd-timesyncd.service";
const OTHER_NTP_SERVICES: &[&str] = &["ntpd.service", "ntpsec.service", "openntpd.service"];

/// Observes Linux time synchronization state on the live host (read-only).
pub(super) fn observe() -> TimeObservation {
    let mut host = SystemHost;
    observe_with(&Files::system(), &mut host)
}

/// Reads Linux's ephemeral local UDP source port range (`/proc/sys/net/ipv4/ip_local_port_range`).
pub(super) fn read_local_port_range(files: &Files) -> Option<(u16, u16)> {
    let text = fs::read_to_string(files.path(LOCAL_PORT_RANGE_PATH)).ok()?;
    let mut parts = text.split_whitespace();
    let start: u16 = parts.next()?.parse().ok()?;
    let end: u16 = parts.next()?.parse().ok()?;
    (start > 0 && start <= end).then_some((start, end))
}

/// Observes time synchronization state through an injected filesystem and command host.
pub(super) fn observe_with(files: &Files, host: &mut impl Host) -> TimeObservation {
    let mut obs = TimeObservation {
        observed_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)),
        ..TimeObservation::default()
    };

    if is_container_or_unprivileged_clock(files, host) {
        let td = read_timedatectl(host);
        obs.service = Some("host".into());
        obs.synchronized = td.synchronized;
        obs.source_kind = Some(TimeSourceKind::Local);
        obs.public_sources = Some(Vec::new());
        if obs.synchronized == Some(false) {
            obs.problems.push("time.unsynchronized".into());
        }
        return obs;
    }

    let td = read_timedatectl(host);
    let Some(units) = query_units(host) else {
        // `systemctl` itself failed or is unavailable; leave service/sources unknown rather than
        // fabricating `service = "none"`.
        obs.synchronized = td.synchronized;
        finish_problems(&mut obs);
        return obs;
    };

    let kernel_port_range = read_local_port_range(files);

    if units.chrony_active {
        observe_chrony(files, host, &td, kernel_port_range, &mut obs);
    } else if units.timesyncd_active {
        observe_timesyncd(host, &td, kernel_port_range, &mut obs);
    } else if let Some(other) = units.other_active {
        obs.service = Some(other);
        obs.synchronized = td.synchronized;
    } else {
        obs.service = Some("none".into());
        obs.synchronized = td.synchronized;
        obs.problems.push("time.service_inactive".into());
    }

    finish_problems(&mut obs);
    obs
}

fn finish_problems(obs: &mut TimeObservation) {
    if obs.synchronized == Some(false) {
        push_unique(&mut obs.problems, "time.unsynchronized");
    }
    if !obs.offset_within_limit() {
        push_unique(&mut obs.problems, "time.offset_excessive");
    }
}

fn push_unique(list: &mut Vec<String>, code: &str) {
    if !list.iter().any(|existing| existing == code) {
        list.push(code.to_owned());
    }
}

fn observe_chrony(
    files: &Files,
    host: &mut impl Host,
    td: &TimedatectlInfo,
    kernel_port_range: Option<(u16, u16)>,
    obs: &mut TimeObservation,
) {
    obs.service = Some("chrony".into());
    let tracking = run_cmd(host, &["chronyc", "-n", "-c", "tracking"])
        .and_then(|o| parse_chronyc_tracking(&o.stdout));
    let sources = run_cmd(host, &["chronyc", "-n", "-c", "sources"])
        .map(|o| parse_chronyc_sources(&o.stdout));
    let config = parse_chrony_config(files);

    if let Some(t) = &tracking {
        obs.offset_micros = t.offset_micros;
        obs.stratum = t.stratum;
    }

    if let Some(cfg) = &config {
        if let Some(port) = cfg.acquisition_port {
            obs.local_port_start = Some(port);
            obs.local_port_end = Some(port);
        } else if let Some((start, end)) = kernel_port_range {
            obs.local_port_start = Some(start);
            obs.local_port_end = Some(end);
        }
    }

    let mut runtime_public_ips = BTreeSet::new();
    let mut public_sources_valid = false;

    if let Some(srcs) = &sources {
        let total = u32::try_from(srcs.len()).unwrap_or(u32::MAX);
        let reachable =
            u32::try_from(srcs.iter().filter(|s| s.reach > 0).count()).unwrap_or(u32::MAX);
        let selected_source = srcs
            .iter()
            .find(|s| s.reach > 0 && s.is_selected())
            .map(|s| s.name.clone());

        obs.total_sources = Some(total);
        obs.reachable_sources = Some(reachable);
        obs.reference.clone_from(&selected_source);
        obs.synchronized = if selected_source.is_none() {
            Some(false)
        } else if let Some(t) = &tracking {
            Some(t.synchronized)
        } else {
            td.synchronized
        };
        if reachable == 0 {
            push_unique(&mut obs.problems, "time.no_reachable_sources");
        } else if selected_source.is_none() {
            push_unique(&mut obs.problems, "time.no_selected_source");
        }

        let mut endpoints = BTreeSet::new();
        let mut all_network_sources_numeric = true;
        for src in srcs {
            if !src.is_network_source() {
                continue;
            }
            let Ok(ip) = src.name.parse::<IpAddr>() else {
                all_network_sources_numeric = false;
                continue;
            };
            if is_public_ip(ip) {
                runtime_public_ips.insert(ip);
                if let Some(ports) = config
                    .as_ref()
                    .and_then(|c| c.fixed_public_ports.get(&ip))
                    .filter(|p| !p.is_empty())
                {
                    for &port in ports {
                        endpoints.insert(ObservedUdpEndpoint {
                            address: ip.to_string(),
                            port,
                        });
                    }
                } else {
                    endpoints.insert(ObservedUdpEndpoint {
                        address: ip.to_string(),
                        port: DEFAULT_NTP_PORT,
                    });
                }
            }
        }
        if all_network_sources_numeric {
            public_sources_valid = true;
            obs.public_sources = Some(endpoints.into_iter().collect());
        }
    }

    if let Some(cfg) = &config {
        let unexpected_runtime_public = public_sources_valid
            && runtime_public_ips
                .iter()
                .any(|ip| !cfg.fixed_public_ports.contains_key(ip));
        obs.source_kind = classify_source_kind(
            !cfg.fixed_public_ports.is_empty(),
            cfg.has_rotating,
            cfg.has_local,
            unexpected_runtime_public,
        );
    }
}

fn observe_timesyncd(
    host: &mut impl Host,
    td: &TimedatectlInfo,
    kernel_port_range: Option<(u16, u16)>,
    obs: &mut TimeObservation,
) {
    obs.service = Some("systemd-timesyncd".into());
    obs.synchronized = td.synchronized;
    if let Some((start, end)) = kernel_port_range {
        obs.local_port_start = Some(start);
        obs.local_port_end = Some(end);
    }
    let Some(out) = run_cmd(host, &["timedatectl", "show-timesync", "--all"]) else {
        return;
    };
    let info = parse_timesync_show(&out.stdout);
    obs.reference = info.server_address.clone().or(info.server_name.clone());

    // systemd-timesyncd uses Link/Runtime/SystemNTPServers when any are configured and only falls
    // back to FallbackNTPServers when all three are empty.
    let explicit: Vec<&str> = info
        .link_servers
        .iter()
        .chain(&info.runtime_servers)
        .chain(&info.system_servers)
        .map(String::as_str)
        .collect();
    let effective: Vec<&str> = if explicit.is_empty() {
        info.fallback_servers.iter().map(String::as_str).collect()
    } else {
        explicit
    };

    let mut fixed_public = BTreeSet::new();
    let mut has_rotating = false;
    let mut has_local = false;
    for entry in &effective {
        match entry.parse::<IpAddr>() {
            Ok(ip) if is_public_ip(ip) => {
                fixed_public.insert(ip);
            }
            Ok(_) => has_local = true,
            Err(_) => has_rotating = true,
        }
    }
    if let Some(name) = info.server_name.as_deref()
        && name.parse::<IpAddr>().is_err()
    {
        has_rotating = true;
    }

    let mut active_public = fixed_public.clone();
    let mut unexpected_runtime_public = false;
    if let Some(addr) = info.server_address.as_deref()
        && let Ok(ip) = addr.parse::<IpAddr>()
        && is_public_ip(ip)
    {
        if !fixed_public.contains(&ip) {
            unexpected_runtime_public = true;
        }
        active_public.insert(ip);
    }

    obs.source_kind = classify_source_kind(
        !fixed_public.is_empty(),
        has_rotating,
        has_local,
        unexpected_runtime_public,
    );
    if !effective.is_empty() || info.server_address.is_some() {
        obs.public_sources = Some(
            active_public
                .into_iter()
                .map(|ip| ObservedUdpEndpoint {
                    address: ip.to_string(),
                    port: DEFAULT_NTP_PORT,
                })
                .collect(),
        );
    }
}

fn classify_source_kind(
    has_fixed_public: bool,
    has_rotating: bool,
    has_local: bool,
    unexpected_runtime_public: bool,
) -> Option<TimeSourceKind> {
    if has_rotating && has_fixed_public {
        Some(TimeSourceKind::Mixed)
    } else if has_rotating {
        Some(TimeSourceKind::Rotating)
    } else if has_fixed_public && unexpected_runtime_public {
        Some(TimeSourceKind::Mixed)
    } else if has_fixed_public {
        Some(TimeSourceKind::Fixed)
    } else if unexpected_runtime_public {
        Some(TimeSourceKind::Rotating)
    } else if has_local {
        Some(TimeSourceKind::Local)
    } else {
        None
    }
}

fn run_cmd(host: &mut impl Host, argv: &[&str]) -> Option<CommandOutput> {
    host.execute(&Invocation::new(argv, CMD_TIMEOUT_SECS))
        .ok()
        .filter(|o| o.code == 0)
}

fn has_cap_sys_time(files: &Files) -> Option<bool> {
    let content = fs::read_to_string(files.path(PROC_SELF_STATUS)).ok()?;
    for line in content.lines() {
        if let Some(raw) = line.strip_prefix("CapEff:") {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let mask = u64::from_str_radix(trimmed, 16).ok()?;
            return Some((mask & (1_u64 << CAP_SYS_TIME_BIT)) != 0);
        }
    }
    None
}

fn is_container(host: &mut impl Host) -> bool {
    run_cmd(host, &["systemd-detect-virt", "-c"]).is_some_and(|out| {
        let kind = out.stdout.trim();
        !kind.is_empty() && kind != "none"
    })
}

fn is_container_or_unprivileged_clock(files: &Files, host: &mut impl Host) -> bool {
    is_container(host) || has_cap_sys_time(files) == Some(false)
}

#[derive(Debug, Default)]
struct TimeUnits {
    chrony_active: bool,
    timesyncd_active: bool,
    other_active: Option<String>,
}

fn query_units(host: &mut impl Host) -> Option<TimeUnits> {
    let mut argv = vec![
        "systemctl",
        "show",
        "--property=Id,ActiveState",
        CHRONY_SERVICE,
        TIMESYNCD_SERVICE,
    ];
    argv.extend_from_slice(OTHER_NTP_SERVICES);
    let out = run_cmd(host, &argv)?;
    if out.stdout.trim().is_empty() {
        return None;
    }
    let mut units = TimeUnits::default();
    let mut saw_id = false;
    for block in out.stdout.split("\n\n") {
        let mut id = "";
        let mut active = false;
        for line in block.lines() {
            if let Some(v) = line.strip_prefix("Id=") {
                id = v.trim();
                if !id.is_empty() {
                    saw_id = true;
                }
            } else if let Some(v) = line.strip_prefix("ActiveState=") {
                active = v.trim() == "active";
            }
        }
        if !active {
            continue;
        }
        match id {
            CHRONY_SERVICE => units.chrony_active = true,
            TIMESYNCD_SERVICE => units.timesyncd_active = true,
            other if !other.is_empty() && units.other_active.is_none() => {
                units.other_active = Some(other.trim_end_matches(".service").to_owned());
            }
            _ => {}
        }
    }
    saw_id.then_some(units)
}

#[derive(Debug, Default)]
struct TimedatectlInfo {
    synchronized: Option<bool>,
}

fn read_timedatectl(host: &mut impl Host) -> TimedatectlInfo {
    let Some(out) = run_cmd(host, &["timedatectl", "show", "--property=NTPSynchronized"]) else {
        return TimedatectlInfo::default();
    };
    parse_timedatectl_show(&out.stdout)
}

fn parse_timedatectl_show(output: &str) -> TimedatectlInfo {
    let mut info = TimedatectlInfo::default();
    for line in output.lines() {
        if let Some(v) = line.strip_prefix("NTPSynchronized=") {
            info.synchronized = match v.trim() {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            };
        }
    }
    info
}

#[derive(Debug, Default)]
struct TimesyncInfo {
    server_address: Option<String>,
    server_name: Option<String>,
    system_servers: Vec<String>,
    fallback_servers: Vec<String>,
    link_servers: Vec<String>,
    runtime_servers: Vec<String>,
}

fn parse_timesync_show(output: &str) -> TimesyncInfo {
    let mut info = TimesyncInfo::default();
    let words = |v: &str| {
        v.split_whitespace()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };
    for line in output.lines() {
        if let Some(v) = line.strip_prefix("ServerAddress=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                info.server_address = Some(trimmed.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("ServerName=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                info.server_name = Some(trimmed.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("SystemNTPServers=") {
            info.system_servers = words(v);
        } else if let Some(v) = line.strip_prefix("FallbackNTPServers=") {
            info.fallback_servers = words(v);
        } else if let Some(v) = line.strip_prefix("LinkNTPServers=") {
            info.link_servers = words(v);
        } else if let Some(v) = line.strip_prefix("RuntimeNTPServers=") {
            info.runtime_servers = words(v);
        }
    }
    info
}

#[derive(Debug, PartialEq, Eq)]
struct ChronycTracking {
    synchronized: bool,
    offset_micros: Option<i64>,
    stratum: Option<u8>,
}

fn parse_chronyc_tracking(csv: &str) -> Option<ChronycTracking> {
    let line = csv.lines().find(|l| !l.trim().is_empty())?;
    let fields: Vec<&str> = line.split(',').collect();
    if fields.len() < 14 {
        return None;
    }
    let stratum = fields[2].trim().parse::<u8>().ok()?;
    let valid_stratum = (1..=15).contains(&stratum);
    let leap = fields[13].trim();
    let synchronized = valid_stratum
        && !leap.eq_ignore_ascii_case("Not synchronised")
        && !leap.eq_ignore_ascii_case("Not synchronized");
    let offset_micros = valid_stratum
        .then(|| {
            fields[4]
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|secs| (secs * 1_000_000.0).round() as i64)
        })
        .flatten();
    Some(ChronycTracking {
        synchronized,
        offset_micros,
        stratum: valid_stratum.then_some(stratum),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ChronycSource {
    mode: char,
    state: char,
    name: String,
    reach: u16,
}

impl ChronycSource {
    fn is_selected(&self) -> bool {
        self.state == '*'
    }

    fn is_network_source(&self) -> bool {
        matches!(self.mode, '^' | '=')
    }
}

fn parse_chronyc_sources(csv: &str) -> Vec<ChronycSource> {
    let mut out = Vec::new();
    for line in csv.lines() {
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() < 6 {
            continue;
        }
        let mode = fields[0].trim().chars().next().unwrap_or('?');
        let state = fields[1].trim().chars().next().unwrap_or('?');
        let name = fields[2].trim();
        let Ok(reach) = u16::from_str_radix(fields[5].trim(), 8) else {
            continue;
        };
        if !name.is_empty() {
            out.push(ChronycSource {
                mode,
                state,
                name: name.to_owned(),
                reach,
            });
        }
    }
    out
}

#[derive(Debug, Default)]
struct ChronyConfigSummary {
    acquisition_port: Option<u16>,
    fixed_public_ports: BTreeMap<IpAddr, BTreeSet<u16>>,
    has_rotating: bool,
    has_local: bool,
}

fn parse_chrony_config(files: &Files) -> Option<ChronyConfigSummary> {
    let mut summary = ChronyConfigSummary::default();
    let mut visited = BTreeSet::new();
    parse_chrony_file(
        files,
        &files.path(CHRONY_CONF_PATH),
        0,
        &mut visited,
        &mut summary,
    )
    .ok()?;
    Some(summary)
}

fn parse_chrony_file(
    files: &Files,
    path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    summary: &mut ChronyConfigSummary,
) -> io::Result<()> {
    if depth > MAX_CONFIG_DEPTH || visited.len() >= MAX_CONFIG_FILES {
        return Err(io::Error::other("chrony config include limit exceeded"));
    }
    let key = path.to_path_buf();
    if !visited.insert(key) {
        return Ok(());
    }
    let meta = fs::metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::other("chrony config file invalid or too large"));
    }
    let text = fs::read_to_string(path)?;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with('!')
            || line.starts_with(';')
            || line.starts_with('%')
        {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(&directive) = tokens.first() else {
            continue;
        };
        let directive_lower = directive.to_ascii_lowercase();
        match directive_lower.as_str() {
            "acquisitionport" => {
                if let Some(port) = tokens.get(1).and_then(|v| v.parse::<u16>().ok()) {
                    summary.acquisition_port = (port > 0).then_some(port);
                }
            }
            "pool" => {
                if tokens.len() >= 2 {
                    summary.has_rotating = true;
                }
            }
            "server" | "peer" => {
                if let Some(&target) = tokens.get(1) {
                    let port = parse_source_port(&tokens[2..]);
                    match target.parse::<IpAddr>() {
                        Ok(ip) if is_public_ip(ip) => {
                            summary
                                .fixed_public_ports
                                .entry(ip)
                                .or_default()
                                .insert(port);
                        }
                        Ok(_) => summary.has_local = true,
                        Err(_) => summary.has_rotating = true,
                    }
                }
            }
            "refclock" => {
                summary.has_local = true;
            }
            "confdir" => {
                for &dir in &tokens[1..] {
                    read_dropin_dir(files, dir, "conf", depth + 1, visited, summary)?;
                }
            }
            "sourcedir" => {
                for &dir in &tokens[1..] {
                    read_dropin_dir(files, dir, "sources", depth + 1, visited, summary)?;
                }
            }
            "include" => {
                if let Some(&pattern) = tokens.get(1) {
                    read_include_pattern(files, pattern, depth + 1, visited, summary)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_source_port(options: &[&str]) -> u16 {
    let mut port = DEFAULT_NTP_PORT;
    for pair in options.windows(2) {
        if pair[0].eq_ignore_ascii_case("port")
            && let Ok(parsed) = pair[1].parse::<u16>()
            && parsed > 0
        {
            port = parsed;
        }
    }
    port
}

fn read_dropin_dir(
    files: &Files,
    dir: &str,
    ext: &str,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    summary: &mut ChronyConfigSummary,
) -> io::Result<()> {
    let entries = match fs::read_dir(files.path(dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            paths.push(path);
        }
    }
    paths.sort();
    for path in paths {
        parse_chrony_file(files, &path, depth, visited, summary)?;
    }
    Ok(())
}

fn read_include_pattern(
    files: &Files,
    pattern: &str,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    summary: &mut ChronyConfigSummary,
) -> io::Result<()> {
    if let Some((dir, file_pat)) = pattern.rsplit_once('/')
        && file_pat.contains('*')
    {
        let (prefix, suffix) = file_pat
            .split_once('*')
            .expect("contains('*') guarantees split");
        if suffix.contains('*') {
            return Err(io::Error::other(
                "unsupported multi-wildcard chrony include",
            ));
        }
        let entries = match fs::read_dir(files.path(dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(prefix) && name.ends_with(suffix) {
                paths.push(entry.path());
            }
        }
        paths.sort();
        for path in paths {
            parse_chrony_file(files, &path, depth, visited, summary)?;
        }
        return Ok(());
    }
    match parse_chrony_file(files, &files.path(pattern), depth, visited, summary) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeHost {
        units_out: Option<String>,
        tracking_out: Option<String>,
        sources_out: Option<String>,
        timedatectl_out: Option<String>,
        timesync_out: Option<String>,
        container_virt: Option<String>,
    }

    impl Default for FakeHost {
        fn default() -> Self {
            Self {
                units_out: Some(
                    "Id=chrony.service\nActiveState=active\n\nId=systemd-timesyncd.service\nActiveState=inactive\n"
                        .into(),
                ),
                tracking_out: Some(
                    "A29FC801,162.159.200.1,3,1765800000.123456,-0.000124,0.000050,0.000100,0.012,0.004,0.000200,0.001,64,1.2,Normal\n"
                        .into(),
                ),
                sources_out: Some(
                    "^,*,162.159.200.1,3,8,377,32,-0.000120,-0.000124,0.000400\n\
                     ^,+,162.159.200.123,3,8,377,28,0.000040,0.000044,0.000350\n\
                     ^,+,2606:4700:f1::1,3,8,377,31,0.000080,0.000082,0.000380\n\
                     ^,+,2606:4700:f1::123,3,8,377,29,0.000090,0.000091,0.000390\n"
                        .into(),
                ),
                timedatectl_out: Some("NTPSynchronized=yes\n".into()),
                timesync_out: None,
                container_virt: None,
            }
        }
    }

    impl Host for FakeHost {
        fn execute(&mut self, inv: &Invocation) -> Result<CommandOutput, String> {
            let ok = |stdout: &str| CommandOutput {
                code: 0,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            };
            let fail = || CommandOutput {
                code: 1,
                stdout: String::new(),
                stderr: "unavailable".into(),
            };
            match inv.argv.first().map(String::as_str) {
                Some("systemd-detect-virt") => Ok(match &self.container_virt {
                    Some(kind) => ok(kind),
                    None => fail(),
                }),
                Some("systemctl") => Ok(match &self.units_out {
                    Some(s) => ok(s),
                    None => fail(),
                }),
                Some("chronyc") => {
                    let sub = inv.argv.last().map(String::as_str);
                    Ok(match sub {
                        Some("tracking") => self.tracking_out.as_deref().map_or_else(fail, ok),
                        Some("sources") => self.sources_out.as_deref().map_or_else(fail, ok),
                        _ => fail(),
                    })
                }
                Some("timedatectl") => {
                    let sub = inv.argv.get(1).map(String::as_str);
                    Ok(match sub {
                        Some("show") => self.timedatectl_out.as_deref().map_or_else(fail, ok),
                        Some("show-timesync") => self.timesync_out.as_deref().map_or_else(fail, ok),
                        _ => fail(),
                    })
                }
                _ => Ok(fail()),
            }
        }
    }

    fn seed_files(dir: &Path, chrony_conf: Option<&str>) -> Files {
        let files = Files {
            root: dir.to_path_buf(),
            uid: 0,
            gid: 0,
        };
        let status = files.path(PROC_SELF_STATUS);
        fs::create_dir_all(status.parent().unwrap()).unwrap();
        fs::write(&status, "Name:\torbit-agent\nCapEff:\t000001ffffffffff\n").unwrap();
        let range = files.path(LOCAL_PORT_RANGE_PATH);
        fs::create_dir_all(range.parent().unwrap()).unwrap();
        fs::write(&range, "32768\t60999\n").unwrap();
        if let Some(conf) = chrony_conf {
            let p = files.path(CHRONY_CONF_PATH);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, conf).unwrap();
        }
        files
    }

    #[test]
    fn chrony_fixed_ipv4_and_ipv6_sources_and_no_jitter_in_facts() {
        let dir = tempfile::tempdir().unwrap();
        let conf = "\
confdir /etc/chrony/conf.d
server 162.159.200.1 iburst
server 162.159.200.123 iburst
server 2606:4700:f1::1 iburst
server 2606:4700:f1::123 iburst
sourcedir /run/chrony-dhcp
sourcedir /etc/chrony/sources.d
";
        let files = seed_files(dir.path(), Some(conf));
        let mut host = FakeHost::default();
        let obs1 = observe_with(&files, &mut host);

        assert_eq!(obs1.service.as_deref(), Some("chrony"));
        assert_eq!(obs1.synchronized, Some(true));
        assert_eq!(obs1.offset_micros, Some(-124));
        assert_eq!(obs1.stratum, Some(3));
        assert_eq!(obs1.reference.as_deref(), Some("162.159.200.1"));
        assert_eq!(obs1.reachable_sources, Some(4));
        assert_eq!(obs1.total_sources, Some(4));
        assert_eq!(obs1.source_kind, Some(TimeSourceKind::Fixed));
        assert_eq!(obs1.local_port_start, Some(32_768));
        assert_eq!(obs1.local_port_end, Some(60_999));
        assert!(obs1.problems.is_empty());
        assert_eq!(
            obs1.public_sources,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "162.159.200.1".into(),
                    port: 123,
                },
                ObservedUdpEndpoint {
                    address: "162.159.200.123".into(),
                    port: 123,
                },
                ObservedUdpEndpoint {
                    address: "2606:4700:f1::1".into(),
                    port: 123,
                },
                ObservedUdpEndpoint {
                    address: "2606:4700:f1::123".into(),
                    port: 123,
                },
            ])
        );

        // Sub-threshold offset jitter and newer sampling timestamp produce identical facts.
        host.tracking_out = Some(
            "A29FC801,162.159.200.1,3,1765800030.123456,0.004500,0.000050,0.000100,0.012,0.004,0.000200,0.001,64,1.2,Normal\n"
                .into(),
        );
        let obs2 = observe_with(&files, &mut host);
        assert_eq!(obs2.offset_micros, Some(4_500));
        assert_eq!(obs1.facts(), obs2.facts());

        // Crossing 1s threshold flips facts and emits time.offset_excessive.
        host.tracking_out = Some(
            "A29FC801,162.159.200.1,3,1765800060.123456,1.250000,0.000050,0.000100,0.012,0.004,0.000200,0.001,64,1.2,Normal\n"
                .into(),
        );
        let obs3 = observe_with(&files, &mut host);
        assert_ne!(obs1.facts(), obs3.facts());
        assert_eq!(obs3.problems, vec!["time.offset_excessive"]);
    }

    #[test]
    fn chrony_stock_ubuntu_pool_marks_rotating_without_false_problems() {
        let dir = tempfile::tempdir().unwrap();
        let conf = "\
# Stock Ubuntu chrony.conf
confdir /etc/chrony/conf.d
pool ntp.ubuntu.com iburst maxsources 4
sourcedir /run/chrony-dhcp
sourcedir /etc/chrony/sources.d
";
        let files = seed_files(dir.path(), Some(conf));
        let mut host = FakeHost::default();
        let obs = observe_with(&files, &mut host);

        assert_eq!(obs.service.as_deref(), Some("chrony"));
        assert_eq!(obs.synchronized, Some(true));
        assert_eq!(obs.source_kind, Some(TimeSourceKind::Rotating));
        assert_eq!(obs.public_sources.as_ref().map(Vec::len), Some(4));
        assert!(obs.problems.is_empty());
    }

    #[test]
    fn chrony_fixed_acquisitionport_custom_port_and_mixed_detection() {
        let dir = tempfile::tempdir().unwrap();
        let conf = "\
confdir /etc/chrony/conf.d
server 162.159.200.1 port 1123 iburst
acquisitionport 41234
";
        let files = seed_files(dir.path(), Some(conf));
        let mut host = FakeHost {
            sources_out: Some(
                "^,*,162.159.200.1,3,8,377,32,-0.000120,-0.000124,0.000400\n\
                 #,+,PHC0,0,4,377,10,0.000001,0.000001,0.000001\n"
                    .into(),
            ),
            ..FakeHost::default()
        };
        let obs = observe_with(&files, &mut host);
        assert_eq!(obs.source_kind, Some(TimeSourceKind::Fixed));
        assert_eq!(obs.local_port_start, Some(41_234));
        assert_eq!(obs.local_port_end, Some(41_234));
        assert_eq!(
            obs.public_sources,
            Some(vec![ObservedUdpEndpoint {
                address: "162.159.200.1".into(),
                port: 1123,
            }])
        );

        // An unexpected runtime public IP not declared in chrony.conf downgrades Fixed -> Mixed.
        host.sources_out = Some(
            "^,*,162.159.200.1,3,8,377,32,-0.000120,-0.000124,0.000400\n\
             ^,+,91.189.91.157,2,8,377,14,0.000100,0.000100,0.000300\n"
                .into(),
        );
        let mixed = observe_with(&files, &mut host);
        assert_eq!(mixed.source_kind, Some(TimeSourceKind::Mixed));
        assert_eq!(mixed.public_sources.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn timesyncd_distinguishes_rotating_fallback_from_fixed_system_servers() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), None);
        let mut host = FakeHost {
            units_out: Some(
                "Id=chrony.service\nActiveState=inactive\n\nId=systemd-timesyncd.service\nActiveState=active\n"
                    .into(),
            ),
            timesync_out: Some(
                "LinkNTPServers=\nSystemNTPServers=\nRuntimeNTPServers=\nFallbackNTPServers=ntp.ubuntu.com\nServerName=ntp.ubuntu.com\nServerAddress=185.125.190.56\n"
                    .into(),
            ),
            ..FakeHost::default()
        };
        let rotating = observe_with(&files, &mut host);
        assert_eq!(rotating.service.as_deref(), Some("systemd-timesyncd"));
        assert_eq!(rotating.source_kind, Some(TimeSourceKind::Rotating));
        assert_eq!(rotating.local_port_start, Some(32_768));
        assert_eq!(rotating.local_port_end, Some(60_999));
        assert_eq!(
            rotating.public_sources,
            Some(vec![ObservedUdpEndpoint {
                address: "185.125.190.56".into(),
                port: 123,
            }])
        );

        host.timesync_out = Some(
            "LinkNTPServers=\nSystemNTPServers=162.159.200.1 2606:4700:f1::1\nRuntimeNTPServers=\nFallbackNTPServers=ntp.ubuntu.com\nServerName=162.159.200.1\nServerAddress=162.159.200.1\n"
                .into(),
        );
        let fixed = observe_with(&files, &mut host);
        assert_eq!(fixed.source_kind, Some(TimeSourceKind::Fixed));
        assert_eq!(
            fixed.public_sources,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "162.159.200.1".into(),
                    port: 123,
                },
                ObservedUdpEndpoint {
                    address: "2606:4700:f1::1".into(),
                    port: 123,
                },
            ])
        );
    }

    #[test]
    fn unprivileged_container_other_daemon_inactive_and_unknown_evidence_are_honest() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), None);

        // Unprivileged container reports host-managed local clock.
        let mut ct = FakeHost {
            container_virt: Some("lxc\n".into()),
            ..FakeHost::default()
        };
        let obs_ct = observe_with(&files, &mut ct);
        assert_eq!(obs_ct.service.as_deref(), Some("host"));
        assert_eq!(obs_ct.source_kind, Some(TimeSourceKind::Local));
        assert_eq!(obs_ct.public_sources, Some(Vec::new()));
        assert!(obs_ct.problems.is_empty());

        // Unknown/other daemon reports service name honestly with null sources/kind.
        let mut other = FakeHost {
            units_out: Some("Id=openntpd.service\nActiveState=active\n".into()),
            ..FakeHost::default()
        };
        let obs_other = observe_with(&files, &mut other);
        assert_eq!(obs_other.service.as_deref(), Some("openntpd"));
        assert_eq!(obs_other.source_kind, None);
        assert_eq!(obs_other.public_sources, None);
        assert_eq!(obs_other.local_port_start, None);

        // systemctl unavailable leaves service unknown rather than claiming inactive.
        let mut unknown = FakeHost {
            units_out: None,
            timedatectl_out: None,
            ..FakeHost::default()
        };
        let obs_unknown = observe_with(&files, &mut unknown);
        assert_eq!(obs_unknown.service, None);
        assert_eq!(obs_unknown.synchronized, None);
        assert!(obs_unknown.problems.is_empty());

        // No active time service emits time.service_inactive.
        let mut none = FakeHost {
            units_out: Some("Id=chrony.service\nActiveState=inactive\n".into()),
            timedatectl_out: Some("NTPSynchronized=no\n".into()),
            ..FakeHost::default()
        };
        let obs_none = observe_with(&files, &mut none);
        assert_eq!(obs_none.service.as_deref(), Some("none"));
        assert_eq!(
            obs_none.problems,
            vec!["time.service_inactive", "time.unsynchronized"]
        );
    }

    #[test]
    fn chrony_case_insensitive_directives_and_options_preserve_paths_and_block_bypass() {
        let dir = tempfile::tempdir().unwrap();
        let conf = "\
% Chrony percent comment
CONFDIR /etc/chrony/Conf.D
SOURCEDIR /etc/chrony/Sources.D
InClUdE /etc/chrony/Extra/*.conf
SERVER 162.159.200.1 IBURST PORT 1123
Peer 2606:4700:F1::1 Port 2123
";
        let files = seed_files(dir.path(), Some(conf));
        let conf_d = files.path("/etc/chrony/Conf.D/10-Port.conf");
        fs::create_dir_all(conf_d.parent().unwrap()).unwrap();
        fs::write(&conf_d, "ACQUISITIONPORT 31234\n").unwrap();
        let extra = files.path("/etc/chrony/Extra/Local.conf");
        fs::create_dir_all(extra.parent().unwrap()).unwrap();
        fs::write(&extra, "REFCLOCK SHM 0 refid GPS\n").unwrap();

        let mut host = FakeHost {
            sources_out: Some(
                "^,*,162.159.200.1,3,8,377,32,-0.000120,-0.000124,0.000400\n\
                 =,+,2606:4700:f1::1,3,8,377,28,0.000040,0.000044,0.000350\n"
                    .into(),
            ),
            ..FakeHost::default()
        };
        let obs = observe_with(&files, &mut host);
        assert_eq!(obs.source_kind, Some(TimeSourceKind::Fixed));
        assert_eq!(obs.local_port_start, Some(31_234));
        assert_eq!(obs.local_port_end, Some(31_234));
        assert_eq!(
            obs.public_sources,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "162.159.200.1".into(),
                    port: 1123,
                },
                ObservedUdpEndpoint {
                    address: "2606:4700:f1::1".into(),
                    port: 2123,
                },
            ])
        );

        // Uppercase POOL in a mixed-case SOURCEDIR drop-in must classify as Mixed (never bypass).
        let pool_dropin = files.path("/etc/chrony/Sources.D/99-Pool.sources");
        fs::create_dir_all(pool_dropin.parent().unwrap()).unwrap();
        fs::write(&pool_dropin, "POOL ntp.ubuntu.com IBURST MAXSOURCES 4\n").unwrap();
        let mixed = observe_with(&files, &mut host);
        assert_eq!(mixed.source_kind, Some(TimeSourceKind::Mixed));

        // Uppercase POOL alone classifies as Rotating.
        let pool_dir = tempfile::tempdir().unwrap();
        let pool_files = seed_files(pool_dir.path(), Some("POOL ntp.ubuntu.com IBURST\n"));
        let rotating = observe_with(&pool_files, &mut host);
        assert_eq!(rotating.source_kind, Some(TimeSourceKind::Rotating));
    }
}
