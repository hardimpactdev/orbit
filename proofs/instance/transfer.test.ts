import { test, expect } from "bun:test";
import { isIPv4 } from "node:net";
import { api, get, observe, subscribe, uuid, operationFact } from "../lib/api";
import { installedStation, station } from "../lib/apps";
import { capacity, inventory, sampleInventory } from "../lib/containers";
import { withCleanup } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { startPeer, type Sample } from "../lib/https";
import { exec, until, type World } from "../lib/incus";
import { apps, type App } from "../lib/topology";
import {
  create,
  dataMarker,
  digest,
  marker,
  markerPath,
  name,
  project,
  publish,
  setup,
  transferDomain,
} from "./fixtures";
import { freeDisk, guestFacts, payloadSize, putMarker, readiness, usage } from "./transfer-observations";

const [source, destination] = apps;

async function role(w: World, node: App, role: string) {
  await until(node + " " + role, 120, () => {
    const record = get(w, "/nodes/" + node);
    return (
      record.online === true &&
      record.roles.some((r: any) => r.role === role && r.status === "active") &&
      !record.roles.some((r: any) => r.role === (role === "app-dev" ? "app-prod" : "app-dev"))
    );
  });
}

function counter(w: World) {
  const rules = exec(w, destination, ["nft", "-n", "list", "table", "inet", w.id]);
  const match =
    /oifname "orbitinst0" tcp dport 8080 counter packets (\d+) bytes \d+ reject with tcp reset/.exec(rules);
  expect(match).not.toBeNull();
  return Number(match![1]);
}

