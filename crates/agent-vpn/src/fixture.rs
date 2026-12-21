//! A sandbox `/etc/wireguard` with an in-memory kernel and stub tools. [`FakeKernel`] keeps links, addresses, routes and
//! WireGuard devices the way the kernel does (a change without a private key keeps the key; peer flags as
//! `WG_CMD_SET_DEVICE` applies them). The stub `systemctl` keeps each unit's enabled and active state in files; the stub
//! `resolvectl` keeps each setting of the link in a file. Every stub logs its arguments.

use std::{
    collections::BTreeMap,
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use orbit_proto::lan_route::EndpointRoute;

use super::host::Host;
use super::kernel::{DeviceConfig, DeviceState, IpNet, KernelWg, Key, Link, PeerState, Route};
use super::keys;

/// The key the sandbox's key maker returns for a new key.
pub const PRIVATE: &str = "EBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBA=";
/// A second private key, for a node whose key file already exists.
pub const OTHER_PRIVATE: &str = "MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDA=";

/// The public key of a base64 private key.
pub fn public_of(private: &str) -> String {
    keys::encode(&keys::public(
        &keys::decode(private).expect("a fixture key"),
    ))
}

/// The public key of [`PRIVATE`].
pub fn public() -> String {
    public_of(PRIVATE)
}

/// The public key of [`OTHER_PRIVATE`].
pub fn other_public() -> String {
    public_of(OTHER_PRIVATE)
}

#[derive(Debug, Clone, Default)]
struct FakePeer {
    preshared_key: Option<Key>,
    endpoint: Option<SocketAddr>,
    keepalive: u16,
    allowed_ips: Vec<IpNet>,
    last_handshake: Option<std::time::Duration>,
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Debug, Clone, Default)]
struct FakeDevice {
    private_key: Option<Key>,
    listen_port: u16,
    peers: BTreeMap<Key, FakePeer>,
}

#[derive(Debug, Clone)]
struct FakeLink {
    index: u32,
    name: String,
    kind: Option<String>,
    up: bool,
    mtu: u32,
    addresses: Vec<IpNet>,
    routes: Vec<Route>,
    device: Option<FakeDevice>,
}

#[derive(Debug, Default)]
struct State {
    links: Vec<FakeLink>,
    next_index: u32,
    log: Vec<String>,
    failures: Vec<String>,
    cascade_delete_secondaries: bool,
    endpoint_routes: BTreeMap<IpAddr, Option<EndpointRoute>>,
}

/// An in-memory kernel.
#[derive(Debug, Default)]
pub struct FakeKernel {
    state: Mutex<State>,
}

fn failed(what: &str) -> io::Error {
    io::Error::other(format!("{what} failed (fixture)"))
}

