import { expect, test } from "bun:test";
import { api, get, observe, operationFact, ruleFact, subscribe, uuid } from "../lib/api";
import { withCleanup } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { listen, probe } from "../lib/traffic";

const node = "app-dev";
const path = "/nodes/app-dev/firewall-rules";
const list = "/firewall-rules?node=app-dev";
const port = 19460;

test(
  "firewall-rule:destroy lifts a narrow deny then restores default drop",
  () =>
    record("firewall", "firewall-rule/destroy", async (w, { facts, outcomes }) => {
      const channel = await subscribe(w);
      const owned = new Set<number>();
      const spec = (action: "allow" | "deny") => ({
        action, port: String(port), protocol: "tcp", source: action === "deny" ? w.ips.denied : "any",
      });

      async function mutate(request: "allow" | "deny" | number) {
        const remove = typeof request === "number";
        const kind = "firewall." + (remove ? "remove" : request);
        const endpoint = remove ? path + "/" + request : path;
        const method = remove ? "DELETE" : "POST";
        const reply = remove ? api(w, endpoint, method) : api(w, endpoint, method, spec(request));
        const { id, input, node: target, kind: admittedKind, status } = reply.data ?? {};
        const rule = input?.rule_id;
        const admission = { id, node: target, kind: admittedKind, status, rule_id: rule };
        facts.push({ method, endpoint, status: reply.status, code: reply.code, admission });
        expect(reply.status).toBe(202);
        expect(Number.isSafeInteger(rule) && rule > 0).toBe(true);
        if (!remove) owned.add(rule);
        expect(id).toMatch(uuid);
        expect(admission).toEqual({ id, node, kind, status: "running", rule_id: remove ? request : rule });

        const { op, update, transport } = await observe(id, channel.events, () => get(w, "/operations/" + id));
        const terminal = { id, node, kind, status: "succeeded" };
        const operation = { ...operationFact(op), rule_id: op.input.rule_id };
        facts.push({ operation, transport, update });
        expect(transport).toBe("operation.updated");
        expect(update).toEqual({ ...terminal, subject: "orbit.events.operation.updated", operation: id });
        expect(operation).toMatchObject({ ...terminal, rule_id: rule });
        expect(operation.result).toMatchObject({ rule_id: rule, outcome: remove ? "removed" : "applied" });
        if (remove) owned.delete(rule);
        return { rule, outcome: { operation: id, status: op.status, code: op.result.outcome } };
      }

      function traffic(stage: string, open: "both" | "allowed" | "neither") {
        const probes: ReturnType<typeof probe>[] = [];
        facts.push({ stage, probes });
        for (const peer of ["denied", "allowed"] as const) {
          const sample = probe(w, peer, port);
          probes.push(sample);
          expect(sample.output).toBe(open === "both" || open === peer ? "connect=0" : "connect=124");
        }
        // Both routes and this same listener must stay healthy across every reversal.
        for (const peer of ["denied", "allowed", "app-dev"] as const) {
          const control = probe(w, peer, peer === node ? port : 22);
          probes.push(control);
          expect(control.output).toBe("connect=0");
        }
      }

      function state(stage: string, allow?: number, deny?: number) {
        const stored = get(w, list)[0];
        const fresh = get(w, list + "&live=true")[0];
        const { status, possibly_outdated, error_code, unmatched } = fresh.live;
        const live = { status, possibly_outdated, error_code, unmatched: unmatched.map(ruleFact) };
        const cached = stored.rules.map(ruleFact);
        const rules = fresh.rules.map(ruleFact);
        facts.push({ stage, cached, live, rules });
        expect(stored.node).toBe(node);
        expect(fresh.node).toBe(node);
        expect(live).toEqual({ status: "present", possibly_outdated: false, error_code: null, unmatched: [] });
        const active = { status: "active", drift: "in_sync", label: null };
        const expected = [];
        if (deny) expected.push({ id: deny, ...spec("deny"), ...active });
        if (allow) expected.push({ id: allow, ...spec("allow"), ...active });
        expect(cached).toEqual(expected);
        expect(rules).toEqual(expected);

        const doctor = get(w, "/nodes/app-dev/doctor");
        const host = doctor.drift.items.find((i: any) => i.family === "firewall" && i.resource === "host");
        const { name, online, possibly_outdated: stale } = doctor;
        const { reported_at } = doctor.drift;
        facts.push({ doctor: { name, online, stale, reported_at, observed: host?.observed } });
        expect(name).toBe(node);
        expect(online).toBe(true);
        expect(stale).toBe(false);
        expect(Date.parse(reported_at)).toBeFinite();
        expect(host?.observed).toBe("enforce");
        return cached;
      }

      function operations() {
        const page = api(w, "/operations?limit=200");
        expect(page.status).toBe(200);
        expect(page.meta.next_cursor).toBeNull();
        const ids = page.data.map((op: any) => op.id).sort();
        facts.push({ ids, next_cursor: page.meta.next_cursor });
        return ids;
      }

      await withCleanup(
        async () => {
          facts.push({ pong: channel.pong });
          expect(channel.pong).toBe(true);
          expect(get(w, list)[0].rules).toEqual([]);
          listen(w, port);
          const { rule: allow } = await mutate("allow");
          traffic("broad allow", "both");
          const { rule: deny } = await mutate("deny");
          traffic("narrow deny", "allowed");
          state("before destroy", allow, deny);

          const { outcome: lifted } = await mutate(deny);
          traffic("deny removed", "both");
          const before = state("deny removed", allow);
          outcomes.push({ id: "removed", lane: "N", ...lifted });

          const ids = operations();
          expect(ids).toContain(lifted.operation);
          const { status, code } = api(w, path + "/" + deny, "DELETE");
          facts.push({ method: "DELETE", rule_id: deny, status, code });
          expect(status).toBe(404);
          expect(code).toBe("firewall_rule.not_found");
          expect(operations()).toEqual(ids);
          traffic("repeat refused", "both");
          expect(state("repeat refused", allow)).toEqual(before);
          outcomes.push({ id: "missing-rule", lane: "GW", status: String(status), code });

          const { outcome: closed } = await mutate(allow);
          traffic("allow removed", "neither");
          state("allow removed");
          outcomes.push({ id: "removed", lane: "N", ...closed });
        },
        async () => {
          const failures: unknown[] = [];
          for (const rule of [...owned].reverse()) {
            await mutate(rule).catch((error) => failures.push(error));
          }
          channel.close();
          if (failures.length) throw new AggregateError(failures, "rule cleanup failed");
        },
      );
    }),
  480000,
);
