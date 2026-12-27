import { test, expect } from "bun:test";
import { api, get, observe, subscribe, uuid, operationFact } from "../lib/api";
import { installedConnServer } from "../lib/apps";
import { backend, capacity, inventory, sampleInventory, snapshots, type Container } from "../lib/containers";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { startPeer, type Sample } from "../lib/https";
import { until } from "../lib/incus";
import { create, domain, marker, name, project, publish, revisions, setup, type Revision } from "./fixtures";
import { releases } from "./releases";

const [dev, node] = ["dev", "app-a"] as const;
const paths = { A: "initial-release", F: "not-ready", B: "cutover", C: "after-required", D: "after-warning" };

test(
  "instance:deploy serves only verified releases across readiness and activation failures",
  () =>
    record("app", "instance/deploy-production", async (w, observations) => {
      const { facts, outcomes } = observations;
      const timed = <T>(name: string, work: () => T | Promise<T>) => section(observations, name, work);
      const commits = w.commits!;
      const installed = installedConnServer(w, dev);
      facts.push({ installed });
      expect(installed).toBe(w.connServer!.sha256);
      const slug = "proof-release";
      project(w, slug, facts);
      const source = await create(w, facts, "/instances", { project: slug, node: dev, name: "default" });
      const around = releases(w, observations, slug, source, dev, node);
      const id = await timed("candidates", around.candidates);
      const base = "/instances/" + id;
      let previous: Container | undefined;
      const windows: { rev: Revision; start: number; admitted: number; terminal: number }[] = [];

      async function deploy(rev: Revision) {
        const commit = commits[rev];
        const refused = rev === "F";
        const error = refused ? "deployment.not_ready" : rev === "C" ? "deployment.step_failed" : null;
        const live = refused ? commits.A : commit;
        const old = refused ? null : (previous?.commit ?? null);
        if (rev === "C" || rev === "D") {
          const path = base + "/deploy-steps";
          const step =
            rev === "C"
              ? api(w, path, "POST", {
                  name: "post-check",
                  phase: "after_activation",
                  command: "exit 42",
                  required: true,
                })
              : api(w, path + "/post-check", "PATCH", { required: false });
          facts.push({ rev, step });
          expect(step.status).toBe(rev === "C" ? 201 : 200);
          expect(step.data.command).toBe("exit 42");
          expect(step.data.phase).toBe("after_activation");
          expect(step.data.required).toBe(rev === "C");
        }
        if (rev !== "A") publish(w, commit);
        facts.push({ rev, capacity: capacity(w, node) });
        const channel = await subscribe(w);
        let candidate: ReturnType<typeof backend> | undefined;
        try {
          expect(channel.pong).toBe(true);
          const start = Date.now();
          const { status, data, code } = api(w, base + "/deploy", "POST", { commit });
          const admitted = Date.now();
          facts.push({ rev, start, admitted, status, code, id: data?.id });
          expect(status).toBe(202);
          expect(data.id).toMatch(uuid);
          expect(data.input.commit).toBe(commit);
          expect(data.input.instance_id).toBe(id);
          const read = () => get(w, "/operations/" + data.id);
          const first = read();
          facts.push(operationFact(first));
          expect(first.id).toBe(data.id);
          expect(["queued", "running"]).toContain(first.status);
          const {
            op,
            update,
            transport,
            readAt: terminal,
          } = await observe(
            data.id,
            channel.events,
            () => {
              const current = read();
              if (refused && !candidate && current.status === "running") {
                const c = sampleInventory(w, node, true)?.find((c) => c.name === name(id, commit));
                if (c?.status === "Running" && c.address) {
                  // FrankenPHP may still be starting. Retain the actual /up response.
                  try {
                    const response = backend(w, node, c, domain, "/up");
                    facts.push({ response });
                    if (response.status_code === 500) candidate = response;
                  } catch (error) {
                    facts.push({ retry: error });
                  }
                }
              }
              return current;
            },
            420000,
          );
          facts.push({ terminal, op: operationFact(op), update, transport });
          windows.push({ rev, start, admitted, terminal });
          expect(op.kind).toBe("instance.deploy");
          expect(op.node).toBe(node);
          expect(op.input.instance_id).toBe(id);
          expect(op.input.commit).toBe(commit);
          expect(op.status).toBe(error ? "failed" : "succeeded");
          expect(op.error_code).toBe(error);
          expect(transport).toBe("operation.updated");
          expect(update?.subject).toBe("orbit.events.operation.updated");
          expect(update?.id).toBe(data.id);
          expect(update?.operation).toBe(data.id);
          expect(update?.node).toBe(node);
          expect(update?.kind).toBe(op.kind);
          expect(update?.status).toBe(op.status);

          const { address, container, release, node: owner, status: state } = get(w, base);
          const selection = get(w, base + "/releases");
          const history = get(w, base + "/deployments")[0];
          const routes = get(w, "/routes?instance=" + id);
          facts.push({ address, container, release, owner, state, selection, history, routes });
          expect(owner).toBe(node);
          expect(state).toBe("active");
          expect(container).toBe(name(id, live));
          expect(release.live).toBe(live);
          expect(release.old).toBe(old);
          expect(release.artifact).toMatch(/^sha256:[a-f0-9]{64}$/);
          expect(selection.selected_release).toBe(live.slice(0, 12));
          expect(selection.releases.map((r: any) => r.commit)).toEqual(old ? [live, old] : [live]);
          for (const r of selection.releases) expect(r.selected).toBe(r.commit === live);
          expect(routes).toHaveLength(1);
          expect(routes[0].domain).toBe(domain);
          expect(routes[0].node).toBe(node);
          expect(routes[0].status).toBe("active");
          expect(routes[0].instance_id).toBe(id);
          expect(routes[0].targets).toEqual([id]);
          expect(history.operation).toBe(op.id);
          expect(history.instance_id).toBe(id);
          expect(history.kind).toBe("deploy");
          expect(history.commit).toBe(commit);
          expect(history.from_commit).toBe(previous?.commit ?? null);
          expect(history.status).toBe(op.status);
          expect(history.error_code).toBe(error);
          expect(history.failed_step).toBe(refused ? "ready" : rev === "C" ? "after" : null);
          expect(history.selected_release).toBe(error ? null : selection.selected_release);
          if (!error) {
            expect(op.result.commit).toBe(commit);
            expect(op.result.live).toBe(live);
            expect(op.result.old).toBe(old);
            expect(op.result.address).toBe(address);
            expect(op.result.artifact).toBe(release.artifact);
            expect(op.result.best_effort_failed).toEqual(rev === "D" ? ["post-check"] : []);
            expect(history.best_effort_steps.map((s: any) => s.name)).toEqual(op.result.best_effort_failed);
          }
          const list = inventory(w, node, true);
          facts.push({ list });
          const active = list.find((c) => c.name === container)!;
          expect(active?.status).toBe("Running");
          expect(active.address).toBe(address);
          expect(active.artifact).toBe(release.artifact);
          expect(active.commit).toBe(live);
          expect(active.deployment).toBe(refused ? previous?.deployment : op.id);
          const response = backend(w, node, active, domain, "/");
          facts.push({ response });
          expect(response.head).toBe(live);
          expect(response.status_code).toBe(200);
          expect(response.body_sha256).toBe(marker(w, refused ? "A" : rev));
          const prep = list.find((c) => c.name === "prepare-instance-" + id);
          expect(prep).toBeDefined();
          expect(list).toHaveLength(old ? 3 : 2);
          const seals = snapshots(w, node, id);
          facts.push({ seals });
          expect(seals).toHaveLength(0);
          if (old) {
            const retained = list.find((c) => c.name === previous?.name);
            expect(retained?.status).toBe("Stopped");
            expect(retained?.commit).toBe(old);
            expect(retained?.artifact).toBe(previous?.artifact);
            expect(retained?.deployment).toBe(previous?.deployment);
          }
          if (refused) {
            expect(candidate?.status_code).toBe(500);
            expect(candidate?.head).toBe(commit);
            expect(candidate?.commit).toBe(commit);
            expect(candidate?.artifact).toMatch(/^sha256:[a-f0-9]{64}$/);
            expect(candidate?.deployment).toBe(op.id);
            expect(candidate?.address).not.toBe(address);
            expect(candidate?.body_sha256).toBe(marker(w, "F"));
            expect(list.some((c) => c.name === candidate?.name)).toBe(false);
            expect(["Stopped", "Frozen"]).toContain(prep!.status);
            expect(active.artifact).toBe(previous?.artifact);
            expect(address).toBe(previous?.address);
          }
          previous = active;
          await timed("release Process " + rev, around.work);
          // A successful deploy reports live/old and named step failures, no outcome code.
          outcomes.push({
            id: paths[rev],
            lane: "A",
            operation: op.id,
            status: op.status,
            derived: !error,
            code:
              op.error_code ?? (op.result.best_effort_failed.length ? "verified_with_warning" : "verified"),
          });
        } finally {
          channel.close();
        }
      }

      await timed("deploy steps", around.deploySteps);
      await timed("sources", around.sources);
      await timed("policies", around.policies);
      await timed("deploy A", () => deploy("A"));
      // The Route keeps the target it has, and takes no other while this one is active.
      const [own] = get(w, "/routes?instance=" + id);
      const target = `/routes/${own.id}/target`;
      const same = await setup(w, facts, target, { instance_id: id }, "PUT");
      expect(same).toMatchObject({ kind: "route.target_set", node, input: { changed: false }, result: { route_id: own.id, changed: false } });
      const taken = api(w, target, "PUT", { instance_id: source });
      facts.push({ taken: { status: taken.status, code: taken.code } });
      expect([taken.status, taken.code]).toEqual([409, "route.target_conflict"]);
      expect(get(w, "/routes/" + own.id)).toMatchObject({ instance_id: id, status: "active" });
      const peer = startPeer(w, domain, [node], ["/"], 0, facts);
      let trace: Sample[] = [];
      await withCleanup(
        async () => {
          const broken = peer.broken();
          facts.push({ broken });
          expect(broken.exit).toBe(7);
          expect(broken.status).toBe(0);
          for (const rev of revisions.slice(1)) {
            await until("baseline HTTPS", 15, () => peer.samples().length > 0);
            await timed("deploy " + rev, () => deploy(rev));
            await until("post-deploy HTTPS", 15, () =>
              peer.samples().some((p) => p.start >= windows.at(-1)!.terminal),
            );
          }
          around.readiness();
        },
        () => {
          trace = peer.stop();
        },
      );

      const changes: string[] = [];
      for (const p of trace) {
        expect(p.target).toBe(w.ips[node]);
        expect(p.domain).toBe(domain);
        expect(p.path).toBe("/");
        expect(p.exit).toBe(0);
        expect(p.status).toBe(200);
        if (changes.at(-1) !== p.body_sha256) changes.push(p.body_sha256);
      }
      expect(changes).toEqual(["A", "B", "C", "D"].map((r) => marker(w, r as Revision)));
      let before = marker(w, "A");
      for (const { rev, start, admitted, terminal } of windows.slice(1)) {
        const after = marker(w, rev === "F" ? "A" : rev);
        const during = trace.filter((p) => p.start >= admitted && p.end <= terminal);
        expect(trace.findLast((p) => p.end <= start)?.body_sha256).toBe(before);
        expect(during.some((p) => p.body_sha256 === before)).toBe(true);
        expect(during.some((p) => p.body_sha256 === after)).toBe(true);
        expect(trace.find((p) => p.start >= terminal)?.body_sha256).toBe(after);
        before = after;
      }
      await timed("refused deploys", around.refusedDeploys);
      await timed("capacity refusal", around.capacityRefusal);
      await timed("switch refusal", around.switchRefusal);
      await timed("public refusal", around.publicRefusal);
      await timed("rollbacks", around.rollbacks);
      await timed("targets", around.targets);
    }),
  2400000,
);