impl FakeKernel {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("fake kernel lock")
    }

    /// Makes every later call of `operation` fail, such as `configure` or `create_wireguard`.
    pub fn fail(&self, operation: &str) {
        self.state().failures.push(operation.into());
    }

    pub fn unfail(&self, operation: &str) {
        self.state().failures.retain(|f| f != operation);
    }

    /// Simulates Linux `promote_secondaries = 0`: deleting the first IPv4 address in a subnet
    /// also drops any later IPv4 addresses in that same subnet on the link.
    pub fn cascade_delete_secondaries(&self, enabled: bool) {
        self.state().cascade_delete_secondaries = enabled;
    }

    /// Sets the OS route lookup (`RTM_GETROUTE`) result for `dst`. `None` simulates no route.
    pub fn set_endpoint_route(&self, dst: IpAddr, route: Option<EndpointRoute>) {
        self.state().endpoint_routes.insert(dst, route);
    }

    /// Simulates withdrawing the OS route to `dst` (`ENETUNREACH` / no route).
    pub fn withdraw_endpoint_route(&self, dst: IpAddr) {
        self.set_endpoint_route(dst, None);
    }

    /// Marks an existing link administratively down (`IFF_UP` cleared).
    pub fn set_down(&self, name: &str) {
        if let Some(link) = self.state().links.iter_mut().find(|l| l.name == name) {
            link.up = false;
        }
    }

    /// Sets the handshake time (since the Unix epoch) and traffic the kernel reports for `peer` (base64) of `name`.
    pub fn set_traffic(
        &self,
        name: &str,
        peer: &str,
        last_handshake: Option<std::time::Duration>,
        rx_bytes: u64,
        tx_bytes: u64,
    ) {
        let key = keys::decode_public(peer).expect("a public key");
        let mut state = self.state();
        let peer = state
            .links
            .iter_mut()
            .find(|l| l.name == name)
            .and_then(|l| l.device.as_mut())
            .and_then(|d| d.peers.get_mut(&key))
            .expect("the peer exists");
        peer.last_handshake = last_handshake;
        peer.rx_bytes = rx_bytes;
        peer.tx_bytes = tx_bytes;
    }

    /// The operations so far, such as `configure orbit peers=2 key`. No key appears in it.
    pub fn log(&self) -> Vec<String> {
        self.state().log.clone()
    }

    pub fn clear_log(&self) {
        self.state().log.clear();
    }

    /// Adds a link that is not WireGuard, or a WireGuard link set up by someone else.
    pub fn add_link(&self, name: &str, kind: Option<&str>, addresses: &[&str]) -> u32 {
        let mut state = self.state();
        state.next_index += 1;
        let index = state.next_index + 1;
        state.links.push(FakeLink {
            index,
            name: name.into(),
            kind: kind.map(String::from),
            up: true,
            mtu: 1420,
            addresses: addresses
                .iter()
                .map(|a| a.parse().expect("an address"))
                .collect(),
            routes: Vec::new(),
            device: (kind == Some("wireguard")).then(FakeDevice::default),
        });
        index
    }

    /// What `wg-quick up` leaves behind: a running WireGuard link with its address, key, port and peers.
    pub fn add_wg_quick_interface(
        &self,
        name: &str,
        address: &str,
        private: &str,
        listen_port: u16,
        peers: &[(&str, Option<&str>, u16, &[&str])],
    ) {
        self.add_link(name, Some("wireguard"), &[address]);
        let mut state = self.state();
        let link = state
            .links
            .iter_mut()
            .find(|l| l.name == name)
            .expect("the link just made");
        let device = link.device.as_mut().expect("a WireGuard device");
        device.private_key = Some(*keys::decode(private).expect("a fixture key"));
        device.listen_port = listen_port;
        for (key, endpoint, keepalive, ips) in peers {
            device.peers.insert(
                keys::decode_public(key).expect("a fixture key"),
                FakePeer {
                    preshared_key: None,
                    endpoint: endpoint.map(|e| e.parse().expect("an endpoint")),
                    keepalive: *keepalive,
                    allowed_ips: ips
                        .iter()
                        .map(|ip| ip.parse().expect("an address"))
                        .collect(),
                    ..FakePeer::default()
                },
            );
        }
    }

    /// Adds a route through a link, as the host or wg-quick would.
    pub fn add_host_route(&self, name: &str, destination: &str, protocol: u8) {
        let mut state = self.state();
        let link = state
            .links
            .iter_mut()
            .find(|l| l.name == name)
            .expect("the link");
        link.routes.push(Route {
            protocol,
            ..Route::orbit(destination.parse().expect("a route"))
        });
    }

    fn with_link<T>(&self, name: &str, run: impl FnOnce(&FakeLink) -> T) -> Option<T> {
        self.state().links.iter().find(|l| l.name == name).map(run)
    }

    pub fn exists(&self, name: &str) -> bool {
        self.with_link(name, |_| ()).is_some()
    }

    pub fn index(&self, name: &str) -> Option<u32> {
        self.with_link(name, |l| l.index)
    }

    pub fn is_up(&self, name: &str) -> bool {
        self.with_link(name, |l| l.up).unwrap_or(false)
    }

    /// The device's private key, base64: the one thing the kernel never answers, which only this fake can show.
    pub fn private_key(&self, name: &str) -> Option<String> {
        self.with_link(name, |l| {
            l.device.as_ref()?.private_key.map(|k| keys::encode(&k))
        })
        .flatten()
    }

    pub fn listen_port(&self, name: &str) -> Option<u16> {
        self.with_link(name, |l| l.device.as_ref().map(|d| d.listen_port))
            .flatten()
    }

    pub fn addresses_of(&self, name: &str) -> Vec<String> {
        self.with_link(name, |l| {
            l.addresses.iter().map(ToString::to_string).collect()
        })
        .unwrap_or_default()
    }

    pub fn routes_of(&self, name: &str) -> Vec<String> {
        self.with_link(name, |l| {
            l.routes
                .iter()
                .map(|r| format!("{} proto {}", r.destination, r.protocol))
                .collect()
        })
        .unwrap_or_default()
    }

    /// The live peers: key → allowed addresses, space-joined.
    pub fn peers_of(&self, name: &str) -> Vec<(String, String)> {
        self.with_link(name, |l| {
            l.device
                .as_ref()
                .map(|d| {
                    d.peers
                        .iter()
                        .map(|(key, peer)| {
                            let ips: Vec<String> =
                                peer.allowed_ips.iter().map(ToString::to_string).collect();
                            (keys::encode(key), ips.join(" "))
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .unwrap_or_default()
    }

    pub fn endpoint_of(&self, name: &str, peer: &str) -> Option<SocketAddr> {
        let key = keys::decode_public(peer)?;
        self.with_link(name, |l| l.device.as_ref()?.peers.get(&key)?.endpoint)
            .flatten()
    }

    /// Fails a read that [`Self::fail`] names; reads are not logged.
    fn read_check(&self, operation: &str) -> io::Result<()> {
        if self.state().failures.iter().any(|f| f == operation) {
            return Err(failed(operation));
        }
        Ok(())
    }

    fn check(&self, state: &mut State, operation: &str, entry: String) -> io::Result<()> {
        if state.failures.iter().any(|f| f == operation) {
            return Err(failed(operation));
        }
        state.log.push(entry);
        Ok(())
    }
}

fn link_mut(state: &mut State, index: u32) -> io::Result<&mut FakeLink> {
    state
        .links
        .iter_mut()
        .find(|l| l.index == index)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENODEV))
}

impl KernelWg for FakeKernel {
    fn link(&self, name: &str) -> io::Result<Option<Link>> {
        self.read_check("link")?;
        Ok(self.with_link(name, |l| Link {
            index: l.index,
            kind: l.kind.clone(),
            up: l.up,
            mtu: l.mtu,
        }))
    }

    fn create_wireguard(&self, name: &str, mtu: u32) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "create_wireguard",
            format!("create {name} mtu {mtu}"),
        )?;
        if state.links.iter().any(|l| l.name == name) {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        state.next_index += 1;
        let index = state.next_index + 1;
        state.links.push(FakeLink {
            index,
            name: name.into(),
            kind: Some("wireguard".into()),
            up: false,
            mtu,
            addresses: Vec::new(),
            routes: Vec::new(),
            device: Some(FakeDevice::default()),
        });
        Ok(())
    }

    fn set_up(&self, index: u32) -> io::Result<()> {
        let mut state = self.state();
        self.check(&mut state, "set_up", format!("up {index}"))?;
        link_mut(&mut state, index)?.up = true;
        Ok(())
    }

    fn delete_link(&self, index: u32) -> io::Result<()> {
        let mut state = self.state();
        self.check(&mut state, "delete_link", format!("delete {index}"))?;
        state.links.retain(|l| l.index != index);
        Ok(())
    }

    fn addresses(&self, index: u32) -> io::Result<Vec<IpNet>> {
        let mut state = self.state();
        let mut out = link_mut(&mut state, index)?.addresses.clone();
        out.sort();
        Ok(out)
    }

    fn add_address(&self, index: u32, address: IpNet) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "add_address",
            format!("address add {address} {index}"),
        )?;
        let link = link_mut(&mut state, index)?;
        if !link.addresses.contains(&address) {
            link.addresses.push(address);
        }
        Ok(())
    }

    fn delete_address(&self, index: u32, address: IpNet) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "delete_address",
            format!("address del {address} {index}"),
        )?;
        let cascade = state.cascade_delete_secondaries;
        let link = link_mut(&mut state, index)?;
        let subnet = address.network();
        let is_primary_v4 = matches!(address.addr, IpAddr::V4(_))
            && link
                .addresses
                .iter()
                .find(|a| matches!(a.addr, IpAddr::V4(_)) && a.network() == subnet)
                == Some(&address);
        if cascade && is_primary_v4 {
            link.addresses
                .retain(|a| !(matches!(a.addr, IpAddr::V4(_)) && a.network() == subnet));
        } else {
            link.addresses.retain(|a| *a != address);
        }
        Ok(())
    }

    fn address_owner(&self, ip: IpAddr, except: &str) -> io::Result<Option<String>> {
        Ok(self
            .state()
            .links
            .iter()
            .find(|l| l.name != except && l.addresses.iter().any(|a| a.addr == ip))
            .map(|l| l.name.clone()))
    }

    fn routes(&self, index: u32) -> io::Result<Vec<Route>> {
        let mut state = self.state();
        let mut out = link_mut(&mut state, index)?.routes.clone();
        out.sort();
        Ok(out)
    }

    fn add_route(&self, index: u32, route: &Route) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "add_route",
            format!("route add {} {index}", route.destination),
        )?;
        let taken = state
            .links
            .iter()
            .any(|l| l.routes.iter().any(|r| r.destination == route.destination));
        if taken {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        link_mut(&mut state, index)?.routes.push(*route);
        Ok(())
    }

    fn delete_route(&self, index: u32, route: &Route) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "delete_route",
            format!("route del {} {index}", route.destination),
        )?;
        link_mut(&mut state, index)?
            .routes
            .retain(|r| r.destination != route.destination);
        Ok(())
    }

    fn endpoint_route(&self, dst: IpAddr) -> io::Result<Option<EndpointRoute>> {
        self.read_check("endpoint_route")?;
        if let Some(route) = self.state().endpoint_routes.get(&dst) {
            return Ok(route.clone());
        }
        Ok(Some(EndpointRoute {
            out_interface: 1,
            source_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 6, 1))),
        }))
    }

    fn device(&self, name: &str) -> io::Result<Option<DeviceState>> {
        self.read_check("device")?;
        Ok(self
            .with_link(name, |l| {
                let device = l.device.as_ref()?;
                Some(DeviceState {
                    public_key: device.private_key.map(|k| keys::public(&k)),
                    has_private_key: device.private_key.is_some(),
                    listen_port: device.listen_port,
                    fwmark: 0,
                    peers: device
                        .peers
                        .iter()
                        .map(|(key, peer)| {
                            let mut allowed_ips = peer.allowed_ips.clone();
                            allowed_ips.sort();
                            PeerState {
                                public_key: *key,
                                has_preshared_key: peer.preshared_key.is_some(),
                                endpoint: peer.endpoint,
                                keepalive: peer.keepalive,
                                last_handshake: peer.last_handshake,
                                rx_bytes: peer.rx_bytes,
                                tx_bytes: peer.tx_bytes,
                                allowed_ips,
                            }
                        })
                        .collect(),
                })
            })
            .flatten())
    }

    fn configure(&self, name: &str, config: &DeviceConfig) -> io::Result<()> {
        let mut state = self.state();
        self.check(
            &mut state,
            "configure",
            format!(
                "configure {name} peers={} key{}",
                config.peers.len(),
                config
                    .listen_port
                    .map_or_else(String::new, |port| format!(" port={port}"))
            ),
        )?;
        let link = state
            .links
            .iter_mut()
            .find(|l| l.name == name)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENODEV))?;
        let device = link
            .device
            .as_mut()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EOPNOTSUPP))?;
        device.private_key = Some(*config.private_key);
        if let Some(port) = config.listen_port {
            device.listen_port = port;
        }
        for change in &config.peers {
            if change.remove {
                device.peers.remove(&change.public_key);
                continue;
            }
            if change.update_only && !device.peers.contains_key(&change.public_key) {
                continue;
            }
            let peer = device.peers.entry(change.public_key).or_default();
            if change.replace_allowed_ips {
                peer.allowed_ips.clear();
            }
            for ip in &change.allowed_ips {
                let ip = ip.network();
                if !peer.allowed_ips.contains(&ip) {
                    peer.allowed_ips.push(ip);
                }
            }
            if let Some(endpoint) = change.endpoint {
                peer.endpoint = Some(endpoint);
            }
            if let Some(keepalive) = change.keepalive {
                peer.keepalive = keepalive;
            }
            if let Some(psk) = &change.preshared_key {
                peer.preshared_key = Some(**psk);
            }
        }
        Ok(())
    }
}

