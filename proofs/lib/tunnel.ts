import { execAsync, script, settle, type World } from "./incus";
import type { Node } from "./topology";

// A Node's Agent binds what is private, such as the fleet's mail, to its WireGuard interface,
// and lets other Nodes reach a database server only through it. World B enrolls its Nodes by
// their address on the bridge, so this gives some of them real tunnels to each other that hold
// exactly those addresses. The packets travel between second addresses on the bridge, or a tunnel
// would have to carry itself.
export async function tunnel(w: World, nodes: readonly [Node, Node, ...Node[]]) {
  const outer = (node: Node) => w.ips[node].replace(/\d+$/, (last) => String(100 + Number(last)));
  const others = (node: Node) => nodes.filter((other) => other !== node);
  const each = (source: (node: Node, peers: Node[]) => string) => nodes.map((node) => script(w, node, source(node, others(node))));
  const lines = (peers: Node[], line: (peer: Node) => string) => peers.map(line).join("\n");
  // WireGuard answers to the address a packet came from, so each side keeps to its outer one.
  const keys = each(
    (node, peers) => `
ip addr add ${outer(node)}/24 dev eth0
${lines(peers, (peer) => `ip route replace ${outer(peer)}/32 dev eth0 src ${outer(node)}`)}
umask 077
wg genkey >/run/proof-wg.key
wg pubkey </run/proof-wg.key
`,
  );
  // Nothing opens the Nodes' firewalls for this. One datagram from each end, on the ports that
  // WireGuard takes next, makes the other's packets replies. A handshake alone would get there
  // too, but only after one or more of its five-second retries.
  each((node, peers) =>
    lines(peers, (peer) => `echo proof | socat -u - UDP4-DATAGRAM:${outer(peer)}:51820,bind=${outer(node)}:51820`),
  );
  const key = (node: Node) => keys[nodes.indexOf(node)];
  each(
    (node, peers) => `
ip link add orbit type wireguard
wg set orbit listen-port 51820 private-key /run/proof-wg.key
${lines(peers, (peer) => `wg set orbit peer ${key(peer)} endpoint ${outer(peer)}:51820 allowed-ips ${w.ips[peer]}/32 persistent-keepalive 5`)}
ip addr add ${w.ips[node]}/32 dev orbit
ip link set orbit up
${lines(peers, (peer) => `ip route replace ${w.ips[peer]}/32 dev orbit src ${w.ips[node]}`)}
`,
  );
  const reach = "for i in {1..20}; do ping -q -c 1 -W 1 \"$1\" >/dev/null && exit 0; done; exit 1";
  await settle(
    nodes.flatMap((node) => others(node).map((peer) => execAsync(w, node, ["bash", "-c", reach, "reach", w.ips[peer]]))),
    [],
    "no tunnel",
  );
}
