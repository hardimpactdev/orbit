//! What the node itself says about its firewall policy: its roles, SSH ports, bridges and tunnel. The Hub's snapshot is
//! the other half ([`super::Stored`]).
//!
//! Both halves are saved with the confirmed policy, so that one can change without the other. A snapshot is rendered on
//! the facts the Hub confirmed, not on those a failed role order left behind, and a fact that was put back is known again
//! whatever snapshot came with it.

use sha2::{Digest as _, Sha256};

use super::*;

/// The facts of one node, as they were read together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Facts {
    mode: PolicyMode,
    roles: Vec<String>,
    ssh_ports: Vec<u16>,
    http_port: u16,
    https_port: u16,
    /// The broker's port as the agent was installed with it, until the Hub names the transport ports.
    agent_nats_port: NonZeroU16,
    incus_bridge: String,
    bridge_input_ports: Vec<u16>,
    lan_dns: Vec<std::net::Ipv4Addr>,
    tunnel: Tunnel,
}

/// The node's end of the fleet's network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tunnel {
    interface: Option<String>,
    listen_port: Option<NonZeroU16>,
    /// The node is the hub, which every peer may reach.
    hub: bool,
    /// The node is about to be the hub: its own listener needs handshakes before the role is there.
    switching: bool,
}

/// The Hub's `WireGuard` port that a step took on ahead of the snapshot it came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Moved {
    pub wireguard: Option<NonZeroU16>,
}

/// The part of the facts an order is about. It confirms that part alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    /// An order that configures the node, and the agent's own upkeep.
    Whole,
    /// Only the Hub's snapshot.
    Nothing,
    /// The LAN address private DNS answers on.
    Dns,
    /// The tunnel's interface and listener.
    Tunnel,
}

impl Part {
    /// `base` with this part from `other`.
    pub(super) fn of(self, other: &Facts, base: &Facts) -> Facts {
        match self {
            Self::Whole => other.clone(),
            Self::Nothing => base.clone(),
            Self::Dns => Facts {
                lan_dns: other.lan_dns.clone(),
                ..base.clone()
            },
            Self::Tunnel => Facts {
                tunnel: other.tunnel.clone(),
                ..base.clone()
            },
        }
    }
}

impl Facts {
    pub(super) fn read(
        settings: &roles::Settings,
        mode: PolicyMode,
        ssh_ports: Vec<u16>,
        listen_port: Option<NonZeroU16>,
    ) -> Self {
        let effective = settings.effective();
        let mut ssh: BTreeSet<u16> = ssh_ports.into_iter().filter(|&p| p > 0).collect();
        if ssh.is_empty() {
            ssh.insert(22);
        }
        let interface = effective.wireguard_interface();
        let roles = role::installed_roles(&effective.role_marks());
        let holds = |role: &str| roles.iter().any(|held| held == role);
        let hub = holds("vpn");
        // During relocation only the switched destination's authorized local listener needs handshakes before role
        // installation.
        let switching = !hub
            && listen_port.is_some_and(|port| {
                crate::hub_switch::Store::in_state_dir(&effective.state)
                    .authorizes_hub_listener(interface, port.get())
            });
        // The `dns` role answers on the WireGuard interface, which the floor admits whole, and on the LAN address its
        // published zone names: only that address's /24 reaches port 53 there.
        let lan_dns = if holds("dns") {
            roles::dns::published_lan(&effective).into_iter().collect()
        } else {
            Vec::new()
        };
        let mut bridge_input_ports = vec![roles::egress::PORT, roles::access::INSTANCE_REVERB_PORT];
        if holds("app-dev") {
            bridge_input_ports.push(orbit_ai_forwarder::PORT);
            // The mail listener on this node itself: its own Mailpit until it switches, and the fleet's when it
            // holds `mail-dev` too. A holder elsewhere is forwarded over WireGuard. The guard ACL admits the one in use.
            let mail = roles::mailpit::Files::of(&effective);
            bridge_input_ports.extend(mail.own().map(|own| own.port));
            if mail.holds() && !bridge_input_ports.contains(&orbit_proto::MAILPIT_SMTP_PORT) {
                bridge_input_ports.push(orbit_proto::MAILPIT_SMTP_PORT);
            }
        }
        Self {
            mode,
            ssh_ports: ssh.into_iter().collect(),
            http_port: effective.http_port,
            https_port: effective.https_port,
            agent_nats_port: effective.agent_nats_port,
            incus_bridge: roles::instances::bridge(&effective),
            bridge_input_ports,
            lan_dns,
            tunnel: Tunnel {
                interface: orbit_firewall::policy::valid_interface(interface)
                    .then(|| interface.to_owned()),
                listen_port,
                hub,
                switching,
            },
            roles,
        }
    }