const SYSTEMCTL: &str = r#"log systemctl "$@"
U="$S/units"; mkdir -p "$U"
unit=${@: -1}
case "$1" in
    daemon-reload) touch "$S/daemon-reloaded" ;;
    is-active) [ -e "$U/$unit.active" ] ;;
    is-enabled) [ -e "$U/$unit.enabled" ] ;;
    enable) [ ! -e "$S/enable-failure" ] || exit 1; touch "$U/$unit.enabled" ;;
    disable)
        rm -f "$U/$unit.enabled"
        if [ "$2" = --now ]; then rm -f "$U/$unit.active"; fi ;;
    start) [ ! -e "$S/start-failure" ] || exit 1; touch "$U/$unit.active" ;;
    stop) rm -f "$U/$unit.active" ;;
    *) exit 1 ;;
esac"#;

const APPARMOR_PARSER: &str = r#"log apparmor_parser "$@"
[ "$1" = -r ] && [ "$2" = "$AA/wg-quick" ] || exit 1
[ ! -e "$S/apparmor-reload-failure" ] || exit 1
touch "$S/apparmor-loaded""#;

const SYSCTL: &str = r#"log sysctl "$@"
case "$1" in
    -n) cat "$S/forward" 2>/dev/null || echo 0 ;;
    -w) echo 1 > "$S/forward" ;;
    *) exit 1 ;;
