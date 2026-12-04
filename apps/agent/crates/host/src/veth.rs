use std::net::Ipv4Addr;
use std::num::NonZeroU32;
use std::os::fd::AsRawFd as _;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{bridge_link_read, conditional::object, invalid, netns::NamespacePin, Failure, System};

const IP: &str = "/usr/sbin/ip";
const NSENTER: &str = "/usr/bin/nsenter";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    host: String,
    peer: String,
    bridge: Bridge,
    namespace: NamespacePin,
    state: State,
    from: Option<PairIdentity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bridge {
    interface: String,
    address: Ipv4Addr,
    ifindex: NonZeroU32,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Present,
    Absent,
}

/// The interface indexes of the pair across the two admitted namespaces.
#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PairIdentity {
    host_ifindex: NonZeroU32,
    peer_ifindex: NonZeroU32,
}

/// Verified state of one veth pair.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VethPair {
    /// Neither endpoint is present.
    Absent,
    /// The pair is up and attached to the admitted bridge.
    Present {
        /// The paired endpoint indexes.
        #[serde(flatten)]
        identity: PairIdentity,
    },
}

#[derive(Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "Match the signed wire field names"
)]
struct Link {
    ifname: String,
    ifindex: NonZeroU32,
    link_index: Option<NonZeroU32>,
    ifalias: Option<String>,
    address: Option<String>,
    master: Option<String>,
    linkinfo: Option<LinkInfo>,
    flags: Vec<String>,
}

#[derive(Deserialize)]
struct LinkInfo {
    info_kind: String,
}

/// Converges an owned veth pair between the host bridge and a pinned network namespace.
///
/// # Errors
///
/// Invalid input, a changed bridge or namespace identity, a foreign endpoint, or failed convergence.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn veth_pair_ensure(system: &impl System, input: &Value) -> Result<VethPair, Failure> {
    let order: Input = object(input)?;
    if !valid_name(&order.host)
        || !valid_name(&order.peer)
        || !valid_name(&order.bridge.interface)
        || order.host == order.bridge.interface
    {
        return Err(invalid("veth pair interface"));
    }

    let namespace = order.namespace.open(system)?;
    let handle = format!("/proc/{}/fd/{}", std::process::id(), namespace.as_raw_fd());
    let in_namespace = format!("--net={handle}");
    let snapshot = || {
        let host_link = link(
            system,
            &[IP, "-json", "-details", "link", "show", "dev", &order.host],
            &order.host,
        )?;
        let peer_link = link(
            system,
            &peer_command(
                &in_namespace,
                &["-json", "-details", "link", "show", "dev", &order.peer],
            ),
            &order.peer,
        )?;
        Ok((host_link, peer_link))
    };
    let bridge = || {
        bridge_link_read(
            system,
            &json!({
                "interface": order.bridge.interface,
                "address": order.bridge.address,
                "ifindex": order.bridge.ifindex,
            }),
        )
    };

    let (host_link, peer_link) = snapshot()?;
    let current = identify(&order, host_link.as_ref(), peer_link.as_ref())?;
    if order.state == State::Absent {
        if current.is_some() {
            run(system, &[IP, "link", "delete", "dev", &order.host])?;
        }
        let (host_link, peer_link) = snapshot()?;
        if host_link.is_some() || peer_link.is_some() {
            return Err(conflict());
        }
        return Ok(VethPair::Absent);
    }

    bridge()?;
    let owner = order.namespace.owner();
    if current.is_none() {
        let host_mac = owned_mac(owner, "host", &order.host);
        let peer_mac = owned_mac(owner, "peer", &order.peer);
        run(
            system,
            &[
                IP,
                "link",
                "add",
                "name",
                &order.host,
                "address",
                &host_mac,
                "type",
                "veth",
                "peer",
                "name",
                &order.peer,
                "address",
                &peer_mac,
                "netns",
                &handle,
            ],
        )?;
    }

    let (host_link, peer_link) = snapshot()?;
    let identity = identify(&order, host_link.as_ref(), peer_link.as_ref())?.ok_or_else(failed)?;
    let host = host_link.as_ref().ok_or_else(failed)?;
    let guest = peer_link.as_ref().ok_or_else(failed)?;
    if host.ifalias.is_none() {
        run(
            system,
            &[IP, "link", "set", "dev", &order.host, "alias", owner],
        )?;
    }
    if guest.ifalias.is_none() {
        run(
            system,
            &peer_command(
                &in_namespace,
                &["link", "set", "dev", &order.peer, "alias", owner],
            ),
        )?;
    }
    if host.master.is_none() {
        bridge()?;
        run(
            system,
            &[
                IP,
                "link",
                "set",
                "dev",
                &order.host,
                "master",
                &order.bridge.interface,
                "up",
            ],
        )?;
    } else if !up(host) {
        run(system, &[IP, "link", "set", "dev", &order.host, "up"])?;
    }
    if !up(guest) {
        run(
            system,
            &peer_command(&in_namespace, &["link", "set", "dev", &order.peer, "up"]),
        )?;
    }

    let (host_link, peer_link) = snapshot()?;
    let after = identify(&order, host_link.as_ref(), peer_link.as_ref())?;
    if after.as_ref() != Some(&identity)
        || !host_link.as_ref().is_some_and(|host| {
            up(host)
                && host.ifalias.as_deref() == Some(owner)
                && host.master.as_deref() == Some(&order.bridge.interface)
        })
        || !peer_link
            .as_ref()
            .is_some_and(|peer| up(peer) && peer.ifalias.as_deref() == Some(owner))
    {
        return Err(failed());
    }
    bridge()?;
    order.namespace.still(system)?;
    Ok(VethPair::Present { identity })
}