test(
  "instance:transfer moves development and production, restoring the drained source on abort",
  () =>
    record("transfer", "instance/transfer", async (w, { facts, outcomes }) => {
      const commits = w.commits!;
      const deploys: { id: string; artifact: string }[] = [];
      async function convert(node: App) {
        expect(inventory(w, node, false)).toHaveLength(0);
        const path = "/nodes/" + node + "/roles";
        await setup(w, facts, path + "/app-dev", { force: true }, "DELETE");
        await until(node + " free of development role", 120, () => {
          const record = get(w, "/nodes/" + node);
          return record.online === true && !record.roles.some((r: any) => r.role === "app-dev");
        });
        await setup(w, facts, path, { role: "app-prod" });
        await role(w, node, "app-prod");
      }

      async function transfer(id: number, run: number) {
        const prod = run > 0,
          abort = run === 1;
        const base = "/instances/" + id;
        const domain = transferDomain(prod);
        const live = prod ? commits.B : commits.A;
        const container = prod ? name(id, live) : "instance-" + id;
        const paths = prod ? ["/"] : ["/", markerPath(w)];
        const width = apps.length * paths.length;
        const dataHash = digest(dataMarker(w, id));
        for (const node of apps) await role(w, node, prod ? "app-prod" : "app-dev");

        function placement(owner: App) {
          const {
            node,
            address,
            status,
            purpose,
            domain: host,
            release,
            container: current,
            worker_node,
          } = get(w, base);
          const routes = get(w, "/routes?instance=" + id);
          facts.push({ id, node, address, status, purpose, host, release, current, worker_node, routes });
          expect(node).toBe(owner);
          expect(status).toBe("active");
          expect(purpose).toBe(prod ? "production" : "default");
          expect(worker_node).toBeNull();
          expect(host).toBe(domain);
          expect(current).toBe(container);
          expect(isIPv4(address)).toBe(true);
          expect(routes).toHaveLength(1);
          const route = routes[0];
          expect(route.id).toBeGreaterThan(0);
          expect(route.node).toBe(owner);
          expect(route.domain).toBe(domain);
          expect(route.instance_id).toBe(id);
          expect(route.targets).toEqual([id]);
          expect(route.status).toBe("active");
          expect(route.publication).toBe("private");
          const retained = prod && owner === source;
          if (prod) {
            expect(release.live).toBe(live);
            expect(release.old).toBe(retained ? commits.A : null);
            expect(release.artifact).toBe(deploys[1].artifact);
            const selection = get(w, base + "/releases");
            facts.push({ selection });
            expect(selection.selected_release).toBe(live.slice(0, 12));
            expect(selection.releases.map((r: any) => r.commit)).toEqual(
              retained ? [live, commits.A] : [live],
            );
            for (const r of selection.releases) expect(r.selected).toBe(r.commit === live);
          } else expect(release).toBeNull();
          for (const guest of apps) {
            const g = guestFacts(w, guest, prod, id, container);
            facts.push(g);
            const owns = guest === owner;
            expect(g.acl).toBe(owns);
            expect(g.mirror).toBe(owns && guest === source);
            expect(g.volume).toBe(owns && prod);
            expect(g.folder).toBe(owns && prod);
            expect(g.link).toBe(owns && prod ? container : null);
            if (!owns) {
              expect(g.list).toHaveLength(0);
              continue;
            }
            expect(g.workspace?.head).toBe(live);
            expect(g.workspace?.digest).toBe(dataHash);
            if (!prod) expect(g.workspace?.untracked).toBe("public" + markerPath(w));
            const active = g.list.find((c) => c.name === container);
            expect(active?.status).toBe("Running");
            expect(active?.address).toBe(address);
            expect(g.list).toHaveLength(retained ? 3 : 1);
            if (prod) {
              expect(active?.autostart).toBe("true");
              expect(active?.commit).toBe(live);
              expect(active?.artifact).toBe(deploys[1].artifact);
              expect(active?.deployment).toBe(deploys[1].id);
              expect(active?.shared).toBe("instance-" + id + "-shared");
            }
            if (retained) {
              const old = g.list.find((c) => c.name === name(id, commits.A));
              expect(old?.status).toBe("Stopped");
              expect(old?.autostart).toBe("false");
              expect(old?.commit).toBe(commits.A);
              expect(old?.artifact).toBe(deploys[0].artifact);
              expect(old?.deployment).toBe(deploys[0].id);
              const prep = g.list.find((c) => c.name === "prepare-instance-" + id);
              expect(["Stopped", "Frozen"]).toContain(prep!.status);
            }
          }
          return { address, route: route.id };
        }

        const before = placement(source);
        const payload = payloadSize(w, prod, container);
        const disk = freeDisk(w);
        const peak = { ...disk };
        facts.push({ run, payload, disk, peak });
        // Export, two JetStream copies, import staging and expanded destination.
        expect(payload).toBeGreaterThan(0);
        expect(Math.min(disk.free, disk.backing)).toBeGreaterThanOrEqual(
          5 * Math.max(payload, 256 * 2 ** 20) + 2 ** 30,
        );
        const peer = startPeer(w, domain, apps, paths, run, facts);
        let armed = false;
        let drainedAt = 0,
          hitAt = 0;
        let trace: Sample[] = [];
        const terminal = await withCleanup(
          async () => {
            await until("baseline HTTPS", 15, () => peer.samples().length >= width);
            const channel = await subscribe(w);
            try {
              expect(channel.pong).toBe(true);
              if (abort) {
                // Only backend probes originating on the destination cross this hook.
                exec(
                  w,
                  destination,
                  ["nft", "-f", "-"],
                  `
create table inet ${w.id}
add chain inet ${w.id} output { type filter hook output priority -10; policy accept; }
add rule inet ${w.id} output oifname "orbitinst0" tcp dport 8080 counter reject with tcp reset
`,
                );
                armed = true;
                const initial = counter(w);
                facts.push({ initial });
                expect(initial).toBe(0);
              }
              const start = Date.now();
              const { status, data, code } = api(
                w,
                base + "/transfer",
                "POST",
                { node: destination },
                crypto.randomUUID(),
              );
              const admitted = Date.now();
              facts.push({ start, admitted, status, code, id: data?.id });
              expect(status).toBe(202);
              expect(data.id).toMatch(uuid);
              const read = () => get(w, "/operations/" + data.id);
              const first = read();
              facts.push(operationFact(first));
              expect(first.id).toBe(data.id);
              expect(["queued", "running"]).toContain(first.status);
              expect(first.input.transfer).toBe(data.input.transfer);
              const result = await observe(
                data.id,
                channel.events,
                () => {
                  const op = read();
                  if (op.status !== "running") return op;
                  const d = freeDisk(w);
                  peak.used = Math.max(peak.used, d.used);
                  peak.free = Math.min(peak.free, d.free);
                  peak.backing = Math.min(peak.backing, d.backing);
                  if (abort && !drainedAt) {
                    const stopped = sampleInventory(w, source, true)?.find((c) => c.name === container);
                    if (
                      stopped?.status === "Stopped" &&
                      stopped.autostart === "false" &&
                      peer
                        .samples()
                        .some((p) => p.target === w.ips[source] && p.start >= admitted && p.status === 503)
                    ) {
                      drainedAt = Date.now();
                      const hits = counter(w);
                      facts.push({ drainedAt, stopped, hits });
                      expect(hits).toBe(0);
                      expect(stopped.address).toBeNull();
                      expect(stopped.artifact).toBe(deploys[1].artifact);
                    }
                  } else if (abort && !hitAt) {
                    const imported = sampleInventory(w, destination, true)?.find((c) => c.name === container);
                    if (imported?.status === "Running" && imported.address) {
                      const hits = counter(w);
                      if (hits > 0) {
                        hitAt = Date.now();
                        facts.push({ hitAt, hits, imported });
                        expect(imported.autostart).toBe("false");
                        expect(imported.commit).toBe(live);
                        expect(imported.artifact).toBe(deploys[1].artifact);
                        expect(imported.deployment).toBe(deploys[1].id);
                        const { node, address } = get(w, base);
                        const routes = get(w, "/routes?instance=" + id);
                        facts.push({ node, address, routes });
                        expect(node).toBe(source);
                        expect(address).toBe(before.address);
                        expect(routes[0].id).toBe(before.route);
                        expect(routes[0].node).toBe(source);
                        const local = readiness(w, container);
                        facts.push({ local });
                        expect(local.status).toBe(200);
                        expect(local.body_sha256).toBe(marker(w, "B"));
                      }
                    }
                  }
                  return op;
                },
                900000,
                250,
              );
              facts.push({
                op: operationFact(result.op),
                update: result.update,
                transport: result.transport,
                terminal: result.readAt,
              });
              if (abort) facts.push({ hits: counter(w) });
              await until("post-transfer HTTPS", 15, () => peer.samples().at(-width)!.start >= result.readAt);
              return { ...result, start, admitted, first };
            } finally {
              channel.close();
            }
          },
          () =>
            withCleanup(
              async () => {
                if (armed) {
                  exec(w, destination, ["nft", "delete", "table", "inet", w.id]);
                  const tables = exec(w, destination, ["nft", "list", "tables"]);
                  facts.push({ tables });
                  expect(tables).not.toContain(w.id);
                }
              },
              () => {
                trace = peer.stop();
              },
            ),
        );

        const { first, op, update, transport, start, admitted, readAt } = terminal;
        expect(op.kind).toBe("instance.transfer");
        expect(op.node).toBe(source);
        expect(op.status).toBe(abort ? "failed" : "succeeded");
        expect(op.error_code).toBe(abort ? "deployment.not_ready" : null);
        expect(op.input.transfer).toMatch(/^[a-f0-9]{32}$/);
        expect(op.input.transfer).toBe(first.input.transfer);
        expect(op.input.address).toBe(before.address);
        expect(op.input.commit ?? null).toBe(prod ? live : null);
        expect(transport).toBe("operation.updated");
        expect(update?.subject).toBe("orbit.events.operation.updated");
        expect(update?.id).toBe(op.id);
        expect(update?.operation).toBe(op.id);
        expect(update?.status).toBe(op.status);
        expect(update?.node).toBe(source);
        expect(update?.kind).toBe(op.kind);
        const after = placement(abort ? source : destination);
        expect(after.route).toBe(before.route);
        if (abort) {
          expect(op.result).toBeNull();
          expect(after.address).toBe(before.address);
          expect(drainedAt).toBeGreaterThan(0);
          expect(hitAt).toBeGreaterThan(0);
        } else {
          expect(op.result.address).toBe(after.address);
          expect(op.result.live ?? null).toBe(prod ? live : null);
          expect(op.result.bytes).toBeGreaterThan(0);
        }
        for (const p of [first.input, op.input, ...(!abort ? [op.result] : [])]) {
          expect(p.instance_id).toBe(id);
          expect(p.source).toBe(source);
          expect(p.destination).toBe(destination);
          expect(p.container).toBe(container);
          expect(p.flavor ?? null).toBe(prod ? "production" : null);
          expect(p.artifact ?? null).toBe(prod ? deploys[1].artifact : null);
          expect(p.worker_node ?? null).toBeNull();
        }

        let baseline = false,
          during = false,
          tail = false,
          switched = false,
          drained = false,
          recovered = false;
        expect(trace.length % width).toBe(0);
        for (let k = 0; k < trace.length; k += width) {
          const round = trace.slice(k, k + width);
          const serving = [0, 0];
          for (const [j, p] of round.entries()) {
            const side = Math.floor(j / paths.length);
            expect(p.target).toBe(w.ips[apps[side]]);
            expect(p.domain).toBe(domain);
            expect(p.path).toBe(paths[j % paths.length]);
            if (p.status === 200) {
              expect(p.exit).toBe(0);
              expect(p.body_sha256).toBe(p.path === "/" ? marker(w, prod ? "B" : "A") : dataHash);
              serving[side]++;
              if (side) {
                expect(abort).toBe(false);
                expect(p.start).toBeGreaterThanOrEqual(admitted);
                if (prod) expect(drained).toBe(true);
                switched = true;
              } else {
                expect(switched).toBe(false);
                if (drained) {
                  expect(abort).toBe(true);
                  expect(p.start).toBeGreaterThanOrEqual(hitAt);
                  recovered = true;
                }
              }
            } else if (!side && p.status === 503 && p.body_sha256 === digest("Orbit Route unavailable")) {
              expect(p.exit).toBe(0);
              expect(p.start).toBeGreaterThanOrEqual(admitted);
              expect(p.start).toBeLessThan(readAt);
              expect(recovered).toBe(false);
              if (prod) drained = true;
            } else {
              expect(p.body_sha256).toBe(digest(""));
              expect(side ? switched : abort).toBe(false);
              if (
                !side &&
                !prod &&
                p.start >= start &&
                p.start < readAt &&
                ([502, 503, 504].includes(p.status) || p.exit === 28)
              ) {
                expect(p.exit).toBe(p.status ? 0 : 28);
              } else if (p.status === 404) expect(p.exit).toBe(0);
              else {
                expect(p.status).toBe(0);
                expect([7, 35]).toContain(p.exit);
              }
            }
          }
          expect(serving[0] && serving[1]).toBe(0);
          if (round.at(-1)!.end <= start) {
            baseline = true;
            expect(serving[0]).toBe(paths.length);
          }
          if (round[0].start >= admitted && round.at(-1)!.end <= readAt) during = true;
          if (round[0].start >= readAt) {
            tail = true;
            expect(serving[abort ? 0 : 1]).toBe(paths.length);
          }
        }
        expect(baseline).toBe(true);
        expect(during).toBe(true);
        expect(tail).toBe(true);
        if (prod) expect(drained).toBe(true);
        if (abort) {
          expect(recovered).toBe(true);
          expect(trace.some((p) => p.target === w.ips[source] && p.status === 503 && p.start >= hitAt)).toBe(
            true,
          );
        }
        facts.push({ usage: usage(w) });
        outcomes.push({
          id: abort ? "production-abort" : prod ? "production-transfer" : "development-transfer",
          lane: abort ? "D" : "GW",
          status: op.status,
          operation: op.id,
          derived: !abort,
          code: op.error_code ?? "verified",
        });
      }

      for (const node of apps) {
        const installed = installedStation(w, node);
        facts.push({ node, installed });
        expect(installed).toBe(station.sha256);
      }
      const slug = "proof-transfer";
      project(w, slug, facts);
      const development = await create(w, facts, "/instances", {
        project: slug,
        node: source,
        name: "default",
        domain: transferDomain(false),
      });
      const base = "/instances/" + development;
      const wake = await setup(w, facts, base + "/wake");
      const { power, container, address } = get(w, base);
      const guest = inventory(w, source, false).find((c) => c.name === container);
      facts.push({ power, container, address, guest });
      expect(wake.kind).toBe("instance.wake");
      expect(wake.node).toBe(source);
      expect(wake.result.instance_id).toBe(development);
      expect(wake.result.power).toBe("awake");
      expect(power).toBe("awake");
      expect(container).toBe("instance-" + development);
      expect(guest?.status).toBe("Running");
      expect(guest?.address).toBe(address);
      putMarker(w, false, container, dataMarker(w, development));
      await transfer(development, 0);
      await convert(source);
      const production = await create(w, facts, base + "/clone", {
        node: source,
        name: "production",
        domain: transferDomain(true),
      });
      for (const rev of ["A", "B"] as const) {
        const commit = commits[rev];
        if (rev === "B") publish(w, commit);
        facts.push({ rev, capacity: capacity(w, source) });
        const op = await setup(w, facts, `/instances/${production}/deploy`, { commit });
        expect(op.kind).toBe("instance.deploy");
        expect(op.input.instance_id).toBe(production);
        expect(op.result.live).toBe(commit);
        expect(op.result.old).toBe(rev === "A" ? null : commits.A);
        expect(op.result.artifact).toMatch(/^sha256:[a-f0-9]{64}$/);
        deploys.push({ id: op.id, artifact: op.result.artifact });
      }
      putMarker(w, true, name(production, commits.B), dataMarker(w, production));
      await setup(w, facts, base, undefined, "DELETE");
      expect(api(w, base).status).toBe(404);
      await convert(destination);
      await transfer(production, 1);
      await transfer(production, 2);
    }),
  3600000,
);
