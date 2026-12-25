import { test, expect } from "bun:test";
import { withCleanup } from "../lib/diagnostics";
import { api, get, observe, subscribe, uuid, operationFact, ruleFact } from "../lib/api";
import { inputRules, listen, probe, probeAll, removeHandle, withAgentPaused } from "../lib/traffic";
import { record } from "../lib/evidence";

const path = "/nodes/app-dev/firewall-rules";
const list = "/firewall-rules?node=app-dev";
const ports = [19410, 19419];
test(
  "firewall-rule:create controls fresh TCP connections",
  () =>
    record("firewall", "firewall-rule/create", async (w, { facts, outcomes }, identity) => {
      const channel = await subscribe(w);
      const owned = new Set<number>();
      const source = w.ips.allowed + "/32";
      const body = (action: string, port: number, scope = "any", label = "control") => ({
        action,
        port: String(port),
        protocol: "tcp",
        source: scope,
        label,
      });
      const stored = () => get(w, list)[0].rules;

      async function traffic(
        stage: string,
        expected: "both" | "only-allowed" | "none",
        first?: ReturnType<typeof probe>,
      ) {
        const targets = [
          ...(["allowed", "denied"] as const).flatMap((peer) => [...ports, 22].map((port) => [peer, port] as const)),
          ...ports.map((port) => ["app-dev", port] as const),
        ].filter(([peer, port]) => first?.peer !== peer || first.port !== port);
        const probes = [...(first ? [first] : []), ...(await probeAll(w, targets))];
        facts.push({ stage, probes });
        expect(probes).toHaveLength(8);
        for (const { peer, port, output } of probes) {
          const open =
            peer === "app-dev" ||
            port === 22 ||
            expected === "both" ||
            (expected === "only-allowed" && peer === "allowed" && port === 19410);
          expect({ peer, port, output }).toEqual({ peer, port, output: open ? "connect=0" : "connect=124" });
        }
      }

      async function mutate(request: ReturnType<typeof body> | number, outcome: string) {
        const start = performance.now();
        const deleting = typeof request === "number";
        const method = deleting ? "DELETE" : "POST";
        const endpoint = deleting ? path + "/" + request : path;
        const reply = api(w, endpoint, method, deleting ? undefined : request);
        const admitted = performance.now();
        facts.push({ method, endpoint, request, status: reply.status, code: reply.code, id: reply.data?.id });
        expect(reply.status).toBe(202);
        const id = reply.data.id;
        expect(id).toMatch(uuid);
        if (!deleting && Number.isSafeInteger(reply.data.input.rule_id)) owned.add(reply.data.input.rule_id);
        const { op, transport, terminalAt, update } = await observe(id, channel.events, () =>
          get(w, "/operations/" + id),
        );
        const fact = {
          ...operationFact(op),
          request,
          http: { method, path: endpoint, status: reply.status },
          transport,
          update,
          admission_ms: admitted - start,
          terminal_ms: terminalAt - start,
        };
        facts.push(fact);
        expect(transport).toBe("operation.updated");
        expect(update?.subject).toBe("orbit.events.operation.updated");
        expect(update?.id).toBe(id);
        expect(update?.operation).toBe(id);
        expect(update?.kind).toBe(op.kind);
        expect(update?.node).toBe("app-dev");
        expect(update?.status).toBe("succeeded");
        expect(op.node).toBe("app-dev");
        expect(op.status).toBe("succeeded");
        const rule = op.result.rule_id;
        expect(Number.isSafeInteger(rule) && rule > 0).toBe(true);
        expect(rule).toBe(deleting ? request : reply.data.input.rule_id);
        expect(op.kind).toBe("firewall." + (deleting ? "remove" : request.action));
        expect(op.result.outcome).toBe(outcome);
        if (deleting) owned.delete(rule);
        return { rule, id, status: op.status, code: op.result.outcome };
      }

      function records() {
        const page = api(w, "/operations?limit=200");
        expect(page.status).toBe(200);
        expect(page.meta.next_cursor).toBeNull();
        const rules = stored();
        const ids = page.data.map((op: any) => op.id).sort();
        facts.push({ ids, rules: rules.map(ruleFact) });
        return { ids, rules };
      }

      await withCleanup(
        async () => {
          expect(channel.pong).toBe(true);
          expect(stored()).toEqual([]);
          const controls = [];
          for (const port of ports) {
            listen(w, port);
            controls.push(await mutate(body("allow", port), "applied"));
          }
          await traffic("positive controls", "both");
          for (const control of controls) await mutate(control.rule, "removed");

          const denies: Awaited<ReturnType<typeof mutate>>[] = [];
          for (const port of ports) denies.push(await mutate(body("deny", port, "any", "broad"), "applied"));
          await traffic("broad denies", "none");
          for (const { id, status, code } of denies)
            outcomes.push({ id: "applied-deny", lane: "N", operation: id, status, code });

          const allow = await mutate(body("allow", 19410, source, "first"), "applied");
          await traffic("restricted allow", "only-allowed");
          const cached = stored().map(ruleFact);
          facts.push({ cached });
          expect(cached).toContainEqual(
            expect.objectContaining({
              id: allow.rule,
              source: w.ips.allowed,
              status: "active",
              port: "19410",
              protocol: "tcp",
              action: "allow",
              label: "first",
            }),
          );
          const live = get(w, list + "&live=true")[0];
          facts.push({ live: live.live.status, rules: live.rules.map(ruleFact) });
          expect(live.live.status).toBe("present");
          for (const { rule } of [allow, ...denies]) {
            expect(live.rules.find((r: any) => r.id === rule)).toMatchObject({
              status: "active",
              drift: "in_sync",
            });
          }
          const doctor = get(w, "/nodes/app-dev/doctor");
          const host = doctor.drift.items.find((i: any) => i.family === "firewall" && i.resource === "host");
          facts.push({
            doctor: {
              online: doctor.online,
              observed: host?.observed,
              reported_at: doctor.drift.reported_at,
            },
          });
          expect(doctor.online).toBe(true);
          expect(doctor.possibly_outdated).toBe(false);
          expect(doctor.drift.reported_at).toBeString();
          expect(host?.observed).toBe("enforce");
          outcomes.push({
            id: "applied-allow",
            lane: "N",
            operation: allow.id,
            status: allow.status,
            code: allow.code,
          });

          const repeat = await mutate(body("allow", 19410, source, "renamed"), "rule_exists");
          expect(repeat.id).not.toBe(allow.id);
          expect(repeat.rule).toBe(allow.rule);
          expect(stored().find((r: any) => r.id === allow.rule)?.label).toBe("renamed");
          await traffic("repeat", "only-allowed");
          outcomes.push({
            id: "unchanged-repeat",
            lane: "N",
            operation: repeat.id,
            status: repeat.status,
            code: repeat.code,
          });

          for (const [id, request, status, code] of [
            ["refused-protected-port", body("deny", 22), 422, "firewall_rule.protected_port"],
            ["refused-conflict", body("deny", 19410, source), 409, "firewall_rule.conflict"],
          ] as const) {
            const before = records();
            const reply = api(w, path, "POST", request);
            facts.push({
              request,
              http: { method: "POST", path, status: reply.status, code: reply.code },
            });
            expect(reply.status).toBe(status);
            expect(reply.code).toBe(code);
            const after = records();
            expect(after.ids).toEqual(before.ids);
            expect(after.rules.map(ruleFact)).toEqual(before.rules.map(ruleFact));
            await traffic(id, "only-allowed");
            outcomes.push({ id, lane: "GW", status: String(reply.status), code: reply.code });
          }

          await mutate(allow.rule, "removed");
          expect(
            stored()
              .map((r: any) => r.id)
              .sort(),
          ).toEqual(denies.map((d) => d.rule).sort());
          await traffic("deleted", "none");
          const again = await mutate(body("allow", 19410, source, "sabotage"), "applied");
          await traffic("restored", "only-allowed");
          outcomes.push({
            id: "applied-allow",
            lane: "N",
            operation: again.id,
            status: again.status,
            code: again.code,
          });

          const agent = identity.processes.find((p) => p.service === "orbit-agent")!;
          const sabotaged = withAgentPaused(w, agent.pid, () => {
            const comment = "orbit:rule-" + again.rule;
            const matches = inputRules(w).filter((r: any) => r.comment === comment);
            expect(matches).toHaveLength(1);
            const [{ handle, expr }] = matches;
            expect(expr.some((e: any) => "accept" in e)).toBe(true);
            removeHandle(w, handle);
            const sample = probe(w, "allowed", 19410);
            facts.push({ pausedProbe: sample });
            const after = inputRules(w).map((r: any) => r.comment);
            facts.push({ removed: { comment, handle }, paused_agent_pid: agent.pid, remaining: after });
            expect(after).not.toContain(comment);
            for (const deny of denies) expect(after).toContain("orbit:rule-" + deny.rule);
            return sample;
          });
          // Reuse the one connection attempted while reconciliation was suspended.
          await traffic("sabotage", "none", sabotaged);
        },
        async () => {
          try {
            const failures = [];
            for (const id of [...owned].reverse()) {
              try {
                await mutate(id, "removed");
              } catch (error) {
                failures.push(error);
              }
            }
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