fn peer_command<'a>(namespace: &'a str, args: &[&'a str]) -> Vec<&'a str> {
    let prefix = [NSENTER, namespace, "--", IP];
    [prefix.as_slice(), args].concat()
}

fn valid_name(name: &str) -> bool {
    name.len() <= 15
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn up(link: &Link) -> bool {
    link.flags.iter().any(|flag| flag == "UP")
}

// Linux sets both veth MACs at creation. It ignores IFLA_IFALIAS on the creation request.
fn owned_mac(owner: &str, endpoint: &str, name: &str) -> String {
    let digest = Sha256::digest(format!("{owner}:{endpoint}:{name}"));
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        (digest[0] & 0xfc) | 0x02,
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
    )
}

fn identify(
    order: &Input,
    host: Option<&Link>,
    peer: Option<&Link>,
) -> Result<Option<PairIdentity>, Failure> {
    let (host, peer) = match (host, peer) {
        (Some(host), Some(peer)) => (host, peer),
        (None, None) if order.from.is_none() || order.state == State::Absent => return Ok(None),
        _ => return Err(conflict()),
    };
    let owner = order.namespace.owner();
    let matches_owner = |link: &Link, endpoint: &str| {
        link.address.as_deref() == Some(&owned_mac(owner, endpoint, &link.ifname))
            && link.ifalias.as_deref().is_none_or(|alias| alias == owner)
            && link
                .linkinfo
                .as_ref()
                .is_some_and(|info| info.info_kind == "veth")
    };
    let identity = PairIdentity {
        host_ifindex: host.ifindex,
        peer_ifindex: peer.ifindex,
    };
    if host.ifname != order.host
        || peer.ifname != order.peer
        || !matches_owner(host, "host")
        || !matches_owner(peer, "peer")
        || host.link_index != Some(peer.ifindex)
        || peer.link_index != Some(host.ifindex)
        || host
            .master
            .as_deref()
            .is_some_and(|master| master != order.bridge.interface)
        || peer.master.is_some()
        || order
            .from
            .as_ref()
            .is_some_and(|expected| *expected != identity)
    {
        return Err(conflict());
    }
    Ok(Some(identity))
}

fn link(system: &impl System, args: &[&str], name: &str) -> Result<Option<Link>, Failure> {
    let command_args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = system.exec(3, &command_args, None).map_err(|_| failed())?;
    if output.code == Some(1)
        && output.stdout.is_empty()
        && output.stderr == format!("Device \"{name}\" does not exist.\n").as_bytes()
    {
        return Ok(None);
    }
    if output.code != Some(0) || output.stdout.len() > 16 * 1024 {
        return Err(failed());
    }
    let links: Vec<Link> = serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
    let [link]: [Link; 1] = links.try_into().map_err(|_| failed())?;
    if link.ifname != name {
        return Err(conflict());
    }
    Ok(Some(link))
}

fn run(system: &impl System, args: &[&str]) -> Result<(), Failure> {
    let command_args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = system.exec(3, &command_args, None).map_err(|_| failed())?;
    if output.code == Some(0) {
        return Ok(());
    }
    Err(failed())
}

fn conflict() -> Failure {
    Failure::new(
        "veth.pair_conflict",
        "veth endpoints do not match the admitted pair",
    )
}

fn failed() -> Failure {
    Failure::new("veth.pair_ensure_failed", "cannot converge the veth pair")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(state: &str, from: &Value) -> Input {
        serde_json::from_value(json!({
            "host": "vh0", "peer": "vp0",
            "bridge": {"interface":"br0","address":"10.0.0.3","ifindex":42},
            "namespace": {"path":"/run/leases/slot/pin","owner":"a".repeat(64),"device":3,"inode":4},
            "state": state, "from":from,
        })).expect("typed order")
    }

    fn endpoints() -> (Link, Link) {
        let endpoint = |kind, name, index, other, master| {
            serde_json::from_value(json!({
                "ifname":name, "ifindex":index, "link_index":other, "master":master,
                "ifalias":"a".repeat(64), "address":owned_mac(&"a".repeat(64), kind, name),
                "linkinfo":{"info_kind":"veth"}, "flags":[],
            }))
            .expect("veth link")
        };
        (
            endpoint("host", "vh0", 10, 11, Some("br0")),
            endpoint("peer", "vp0", 11, 10, None),
        )
    }

    #[test]
    fn veth_pair_recovers_an_owned_down_pair_and_requires_a_complete_pair() {
        let requested = order("present", &Value::Null);
        let (mut host, mut peer) = endpoints();
        host.ifalias = None;
        peer.ifalias = None;
        assert_eq!(
            serde_json::to_value(
                identify(&requested, Some(&host), Some(&peer)).expect("owned pair")
            )
            .expect("identity"),
            json!({"host_ifindex":10,"peer_ifindex":11}),
        );
        assert!(identify(&requested, Some(&host), None).is_err());
        assert!(identify(&requested, None, Some(&peer)).is_err());
        host.ifalias = Some("a".repeat(64));
        assert!(identify(&requested, Some(&host), Some(&peer))
            .expect("partially labeled owner")
            .is_some());
        peer.address = Some(owned_mac(&"b".repeat(64), "peer", "vp0"));
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
        assert!(identify(&requested, None, None)
            .expect("no prior pair")
            .is_none());
    }

    #[test]
    fn veth_pair_cleanup_is_idempotent_and_refuses_foreign_endpoints() {
        let requested = order("absent", &json!({"host_ifindex":10,"peer_ifindex":11}));
        let (mut host, mut peer) = endpoints();
        assert!(identify(&requested, Some(&host), Some(&peer))
            .expect("owned pair")
            .is_some());
        assert!(identify(&requested, None, None)
            .expect("already removed")
            .is_none());

        host.ifalias = Some("b".repeat(64));
        assert_eq!(
            identify(&requested, Some(&host), Some(&peer))
                .expect_err("foreign alias")
                .code,
            "veth.pair_conflict"
        );
        host.ifalias = Some("a".repeat(64));
        peer.link_index = NonZeroU32::new(9);
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
        peer.link_index = NonZeroU32::new(10);
        host.master = Some("other".to_owned());
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
        host.master = None;
        peer.linkinfo = Some(LinkInfo {
            info_kind: "dummy".to_owned(),
        });
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
    }

    #[test]
    fn veth_pair_refuses_replaced_indices_even_with_matching_owner_and_names() {
        let mut requested = order("present", &json!({"host_ifindex":8,"peer_ifindex":9}));
        let (host, peer) = endpoints();
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
        assert!(identify(&requested, None, None).is_err());
        requested.state = State::Absent;
        assert!(identify(&requested, Some(&host), Some(&peer)).is_err());
    }
}
