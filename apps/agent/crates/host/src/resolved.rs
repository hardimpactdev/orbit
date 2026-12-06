//! `resolved.link.ensure`: the DNS servers, routing domains and default-route flag of one link. The Gateway sends the
//! link and every value. The commands are fixed: `resolvectl dns`, `resolvectl domain` and `resolvectl default-route`.

use std::net::IpAddr;

use serde::Deserialize;

use crate::{invalid, parse, Failure, System};

/// Each `resolvectl` call's time limit, in seconds.
const SECONDS: u32 = 10;

/// The most DNS servers one link order names.
const MAX_SERVERS: usize = 8;

/// The most routing domains one link order names.
const MAX_DOMAINS: usize = 512;

/// The longest interface name Linux holds (`IFNAMSIZ` without the trailing NUL).
const MAX_LINK: usize = 15;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    link: String,
    servers: Vec<String>,
    domains: Vec<String>,
    default_route: bool,
}

struct State {
    servers: Vec<Endpoint>,
    domains: Vec<String>,
    default_route: bool,
}

/// One DNS server as `resolvectl dns` prints it.
enum Endpoint {
    /// A plain address, with no port, interface index or TLS server name.
    Address(IpAddr),
    /// An address plus a port, an interface index or a TLS server name.
    Extended,
}

/// Converges the DNS servers, routing domains and default-route flag of one link.
///
/// The order is `{"link", "servers", "domains", "default_route"}`. It reads the link with `resolvectl dns`,
/// `resolvectl domain` and `resolvectl default-route`, changes only a setting that differs, reads the three back, and
/// answers how many changed. A repeat answers `0`. Each command takes the link as its own argument. A failed command
/// runs no further command. An empty server or domain list is cleared with one empty argument, fixed in this code.
/// A server printed with a port, a TLS server name or an interface index differs from the plain address and is replaced.
///
/// # Errors
///
/// `host.input_invalid` for an input outside its shape, before any command. `resolved.ensure_failed` when a command
/// fails, the link is absent or named twice, or a value cannot be read. `resolved.not_converged` when the read-back
/// differs.
pub fn link_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    if input.get("state").is_some() {
        return link_revert(system, input);
    }
    let input: Input = parse(input)?;
    if !link_name(&input.link) {
        return Err(invalid("link"));
    }
    let wanted = address_list(&input.servers).map_err(invalid)?;
    domain_list(&input.domains).map_err(invalid)?;
    let link = input.link.as_str();
    let held = read(system, link)?;
    let mut changes = 0;
    if !servers_match(&held.servers, &wanted) {
        apply(system, "dns", link, &input.servers)?;
        changes += 1;
    }
    if held.domains != input.domains {
        apply(system, "domain", link, &input.domains)?;
        changes += 1;
    }
    let default_route = if changes > 0 {
        flag(&field(system, "default-route", link)?)?
    } else {
        held.default_route
    };
    if default_route != input.default_route {
        let flag = if input.default_route { "yes" } else { "no" };
        apply(system, "default-route", link, &[flag.to_owned()])?;
        changes += 1;
    }
    let back = read(system, link)?;
    if !servers_match(&back.servers, &wanted)
        || back.domains != input.domains
        || back.default_route != input.default_route
    {
        return Err(failure(
            "resolved.not_converged",
            link,
            "the link read back differs",
        ));
    }
    Ok(changes)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevertInput {
    link: String,
    state: String,
    unless_path: String,
}

/// `{"link", "state": "reverted", "unless_path"}` (feature `resolved.link.ensure_revert`): `resolvectl revert <link>`, run
/// only while the link exists and `unless_path` is absent, the guard a Gateway DNS role keeps when its link is owned by
/// a `WireGuard` DNS hook. Answers `1` when it reverted and `0` when a guard held. The command and its argument are fixed.
fn link_revert(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let input: RevertInput = parse(input)?;
    if input.state != "reverted" || !link_name(&input.link) || !crate::bounded(&input.unless_path) {
        return Err(invalid("revert: link, state reverted and an absolute unless_path"));
    }
    let link = input.link.as_str();
    if system.path(&input.unless_path).symlink_metadata().is_ok()
        || system.path(&format!("/sys/class/net/{link}")).symlink_metadata().is_err()
    {
        return Ok(0);
    }
    system
        .change(SECONDS, &crate::strings(&["resolvectl", "revert", link]))
        .map_err(|detail| failure("resolved.ensure_failed", link, &detail))?;
    Ok(1)
}

