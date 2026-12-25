import { bin } from "./candidates";
import type { Observations } from "./evidence";
import { exec, script, until, type Guest, type World } from "./incus";
import { enrollment, lifecycle } from "./lifecycle";
import { adoptApp, outside } from "./outside";

// Not the usual `.test`. The hub forwards what it does not know to the host's resolver,
// and a host that belongs to a fleet of its own may answer that for itself.
export const domain = "fleet.example";

// Same last byte, another subnet: the two networks can never be confused.
export function tunnelAddress(w: World, guest: Guest) {
  const [first, second, , last] = w.ips[guest].split(".");
  return `${first}.${second}.254.${last}`;
}

// Both Nodes leave and node-a comes back as the hub of a real WireGuard network, with its
// private resolver. Other Nodes can then join with `enroll`.
export async function startVpn(w: World, observations: Observations) {
  const { ok, run, quiet } = lifecycle(w, observations);
  const hub = "node-a";
  const [lan, vpn] = [w.ips[hub], tunnelAddress(w, hub)];

  const enroll = (guest: Guest, name: string, more: object = {}) =>
    run(
      "POST",
      "/nodes",
      enrollment(w, guest, {
        name,
        wireguard_ip: tunnelAddress(w, guest),
        ssh_user: guest === "denied" ? "root" : "orbit",
        ...more,
      }),
      { kind: "node.add", node: name, seconds: 240 },
    );
  const converge = async () => (await run("POST", "/vpn/converge", undefined, { kind: "vpn.converge", seconds: 120 })).result;

  for (const name of [hub, "node-b"])
    await run("DELETE", "/nodes/" + name, { force: true }, { kind: "node.remove", node: name, seconds: 120 });
  await outside(w, [w.build_sha], [{ name: `orbit-dns-${w.build_sha}-linux-x86_64`, from: bin + "/orbit-dns" }]);
  adoptApp(w);
  // The Gateway knows a caller by its WireGuard address, and grants the resolver's
  // download to the hub alone. No tunnel exists yet, so the hub's operator gives the
  // machine that address first.
  const speakAs = `ip route replace ${w.ips.gateway}/32 dev eth0 src ${vpn}`;
  script(w, hub, `ip addr add ${vpn}/32 dev lo; ${speakAs}`);
  exec(w, "gateway", ["ip", "route", "replace", vpn + "/32", "via", lan]);
  const joined = await enroll(hub, hub, { roles: ["vpn"], lan_ip: lan });
  const settings = { address: vpn + "/16", listen_port: 51820, endpoint: `${lan}:51820`, domain };
  const saved = quiet(() => ok("PATCH", "/vpn", settings).data);
  const result = await converge();
  // From here on the address belongs to the tunnel.
  script(w, hub, `ip addr del ${vpn}/32 dev lo; ${speakAs}`);
  // A change to the fleet sends the tunnel's new policy by itself. Let that finish before
  // showing that something else starts no Operation.
  const settled = () => until("the VPN to settle", 40, () => ok("GET", "/operations?status=running").data.length === 0);
  return { hub, joined, settings, saved, result, enroll, converge, settled };
}
