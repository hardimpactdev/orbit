import { expect, test } from "bun:test";
import { get, request, type Request } from "../lib/api";
import { bin } from "../lib/candidates";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, until, type Guest } from "../lib/incus";
import { agentPid, enrollment, lifecycle, restartHub } from "../lib/lifecycle";
import { adoptApp, outside } from "../lib/outside";
import { busSample, hubGuest as host, inspectBus, type BusReport } from "../lib/probes";

type Refused = [number, string, string, string, object?, Request?];
const peer = { as: "node-b" } as const;
const nodes = ["node-a", "node-b"] as const;

// No client here speaks QUIC. What an app hears is proven in crates/hub/src/core_tests/core_bus.rs. This proves what a
// machine shows: who the bus lets in, that its list follows the Hub at once, and that work goes on through every restart
// and a move of the bus.
test(
  "the bus lets in whom the Hub names, orders outlive a Hub restart, and the bus moves to another Node",
  () =>
    record("control", "realtime/auth", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, admit, wait, refuse, run, quiet, online } = lifecycle(w, observations);
      const auth = "/realtime/auth", certificate = "/nodes/bus-certificate";
      const at = (guest: Guest) => `quic://${w.ips[guest]}:4470`;
      const ping = (name: string) => run("POST", `/nodes/${name}/actions`, { kind: "ping" }, { kind: "node.action", node: name });
      const roles = (name: string) => ok("GET", `/nodes/${name}/roles`).data.map((r: any) => [r.role, r.status]).sort();
      const principals = ({ connections }: BusReport) => connections.map((c) => c.principal);
      const hubPid = () => Number(exec(w, host, ["systemctl", "show", "orbit-hub", "-p", "MainPID", "--value"]));
      const listeners = (guest: Guest) => script(w, guest, "ss -Hlun '( sport = :4470 )' | awk '{ print $4 }'").split("\n").filter(Boolean);
      const everybody = async () => {
        for (const name of nodes) await online(name);
      };

      function ticket(options: Request = {}) {
        const reply = request(w, auth, "POST", undefined, options);
        const { data } = JSON.parse(reply.text);
        protect(data?.ticket);
        facts.push({ ticket: { as: options.as ?? host, status: reply.status, expires_at: data?.expires_at } });
        expect([reply.status, reply.headers["cache-control"]]).toEqual([200, "no-store"]);
        expect(data.ticket).toMatch(/^[\w-]{80,}$/);
        const left = data.expires_at - Date.now() / 1000;
        expect(left).toBeGreaterThan(890);
        expect(left).toBeLessThanOrEqual(901);
        return data.ticket as string;
      }

      await section(observations, "tickets and certificates", () => {
        quiet(() => {
          const shown = ok("GET", "/realtime").data;
          expect(shown).toMatchObject({ endpoints: [at(host)], subject: "conn.events", auth_endpoint: "/api/v1/realtime/auth" });
          // The root an app trusts the bus by is the one every Node holds.
          expect(shown.root.trim()).toBe(exec(w, "node-b", ["cat", "/usr/local/share/ca-certificates/orbit-fleet-root.crt"]));
          for (const type of ["instance.updated", "operation.updated", "tool.created", "tool.updated", "tool.deleted"]) expect(shown.events).toContain(type);
        });
        const foreign = { headers: ["Origin: https://other.invalid", "Sec-Fetch-Site: cross-site"] };
        // Only the Node itself can sign for its certificate, from its own address.
        const forged = (node: string) => ({ node, public_key: "not a key", issued_at: Math.floor(Date.now() / 1000), signature: "00".repeat(64) });
        refuse([
          [403, "node_access.required", "GET", "/realtime", undefined, peer],
          [403, "node_access.required", "POST", auth, undefined, peer],
          [403, "peer.identity_unknown", "POST", auth, undefined, { as: "allowed" }],
          [403, "peer.origin_forbidden", "POST", auth, undefined, foreign],
          [422, "validation.failed", "POST", auth, [1]],
          [403, "node.certificate_refused", "POST", certificate, forged("node-b"), peer],
          [403, "node.certificate_refused", "POST", certificate, forged("node-a"), peer],
          [403, "node.certificate_refused", "POST", certificate, forged("no-such-node"), peer],
          [403, "peer.identity_unknown", "POST", certificate, forged("node-b"), { as: "allowed" }],
          [422, "validation.failed", "POST", certificate, { node: "node-b" }, peer],
        ]);
        const given = quiet(() => ticket());
        // The Hub keeps no copy of what it handed out.
        expect(request(w, "/activity?limit=20").text).not.toContain(given);
        outcomes.push({ id: "ticket", lane: "GW", status: "200", code: "signed" });
      });

      await section(observations, "the bus beside the Hub", () => {
        const sample = busSample(w);
        const report = inspectBus(w);
        facts.push({ sample, report });
        expect(sample).toMatchObject({ after: sample.pid, exe: w.candidates["orbit-bus"], mode: "root:root:600" });
        // One address of the fleet's network, never every interface.
        expect(listeners(host)).toEqual([`${w.ips[host]}:4470`]);
        expect(principals(report)).toEqual(expect.arrayContaining(["hub", "node:node-a", "node:node-b"]));
        expect(report.nodes_online.toSorted()).toEqual([...nodes]);
        // It holds no file open, so it writes none.
        expect(script(w, host, `find /proc/${sample.pid}/fd -lname '/*' ! -lname '/dev/*' -printf '%l\\n'`)).toBe("");
      });

      // The answer to a change of a grant comes once the bus holds the new list.
      await section(observations, "an app's right ends with its grant", () => {
        const access = `/nodes/${host}/access/node-b`;
        const before = inspectBus(w).directory!;
        ok("PUT", access);
        const granted = inspectBus(w).directory!;
        ticket(peer);
        ok("DELETE", access);
        const after = inspectBus(w).directory!;
        facts.push({ before, granted, after });
        expect([granted.principals, after.principals]).toEqual([before.principals + 1, before.principals]);
        expect(granted.version).toBeGreaterThan(before.version);
        expect(after.version).toBeGreaterThan(granted.version);
        refuse([[403, "node_access.required", "POST", auth, undefined, peer]]);
        outcomes.push({ id: "revoked", lane: "GW", status: "200", code: "list replaced" });
      });

      // The order goes on at its Node while the Hub is gone, and the next Hub gets its result.
      await section(observations, "an order outlives its Hub", async () => {
        const starts = (id: string) => Number(script(w, "node-a", `journalctl -u orbit-agent -o cat --no-pager | grep -F ${id} | grep -c resuming || true`));
        const pid = agentPid(w, "node-a");
        const op = admit("POST", "/nodes/node-a/roles", { role: "app-prod" }, { kind: "node.role_add", node: "node-a" });
        await until("the order to begin", 30, () => starts(op.id) === 1);
        const began = Date.now();
        const hub = await restartHub(w);
        const done = await wait(op.id, 300);
        facts.push({ hub, began, finished_at: done.finished_at });
        expect({ status: done.status, code: done.error_code, error: done.error }).toEqual({ status: "succeeded", code: null, error: null });
        // It was still open when the Hub went, and it never began a second time.
        expect(Date.parse(done.finished_at)).toBeGreaterThan(began);
        expect(starts(op.id)).toBe(1);
        expect(agentPid(w, "node-a")).toBe(pid);
        expect(roles("node-a")).toEqual([["app-prod", "active"]]);
        outcomes.push({ id: "node.role_add", lane: "N", operation: op.id, status: done.status, code: "resumed" });
      });

      // A bus that starts again knows nobody until the Hub gave it the list, and everybody comes back by itself.
      await section(observations, "the bus restarts", async () => {
        const pids = [hubPid(), ...nodes.map((name) => agentPid(w, name))];
        const before = busSample(w);
        script(w, host, "systemctl restart orbit-bus", 30);
        await until("everybody to come back", 60, () => {
          const there = principals(inspectBus(w));
          return ["hub", "node:node-a", "node:node-b"].every((name) => there.includes(name));
        }, true);
        await everybody();
        for (const name of nodes) await ping(name);
        expect([hubPid(), ...nodes.map((name) => agentPid(w, name))]).toEqual(pids);
        const after = busSample(w);
        expect(after.pid).not.toBe(before.pid);
        expect({ ...after, pid: 0, after: 0 }).toEqual({ ...before, pid: 0, after: 0 });
      });

      await section(observations, "the bus moves", async () => {
        const path = "/nodes/node-b/roles/bus/relocate";
        const refused = (path: string, body: object): Refused => [422, "validation.failed", "POST", path, body];
        // Nobody holds the role yet, so nothing can leave.
        refuse([refused(path, { force: true })]);

        // The Hub's own host takes an Agent and the role in place. A fleet reaches its bus through the tunnel, whose
        // interface is open. These Nodes meet on a plain bridge, so each port they need takes a rule.
        await outside(w, [w.build_sha], [{ name: `orbit-bus-${w.build_sha}-linux-x86_64`, from: bin + "/orbit-bus" }]);
        adoptApp(w);
        await run("POST", "/nodes", enrollment(w, host, { roles: ["bus"] }), { kind: "node.add", node: host, seconds: 240 });
        const bridge = w.ips[host].replace(/\d+$/, "0/24");
        const open = (name: string, port: string, protocol: string) =>
          run("POST", `/nodes/${name}/firewall-rules`, { action: "allow", port, protocol, source: bridge }, { kind: "firewall.allow", node: name });
        for (const [port, protocol] of [["4470", "udp"], ["8080", "tcp"], ["8445", "tcp"]]) await open(host, port, protocol);
        await everybody();
        expect(roles(host)).toEqual([["bus", "active"]]);
        expect(busSample(w)).toMatchObject({ exe: w.candidates["orbit-bus"], mode: "root:root:600" });

        const state = () => [roles(host), roles("node-b"), listeners(host), listeners("node-b")];
        const fixed = "Role [hub] cannot be relocated; relocatable roles are websocket, ingress, app-dev, app-prod, database, bus, vpn, dns.";
        refuse(
          [
            refused(path, { from: host }),
            refused(path, { force: false, from: host }),
            refused(path, { force: true, from: "node-b" }),
            refused(path, { force: true, from: "node-a" }),
            refused(path, { force: true, role: "bus" }),
            refused("/nodes/node-b/roles", { role: "bus" }),
            refused("/nodes/node-b/roles/not-a-role/relocate", { force: true }),
            refused("/nodes/node-b/roles/hub/relocate", { force: true }),
            refused("/nodes/node-b/roles/vpn/relocate", {}),
            [404, "not_found", "POST", "/nodes/no-such-node/roles/bus/relocate", { force: true }],
            [403, "node_access.required", "POST", path, { force: true, from: host }, peer],
          ],
          state,
        );
        expect(JSON.parse(request(w, "/nodes/node-b/roles/hub/relocate", "POST", { force: true }).text).error.details.role).toEqual([fixed]);

        await open("node-b", "4470", "udp");
        const guests = [host, ...nodes] as const;
        const pids = [hubPid(), ...guests.map((name) => agentPid(w, name))];
        const op = await run("POST", path, { force: true, from: host }, { kind: "node.role_relocate", node: "node-b", seconds: 300 });
        expect(op.input).toMatchObject({ role: "bus", from: host, local_source: false });
        expect(op.result).toMatchObject({ role: "bus", from: host, to: "node-b" });

        // The old one is gone with its key, and the new one is the only one.
        expect(roles(host)).toEqual([]);
        expect(roles("node-b")).toEqual([["app-prod", "active"], ["bus", "active"]]);
        expect(listeners(host)).toEqual([]);
        expect(listeners("node-b")).toEqual([`${w.ips["node-b"]}:4470`]);
        expect(script(w, host, "systemctl is-active orbit-bus || true; ls -d /etc/systemd/system/orbit-bus.service /etc/orbit/bus.json /opt/orbit/bus 2>/dev/null || true")).toBe("inactive");
        const sample = busSample(w, "node-b");
        expect(sample).toMatchObject({ after: sample.pid, exe: w.candidates["orbit-bus"], mode: "root:root:600" });

        // Everybody followed in the process: the Hub, and each Agent, which will also start there next time.
        for (const name of guests) await online(name);
        expect([hubPid(), ...guests.map((name) => agentPid(w, name))]).toEqual(pids);
        const report = inspectBus(w, "node-b");
        facts.push({ moved: op.result, sample, report });
        expect(principals(report)).toEqual(expect.arrayContaining(["hub", `node:${host}`, "node:node-a", "node:node-b"]));
        const kept = (guest: Guest) => JSON.parse(exec(w, guest, ["python3", "-c", "import json; print(json.dumps(json.load(open('/var/lib/orbit/agent/bus.json'))['endpoints']))"]));
        for (const guest of guests) expect(kept(guest)).toEqual([at("node-b")]);
        expect(ok("GET", "/realtime").data.endpoints).toEqual([at("node-b")]);
      });

      // The fleet works over the new bus: orders reach the kernel, and both ends find it again after a restart.
      await section(observations, "afterwards", async () => {
        const chain = () => exec(w, "node-a", ["nft", "list", "chain", "inet", "orbit_firewall", "input"]);
        const rule = await run("POST", "/nodes/node-a/firewall-rules", { action: "allow", port: "19877", protocol: "tcp" }, { kind: "firewall.allow", node: "node-a" });
        expect(chain()).toContain("19877");
        await run("DELETE", `/nodes/node-a/firewall-rules/${rule.result.rule_id}`, undefined, { kind: "firewall.remove", node: "node-a" });
        expect(chain()).not.toContain("19877");
        ticket();

        await restartHub(w);
        script(w, "node-a", "systemctl restart orbit-agent", 30);
        await everybody();
        for (const name of nodes) await ping(name);
        expect(get(w, "/hub/status").bus_connected).toBe(true);
        expect(listeners(host)).toEqual([]);
        refuse([[422, "validation.failed", "POST", "/nodes/node-b/roles/bus/relocate", { force: true, from: "node-b" }]], () => roles("node-b"));
        outcomes.push({ id: "resumed", lane: "N", status: "succeeded", code: "new-bus" });
      });
    }),
  900_000,
);