fn read(system: &impl System, link: &str) -> Result<State, Failure> {
    let servers = endpoints(&field(system, "dns", link)?)?;
    let domains = field(system, "domain", link)?;
    let default_route = flag(&field(system, "default-route", link)?)?;
    Ok(State {
        servers,
        domains,
        default_route,
    })
}

fn field(system: &impl System, verb: &str, link: &str) -> Result<Vec<String>, Failure> {
    let stdout = system
        .run(SECONDS, &crate::strings(&["resolvectl", verb, link]))
        .map_err(|_| command_failed(link, verb))?;
    values(&stdout, link).map_err(|detail| failure("resolved.ensure_failed", link, detail))
}

fn apply(system: &impl System, verb: &str, link: &str, values: &[String]) -> Result<(), Failure> {
    let mut argv = crate::strings(&["resolvectl", verb, link]);
    if values.is_empty() {
        argv.push(String::new());
    } else {
        argv.extend(values.iter().cloned());
    }
    system
        .change(SECONDS, &argv)
        .map(|_| ())
        .map_err(|_| command_failed(link, verb))
}

/// One `Link <index> (<name>): <values>` entry and any indented continuation lines that follow it.
/// Every other entry, `Global:` included, is ignored. The named link twice is an error.
fn values(stdout: &str, link: &str) -> Result<Vec<String>, &'static str> {
    let mut found: Option<Vec<String>> = None;
    let mut collecting = false;
    for line in stdout.lines() {
        if collecting {
            if line.starts_with([' ', '\t']) {
                if let Some(items) = found.as_mut() {
                    items.extend(line.split_whitespace().map(str::to_owned));
                }
                continue;
            }
            collecting = false;
        }
        let Some((name, items)) = link_line(line) else {
            continue;
        };
        if name != link {
            continue;
        }
        if found.is_some() {
            return Err("the link is named twice");
        }
        found = Some(items);
        collecting = true;
    }
    found.ok_or("the link is absent")
}

fn link_line(line: &str) -> Option<(&str, Vec<String>)> {
    let rest = line.strip_prefix("Link ")?;
    let (index, rest) = rest.split_once(' ')?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rest = rest.strip_prefix('(')?;
    let (name, rest) = rest.split_once("):")?;
    if name.is_empty() {
        return None;
    }
    Some((name, rest.split_whitespace().map(str::to_owned).collect()))
}

/// The observed servers match when each one is that plain address. A port, an interface index or a TLS server name
/// is part of the endpoint, so the endpoint differs and the plain address replaces it.
fn servers_match(observed: &[Endpoint], wanted: &[IpAddr]) -> bool {
    observed.len() == wanted.len()
        && observed.iter().zip(wanted).all(
            |(endpoint, address)| matches!(endpoint, Endpoint::Address(held) if held == address),
        )
}

fn endpoints(values: &[String]) -> Result<Vec<Endpoint>, Failure> {
    values.iter().map(|value| endpoint(value)).collect()
}

/// `resolvectl` prints `address`, `address:port`, `address#name`, `address%index`, and those parts together.
/// An IPv6 address with a port is `[address]:port`. The order names a plain address, so any added part differs.
fn endpoint(value: &str) -> Result<Endpoint, Failure> {
    let (host, server_name) = take_server_name(value)?;
    let (host, interface) = take_interface(host)?;
    let (address, port) = take_address(host)?;
    if port.is_none() && interface.is_none() && server_name.is_none() {
        return Ok(Endpoint::Address(address));
    }
    Ok(Endpoint::Extended)
}

fn take_server_name(value: &str) -> Result<(&str, Option<&str>), Failure> {
    let Some((host, name)) = value.split_once('#') else {
        return Ok((value, None));
    };
    if !tls_server_name(name) {
        return Err(not_an_address());
    }
    Ok((host, Some(name)))
}

fn take_interface(value: &str) -> Result<(&str, Option<&str>), Failure> {
    let Some((host, interface)) = value.split_once('%') else {
        return Ok((value, None));
    };
    if !interface_suffix(interface) {
        return Err(not_an_address());
    }
    Ok((host, Some(interface)))
}

fn take_address(value: &str) -> Result<(IpAddr, Option<u16>), Failure> {
    if let Some(rest) = value.strip_prefix('[') {
        let (address, port) = bracketed_address(rest)?;
        return Ok((address, Some(port)));
    }
    if let Ok(address) = value.parse::<IpAddr>() {
        return Ok((address, None));
    }
    let (address, port) = ipv4_with_port(value)?;
    Ok((address, Some(port)))
}

