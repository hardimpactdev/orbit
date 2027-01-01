import { expect, test } from "bun:test";
import { api, get, operationFact, request, type Request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { fixture } from "../lib/fixture";
import { exec, execAsync, script, until, type Guest } from "../lib/incus";
import { agentPid, lifecycle, restartHub } from "../lib/lifecycle";
import { root } from "../lib/world";

type Refused = [number, string, string, string, object?, Request?];
type Grant = { token: string; expires_at: number; ticket?: string; replay?: { stream: string; subject: string; inbox_prefix: string; after: number } };
type Heard = {
  accepted: boolean;
  events: { subject: string; type: string; id: string; reply: string | null }[];
  errors: string[];
  closed: string | null;
};
type Store = Record<string, { config: object; created: string; last_seq: number; messages: Record<string, string> }>;
const peer = { as: "node-b" } as const;

test(
  "grants admit one peer to live events, and the broker moves to another Node with its store",
  () =>
    record("control", "realtime/auth", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, admit, refuse, run, quiet, node, online } = lifecycle(w, observations);
      const events = "orbit.events.>";
      const auth = "/realtime/auth";
      const ping = (name: string) => run("POST", `/nodes/${name}/actions`, { kind: "ping" }, { kind: "node.action", node: name });
      const roles = (name: string) => ok("GET", `/nodes/${name}/roles`).data.map((r: any) => [r.role, r.status]).sort();
      for (const guest of ["gateway", "node-b"] as const) fixture(w, guest, "realtime.py");
      fixture(w, "gateway", "nats_observations.py");
      // The broker's certificate names the host in the realtime URL, wherever the broker runs.
      const url = new URL(ok("GET", "/realtime").data.url);
      let broker = w.ips.gateway;

      function mint(body?: object, options: Request = {}): Grant {
        const reply = request(w, auth, "POST", body, options);
        const { data } = JSON.parse(reply.text);
        protect(data?.token);
        if (data?.ticket) protect(data.ticket);
        facts.push({ mint: { as: options.as ?? "gateway", body, status: reply.status, expires_at: data?.expires_at, replay: data?.replay } });
        expect(reply.status).toBe(200);
        expect(reply.headers["cache-control"]).toBe("no-store");
        expect(data.token.length).toBeGreaterThan(20);
        const left = data.expires_at - Date.now() / 1000;
        expect(left).toBeGreaterThan(890);
        expect(left).toBeLessThanOrEqual(901);
        return data;
      }

      // One WebSocket client in a guest, from that guest's own address. It stays for
      // `seconds`, or until `count` events came or the broker closed the connection.
      let clients = 0;
      function listen(guest: Guest, token: string | null, more: object = {}) {
        const ready = "/run/proof-client-" + ++clients;
        const ask = { address: broker, port: 8443, name: url.hostname, ca: "/run/proof-root.crt", token, subscribe: [events], seconds: 3, ready, ...more };
        const reply = execAsync(w, guest, ["python3", "-I", "/run/proof-fixtures/realtime.py"], JSON.stringify(ask), 60).then((out) => {
          const heard: Heard = JSON.parse(out);
          facts.push({ client: guest, subscribe: ask.subscribe, ...heard });
          return heard;
        });
        // A failure shows where the caller awaits it.
        reply.catch(() => {});
        return { reply, connected: () => until("the client in " + guest, 10, () => exec(w, guest, ["bash", "-c", `test -e ${ready} && echo yes || echo no`]) === "yes") };
      }
      const turnedAway = async (guest: Guest, token: string | null) => {
        const heard = await listen(guest, token).reply;
        expect(heard).toMatchObject({ accepted: false, events: [] });
        expect(heard.errors.join()).toContain("Authorization Violation");
      };
      // A client that is already there hears of a real Operation, and of the end of it.
      async function hears(guest: Guest, grant: Grant) {
        const client = listen(guest, grant.token, { seconds: 20, count: 2 });
        await client.connected();
        const op = await ping("node-a");
        const heard = await client.reply;
        expect(heard).toMatchObject({ accepted: true, errors: [], closed: null });
        expect(heard.events.length).toBeGreaterThan(0);
        for (const event of heard.events) expect(event.subject).toStartWith("orbit.events.");
        expect(heard.events.map((e) => e.id)).toContain(op.id);
      }

      async function grants() {
        const ca = exec(w, "node-b", ["cat", "/usr/local/share/ca-certificates/orbit-fleet-root.crt"]);
        for (const guest of ["gateway", "node-b"] as const) exec(w, guest, ["tee", "/run/proof-root.crt"], ca + "\n");
        quiet(() => {
          const shown = ok("GET", "/realtime").data;
          expect(shown).toMatchObject({ url: `wss://${w.ips.gateway}:8443/`, subject: events, subjects: { fleet: events, profile: null }, auth_endpoint: "/api/v1/realtime/auth", bus: { endpoints: [`quic://${w.ips.gateway}:4470`], subject: "conn.events" } });
          expect(shown.bus.root.trim()).toBe(ca.trim());
          for (const type of ["instance.updated", "operation.updated", "tool.created", "tool.updated", "tool.deleted"]) expect(shown.events).toContain(type);
        });
        const foreign = { headers: ["Origin: https://other.invalid", "Sec-Fetch-Site: cross-site"] };
        // Only the Node itself can sign for its certificate for the message bus, from its own address.
        const certificate = "/nodes/bus-certificate";
        const forged = (node: string) => ({ node, public_key: "not a key", issued_at: Math.floor(Date.now() / 1000), signature: "00".repeat(64) });
        refuse([
          [403, "node.certificate_refused", "POST", certificate, forged("node-b"), peer],
          [403, "node.certificate_refused", "POST", certificate, forged("node-a"), peer],
          [403, "node.certificate_refused", "POST", certificate, forged("no-such-node"), peer],
          [403, "peer.identity_unknown", "POST", certificate, forged("node-b"), { as: "allowed" }],
          [422, "validation.failed", "POST", certificate, { node: "node-b" }, peer],
          [403, "node_access.required", "GET", "/realtime", undefined, peer],
          [403, "node_access.required", "POST", auth, undefined, peer],
          [403, "peer.identity_unknown", "POST", auth, undefined, { as: "allowed" }],
          [403, "peer.origin_forbidden", "POST", auth, undefined, foreign],
          [422, "validation.failed", "POST", auth, { profile: 0 }],
          [422, "validation.failed", "POST", auth, { cursor: 3 }],
        ]);
        expect(request(w, auth, "POST", undefined, foreign).text).not.toContain("token");

        const grant = quiet(() => mint());
        // The bus that runs beside the broker takes the caller too, by a ticket.
        expect(typeof grant.ticket).toBe("string");
        // The Hub keeps no copy of what it handed out.
        expect(request(w, "/activity?limit=20").text).not.toContain(grant.token);
        await hears("gateway", grant);
        await turnedAway("gateway", null);
        await turnedAway("gateway", grant.token.slice(0, -4) + "AAAA");
        await turnedAway("node-b", grant.token);
        // It reads events and nothing else, and says nothing at all.
        const curious = await listen("gateway", grant.token, { subscribe: ["orbit.agent.>", "$JS.API.>", "_INBOX.>"], publish: "orbit.events.proof", seconds: 2 }).reply;
        expect(curious).toMatchObject({ accepted: true, events: [] });
        for (const subject of ["orbit.agent.>", "$JS.API.>", "_INBOX.>"]) expect(curious.errors).toContain(`Permissions Violation for Subscription to "${subject}"`);
        expect(curious.errors).toContain('Permissions Violation for Publish to "orbit.events.proof"');
        outcomes.push({ id: "grant", lane: "GW", status: "200", code: "peer-bound" });
      }

      // A grant ends with the access it stands on, for the connection that is open too.
      async function revocation() {
        const access = "/nodes/gateway/access/node-b";
        ok("PUT", access);
        const grant = mint(undefined, peer);
        await hears("node-b", grant);
        const client = listen("node-b", grant.token, { seconds: 25 });
        await client.connected();
        ok("DELETE", access);
        const heard = await client.reply;
        expect(heard.accepted).toBe(true);
        expect(heard.closed).not.toBeNull();
        await turnedAway("node-b", grant.token);
        refuse([[403, "node_access.required", "POST", auth, undefined, peer]]);
        outcomes.push({ id: "revoked", lane: "GW", status: "200", code: "disconnected" });
      }

      async function replay() {
        ok("POST", "/extensions/conn/enable");
        const [bound, other] = ["bound", "other"].map((name) => ok("POST", "/conn/profiles", { name: "proof-" + name }, { status: 201 }).data.id as number);
        ok("PUT", "/conn/me/profile", { profile_id: bound });
        expect(ok("GET", "/realtime").data.subjects.profile).toBe(`orbit.profiles.${bound}.>`);
        refuse([
          [422, "validation.failed", "POST", auth, { replay: { after: 0 } }],
          [403, "realtime.profile_forbidden", "POST", auth, { profile: other, replay: {} }],
          [409, "realtime.cursor_unavailable", "POST", auth, { profile: bound, replay: { after: Number.MAX_SAFE_INTEGER } }],
        ]);
        const cursor = mint({ profile: bound, replay: {} }).replay!;
        expect(cursor.stream).toBe("ORBIT_EVENTS");
        expect(cursor.after).toBeGreaterThan(0);
        expect(cursor.subject).toMatch(/^orbit\.replay\.[0-9a-f-]{36}$/);
        // Nobody listens while these two run. The cursor brings them back, in order.
        const missed = [await ping("node-a"), await ping("node-b")].map((op) => op.id);
        const grant = mint({ profile: bound, replay: { after: cursor.after } });
        const again = await listen("gateway", grant.token, { subscribe: [], pull: { ...grant.replay, batch: 64 }, seconds: 4 }).reply;
        expect(again).toMatchObject({ accepted: true, errors: [] });
        // JetStream's own reply subject carries the stream sequence of each message.
        const sequence = again.events.map((e) => Number(e.reply!.split(".").at(-4)));
        expect(sequence[0]).toBe(cursor.after + 1);
        expect(sequence).toEqual(sequence.toSorted((a, b) => a - b));
        const ids = again.events.map((e) => e.id);
        for (const id of missed) expect(ids).toContain(id);
        expect(ids.indexOf(missed[0])).toBeLessThan(ids.indexOf(missed[1]));
        // One consumer never delivers to another client's inbox.
        const thief = mint({ profile: bound, replay: { after: cursor.after } }).replay!;
        const stolen = await listen("gateway", grant.token, { subscribe: [], pull: { subject: thief.subject, inbox_prefix: grant.replay!.inbox_prefix, batch: 64 }, seconds: 2 }).reply;
        expect(stolen.events).toEqual([]);
        expect(stolen.errors.join()).toContain(`Permissions Violation for Publish to "${thief.subject}"`);
        outcomes.push({ id: "replay", lane: "GW", status: "200", code: "resumed" });
      }

      const store = (...from: string[]): Store =>
        JSON.parse(exec(w, "gateway", ["python3", "-I", "/run/proof-fixtures/nats_observations.py", ...from, "store"], "", 60));
      const listeners = (guest: Guest) =>
        script(w, guest, "ss -Hltn '( sport = :4222 or sport = :8443 or sport = :4290 )' | awk '{ print $4 }' | sort").split("\n").filter(Boolean);
      const hubPid = () => Number(exec(w, "gateway", ["systemctl", "show", "orbit-hub", "-p", "MainPID", "--value"]));

      async function cutover() {
        // A Hub that brought its own broker records it first, and only a broker that
        // passes the Hub's own inspection.
        const adopt = () =>
          JSON.parse(script(w, "gateway", `set -a; . /etc/orbit/hub.env; set +a; ${root}/current/bin/orbit-hub broker-adopt --node gateway | tail -1`, 60));
        expect(roles("gateway")).toEqual([["bus", "active"]]);
        expect(adopt()).toMatchObject({ adopted: true, node: "gateway", placement_created: true });
        expect(adopt()).toMatchObject({ adopted: true, unchanged: true });
        await restartHub(w);
        for (const name of ["node-a", "node-b"]) await online(name);
        expect(roles("gateway")).toEqual([["bus", "active"], ["nats", "active"]]);
        await ping("node-a");

        const path = "/nodes/node-b/roles/nats/relocate";
        const state = () => [roles("gateway"), roles("node-b"), listeners("gateway")];
        const fixed = "Role [hub] cannot be relocated; relocatable roles are websocket, ingress, app-dev, app-prod, database, nats, bus, vpn, dns.";
        const bad = (path: string, body: object) => [422, "validation.failed", "POST", path, body] as Refused;
        refuse(
          [
            bad(path, { from: "gateway" }),
            bad(path, { force: false, from: "gateway" }),
            bad(path, { force: true, from: "node-b" }),
            bad(path, { force: true, from: "node-a" }),
            bad(path, { force: true, role: "nats" }),
            bad("/nodes/node-b/roles/not-a-role/relocate", { force: true }),
            bad("/nodes/node-b/roles/hub/relocate", { force: true }),
            bad("/nodes/node-b/roles/vpn/relocate", {}),
            [404, "not_found", "POST", "/nodes/no-such-node/roles/nats/relocate", { force: true }],
            [403, "node_access.required", "POST", path, { force: true, from: "gateway" }, peer],
          ],
          state,
        );
        expect(JSON.parse(request(w, "/nodes/node-b/roles/hub/relocate", "POST", { force: true }).text).error.details.role).toEqual([fixed]);

        // A fleet reaches its broker through the tunnel, whose interface is open. These Nodes
        // meet on a plain bridge, so the new broker's two ports take a rule each.
        const bridge = w.ips.gateway.replace(/\d+$/, "0/24");
        for (const port of ["4222", "8443"])
          await run("POST", "/nodes/node-b/firewall-rules", { action: "allow", port, protocol: "tcp", source: bridge }, { kind: "firewall.allow", node: "node-b" });

        const filled = JSON.parse(exec(w, "gateway", ["python3", "-I", "/run/proof-fixtures/nats_observations.py", "fill", "60"]));
        expect(filled).toEqual({ PROOF_HANDOFF: 60, KV_proof_handoff: 61 });
        // An Agent on the message bus leaves NATS once nothing of its is left there.
        for (const name of ["node-a", "node-b"] as const)
          await until(name + " to leave NATS", 90, () => get(w, `/nodes/${name}`).transport === "bus" && get(w, `/nodes/${name}/doctor`).broker.reason === "not_reported");
        const agents = { "node-a": agentPid(w, "node-a"), "node-b": agentPid(w, "node-b") };
        const hub = hubPid();
        const settled = store();
        for (const name of ["ORBIT_EVENTS", "ORBIT_ORDERS", "ORBIT_RECEIPTS", "KV_orbit_node_state"]) expect(settled).toHaveProperty(name);
        expect(Object.keys(settled.PROOF_HANDOFF.messages)).toHaveLength(60);
        expect(Object.keys(settled.KV_proof_handoff.messages)).toHaveLength(60);
        const witness = listen("gateway", mint().token, { seconds: 50 });
        await witness.connected();

        const began = performance.now();
        const op = admit("POST", path, { force: true, from: "gateway" }, { kind: "node.role_relocate", node: "node-b" });
        expect(op.input).toMatchObject({ role: "nats", from: "gateway", local_source: true });
        // The Hub goes away and comes back in the middle of its own Operation.
        let done: any;
        await until(
          "the relocation",
          240,
          () => {
            const { data } = api(w, "/operations/" + op.id);
            done = data;
            return ["succeeded", "failed", "cancelled"].includes(data?.status);
          },
          true,
        );
        facts.push({ cutover_ms: Math.round(performance.now() - began), result: done.result, ...operationFact(done) });
        expect({ status: done.status, code: done.error_code, error: done.error }).toEqual({ status: "succeeded", code: null, error: null });
        expect(done).toMatchObject({ id: op.id, node: "node-b", result: { role: "nats", from: "gateway", to: "node-b", source: { retired: true, masked: true } } });
        outcomes.push({ id: "node.role_relocate", lane: "N", operation: op.id, status: done.status, code: "nats" });
        // Whoever watched the old broker was cut off with it.
        const cut = await witness.reply;
        expect(cut.accepted).toBe(true);
        expect(cut.closed).not.toBeNull();

        // The bus stays where it is.
        expect(roles("gateway")).toEqual([["bus", "active"]]);
        expect(roles("node-b")).toEqual([["app-prod", "active"], ["nats", "active"]]);
        const resumed = hubPid();
        expect(resumed).not.toBe(hub);
        expect(get(w, "/hub/status").nats_connected).toBe(true);

        // The old broker is gone for good. Nothing can start it, and nothing listens for it.
        expect(listeners("gateway")).toEqual([]);
        expect(exec(w, "gateway", ["readlink", "/etc/systemd/system/nats-server.service"])).toBe("/dev/null");
        script(w, "gateway", "! systemctl start nats-server 2>/dev/null; ! pgrep -x nats-server");
        broker = w.ips["node-b"];
        expect(listeners("node-b")).toEqual([`${broker}:4222`, `${broker}:8443`]);

        // Both Agents went on over the message bus without a restart and without a broker, and will finish what JetStream holds on
        // the new one when they start.
        for (const name of ["node-a", "node-b"] as const) {
          await online(name);
          expect(agentPid(w, name)).toBe(agents[name]);
          const [url, peers] = script(w, name, `grep ^ORBIT_NATS_URL= /etc/orbit/agent.env; ss -Htnp state established '( dport = :4222 )' | grep orbit-agent | awk '{ print $4 }' | sort -u`).split("\n");
          expect([url, peers ?? ""]).toEqual([`ORBIT_NATS_URL=nats://${broker}:4222`, ""]);
          expect(get(w, `/nodes/${name}`).transport).toBe("bus");
          expect(get(w, `/nodes/${name}/doctor`).broker).toMatchObject({ status: "unknown", reason: "not_reported" });
        }

        // Every stream moved whole. What the fleet wrote since only adds to it.
        const moved = store("--server", `nats://${broker}:4222`);
        expect(Object.keys(moved).sort()).toEqual(Object.keys(settled).sort());
        for (const name of ["PROOF_HANDOFF", "KV_proof_handoff"]) expect(moved[name]).toEqual(settled[name]);
        for (const [name, before] of Object.entries(settled)) {
          expect(moved[name]).toMatchObject({ config: before.config, created: before.created });
          expect(moved[name].last_seq).toBeGreaterThanOrEqual(before.last_seq);
          for (const [seq, digest] of Object.entries(moved[name].messages))
            if (Number(seq) <= before.last_seq) expect([name, seq, digest]).toEqual([name, seq, before.messages[seq]]);
        }
        const history = Object.entries(settled.ORBIT_EVENTS.messages);
        expect(history.length).toBeGreaterThan(10);
        for (const [seq, digest] of history) expect(moved.ORBIT_EVENTS.messages[seq]).toBe(digest);
        facts.push({ streams: Object.fromEntries(Object.entries(settled).map(([name, s]) => [name, { before: s.last_seq, after: moved[name].last_seq, kept: Object.keys(s.messages).length }])) });
        outcomes.push({ id: "store", lane: "N", status: "succeeded", code: "preserved" });
      }

      // The fleet works on the new broker: orders reach the kernel, events reach their
      // listeners, and both ends find it again after a restart.
      async function afterwards() {
        const rule = await run("POST", "/nodes/node-a/firewall-rules", { action: "allow", port: "19877", protocol: "tcp" }, { kind: "firewall.allow", node: "node-a" });
        expect(exec(w, "node-a", ["nft", "list", "chain", "inet", "orbit_firewall", "input"])).toContain("19877");
        await run("DELETE", `/nodes/node-a/firewall-rules/${rule.result.rule_id}`, undefined, { kind: "firewall.remove", node: "node-a" });
        expect(exec(w, "node-a", ["nft", "list", "chain", "inet", "orbit_firewall", "input"])).not.toContain("19877");
        await ping("node-b");
        await hears("gateway", mint());
        await turnedAway("node-b", mint().token);

        await restartHub(w);
        script(w, "node-a", "systemctl restart orbit-agent", 30);
        for (const name of ["node-a", "node-b"]) await online(name);
        await ping("node-a");
        expect(listeners("gateway")).toEqual([]);

        // The new broker asks the Hub who may come in: a replaced key is worth nothing.
        const before = node("node-a").nats_key;
        refuse([
          [404, "not_found", "POST", "/nodes/no-such-node/credentials"],
          [403, "node_access.required", "POST", "/nodes/node-a/credentials", undefined, peer],
        ]);
        const issued = quiet(() => call("POST", "/nodes/node-a/credentials"));
        const seed = issued.credentials.nats_seed as string;
        protect(seed);
        expect(issued.status).toBe(200);
        expect(issued.data).toMatchObject({ name: "node-a", seal_key: null });
        expect(issued.data.nats_key).not.toBe(before);
        await online("node-a", false, 40);
        exec(w, "node-a", ["tee", "/etc/orbit/nats.nkey"], seed + "\n");
        script(w, "node-a", "systemctl restart orbit-agent", 30);
        await online("node-a");
        await until("the Node's seal key", 30, () => !!node("node-a").seal_key);
        await ping("node-a");
        refuse([[422, "validation.failed", "POST", "/nodes/node-b/roles/nats/relocate", { force: true, from: "node-b" }]], () => roles("node-b"));
        outcomes.push({ id: "resumed", lane: "N", status: "succeeded", code: "new-broker" });
      }

      for (const section of [grants, revocation, replay, cutover, afterwards]) {
        const start = performance.now();
        await section();
        facts.push({ section: section.name, ms: Math.round(performance.now() - start) });
      }
    }),
  600000,
);
