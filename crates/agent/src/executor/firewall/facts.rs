//! What the node itself says about its firewall policy: its roles, SSH ports, bridges and tunnel. The Hub's snapshot is
//! the other half ([`super::Stored`]).
//!
//! Both halves are saved with the confirmed policy, so that one can change without the other. A snapshot is rendered on
//! the facts the Hub confirmed, not on those a failed role order left behind. A fact that was put back stays so until it
//! changes itself, whatever else changes about the node.

use super::*;

/// The roles whose sites the node's Caddy serves on its HTTP and HTTPS ports.
const WEB_ROLES: [&str; 4] = ["ingress", "app-dev", "app-prod", "websocket"];

/// The facts of one node, as they were read together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Facts {
    mode: PolicyMode,
    /// The Hub's role is one fact under either of its names ([`orbit_proto::ownership_name`]): renamed, it is the same.
    roles: BTreeSet<String>,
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
    /// The node is neither, so it forwards nothing between peers. Facts from before this was told apart say no: that
    /// release forwarded on every node, and what it confirmed stays until this table is confirmed in its place.
    #[serde(default)]
    isolated: bool,
}

/// The Hub's `WireGuard` port that a step took on ahead of the snapshot it came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Moved {
    pub wireguard: Option<NonZeroU16>,
}

/// What a change takes from the node as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part<'a> {
    /// Everything: an operator's converge.
    All,
    /// Everything but the roles that were put back, unless it is this one: an order about a role.
    Role(&'a str),
    /// What was not put back before: the agent's own upkeep, and orders nobody asked for.
    New,
    /// Nothing. The change is the Hub's snapshot.
    Nothing,
    /// The LAN address private DNS answers on.
    Dns,
    /// The tunnel's interface and listener.
    Tunnel,
}

impl Part<'_> {
    /// The facts to render on: `confirmed` ones, and those of the `node` that this part takes. What was put back is as in
    /// `reverted`.
    pub(super) fn of(self, node: &Facts, confirmed: &Facts, reverted: &Facts) -> Facts {
        match self {
            Self::All => node.clone(),
            Self::Role(name) => {
                let name = orbit_proto::ownership_name(name);
                let mut others = Facts {
                    roles: reverted.roles.clone(),
                    ..confirmed.clone()
                };
                others.roles.remove(name);
                others.roles.extend(confirmed.roles.get(name).cloned());
                node.changed_from(&others, confirmed)
            }
            Self::New => node.changed_from(reverted, confirmed),
            Self::Nothing | Self::Dns | Self::Tunnel => self.alone(node, confirmed),
        }
    }

    /// What counts as put back after this part was tried and is not confirmed. Once it is, the same says that nothing of
    /// it was.
    pub(super) fn tried(self, node: &Facts, reverted: &Facts) -> Facts {
        match self {
            Self::All | Self::Role(_) | Self::New => node.clone(),
            Self::Nothing | Self::Dns | Self::Tunnel => self.alone(node, reverted),
        }
    }

    fn alone(self, node: &Facts, base: &Facts) -> Facts {
        let mut facts = base.clone();
        match self {
            Self::Dns => facts.lan_dns.clone_from(&node.lan_dns),
            Self::Tunnel => facts.tunnel.clone_from(&node.tunnel),
            _ => {}
        }
        facts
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
        let roles: BTreeSet<_> = role::installed_roles(&effective.role_marks())
            .iter()
            .map(|role| orbit_proto::ownership_name(role).to_owned())
            .collect();
        let holds = |role: &str| roles.contains(role);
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
                isolated: !(hub || switching),
            },
            roles,
        }
    }

    pub(super) fn mode(&self) -> PolicyMode {
        self.mode
    }

    /// These facts where they differ from `other`, and `base` where they do not. Each role is a fact of its own.
    pub(super) fn changed_from(&self, other: &Self, base: &Self) -> Self {
        self.combined(other, base, false)
    }

    /// These facts where `other` says the same, and `base` where it does not.
    pub(super) fn still(&self, other: &Self, base: &Self) -> Self {
        self.combined(other, base, true)
    }

    fn combined(&self, other: &Self, base: &Self, same: bool) -> Self {
        fn pick<T: Clone + PartialEq>(own: &T, other: &T, base: &T, same: bool) -> T {
            if (own == other) == same { own } else { base }.clone()
        }
        // No field may be forgotten here: a fact that is not told apart comes in with any other.
        let Self {
            mode,
            roles,
            ssh_ports,
            http_port,
            https_port,
            agent_nats_port,
            incus_bridge,
            bridge_input_ports,
            lan_dns,
            tunnel,
        } = self;
        let every = roles.union(&other.roles).chain(&base.roles);
        Self {
            mode: pick(mode, &other.mode, &base.mode, same),
            roles: every
                .filter(|role| {
                    let held = |facts: &Self| facts.roles.contains(*role);
                    pick(&held(self), &held(other), &held(base), same)
                })
                .cloned()
                .collect(),
            ssh_ports: pick(ssh_ports, &other.ssh_ports, &base.ssh_ports, same),
            http_port: pick(http_port, &other.http_port, &base.http_port, same),
            https_port: pick(https_port, &other.https_port, &base.https_port, same),
            agent_nats_port: pick(
                agent_nats_port,
                &other.agent_nats_port,
                &base.agent_nats_port,
                same,
            ),
            incus_bridge: pick(incus_bridge, &other.incus_bridge, &base.incus_bridge, same),
            bridge_input_ports: pick(
                bridge_input_ports,
                &other.bridge_input_ports,
                &base.bridge_input_ports,
                same,
            ),
            lan_dns: pick(lan_dns, &other.lan_dns, &base.lan_dns, same),
            tunnel: pick(tunnel, &other.tunnel, &base.tunnel, same),
        }
    }

    /// The host policy these facts give with the Hub's transport `ports`, of which a step can have `moved` one already, and
    /// with the `strict` half of its snapshot.
    pub(super) fn policy(
        &self,
        ports: Option<TransportPorts>,
        strict: Option<&Strict>,
        moved: Option<Moved>,
    ) -> HostPolicy {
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
        let mut bridge_input_ports = self.bridge_input_ports.clone();
        // Instances visit the node's own Caddy over the bridge. Legacy access has its ports open on every interface.
        if strict.is_some() && self.roles.iter().any(|role| serves_web(role)) {
            bridge_input_ports.extend([self.http_port, self.https_port]);
        }
        HostPolicy {
            mode: PolicyMode::Enforce,
            confined_process_ports: false,
            ssh_ports: self.ssh_ports.clone(),
            wireguard_interface: tunnel.interface.clone(),
            wireguard_ports: number(wireguard_ports),
            protected_wireguard_ports: number(protected_wireguard_ports),
            bus_port,
            incus_bridge: Some(self.incus_bridge.clone()),
            bridge_input_ports,
            role_ports: self.role_ports(ports),
            lan_databases: Vec::new(),
            lan_peers: Vec::new(),
            lan_dns: self.lan_dns.clone(),
            cluster_lan_allows: Vec::new(),
            isolates_peers: tunnel.isolated,
            strict: strict.cloned(),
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
                role @ (orbit_proto::HUB_ROLE | "nats") => {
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
                role if serves_web(role) => {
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

fn serves_web(role: &str) -> bool {
    WEB_ROLES.contains(&role)
}
