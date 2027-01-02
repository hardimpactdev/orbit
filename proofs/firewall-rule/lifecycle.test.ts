import { expect, test } from "bun:test";
import { api, get, observe, operationFact, ruleFact, subscribe, uuid } from "../lib/api";
import { withCleanup } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { exec, script } from "../lib/incus";
import { agentPid, lifecycle } from "../lib/lifecycle";
import {
  address6,
  addressIPv6,
  inputRules,
  listen,
  probe,
  probeAll,
  removeHandle,
  startHealth,
  withAgentPaused,
  type Target,
} from "../lib/traffic";

const node = "node-a";
const path = "/nodes/node-a/firewall-rules";
const list = "/firewall-rules?node=node-a";
type Rule = { action: "allow" | "deny"; port: string; protocol?: string; source?: string; label?: string | null };

test(
  "firewall rules decide fresh connections for as long as they exist",
  () =>
    record("control", "firewall-rule/create", async (w, observations, identity) => {
      const { facts, outcomes } = observations;
      const { ok, refuse, wait, online } = lifecycle(w, observations);
      const allowed = w.ips.allowed;
      const denied = w.ips.denied;
      const channel = await subscribe(w);
      const owned = new Set<number>();
      const stored = () => get(w, list)[0].rules;
      const facet = () => stored().map(ruleFact);

      async function mutate(request: Rule | number, outcome: string) {
        const remove = typeof request === "number";
        const kind = "firewall." + (remove ? "remove" : request.action);
        const endpoint = remove ? path + "/" + request : path;
        const method = remove ? "DELETE" : "POST";
        const reply = api(w, endpoint, method, remove ? undefined : request);
        const { id, input, node: target, kind: admittedKind, status } = reply.data ?? {};
        const rule = input?.rule_id;
        const admission = { id, node: target, kind: admittedKind, status, rule_id: rule };
        facts.push({ method, endpoint, request, status: reply.status, code: reply.code, admission });
        expect(reply.status).toBe(202);
        expect(id).toMatch(uuid);
        expect(Number.isSafeInteger(rule) && rule > 0).toBe(true);
        if (!remove) owned.add(rule);
        expect(admission).toEqual({ id, node, kind, status: "running", rule_id: remove ? request : rule });

        const { op, transport, update } = await observe(id, channel.events, () => get(w, "/operations/" + id));
        const terminal = { id, node, kind, status: "succeeded" };
        const operation = { ...operationFact(op), rule_id: op.input.rule_id };
        facts.push({ operation, transport, update });
        expect(transport).toBe("operation.updated");
        expect(update).toEqual({ ...terminal, subject: "orbit.events.operation.updated", operation: id });
        expect(operation).toMatchObject({ ...terminal, rule_id: rule });
        expect(op.result.outcome).toBe(outcome);
        expect(op.result.rule_id).toBe(rule);
        if (remove) owned.delete(rule);
        return { rule, id, status: op.status, code: op.result.outcome };
      }

      // Every stage also opens SSH from both peers, which no rule here may ever close.
      async function traffic(stage: string, targets: Target[], open: (...target: Target) => boolean, first?: ReturnType<typeof probe>) {
        const rest = targets.filter(([peer, port]) => first?.peer !== peer || first.port !== port);
        const control: Target[] = [
          ["allowed", 22],
          ["denied", 22],
        ];
        const probes = [...(first ? [first] : []), ...(await probeAll(w, [...rest, ...control]))];
        facts.push({ stage, probes });
        expect(probes).toHaveLength(targets.length + control.length);
        for (const { peer, port, protocol, family, output } of probes) {
          const reachable = port === 22 || peer === "node-a" || open(peer, port, protocol, family);
          expect({ stage, peer, port, protocol, family, output }).toEqual({
            stage,
            peer,
            port,
            protocol,
            family,
            output: reachable ? "connect=0" : "connect=124",
          });
        }
      }

      function healthy() {
        const doctor = get(w, "/nodes/node-a/doctor");
        const host = doctor.drift.items.find((i: any) => i.family === "firewall" && i.resource === "host");
        const { name, online: up, possibly_outdated } = doctor;
        facts.push({ doctor: { name, up, possibly_outdated, reported_at: doctor.drift.reported_at, observed: host?.observed } });
        expect({ name, up, possibly_outdated, observed: host?.observed }).toEqual({
          name: node,
          up: true,
          possibly_outdated: false,
          observed: "enforce",
        });
        expect(Date.parse(doctor.drift.reported_at)).toBeFinite();
      }

      // The stored rules and the kernel's table must tell the same story.
      function state(stage: string, expected: { id: number; status?: string; drift?: string }[]) {
        const cached = get(w, list)[0];
        const fresh = get(w, list + "&live=true")[0];
        const { status, possibly_outdated, error_code, unmatched } = fresh.live;
        facts.push({ stage, cached: cached.rules.map(ruleFact), live: status, rules: fresh.rules.map(ruleFact) });
        expect([cached.node, fresh.node]).toEqual([node, node]);
        expect({ status, possibly_outdated, error_code, unmatched }).toEqual({
          status: "present",
          possibly_outdated: false,
          error_code: null,
          unmatched: [],
        });
        const rows = expected.map((rule) => expect.objectContaining({ status: "active", waiting: false, drift: "in_sync", ...rule }));
        expect(cached.rules).toEqual(rows);
        expect(fresh.rules).toEqual(rows);
        healthy();
        return cached.rules.map(ruleFact);
      }

      async function creates() {
        const ports = [19410, 19419];
        const source = allowed + "/32";
        const rule = (action: Rule["action"], port: number, scope = "any", label = "control"): Rule => ({
          action,
          port: String(port),
          protocol: "tcp",
          source: scope,
          label,
        });
        const targets: Target[] = [
          ...(["allowed", "denied"] as const).flatMap((peer) => ports.map((port) => [peer, port] as const)),
          ...ports.map((port) => [node, port] as const),
        ];
        const both = () => true;
        const none = () => false;
        const only = (peer: string, port: number) => peer === "allowed" && port === 19410;

        expect(stored()).toEqual([]);
        for (const port of ports) listen(w, port);
        await traffic("default drop", targets, none);
        const controls = [];
        for (const port of ports) controls.push(await mutate(rule("allow", port), "applied"));
        await traffic("positive controls", targets, both);
        for (const control of controls) await mutate(control.rule, "removed");

        const denies: Awaited<ReturnType<typeof mutate>>[] = [];
        for (const port of ports) denies.push(await mutate(rule("deny", port, "any", "broad"), "applied"));
        await traffic("broad denies", targets, none);
        for (const { id, status, code } of denies) outcomes.push({ id: "applied-deny", lane: "N", operation: id, status, code });

        const allow = await mutate(rule("allow", 19410, source, "first"), "applied");
        await traffic("restricted allow", targets, only);
        const cached = facet();
        expect(cached).toContainEqual(
          expect.objectContaining({ id: allow.rule, source: allowed, status: "active", port: "19410", protocol: "tcp", action: "allow", label: "first" }),
        );
        // Narrow scopes come first, since the first matching line decides.
        state("restricted allow", [{ id: allow.rule }, ...denies.map((d) => ({ id: d.rule }))]);
        outcomes.push({ id: "applied-allow", lane: "N", operation: allow.id, status: allow.status, code: allow.code });

        const repeat = await mutate(rule("allow", 19410, source, "renamed"), "rule_exists");
        expect(repeat.id).not.toBe(allow.id);
        expect(repeat.rule).toBe(allow.rule);
        expect(stored().find((r: any) => r.id === allow.rule)?.label).toBe("renamed");
        await traffic("repeat", targets, only);
        outcomes.push({ id: "unchanged-repeat", lane: "N", operation: repeat.id, status: repeat.status, code: repeat.code });

        // Labels name nothing: two rules may share one.
        const twin = await mutate(rule("allow", 19411, source, "renamed"), "applied");
        expect(facet().filter((r: any) => r.label === "renamed")).toHaveLength(2);
        await mutate(twin.rule, "removed");

        refuse(
          [
            [422, "firewall_rule.protected_port", "POST", path, rule("deny", 22)],
            [409, "firewall_rule.conflict", "POST", path, rule("deny", 19410, source)],
          ],
          facet,
        );
        await traffic("refused", targets, only);

        await mutate(allow.rule, "removed");
        expect(stored().map((r: any) => r.id).sort()).toEqual(denies.map((d) => d.rule).sort());
        await traffic("deleted", targets, none);
        const again = await mutate(rule("allow", 19410, source, "sabotage"), "applied");
        await traffic("restored", targets, only);
        outcomes.push({ id: "applied-allow", lane: "N", operation: again.id, status: again.status, code: again.code });

        const agent = identity.processes.find((p) => p.guest === node && p.service === "orbit-agent")!;
        const sabotaged = withAgentPaused(w, agent.pid, () => {
          const comment = "orbit:rule-" + again.rule;
          const matches = inputRules(w).filter((r: any) => r.comment === comment);
          expect(matches).toHaveLength(1);
          const [{ handle, expr }] = matches;
          expect(expr.some((e: any) => "accept" in e)).toBe(true);
          removeHandle(w, handle);
          const sample = probe(w, "allowed", 19410);
          const after = inputRules(w).map((r: any) => r.comment);
          facts.push({ pausedProbe: sample, removed: { comment, handle }, paused_agent_pid: agent.pid, remaining: after });
          expect(after).not.toContain(comment);
          for (const deny of denies) expect(after).toContain("orbit:rule-" + deny.rule);
          return sample;
        });
        // Reuse the one connection attempted while reconciliation was suspended.
        await traffic("sabotage", targets, none, sabotaged);
        for (const { rule: id } of [again, ...denies]) await mutate(id, "removed");
      }

      async function destroys() {
        const port = 19460;
        const spec = (action: Rule["action"]): Rule => ({
          action,
          port: String(port),
          protocol: "tcp",
          source: action === "deny" ? denied : "any",
        });
        // Both routes and this same listener must stay healthy across every reversal.
        const targets: Target[] = [
          ["denied", port],
          ["allowed", port],
          [node, port],
        ];
        expect(stored()).toEqual([]);
        listen(w, port);
        const allow = await mutate(spec("allow"), "applied");
        await traffic("broad allow", targets, () => true);
        const deny = await mutate(spec("deny"), "applied");
        await traffic("narrow deny", targets, (peer) => peer === "allowed");
        state("before destroy", [
          { id: deny.rule, ...spec("deny"), label: null } as any,
          { id: allow.rule, ...spec("allow"), label: null } as any,
        ]);

        const lifted = await mutate(deny.rule, "removed");
        await traffic("deny removed", targets, () => true);
        const before = state("deny removed", [{ id: allow.rule }]);
        outcomes.push({ id: "removed", lane: "N", operation: lifted.id, status: lifted.status, code: lifted.code });

        refuse(
          [
            [404, "firewall_rule.not_found", "DELETE", path + "/" + deny.rule],
            [404, "firewall_rule.not_found", "DELETE", path + "/999999"],
            [404, "firewall_rule.not_found", "DELETE", path + "/0"],
            [404, "firewall_rule.not_found", "DELETE", path + "/not-a-number"],
            [404, "not_found", "DELETE", "/nodes/no-such-node/firewall-rules/1"],
          ],
          facet,
        );
        await traffic("repeat refused", targets, () => true);
        expect(state("repeat refused", [{ id: allow.rule }])).toEqual(before);

        const closed = await mutate(allow.rule, "removed");
        await traffic("allow removed", targets, () => false);
        state("allow removed", []);
        outcomes.push({ id: "removed", lane: "N", operation: closed.id, status: closed.status, code: closed.code });
      }

      async function protocols() {
        const port = 19430;
        listen(w, port);
        listen(w, port, "udp");
        const targets: Target[] = (["allowed", "denied"] as const).flatMap((peer) => [
          [peer, port, "tcp"] as const,
          [peer, port, "udp"] as const,
        ]);
        await traffic("no rule for either protocol", targets, () => false);
        const udp = await mutate({ action: "allow", port: "19430", protocol: "udp", source: allowed }, "applied");
        await traffic("one peer over UDP", targets, (peer, _port, protocol) => peer === "allowed" && protocol === "udp");
        const tcp = await mutate({ action: "allow", port: "19430", protocol: "tcp" }, "applied");
        await traffic("and every peer over TCP", targets, (peer, _port, protocol) => peer === "allowed" || protocol === "tcp");
        refuse(
          [
            [409, "firewall_rule.overlap", "POST", path, { action: "allow", port: "19430", protocol: "any" }],
            [409, "firewall_rule.overlap", "POST", path, { action: "deny", port: "19430", protocol: "any", source: allowed }],
          ],
          facet,
        );
        await mutate(udp.rule, "removed");
        await mutate(tcp.rule, "removed");
        // Without a protocol, source or label a rule covers both protocols and every peer.
        const open = await mutate({ action: "allow", port: "19430" }, "applied");
        expect(facet()).toEqual([expect.objectContaining({ id: open.rule, protocol: "any", source: "any", label: null })]);
        await traffic("both protocols at once", targets, () => true);
        await mutate(open.rule, "removed");
      }

      async function addresses() {
        const port = 19440;
        await addressIPv6(w, [node, "allowed", "denied"]);
        listen(w, port);
        listen(w, port, "tcp", 6);
        const targets: Target[] = (["allowed", "denied"] as const).flatMap((peer) => [
          [peer, port, "tcp", 4] as const,
          [peer, port, "tcp", 6] as const,
        ]);
        await traffic("no rule for either family", targets, () => false);
        const peer = address6(w, "allowed");
        const six = await mutate({ action: "allow", port: "19440", protocol: "tcp", source: peer + "/128" }, "applied");
        const [{ source }] = facet();
        // One host needs no prefix, and an address has one canonical spelling.
        expect(source).toBe(new URL(`http://[${peer}]/`).hostname.slice(1, -1));
        await traffic("one peer over IPv6", targets, (from, _port, _protocol, family) => from === "allowed" && family === 6);
        await mutate(six.rule, "removed");
        await traffic("IPv6 closed again", targets, () => false);
      }

      async function scopes() {
        const inside = [19470, 19472, 19474];
        const outside = 19475;
        for (const port of [...inside, outside]) listen(w, port);
        const targets: Target[] = (["allowed", "denied"] as const).flatMap((peer) =>
          [...inside, outside].map((port) => [peer, port] as const),
        );
        const range = "19470:19474";
        const base = allowed.slice(0, allowed.lastIndexOf(".") + 1);
        const last = [allowed, denied].map((ip) => Number(ip.split(".")[3]));
        // The two peers sit side by side, so one /31 holds both and nobody else.
        expect(last[1]).toBe(last[0] + 1);
        expect(last[0] % 2).toBe(0);

        const wall = await mutate({ action: "deny", port: range, protocol: "tcp", label: "wall" }, "applied");
        const pair = await mutate({ action: "allow", port: range, protocol: "tcp", source: `${base}${last[1]}/31` }, "applied");
        expect(stored().find((r: any) => r.id === pair.rule).source).toBe(`${allowed}/31`);
        await traffic("a subnet through a range", targets, (_peer, port) => port !== outside);
        const hole = await mutate({ action: "deny", port: "19472:19472", protocol: "tcp", source: denied }, "applied");
        expect(stored().find((r: any) => r.id === hole.rule).port).toBe("19472");
        await traffic("one host and port inside both", targets, (peer, port) => port !== outside && !(peer === "denied" && port === 19472));
        // Added last to first, listed and enforced from the narrowest source to the widest.
        state("priorities", [{ id: hole.rule }, { id: pair.rule }, { id: wall.rule }]);
        await mutate(pair.rule, "removed");
        await traffic("the wall alone", targets, () => false);
        for (const { rule } of [hole, wall]) await mutate(rule, "removed");
      }

      async function protections() {
        const deny = (port: string, more: object = {}) => ({ action: "deny", port, protocol: "any", ...more });
        refuse(
          [
            [422, "firewall_rule.protected_port", "POST", path, deny("22", { source: allowed })],
            [422, "firewall_rule.protected_port", "POST", path, deny("20:25")],
            [422, "firewall_rule.protected_port", "POST", path, deny("51820", { protocol: "udp" })],
            [422, "firewall_rule.protected_port", "POST", path, deny("1:65535")],
            [422, "firewall_rule.protected_port", "POST", "/nodes/gateway/firewall-rules", deny("80")],
            [422, "firewall_rule.protected_port", "POST", "/nodes/gateway/firewall-rules", deny("440:450")],
            [404, "not_found", "POST", "/nodes/no-such-node/firewall-rules", deny("19480")],
            ...[
              { action: "allow", port: "smtp" },
              { action: "allow", port: "0" },
              { action: "allow", port: "65536" },
              { action: "allow", port: "19481:19480" },
              { action: "allow", port: "19480", protocol: "icmp" },
              { action: "allow", port: "19480", source: "not-an-address" },
              { action: "allow", port: "19480", source: "10.0.0.0/33" },
              { action: "drop", port: "19480" },
              { action: "allow" },
            ].map((body) => [422, "validation.failed", "POST", path, body] as [number, string, string, string, object]),
          ],
          facet,
        );
        // An allow over SSH is a rule like any other. Taking it away again leaves the
        // Node's own admission of SSH, which every stage checks, as it was.
        for (const rule of [
          { action: "allow", port: "22", protocol: "tcp", source: "any" },
          { action: "allow", port: "22:22", protocol: "any", source: allowed },
          { action: "allow", port: "20:30", protocol: "tcp", source: allowed },
        ] as const) {
          const { rule: id } = await mutate(rule, "applied");
          expect(stored().find((r: any) => r.id === id).port).toBe(rule.port === "20:30" ? "20:30" : "22");
          await mutate(id, "removed");
          await traffic("SSH after its rule is gone", [], () => false);
        }
        state("no rule left", []);
      }

      async function lists() {
        const broad = await mutate({ action: "deny", port: "19450" }, "applied");
        const narrow = await mutate({ action: "allow", port: "19450", protocol: "tcp", source: allowed }, "applied");
        const all = ok("GET", "/firewall-rules").data;
        expect(all.map((n: any) => n.node).sort()).toEqual(["gateway", "node-a", "node-b"]);
        expect(all.find((n: any) => n.node === "node-b").rules).toEqual([]);
        expect(all.find((n: any) => n.node === node).rules.map((r: any) => r.id)).toEqual([narrow.rule, broad.rule]);
        const managed = ok("GET", list + "&managed=true&live=true").data[0];
        expect(managed.agent.state).toBe("online");
        expect(managed.live.status).toBe("present");
        expect(managed.managed.length).toBeGreaterThan(0);
        expect(JSON.stringify(managed.managed)).toContain("22");
        refuse(
          [
            [422, "validation.failed", "GET", "/firewall-rules?managed=true"],
            [422, "validation.failed", "GET", "/firewall-rules?live=true"],
            [422, "validation.failed", "GET", list + "&live=maybe"],
            [422, "validation.failed", "GET", list + "&managed=nope"],
            [404, "not_found", "GET", "/firewall-rules?node=no-such-node"],
          ],
          facet,
        );

        // Someone deletes the whole table by hand. A live read says so, and the stored record
        // follows it. A repeat of a rule the node holds changes nothing: the agent repairs its table itself.
        const table = withAgentPaused(w, agentPid(w, node), () => {
          exec(w, node, ["nft", "delete", "table", "inet", "orbit_firewall"]);
          return script(w, node, "nft list table inet orbit_firewall >/dev/null 2>&1 && echo present || echo absent");
        });
        expect(table).toBe("absent");
        const gone = get(w, list + "&live=true")[0];
        facts.push({ removed_table: gone.live, rules: gone.rules.map(ruleFact) });
        expect(gone.live.status).toBe("absent");
        expect(gone.rules.map((r: any) => r.drift)).toEqual(["missing_on_node", "missing_on_node"]);
        await mutate({ action: "allow", port: "19450", protocol: "tcp", source: allowed }, "rule_exists");
        const repaired = Date.now() + 60_000;
        while (get(w, list + "&live=true")[0].live.status !== "present" && Date.now() < repaired) await Bun.sleep(1000);
        state("table restored", [{ id: narrow.rule }, { id: broad.rule }]);
        // A rule whose line is already gone still leaves the records.
        withAgentPaused(w, agentPid(w, node), () => exec(w, node, ["nft", "delete", "table", "inet", "orbit_firewall"]));
        for (const { rule } of [narrow, broad]) await mutate(rule, "removed");
        state("empty again", []);
      }

      async function offline() {
        const port = 19490;
        listen(w, port);
        const targets: Target[] = [
          ["allowed", port],
          ["denied", port],
        ];
        const rule = { action: "allow", port: String(port), protocol: "tcp", source: allowed } as const;
        exec(w, node, ["systemctl", "stop", "orbit-agent"]);
        await withCleanup(
          async () => {
            await online(node, false, 30);
            const read = get(w, list + "&live=true")[0];
            expect(read.agent.state).toBe("offline");
            expect(read.live).toMatchObject({ status: "unverifiable", possibly_outdated: true, error_code: "node.offline" });
            const reply = ok("POST", path, rule, { status: 202 });
            owned.add(reply.data.input.rule_id);
            const op = await wait(reply.data.id);
            expect([op.status, op.error_code]).toEqual(["failed", "node.offline"]);
            expect(facet()).toEqual([expect.objectContaining({ id: reply.data.input.rule_id, status: "failed" })]);
            await traffic("refused while offline", targets, () => false);
          },
          () => exec(w, node, ["systemctl", "start", "orbit-agent"]),
        );
        await online(node);
        const retried = await mutate(rule, "applied");
        await traffic("applied after recovery", targets, (peer) => peer === "allowed");
        state("after recovery", [{ id: retried.rule }]);
        await mutate(retried.rule, "removed");
        await traffic("closed for good", targets, () => false);
      }

      // node-b has no part in this. A Node that reports nothing new stays current.
      const idle = () => {
        const { online: up, possibly_outdated, kernel, time, dns, reboot_required, drift } = get(w, "/nodes/node-b");
        expect({ up, possibly_outdated }).toEqual({ up: true, possibly_outdated: false });
        expect(drift.items.length).toBeGreaterThan(0);
        return { release: kernel.running_release, service: time.service, resolver: dns.resolver, reboot_required };
      };
      const quiet = { since: performance.now(), state: idle() };
      const stopHealth = startHealth(w);
      await withCleanup(
        async () => {
          expect(channel.pong).toBe(true);
          for (const section of [creates, destroys, protocols, addresses, scopes, protections, lists, offline]) {
            const start = performance.now();
            await section();
            facts.push({ section: section.name, ms: Math.round(performance.now() - start) });
          }
          const health = stopHealth();
          facts.push({ health });
          expect(health.samples).toBeGreaterThan(50);
          expect(health.failed).toEqual([]);
          // Longer than any report stays current by itself.
          await Bun.sleep(Math.max(0, 76_000 - (performance.now() - quiet.since)));
          expect(idle()).toEqual(quiet.state);
        },
        async () => {
          try {
            const failures: unknown[] = [];
            for (const id of [...owned].reverse()) await mutate(id, "removed").catch((error) => failures.push(error));
            if (failures.length) throw new AggregateError(failures, "rule cleanup failed");
            expect(stored()).toHaveLength(0);
          } finally {
            channel.close();
          }
        },
      );
    }),
  480000,
);
