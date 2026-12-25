import { expect, test } from "bun:test";
import { bin } from "../lib/candidates";
import { record } from "../lib/evidence";
import { exec, script, until } from "../lib/incus";
import { enrollment, lifecycle } from "../lib/lifecycle";
import { adoptApp, outside, requests } from "../lib/outside";

const port = 19500;
// Not the usual `.test`. The hub forwards what it does not know to the host's resolver,
// and a host that belongs to a fleet of its own may answer that for itself.
const domain = "fleet.example";

test(
  "Nodes meet inside WireGuard, over the hub or straight across the LAN, until they leave",
  () =>
    record("control", "vpn/manage", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, refuse, run, quiet, node } = lifecycle(w, observations);
      const guests = { "node-a": "node-a", "node-b": "node-b", "node-c": "denied" } as const;
      type Name = keyof typeof guests;
      const names = Object.keys(guests) as Name[];
      const lan = (name: Name) => w.ips[guests[name]];
      // Same last byte, another subnet: the two networks can never be confused.
      const [first, second] = w.ips.gateway.split(".");
      const vpn = (name: Name) => `${first}.${second}.254.${lan(name).split(".")[3]}`;
      const hub = "node-a";

      const last = new Map<Name, string>();
      // The kernel's own view of the tunnel, without its private key.
      function tunnel(name: Name) {
        const out = script(
          w,
          guests[name],
          `
for part in public-key listen-port endpoints allowed-ips latest-handshakes transfer; do echo "# $part"; wg show orbit $part; done
echo '# address'; ip -4 -o addr show dev orbit | awk '{ print $4 }'
echo '# route'; ip -4 route show dev orbit`,
        );
        const parts = Object.fromEntries(
          out.split("# ").slice(1).map((block) => {
            const [title, ...lines] = block.trimEnd().split("\n");
            return [title, lines];
          }),
        );
        const rows = (part: string) =>
          Object.fromEntries(parts[part].map((line: string) => [line.split("\t")[0], line.split("\t").slice(1).join(" ")]));
        const state = {
          key: parts["public-key"][0] as string,
          port: Number(parts["listen-port"][0]),
          endpoints: rows("endpoints"),
          allowed: rows("allowed-ips"),
          handshakes: rows("latest-handshakes"),
          bytes: rows("transfer"),
          address: parts.address,
          route: parts.route,
        };
        // Polling reads the same state many times. Keep each one once.
        const seen = JSON.stringify(state);
        if (last.get(name) !== seen) facts.push({ tunnel: name, ...state, key: undefined, public: state.key });
        last.set(name, seen);
        return state;
      }
      const received = (state: ReturnType<typeof tunnel>, key: string) => Number(state.bytes[key].split(" ")[0]);

      // Open a new connection and hear from the other end which address it came from.
      // Nothing back within the timeout is null.
      function reach(from: Name, to: string, source?: string) {
        const output = script(
          w,
          guests[from],
          `timeout 3 curl -s --http0.9 --noproxy '*' ${source ? "--interface " + source : ""} http://${to}:${port}/ || true`,
          10,
        );
        facts.push({ reach: { from, to, source, output } });
        return output || null;
      }

      function resolve(from: Name, name: string) {
        const output = script(w, guests[from], `timeout 5 resolvectl query --legend=no --cache=no --type=A ${name} 2>/dev/null || true`, 15);
        const address = /IN A (\S+)/.exec(output)?.[1] ?? null;
        facts.push({ resolve: { from, name, address } });
        return address;
      }

      const handshake = (a: Name, b: Name, after = 0) =>
        until(`${a} and ${b} to shake hands`, 40, () => {
          const key = tunnel(b).key;
          return Number(tunnel(a).handshakes[key] ?? 0) > after;
        }, true);

      const enroll = (name: Name, more: object = {}) =>
        run(
          "POST",
          "/nodes",
          enrollment(w, guests[name], {
            name,
            wireguard_ip: vpn(name),
            ssh_user: name === "node-c" ? "root" : "orbit",
            ...more,
          }),
          { kind: "node.add", node: name, seconds: 180 },
        );
      const converge = async () => {
        const op = await run("POST", "/vpn/converge", undefined, { kind: "vpn.converge", seconds: 120 });
        return op.result;
      };
      const view = () => ok("GET", "/vpn").data;
      // A change to the fleet sends the tunnel's new policy by itself. Let that finish
      // before showing that a refusal starts nothing.
      const settled = () => until("the VPN to settle", 40, () => ok("GET", "/operations?status=running").data.length === 0);

      function unconfigured() {
        expect(view()).toBeNull();
        const patch = (body: object) => [422, "validation.failed", "PATCH", "/vpn", body] as [number, string, string, string, object];
        refuse(
          [
            patch({ listen_port: 0 }),
            patch({ endpoint: "not-a-host-port" }),
            patch({ domain: "BAD DOMAIN!" }),
            patch({ address: vpn(hub) + "/24" }),
            patch({ listen_port: 51820 }),
            [409, "vpn.hub_missing", "POST", "/vpn/converge"],
            [403, "node_access.required", "GET", "/vpn", undefined, { as: "node-b" }],
            [403, "node_access.required", "PATCH", "/vpn", { listen_port: 51821 }, { as: "node-b" }],
            [403, "node_access.required", "POST", "/vpn/converge", undefined, { as: "node-b" }],
          ],
          view,
        );
      }

      // The hub comes first, then a Node that joins a running VPN with its first login.
      async function build() {
        for (const name of ["node-a", "node-b"] as const)
          await run("DELETE", "/nodes/" + name, { force: true }, { kind: "node.remove", node: name, seconds: 120 });
        await outside(w, [w.build_sha], [{ name: `orbit-dns-${w.build_sha}-linux-x86_64`, from: bin + "/orbit-dns" }]);
        adoptApp(w);
        // The Gateway knows a caller by its WireGuard address, and grants the resolver's
        // download to the hub alone. No tunnel exists yet, so the hub's operator gives the
        // machine that address first.
        const speakAs = `ip route replace ${w.ips.gateway}/32 dev eth0 src ${vpn(hub)}`;
        script(w, hub, `ip addr add ${vpn(hub)}/32 dev lo; ${speakAs}`);
        exec(w, "gateway", ["ip", "route", "replace", vpn(hub) + "/32", "via", lan(hub)]);
        const op = await enroll(hub, { roles: ["vpn"], lan_ip: lan(hub) });
        expect(node(hub).roles.map((r: any) => [r.role, r.status]).sort()).toEqual([
          ["dns", "active"],
          ["vpn", "active"],
        ]);
        facts.push({ hub: op.result.roles });
        // The hub fetched the pinned resolver through a download only it was granted.
        expect(requests(w).some((line) => line.startsWith("front GET /api/v1/gateway/agent-assets/"))).toBe(true);
        expect(exec(w, hub, ["sha256sum", "/opt/orbit/dns/current/orbit-dns"]).split(" ")[0]).toBe(w.candidates["orbit-dns"]);
        const saved = quiet(() => ok("PATCH", "/vpn", { address: vpn(hub) + "/16", listen_port: 51820, endpoint: `${lan(hub)}:51820`, domain }).data);
        expect(saved).toMatchObject({ address: vpn(hub) + "/16", listen_port: 51820, endpoint: `${lan(hub)}:51820`, domain, hub, converged_at: null });
        const result = await converge();
        expect(result.hub).toBe(hub);
        // From here on the address belongs to the tunnel.
        script(w, hub, `ip addr del ${vpn(hub)}/32 dev lo; ${speakAs}`);
        const alone = tunnel(hub);
        expect(alone).toMatchObject({ port: 51820, address: [vpn(hub) + "/16"], endpoints: {} });
        expect(alone.route.join()).toContain(`${first}.${second}.0.0/16`);

        await enroll("node-b", { lan_ip: null });
        await enroll("node-c", { lan_ip: null });
        await settled();
        refuse([
          [409, "node.vpn_removal_forbidden", "DELETE", "/nodes/" + hub, { force: true }],
          [409, "vpn.address_in_use", "PATCH", "/vpn", { address: vpn("node-b") + "/16" }],
        ], () => view().address);
      }

      async function traffic() {
        for (const name of names)
          exec(w, guests[name], [
            "systemd-run",
            "--quiet",
            "--unit=proof-echo",
            "bash",
            "-c",
            // Whoever connects is told the address it arrived from.
            `exec python3 -I -c 'import socketserver
class Peer(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.recv(4096)
        self.request.sendall(self.client_address[0].encode())
socketserver.ThreadingTCPServer.allow_reuse_address = True
socketserver.ThreadingTCPServer(("0.0.0.0", ${port}), Peer).serve_forever()'`,
          ]);
        await handshake("node-b", hub);
        await handshake("node-c", hub);
        const at = tunnel("node-b");
        const center = tunnel(hub);
        // One peer, the hub, for the whole network. The hub knows each peer by one address.
        expect(at.endpoints).toEqual({ [center.key]: `${lan(hub)}:51820` });
        expect(at.allowed).toEqual({ [center.key]: `${first}.${second}.0.0/16` });
        expect(at.address).toEqual([vpn("node-b") + "/16"]);
        expect(center.allowed).toEqual({ [at.key]: vpn("node-b") + "/32", [tunnel("node-c").key]: vpn("node-c") + "/32" });
        expect(center.endpoints[at.key].split(":")[0]).toBe(lan("node-b"));

        await until("the echo", 20, () => reach("node-b", vpn(hub)) !== null);
        // The same two machines, twice. Each path shows its own source address, and only
        // the tunnel is open: nobody allowed this port on the LAN.
        expect(reach("node-b", vpn(hub))).toBe(vpn("node-b"));
        expect(reach("node-b", lan(hub))).toBeNull();
        const rule = await run("POST", `/nodes/${hub}/firewall-rules`, { action: "allow", port: String(port), protocol: "tcp" }, { kind: "firewall.allow", node: hub });
        expect(reach("node-b", lan(hub))).toBe(lan("node-b"));
        expect(reach("node-b", vpn(hub))).toBe(vpn("node-b"));
        await run("DELETE", `/nodes/${hub}/firewall-rules/${rule.result.rule_id}`, undefined, { kind: "firewall.remove", node: hub });
        expect(received(tunnel(hub), at.key)).toBeGreaterThan(received(center, at.key));

        // Peer to peer, every packet crosses the hub.
        const before = received(tunnel(hub), at.key);
        expect(reach("node-b", vpn("node-c"))).toBe(vpn("node-b"));
        expect(reach("node-c", vpn("node-b"))).toBe(vpn("node-c"));
        expect(received(tunnel(hub), at.key)).toBeGreaterThan(before);
        expect(exec(w, "node-b", ["ip", "-4", "route", "get", vpn("node-c")])).toContain("dev orbit src " + vpn("node-b"));
        expect(exec(w, "node-b", ["ip", "-4", "route", "get", lan("node-a")])).toContain("dev eth0");

        // The hub's resolver answers for the fleet, over the tunnel.
        await until("private names", 20, () => resolve("node-b", "node-c." + domain) === vpn("node-c"));
        expect(resolve("node-c", "node-b." + domain)).toBe(vpn("node-b"));
        expect(node("node-b").dns_server).toBe(vpn(hub));
        await until("a healthy tunnel report", 45, () => node("node-b").wireguard.status === "ok");
        outcomes.push({ id: "traffic", lane: "N", status: "succeeded", code: "handshake" });
      }

      // The Gateway knows a caller by its address on the tunnel, not by its LAN address.
      function identity() {
        quiet(() => expect(ok("GET", "/nodes/whoami", undefined, { as: hub, source: vpn(hub) }).data).toMatchObject({ node: hub, ip: vpn(hub) }));
        refuse([
          [403, "peer.identity_unknown", "GET", "/nodes/whoami", undefined, { as: hub, source: lan(hub) }],
          [403, "peer.identity_unknown", "GET", "/nodes/whoami", undefined, { as: "node-b" }],
        ]);
      }

      async function rotate() {
        // Another port for the whole fleet.
        const before = tunnel("node-b");
        const center = tunnel(hub).key;
        const moved = ok("PATCH", "/vpn", { listen_port: 51821, endpoint: `${lan(hub)}:51821` }).data;
        expect(moved).toMatchObject({ listen_port: 51821, endpoint: `${lan(hub)}:51821` });
        await converge();
        expect(tunnel(hub).port).toBe(51821);
        expect(tunnel("node-b").endpoints).toEqual({ [center]: `${lan(hub)}:51821` });
        // The session survives the move, and nothing listens where the hub used to be.
        await until("traffic on the new port", 40, () => reach("node-b", vpn(hub)) === vpn("node-b"));
        expect(script(w, hub, "ss -Hlun 'sport = :51820' | wc -l; ss -Hlun 'sport = :51821' | wc -l").split("\n").map(Number)).toEqual([0, expect.any(Number)]);

        // Another key for one Node: it loses the file and makes a new pair, which the hub
        // has to shake hands with anew.
        const at = Number(exec(w, "node-b", ["date", "+%s"]));
        script(w, "node-b", 'file=$(find /etc /var/lib/orbit -xdev -type f -name "*.key" -path "*wireguard*" | head -1); test -n "$file"; rm "$file"');
        await run("POST", "/nodes/node-b/converge", { roles: [], full: true }, { kind: "node.converge", node: "node-b", seconds: 120 });
        await until("the new key on the hub", 40, () => {
          const fresh = tunnel("node-b").key;
          const peers = Object.keys(tunnel(hub).allowed);
          return fresh !== before.key && peers.includes(fresh) && !peers.includes(before.key);
        });
        expect(node("node-b").wireguard_public_key).toBe(tunnel("node-b").key);
        await until("traffic with the new key", 40, () => reach("node-b", vpn(hub)) === vpn("node-b"));
        await handshake("node-b", hub, at - 1);
        outcomes.push({ id: "rotate", lane: "N", status: "succeeded", code: "rotated" });
      }

      // Two members of one Cluster with LAN addresses meet directly. The addresses inside
      // the tunnel stay the same.
      async function cluster() {
        const direct = (from: Name, to: Name) => tunnel(from).allowed[tunnel(to).key];
        const { id } = ok("POST", "/clusters", { name: "proof-lan", tld: "proof-lan" }, { status: 201 }).data;
        const members = `/clusters/${id}/nodes/`;
        for (const name of ["node-b", "node-c"]) ok("PUT", members + name);
        expect(view().lan_peers).toEqual({});
        expect(direct("node-b", "node-c")).toBeUndefined();

        for (const name of ["node-b", "node-c"] as const) expect(ok("PATCH", "/nodes/" + name, { lan_ip: lan(name) }).data.lan_ip).toBe(lan(name));
        await settled();
        refuse([[409, "cluster.lan_ip_conflict", "PATCH", "/nodes/node-c", { lan_ip: lan("node-b") }]], () => node("node-c").lan_ip);
        const peers = view().lan_peers;
        const key = node("node-c").wireguard_public_key;
        expect(peers["node-b"]).toEqual([{ name: "node-c", public_key: key, endpoint: `${lan("node-c")}:51821`, allowed_ips: vpn("node-c") + "/32" }]);
        expect(peers["node-c"]).toHaveLength(1);
        // Each Agent probes a new path once, for ten seconds, and the Hub opens the two
        // firewalls only after it sent both peers. A handshake that misses that window is
        // not tried again before the next converge, so count how many it takes.
        const met = () => {
          reach("node-b", vpn("node-c"));
          return direct("node-b", "node-c") === vpn("node-c") + "/32" && direct("node-c", "node-b") === vpn("node-b") + "/32";
        };
        let converges = 0;
        for (let done = false; !done; ) {
          expect(++converges).toBeLessThanOrEqual(4);
          await converge();
          done = await until("a direct path", 14, met).then(() => true, () => false);
        }
        facts.push({ direct_path: { converges } });
        expect(tunnel("node-b").endpoints[key]).toBe(`${lan("node-c")}:51821`);
        const relayed = () => received(tunnel(hub), tunnel("node-b").key);
        // Keepalives still reach the hub, so compare a burst too large to be one.
        const burst = () => {
          const start = relayed();
          script(w, "node-b", `for i in $(seq 60); do timeout 3 curl -s --http0.9 --noproxy '*' -o /dev/null http://${vpn("node-c")}:${port}/; done`, 60);
          return relayed() - start;
        };
        const straight = burst();
        expect(reach("node-b", vpn("node-c"))).toBe(vpn("node-b"));
        facts.push({ relayed_bytes: { direct: straight } });

        // Without its LAN address, or outside the Cluster, a Node is back behind the hub.
        ok("PATCH", "/nodes/node-c", { lan_ip: null });
        expect(view().lan_peers).toEqual({});
        await until("the hub route again", 45, () => direct("node-b", "node-c") === undefined);
        const across = burst();
        facts.push({ relayed_bytes: { direct: straight, across } });
        expect(across).toBeGreaterThan(10_000);
        expect(straight).toBeLessThan(across / 10);
        ok("PATCH", "/nodes/node-c", { lan_ip: lan("node-c") });
        expect(Object.keys(view().lan_peers).sort()).toEqual(["node-b", "node-c"]);

        await settled();
        refuse(
          [
            [422, "validation.failed", "DELETE", members + "node-c"],
            [409, "cluster.membership_missing", "DELETE", members + "node-a", { force: true }],
            [404, "not_found", "PUT", members + "no-such-node"],
            [404, "not_found", "DELETE", "/clusters/999999/nodes/node-b", { force: true }],
          ],
          () => view().lan_peers,
        );
        ok("DELETE", members + "node-c", { force: true });
        expect(view().lan_peers).toEqual({});
        await converge();
        await until("the former member's direct peer to go", 45, () => direct("node-b", "node-c") === undefined && direct("node-c", "node-b") === undefined);
        expect(reach("node-c", vpn("node-b"))).toBe(vpn("node-c"));
        ok("DELETE", members + "node-b", { force: true });
        ok("DELETE", "/clusters/" + id);
        outcomes.push({ id: "cluster-lan", lane: "N", status: "succeeded", code: "direct" });
      }

      // A Node that leaves the fleet leaves the tunnel. Its machine still runs, still has
      // its key, and still reaches the hub's host. Nobody answers it any more.
      async function leave() {
        const key = tunnel("node-c").key;
        expect(reach("node-c", vpn(hub))).toBe(vpn("node-c"));
        await run("DELETE", "/nodes/node-c", { force: true, offline: true }, { kind: "node.remove", node: "node-c", seconds: 120 });
        await until("the hub to forget the peer", 40, () => !(key in tunnel(hub).allowed));
        expect(view().peers.map((p: any) => p.name)).toEqual(["node-b"]);
        expect(tunnel("node-c").key).toBe(key);
        expect(reach("node-c", vpn(hub))).toBeNull();
        expect(reach("node-c", vpn("node-b"))).toBeNull();
        exec(w, "denied", ["bash", "-c", `timeout 2 bash -c 'exec 3<>/dev/tcp/${lan(hub)}/22'`]);
        // Everyone else noticed nothing.
        expect(reach("node-b", vpn(hub))).toBe(vpn("node-b"));
        expect(resolve("node-b", "node-c." + domain)).toBeNull();
        outcomes.push({ id: "leave", lane: "N", status: "succeeded", code: "disconnected" });
      }

      for (const section of [unconfigured, build, traffic, identity, rotate, cluster, leave]) {
        const start = performance.now();
        await section();
        facts.push({ section: section.name, ms: Math.round(performance.now() - start) });
      }
    }),
  600000,
);
