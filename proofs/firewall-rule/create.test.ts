import { test, expect } from "bun:test";
import { writeFileSync } from "node:fs";
import { attest } from "../lib/world";
import { readWorld } from "../lib/incus";
import { api, get, observe, subscribe } from "../lib/api";
import { inputRules, listen, probe, removeHandle, withAgentPaused } from "../lib/traffic";
import { operationFact, ruleFact, timings } from "../lib/evidence";
import { checkConnection } from "./traffic";

const path = "/nodes/app-dev/firewall-rules";
const list = "/firewall-rules?node=app-dev";
const ports = [19410, 19419];
const now = () => performance.now();

test("firewall-rule:create controls fresh TCP connections", async () => {
  const w = readWorld();
  const identity = attest(w);
  expect(identity.digest).toBe(w.attestation_digest);
  const channel = await subscribe(w);
  const owned = new Map<number, number>();
  const outcomes: { id: string; status: string; code: string; operation?: string }[] = [];
  const facts: any[] = [];
  const receipt = { passed: false, build_sha: w.build_sha, identity, ips: w.ips, facts, outcomes };
  const source = w.ips.allowed + "/32";
  const body = (action: string, port: number, scope = "any", label = "control") => ({
    action,
    port: String(port),
    protocol: "tcp",
    source: scope,
    label,
  });
  const stored = () => get(w, list)[0].rules;

  function traffic(
    stage: string,
    expected: "both" | "only-allowed" | "none",
    first?: ReturnType<typeof probe>,
  ) {
    const probes = [];
    facts.push({ stage, probes });
    const effects: Record<number, number> = {};
    for (const peer of ["allowed", "denied"] as const) {
      for (const port of ports) {
        const sample = first?.peer === peer && first.port === port ? first : probe(w, peer, port);
        effects[port] ??= now();
        probes.push(sample);
        checkConnection(
          sample,
          expected === "both" ||
            (expected === "only-allowed" && peer === "allowed" && port === 19410),
        );
      }
      const route = probe(w, peer, 22);
      probes.push(route);
      checkConnection(route, true);
    }
    for (const port of ports) {
      const listener = probe(w, "app-dev", port);
      probes.push(listener);
      checkConnection(listener, true);
    }
    return { stage, effects };
  }

  async function mutate(request: ReturnType<typeof body> | number, outcome: string) {
    const start = now();
    const deleting = typeof request === "number";
    const method = deleting ? "DELETE" : "POST";
    const endpoint = deleting ? path + "/" + request : path;
    const reply = api(w, endpoint, method, deleting ? undefined : request);
    const admitted = now();
    expect(reply.status).toBe(202);
    const id = reply.data.id;
    expect(id).toBeString();
    const { op, transport, terminalAt } = await observe(id, channel.events, () =>
      get(w, "/operations/" + id),
    );
    const fact = {
      ...operationFact(op),
      request,
      http: { method, path: endpoint, status: reply.status },
      transport,
      admission_ms: admitted - start,
      terminal_ms: terminalAt - start,
    };
    facts.push(fact);
    expect(op.status).toBe("succeeded");
    const rule = op.result.rule_id;
    expect(Number.isSafeInteger(rule) && rule > 0).toBe(true);
    const port = deleting ? owned.get(request)! : Number(request.port);
    if (deleting) owned.delete(rule);
    else owned.set(rule, Number(request.port));
    expect(rule).toBe(deleting ? request : reply.data.input.rule_id);
    expect(op.kind).toBe("firewall." + (deleting ? "remove" : request.action));
    expect(op.result.outcome).toBe(outcome);
    return {
      rule,
      id,
      finish({ stage, effects }: ReturnType<typeof traffic>, chartId?: string) {
        Object.assign(fact, { stage }, timings(start, admitted, terminalAt, effects[port], now()));
        if (chartId)
          outcomes.push({ id: chartId, operation: id, status: op.status, code: op.result.outcome });
      },
    };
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

  try {
    expect(stored()).toEqual([]);
    const controls = [];
    for (const port of ports) {
      listen(w, port);
      controls.push(await mutate(body("allow", port), "applied"));
    }
    const positive = traffic("positive controls", "both");
    for (const control of controls) control.finish(positive);
    for (const control of controls) await mutate(control.rule, "removed");

    const denies = [];
    for (const port of ports)
      denies.push(await mutate(body("deny", port, "any", "broad"), "applied"));
    const blocked = traffic("broad denies", "none");
    for (const deny of denies) deny.finish(blocked, "applied-deny");

    const allow = await mutate(body("allow", 19410, source, "first"), "applied");
    const effect = traffic("restricted allow", "only-allowed");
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
    const host = doctor.drift.items.find(
      (i: any) => i.family === "firewall" && i.resource === "host",
    );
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
    allow.finish(effect, "applied-allow");

    const repeat = await mutate(body("allow", 19410, source, "renamed"), "rule_exists");
    expect(repeat.id).not.toBe(allow.id);
    expect(repeat.rule).toBe(allow.rule);
    expect(stored().find((r: any) => r.id === allow.rule)?.label).toBe("renamed");
    repeat.finish(traffic("repeat", "only-allowed"), "unchanged-repeat");

    for (const [id, request, status, code] of [
      ["refused-protected-port", body("deny", 22), 422, "firewall_rule.protected_port"],
      ["refused-conflict", body("deny", 19410, source), 409, "firewall_rule.conflict"],
    ] as const) {
      const before = records();
      const reply = api(w, path, "POST", request);
      expect(reply.status).toBe(status);
      expect(reply.code).toBe(code);
      facts.push({
        request,
        http: { method: "POST", path, status: reply.status, code: reply.code },
      });
      const after = records();
      expect(after.ids).toEqual(before.ids);
      expect(Bun.deepEquals(after.rules, before.rules)).toBe(true);
      traffic(id, "only-allowed");
      outcomes.push({ id, status: String(reply.status), code: reply.code });
    }

    const deleted = await mutate(allow.rule, "removed");
    expect(
      stored()
        .map((r: any) => r.id)
        .sort(),
    ).toEqual(denies.map((d) => d.rule).sort());
    deleted.finish(traffic("deleted", "none"));
    const again = await mutate(body("allow", 19410, source, "sabotage"), "applied");
    again.finish(traffic("restored", "only-allowed"), "applied-allow");

    const agent = identity.processes.find((p) => p.service === "orbit-agent")!;
    const sabotaged = withAgentPaused(w, agent.pid, () => {
      const comment = "orbit:rule-" + again.rule;
      const matches = inputRules(w).filter((r: any) => r.comment === comment);
      expect(matches).toHaveLength(1);
      const [{ handle, expr }] = matches;
      expect(expr.some((e: any) => "accept" in e)).toBe(true);
      removeHandle(w, handle);
      const sample = probe(w, "allowed", 19410);
      const after = inputRules(w).map((r: any) => r.comment);
      facts.push({ removed: { comment, handle }, paused_agent_pid: agent.pid, remaining: after });
      expect(after).not.toContain(comment);
      for (const deny of denies) expect(after).toContain("orbit:rule-" + deny.rule);
      return sample;
    });
    // Reuse the one connection attempted while reconciliation was suspended.
    traffic("sabotage", "none", sabotaged);
    expect(attest(w).digest).toBe(identity.digest);
    receipt.passed = true;
  } finally {
    try {
      const failures = [];
      for (const id of [...owned.keys()].reverse()) {
        try {
          await mutate(id, "removed");
        } catch (error) {
          failures.push(error);
        }
      }
      if (failures.length) throw Error("rule cleanup failed");
      expect(stored()).toEqual([]);
    } catch (error) {
      receipt.passed = false;
      throw error;
    } finally {
      channel.close();
      writeFileSync(process.env.WORLD_RECEIPT || "receipt.json", JSON.stringify(receipt, null, 2));
    }
  }
}, 480000);