    pub(super) fn mode(&self) -> PolicyMode {
        self.mode
    }

    /// What these facts ask of the table, whatever the Hub's snapshot says: facts that open and close the same are the
    /// same ones here.
    pub(super) fn identity(&self) -> String {
        let port = |port| NonZeroU16::new(port).expect("a nonzero port");
        let ports = TransportPorts {
            nats: port(1),
            agent_nats: port(2),
            realtime: Some(port(3)),
            wireguard: Some(port(4)),
            broker_external: false,
            bulk: None,
            bus: Some(port(5)),
        };
        let policy = self.policy(Some(ports), None);
        let bytes = serde_json::to_vec(&policy).expect("a host policy serializes");
        format!("{:x}", Sha256::digest(bytes))
    }

    /// The host policy these facts give with the Hub's transport `ports`, of which a step can have `moved` one already.
    pub(super) fn policy(&self, ports: Option<TransportPorts>, moved: Option<Moved>) -> HostPolicy {
        if self.mode == PolicyMode::Coexist {
            return HostPolicy::coexist();
        }
        let mut ports = ports.unwrap_or_else(|| TransportPorts::bootstrap(self.agent_nats_port));
        if let Some(moved) = moved {
            ports.wireguard = moved.wireguard;
        }
        // Members reserve both ports against denies, and open neither to every source.
        let tunnel = &self.tunnel;
        let (wireguard_ports, protected_wireguard_ports): (Vec<_>, Vec<_>) = ports
            .wireguard
            .into_iter()
            .chain(tunnel.listen_port)
            .partition(|port| {
                tunnel.hub || (tunnel.switching && tunnel.listen_port == Some(*port))
            });
        let number = |ports: Vec<NonZeroU16>| ports.into_iter().map(NonZeroU16::get).collect();
        // The fleet reaches the bus over WireGuard alone, whatever an operator's rules say.
        let bus_port = self
            .roles
            .iter()
            .any(|role| role == orbit_proto::BUS_ROLE)
            .then(|| ports.bus.unwrap_or(BUS_PORT).get());
        HostPolicy {
            mode: PolicyMode::Enforce,
            confined_process_ports: false,
            ssh_ports: self.ssh_ports.clone(),
            wireguard_interface: tunnel.interface.clone(),
            wireguard_ports: number(wireguard_ports),
            protected_wireguard_ports: number(protected_wireguard_ports),
            bus_port,
            incus_bridge: Some(self.incus_bridge.clone()),
            bridge_input_ports: self.bridge_input_ports.clone(),
            role_ports: self.role_ports(ports),
            lan_databases: Vec::new(),
            lan_peers: Vec::new(),
            lan_dns: self.lan_dns.clone(),
            cluster_lan_allows: Vec::new(),
        }
    }

    fn role_ports(&self, ports: TransportPorts) -> Vec<ServicePort> {
        let mut out = Vec::new();
        let mut open = |label: &str, protocol, port| {
            out.push(ServicePort {
                label: label.into(),
                protocol,
                port,
            });
        };
        // The Hub's role keeps the broker transport ports until the broker cutover (`broker_external`), after which the
        // `nats` node owns the agent and WebSocket ports. A node holding both opens each port once.
        let mut transport = BTreeSet::new();
        for role in &self.roles {
            match role.as_str() {
                role @ (orbit_proto::HUB_ROLE | orbit_proto::LEGACY_HUB_ROLE | "nats") => {
                    let broker = role == "nats" || !ports.broker_external;
                    for (label, port) in [
                        ("nats", Some(ports.nats)),
                        ("nats-agent", broker.then_some(ports.agent_nats)),
                        ("nats-realtime", ports.realtime.filter(|_| broker)),
                    ] {
                        if let Some(port) = port.filter(|&p| transport.insert(p)) {
                            open(label, Protocol::Tcp, port.get());
                        }
                    }
                }
                "ingress" | "app-dev" | "app-prod" | "websocket" => {
                    open("http", Protocol::Tcp, self.http_port);
                    open("https", Protocol::Tcp, self.https_port);
                    open("https-quic", Protocol::Udp, self.https_port);
                }
                // `mail-dev` opens nothing: SMTP and the UI's private Route are reached over WireGuard only.
                // `database` ports are never opened to WAN; they are reached via Incus bridge -> Docker
                // (guarded by Incus NIC ACLs), WireGuard -> Docker DNAT, host-local, or explicit operator allow rules.
                _ => {}
            }
        }
        out
    }
}