esac"#;

const RESOLVECTL: &str = r#"log resolvectl "$@"
R="$S/resolver"; mkdir -p "$R"
case "$1" in
    dns)
        if [ "$#" = 1 ]; then
            printf 'Global:\nLink 2 (eth0): %s\nLink 9 (%s): %s\n' "$(cat "$S/uplink" 2>/dev/null)" "$IF" "$(cat "$R/dns" 2>/dev/null)"
        elif [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/dns" 2>/dev/null)"
        else echo "$3" > "$R/dns"; fi ;;
    domain)
        if [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/domain" 2>/dev/null)"
        else shift 2; echo "$*" > "$R/domain"; fi ;;
    default-route)
        if [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/default-route" 2>/dev/null || echo yes)"
        else echo "$3" > "$R/default-route"; fi ;;
    revert) [ ! -e "$S/revert-failure" ] || exit 1; rm -f "$R/dns" "$R/domain" "$R/default-route" ;;
    query)
        name=$3
        for d in $(cat "$R/domain" 2>/dev/null); do
            d=${d#\~}
            case "$name" in "$d"|*".$d") printf '%s: 10.6.0.1 -- link: %s\n' "$name" "$IF"; exit 0 ;; esac
        done
        [ -n "$(cat "$S/uplink" 2>/dev/null)" ] || exit 1
        printf '%s: 192.0.2.80 -- link: eth0\n' "$name" ;;
    *) exit 1 ;;