fn bracketed_address(rest: &str) -> Result<(IpAddr, u16), Failure> {
    let Some((inside, after)) = rest.split_once(']') else {
        return Err(not_an_address());
    };
    let address = inside
        .parse::<IpAddr>()
        .ok()
        .filter(IpAddr::is_ipv6)
        .ok_or_else(not_an_address)?;
    let Some(port) = after.strip_prefix(':') else {
        return Err(not_an_address());
    };
    Ok((address, port_number(port)?))
}

fn ipv4_with_port(value: &str) -> Result<(IpAddr, u16), Failure> {
    let Some((host, port)) = value.rsplit_once(':') else {
        return Err(not_an_address());
    };
    let address = host
        .parse::<IpAddr>()
        .ok()
        .filter(IpAddr::is_ipv4)
        .ok_or_else(not_an_address)?;
    Ok((address, port_number(port)?))
}

fn port_number(value: &str) -> Result<u16, Failure> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(not_an_address());
    }
    let parsed = value.parse::<u32>().ok().ok_or_else(not_an_address)?;
    u16::try_from(parsed)
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(not_an_address)
}

/// A TLS server name `resolvectl` can print after `#`: non-empty, at most 255 bytes, with no spaces.
fn tls_server_name(value: &str) -> bool {
    (1..=255).contains(&value.len())
        && value
            .bytes()
            .all(|byte| !byte.is_ascii_whitespace() && !byte.is_ascii_control())
}

/// The `%index` or `%name` `resolvectl` prints on a link-local address.
fn interface_suffix(value: &str) -> bool {
    (1..=15).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
}

fn not_an_address() -> Failure {
    Failure::new("resolved.ensure_failed", "a server is not an address")
}

fn flag(values: &[String]) -> Result<bool, Failure> {
    match values {
        [value] if value == "yes" => Ok(true),
        [value] if value == "no" => Ok(false),
        _ => Err(Failure::new(
            "resolved.ensure_failed",
            "the default route is not yes or no",
        )),
    }
}

fn link_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && value.len() <= MAX_LINK
        && bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
        && value.bytes().any(|byte| !byte.is_ascii_digit())
}

fn address_list(values: &[String]) -> Result<Vec<IpAddr>, &'static str> {
    if values.len() > MAX_SERVERS {
        return Err("too many servers");
    }
    let mut servers = Vec::with_capacity(values.len());
    for value in values {
        let server = value
            .parse::<IpAddr>()
            .map_err(|_| "a server is not an address")?;
        if servers.contains(&server) {
            return Err("a server is repeated");
        }
        servers.push(server);
    }
    Ok(servers)
}

fn domain_list(values: &[String]) -> Result<(), &'static str> {
    if values.len() > MAX_DOMAINS {
        return Err("too many domains");
    }
    for (index, value) in values.iter().enumerate() {
        if !routing_domain(value) {
            return Err("a domain is not a routing domain");
        }
        if values[..index].iter().any(|earlier| earlier == value) {
            return Err("a domain is repeated");
        }
    }
    Ok(())
}

/// A routing domain: `~.` or `~` plus one lower-case DNS name.
fn routing_domain(value: &str) -> bool {
    let Some(name) = value.strip_prefix('~') else {
        return false;
    };
    if name == "." {
        return true;
    }
    (1..=253).contains(&name.len())
        && !name.ends_with('.')
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn command_failed(link: &str, verb: &str) -> Failure {
    Failure::new(
        "resolved.ensure_failed",
        format!("{link}: resolvectl {verb} failed"),
    )
}

fn failure(code: &'static str, link: &str, detail: &str) -> Failure {
    Failure::new(code, format!("{link}: {detail}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    name: String,
    link: String,
}

/// Reports whether resolution of one name used the named link, bypassing the resolver cache.
///
/// # Errors
///
/// Invalid input or a failed lookup.
pub fn query_read(system: &impl System, input: &serde_json::Value) -> Result<serde_json::Value, Failure> {
    let Query { name, link } = parse(input)?;
    if !routing_domain(&format!("~{name}")) || name == "." || !link_name(&link) {
        return Err(invalid("resolver query name or link"));
    }
    let output = system.run(
        SECONDS,
        &crate::strings(&["resolvectl", "query", "--cache=no", "--", &name]),
    ).map_err(|_| Failure::new("resolved.query_failed", "the uncached lookup failed"))?;
    let on_link = output.lines().filter_map(|line| line.rsplit_once("-- link: "))
        .any(|(_, answer_link)| answer_link.trim() == link);
    Ok(serde_json::json!({"on_link": on_link}))
}
