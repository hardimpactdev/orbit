import { execAsync, script, settle, type World } from "./incus";
import type { Node } from "./topology";

// A Node's Agent binds what is private, such as the fleet's mail, to its WireGuard interface,
// and lets other Nodes reach a database server only through it. World B enrolls its Nodes by
// their address on the bridge, so this gives two of them a real tunnel that holds exactly those
// addresses. The packets travel between second addresses on the bridge, or the tunnel would
// have to carry itself.
export async function tunnel(w: World, pair: readonly [Node, Node]) {
  const outer = (node: Node) => w.ips[node].replace(/\d+$/, (last) => String(100 + Number(last)));
  const both = (source: (node: Node, peer: Node, i: number) => string) =>
    pair.map((node, i) => script(w, node, source(node, pair[1 - i], i)));
  // WireGuard answers to the address a packet came from, so each side keeps to its outer one.
  const keys = both(
    (node, peer) => `
ip addr add ${outer(node)}/24 dev eth0
ip route replace ${outer(peer)}/32 dev eth0 src ${outer(node)}
umask 077
wg genkey >/run/proof-wg.key
wg pubkey </run/proof-wg.key
`,
  );
  // Nothing opens the Nodes' firewalls for this. One datagram from each end, on the ports that
  // WireGuard takes next, makes the other's packets replies. A handshake alone would get there
  // too, but only after one or more of its five-second retries.
  both((node, peer) => `echo proof | socat -u - UDP4-DATAGRAM:${outer(peer)}:51820,bind=${outer(node)}:51820`);
  both(
    (node, peer, i) => `
ip link add orbit type wireguard
wg set orbit listen-port 51820 private-key /run/proof-wg.key \\
  peer ${keys[1 - i]} endpoint ${outer(peer)}:51820 allowed-ips ${w.ips[peer]}/32 persistent-keepalive 5
ip addr add ${w.ips[node]}/32 dev orbit
ip link set orbit up
ip route replace ${w.ips[peer]}/32 dev orbit src ${w.ips[node]}
`,
  );
  const reach = "for i in {1..20}; do ping -q -c 1 -W 1 \"$1\" >/dev/null && exit 0; done; exit 1";
  await settle(
    pair.map((_, i) => execAsync(w, pair[i], ["bash", "-c", reach, "reach", w.ips[pair[1 - i]]])),
    [],
    "no tunnel",
  );
}
