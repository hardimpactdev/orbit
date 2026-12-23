import { test, expect } from "bun:test";
import { root } from "../lib/world";
import { exec, script, until } from "../lib/incus";
import { api, get, subscribe, observe, uuid, operationFact, ruleFact } from "../lib/api";
import { listen, probe } from "../lib/traffic";
import { brokerSample, gatewaySample, health, processSample } from "../lib/probes";
import { record } from "../lib/evidence";
import { withCleanup } from "../lib/diagnostics";
import type { Release } from "../lib/candidates";

const collection = "/gateway/releases";
const firewall = "/nodes/app-dev/firewall-rules";
const firstPort = 19420;

test(
  "gateway:release:deploy verifies takeover, rollback and automatic recovery",
  () =>
    record("release", "gateway/release-deploy", async (w, { facts, outcomes }, initial) => {
      const a = { commit: w.build_sha, sha256: w.candidates["orbit-gateway"] };
      const b = w.release!;
      const [gateway, agent] = initial.processes;
      const operation = (id: string) => get(w, "/operations/" + id);
      const rules = new Map<number, { id: string; label: string; port: string }>();
      const releases = new Map<number, { operationId: string; outcome: string; sha: string }>();
      const pids = new Set<number>();
      const baseline = brokerSample(w);
      facts.push({ baseline });
      expect(baseline.pid).toBeGreaterThan(0);
      expect(baseline.after).toBe(baseline.pid);
      expect(baseline.max_connections).toBe(43210);
      expect(baseline.sha256).not.toBe(baseline.clean);

      function serving(expected: Release, unhealthy = false) {
        const sample = gatewaySample(w);
        facts.push({ gateway: sample });
        expect(sample.process.pid).toBeGreaterThan(0);
        expect(sample.process.after).toBe(sample.pid);
        expect(sample.process.pid).toBe(sample.pid);
        expect(sample.staged).toBe(expected.sha256);
        expect(sample.process.sha256).toBe(expected.sha256);
        expect(sample.current).toBe(expected.commit.slice(0, 12));
        expect(sample.bridge.status).toBe("ok");
        expect(sample.bridge.version).toBe(expected.commit);
        expect(sample.loopback.exit).toBe(unhealthy ? 7 : 0);
        if (!unhealthy) {
          expect(sample.loopback.status).toBe("ok");
          expect(sample.loopback.version).toBe(expected.commit);
        }
        expect(pids.has(sample.pid)).toBe(false);
        pids.add(sample.pid);
        return sample.pid;
      }

      async function traffic(i: number) {
        await until("enrolled Agent online", 90, () => get(w, "/nodes/app-dev").online === true);
        const current = processSample(w, "orbit-agent");
        facts.push({ agent: current });
        expect(current.pid).toBe(agent.pid);
        expect(current.after).toBe(agent.pid);
        expect(current.sha256).toBe(agent.sha256);
        const port = firstPort + i;
        listen(w, port);
        function connect(peer: "allowed" | "denied" | "app-dev") {
          const sample = probe(w, peer, port);
          facts.push(sample);
          return sample.output;
        }
        expect(connect("app-dev")).toBe("connect=0");
        expect(connect("allowed")).toBe("connect=124");
        const channel = await subscribe(w);
        try {
          expect(channel.pong).toBe(true);
          const body = {
            action: "allow",
            protocol: "tcp",
            port: String(port),
            source: w.ips.allowed + "/32",
            label: i === 1 ? "sentinel-on-b" : "release-" + i,
          };
          const { status, data, code } = api(w, firewall, "POST", body);
          facts.push({ body, status, code, id: data?.id });
          expect(status).toBe(202);
          expect(data.id).toMatch(uuid);
          const { op, update, transport } = await observe(data.id, channel.events, () => operation(data.id));
          facts.push({ op: operationFact(op), update, transport });
          expect(transport).toBe("operation.updated");
          expect(update?.subject).toBe("orbit.events.operation.updated");
          expect(update?.id).toBe(data.id);
          expect(update?.operation).toBe(data.id);
          expect(update?.kind).toBe("firewall.allow");
          expect(update?.node).toBe("app-dev");
          expect(update?.status).toBe("succeeded");
          expect(op.kind).toBe("firewall.allow");
          expect(op.status).toBe("succeeded");
          expect(op.result.outcome).toBe("applied");
          expect(op.result.rule_id).toBe(data.input.rule_id);
          expect(op.result.rule_id).toBeGreaterThan(0);
          expect(rules.has(op.result.rule_id)).toBe(false);
          rules.set(op.result.rule_id, { id: data.id, label: body.label, port: body.port });
          expect(connect("allowed")).toBe("connect=0");
          expect(connect("denied")).toBe("connect=124");
        } finally {
          channel.close();
        }
        const stored = get(w, "/firewall-rules?node=app-dev")[0].rules.map(ruleFact);
        facts.push({ stored });
        for (const [rule, { id, label, port }] of rules) {
          const entry = stored.find((r: any) => r.id === rule);
          const op = operation(id);
          facts.push(operationFact(op));
          expect(entry?.status).toBe("active");
          expect(entry.label).toBe(label);
          expect(entry.port).toBe(port);
          expect(entry.source).toBe(w.ips.allowed);
          expect(entry.action).toBe("allow");
          expect(op.id).toBe(id);
          expect(op.status).toBe("succeeded");
          expect(op.result.rule_id).toBe(rule);
          expect(op.result.outcome).toBe("applied");
        }
      }

      async function change(id: string) {
        const rollback = id === "explicit-rollback";
        const fault = id === "unhealthy-switch-back";
        const badDigest = id === "prepare-failed";
        const target = rollback ? a : b;
        const previous = (rollback ? b : a).commit.slice(0, 12);
        const path = rollback ? `${collection}/${target.commit.slice(0, 12)}/rollback` : collection;
        if (fault)
          script(
            w,
            "gateway",
            `
set -C
test ! -e ${root}/${a.commit.slice(0, 12)}/proof.env
echo 'ORBIT_LISTEN=${w.ips.gateway}:8080' >${root}/${b.commit.slice(0, 12)}/proof.env`,
          );
        const { status, data, code } = api(w, path, "POST", rollback ? {} : { commit: target.commit });
        facts.push({ path, status, code, release: data });
        expect(status).toBe(202);
        expect(data.id).toBeGreaterThan(0);
        expect(releases.has(data.id)).toBe(false);
        const operationId = data.phases.run.operation_id;
        expect(operationId).toMatch(uuid);
        if (!badDigest) {
          await until("target bridge health", 90, () => {
            const bridge = health(w, w.ips.gateway);
            facts.push({ bridge });
            return bridge.version === target.commit;
          });
          if (fault) serving(b, true);
        }
        // Only reads are retried across the restart. Never repeat admission.
        let release: ReturnType<typeof get>;
        await until("release settlement", 120, () => {
          try {
            release = get(w, collection + "/" + data.id);
            return release.finished === true;
          } catch (error) {
            facts.push({ retry: error });
            return false;
          }
        });
        const op = operation(operationId);
        facts.push({ release, op: operationFact(op) });
        const errorCode = badDigest
          ? "gateway.release_prepare_failed"
          : fault
            ? "gateway.release_switched_back"
            : null;
        expect(release.id).toBe(data.id);
        expect(release.sha).toBe(target.commit);
        expect(release.previous).toBe(previous);
        expect(release.trigger).toBe(rollback ? "rollback" : "deploy");
        expect(release.phases.run.operation_id).toBe(operationId);
        expect(release.phases.run.status).toBe(op.status);
        expect(release.outcome).toBe(badDigest ? "failed" : fault ? "switched_back" : "verified");
        expect(release.error_code).toBe(errorCode);
        expect(op.id).toBe(operationId);
        expect(op.kind).toBe("gateway.release");
        expect(op.node).toBe("gateway");
        expect(op.input.commit).toBe(target.commit);
        expect(op.input.trigger).toBe(release.trigger);
        expect(op.input.restore_database).toBe(false);
        expect(op.status).toBe(errorCode ? "failed" : "succeeded");
        expect(op.error_code).toBe(errorCode);
        expect(op.result.outcome).toBe(release.outcome);
        expect(op.result.error_code).toBe(errorCode);
        if (badDigest) {
          expect(release.message).toContain("SHA-256 does not match");
          const unchanged = gatewaySample(w);
          facts.push({ unchanged });
          expect(unchanged.pid).toBe(gateway.pid);
          expect(unchanged.current).toBe(a.commit.slice(0, 12));
          expect(unchanged.process.sha256).toBe(a.sha256);
          expect(unchanged.loopback.version).toBe(a.commit);
        }
        if (fault) expect(release.message).toContain("Gateway did not serve /health at commit " + b.commit);
        releases.set(data.id, { operationId, outcome: release.outcome, sha: release.sha });
        outcomes.push({
          id,
          lane: badDigest ? "G" : "U",
          operation: op.id,
          status: op.status,
          code: op.error_code ?? op.result.outcome,
        });
        return data.id;
      }

      const control = await subscribe(w);
      try {
        expect(control.pong).toBe(true);
        const deny = api(w, firewall, "POST", {
          action: "deny",
          port: firstPort + ":" + (firstPort + 3),
          protocol: "tcp",
          source: "any",
        });
        facts.push({ deny: deny.status, code: deny.code, id: deny.data?.id });
        expect(deny.status).toBe(202);
        expect(deny.data.id).toMatch(uuid);
        const { op, update, transport } = await observe(deny.data.id, control.events, () =>
          operation(deny.data.id),
        );
        facts.push({ op: operationFact(op), transport, update });
        expect(transport).toBe("operation.updated");
        expect(update?.subject).toBe("orbit.events.operation.updated");
        expect(update?.kind).toBe("firewall.deny");
        expect(update?.node).toBe("app-dev");
        expect(update?.operation).toBe(deny.data.id);
        expect(update?.id).toBe(deny.data.id);
        expect(update?.status).toBe("succeeded");
        expect(op.status).toBe("succeeded");
        expect(op.result.outcome).toBe("applied");
      } finally {
        control.close();
      }

      for (const [i, id] of [
        "baseline",
        "manual-deploy",
        "explicit-rollback",
        "unhealthy-switch-back",
      ].entries()) {
        if (i === 1) {
          const checksum = root + "/artifacts/" + b.commit + "/sha256";
          exec(w, "gateway", ["tee", checksum], a.sha256);
          await withCleanup(
            () => change("prepare-failed"),
            () => exec(w, "gateway", ["tee", checksum], b.sha256),
          );
        }
        const release = i ? await change(id) : undefined;
        const expected = i === 1 ? b : a;
        const pid = serving(expected);
        if (!i) expect(pid).toBe(gateway.pid);
        const { version, database_ok, nats_connected } = get(w, "/gateway/status");
        const { current_sha, pause } = get(w, "/gateway/release-automation");
        facts.push({ id, version, database_ok, nats_connected, current_sha, pause });
        expect(version).toBe(expected.commit);
        expect(current_sha).toBe(expected.commit);
        expect(database_ok).toBe(true);
        expect(nats_connected).toBe(true);
        if (i >= 2) {
          expect(pause.reason).toBe(i === 2 ? "rollback" : "release_failed");
          expect(pause.record).toBe(release);
        }
        for (const [number, { operationId, outcome, sha }] of releases) {
          const prior = get(w, collection + "/" + number);
          const stored = operation(operationId);
          facts.push({ prior, stored: operationFact(stored) });
          expect(prior.sha).toBe(sha);
          expect(prior.outcome).toBe(outcome);
          expect(prior.finished).toBe(true);
          expect(prior.phases.run.operation_id).toBe(operationId);
          expect(stored.id).toBe(operationId);
          expect(stored.result.outcome).toBe(prior.outcome);
          expect(stored.status).toBe(prior.phases.run.status);
        }
        await until("broker effective configuration", 15, () => {
          const broker = brokerSample(w);
          facts.push({ broker });
          expect(broker.pid).toBe(baseline.pid);
          expect(broker.after).toBe(baseline.pid);
          expect(broker.gid).toMatch(/^[1-9]\d*$/);
          expect(broker.dir).toBe(`0:${broker.gid}:750`);
          expect(broker.store).toBe(`${broker.uid}:${broker.gid}:700`);
          for (const file of [broker.config, broker.auth, broker.pem_mode])
            expect(file).toBe(`0:${broker.gid}:640`);
          expect(broker.sha256).toBe(i ? baseline.clean : baseline.sha256);
          return (
            !i ||
            (broker.max_connections === 65536 &&
              Date.parse(broker.config_load_time) > Date.parse(baseline.config_load_time))
          );
        });
        await traffic(i);
      }
    }),
  720000,
);