esac"#;

/// Waits until a new stub can run. Another test thread that forks while the stub is open for writing holds the open
/// file until its child execs, and an exec in that window fails with ETXTBSY.
fn runnable(path: &Path) {
    for _ in 0..200 {
        match std::process::Command::new(path)
            .arg("probe")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => return,
        }
    }
    panic!("{} stays busy", path.display());
}

/// The address every endpoint name resolves to in the sandbox.
pub const RESOLVED: &str = "192.0.2.1";

pub struct Fixture {
    pub root: PathBuf,
    pub host: Host,
    pub kernel: Arc<FakeKernel>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sandbox_resolve(endpoint: &str) -> io::Result<Vec<SocketAddr>> {
    if let Ok(addr) = endpoint.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }
    let (host, port) = endpoint
        .rsplit_once(':')
        .ok_or_else(|| io::Error::other("no port"))?;
    if host.starts_with("unresolvable") {
        return Err(io::Error::other("name does not resolve (fixture)"));
    }
    let port: u16 = port.parse().map_err(io::Error::other)?;
    Ok(vec![SocketAddr::new(
        RESOLVED.parse().expect("an address"),
        port,
    )])
}

impl Fixture {
    pub fn new(interface: &str) -> Self {
        let root = std::env::temp_dir().join(format!("orbit-vpn-{}", uuid::Uuid::new_v4()));
        for dir in [
            "wireguard",
            "bin",
            "state",
            "sysctl",
            "apparmor.d",
            "systemd",
        ] {
            fs::create_dir_all(root.join(dir)).expect("create WireGuard fixture directory");
        }
        let header = format!(
            "#!/bin/bash\nset -eu\nS='{s}'\nAA='{aa}'\nIF='{interface}'\nlog() {{ printf '%s\\n' \"$*\" >> '{log}'; }}\n",
            s = root.join("state").display(),
            aa = root.join("apparmor.d").display(),
            log = root.join("commands.log").display(),
        );
        for (name, body) in [
            ("systemctl", SYSTEMCTL),
            ("apparmor_parser", APPARMOR_PARSER),
            ("sysctl", SYSCTL),
            ("resolvectl", RESOLVECTL),
        ] {
            let path = root.join("bin").join(name);
            fs::write(&path, format!("{header}{body}\n")).expect("write WireGuard stub");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("make WireGuard stub executable");
            runnable(&path);
        }
        let _ = fs::remove_file(root.join("commands.log"));
        let kernel = Arc::new(FakeKernel::default());
        let host = Host {
            wireguard: root.join("wireguard"),
            sysctl: root.join("sysctl"),
            apparmor: root.join("apparmor.d"),
            systemd: root.join("systemd"),
            interface: interface.into(),
            agent: PathBuf::from("/opt/orbit-agent/current/bin/orbit-agent"),
            lock: root.join("wireguard.lock"),
            bin: Some(root.join("bin")),
            lock_wait: Duration::from_millis(200),
            kernel: kernel.clone(),
            resolver: Arc::new(sandbox_resolve),
            keygen: Arc::new(|| {
                keys::decode(PRIVATE).ok_or_else(|| io::Error::other("fixture key"))
            }),
            resolve_attempts: 1,
        };
        let fixture = Self { root, host, kernel };
        fixture.write("state/uplink", "192.0.2.53\n");
        fixture
    }

    pub fn write(&self, path: &str, content: &str) {
        if let Some(parent) = self.root.join(path).parent() {
            fs::create_dir_all(parent).expect("create WireGuard fixture directory");
        }
        fs::write(self.root.join(path), content).expect("write WireGuard fixture state");
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap_or_default()
    }

    pub fn flag(&self, name: &str) {
        self.write(&format!("state/{name}"), "");
    }

    /// Installs an extra executable stub tool in the sandbox `bin` folder and waits until it is runnable.
    pub fn add_stub(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        fs::write(&path, script).expect("write WireGuard stub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make WireGuard stub executable");
        runnable(&path);
    }

    pub fn unflag(&self, name: &str) {
        let _ = fs::remove_file(self.root.join("state").join(name));
    }

    pub fn exists(&self, path: &str) -> bool {
        Path::new(&self.root.join(path)).exists()
    }

    /// Marks a unit enabled or active in the stub `systemctl`.
    pub fn unit(&self, unit: &str, enabled: bool, active: bool) {
        for (on, suffix) in [(enabled, "enabled"), (active, "active")] {
            let path = format!("state/units/{unit}.{suffix}");
            if on {
                self.write(&path, "");
            } else {
                let _ = fs::remove_file(self.root.join(path));
            }
        }
    }

    pub fn unit_enabled(&self, unit: &str) -> bool {
        self.exists(&format!("state/units/{unit}.enabled"))
    }

    pub fn unit_active(&self, unit: &str) -> bool {
        self.exists(&format!("state/units/{unit}.active"))
    }

    /// The live peers of the fixture's interface: key → allowed addresses.
    pub fn live_peers(&self) -> Vec<(String, String)> {
        self.kernel.peers_of(&self.host.interface)
    }

    /// The private key the interface runs, base64.
    pub fn live_private_key(&self) -> Option<String> {
        self.kernel.private_key(&self.host.interface)
    }

    pub fn commands(&self) -> Vec<String> {
        self.read("commands.log")
            .lines()
            .map(|l| l.replace(&self.root.display().to_string(), "ROOT"))
            .collect()
    }

    pub fn clear_log(&self) {
        self.write("commands.log", "");
        self.kernel.clear_log();
    }

    /// The legacy AppArmor rules older agents appended to `local/wg-quick`.
    pub fn legacy_apparmor_block() -> String {
        super::unit::legacy_apparmor_block()
    }
}
