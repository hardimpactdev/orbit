import { test } from "bun:test";
import { writeFileSync } from "node:fs";
import { api, Events, get, observe, subscribe } from "../lib/api";
import { installedStation, publish, transferApps, type TransferApp } from "../lib/apps";
import { capacity } from "../lib/containers";
import { timings } from "../lib/evidence";
import { startVisits, transferDomain, visits } from "../lib/https";
import { exec, ExecFailure, readWorld, until, type World } from "../lib/incus";
import {
  freeDisk,
  inventory,
  payloadSize,
  putMarker,
  readiness,
  sampleInventory,
  usage,
} from "../lib/transfer";
import { attest } from "../lib/world";
import { digest, name, preflight, uuid } from "./evidence";
import {
  awakeSource,
  chartName,
  check,
  checkStage,
  dataMarker,
  diskCheck,
  evidence,
  operationFact,
  paths,
  placement,
  type Cycle,
  type Fault,
  type Stage,
} from "./transfer-evidence";
import { readRecords, snapshot } from "./transfer-observations";

const [source, destination] = transferApps;
async function setup(w: World, path: string, body?: object, method = "POST") {
  const { status, data } = api(w, path, method, body);
  check(status === 202 && uuid.test(data.id), "setup admission " + path + " HTTP " + status);
  const { op } = await observe(
    data.id,
    new Events(),
    () => get(w, "/operations/" + data.id),
    1200000,
    0,
  );
  check(
    op.status === "succeeded",
    "setup " + path + " " + (/^[a-z_]+\.[a-z_]+$/.test(op.error_code) ? op.error_code : "failed"),
  );
  return op;
}

async function role(w: World, node: TransferApp, role: string) {
  await until(node + " " + role, 120, () => {
    const record = get(w, "/nodes/" + node);
    return (
      record.online === true &&
      record.roles.some((r: any) => r.role === role && r.status === "active") &&
      !record.roles.some((r: any) => r.role === (role === "app-dev" ? "app-prod" : "app-dev"))
    );
  });
}

async function convert(w: World, node: TransferApp) {
  check(inventory(w, node, false).length === 0, "empty development project");
  const path = "/nodes/" + node + "/roles";
  await setup(w, path + "/app-dev", { force: true }, "DELETE");
  await until(node + " free of development role", 120, () => {
    const record = get(w, "/nodes/" + node);
    return record.online === true && !record.roles.some((r: any) => r.role === "app-dev");
  });
  await setup(w, path, { role: "app-prod" });
  await role(w, node, "app-prod");
}

async function create(w: World, path: string, body: object) {
  const op = await setup(w, path, body);
  const id = op.input.instance_id;
  check(
    Number.isSafeInteger(id) && id > 0 && get(w, "/instances/" + id).status === "active",
    "active Instance",
  );
  return id;
}

function counter(w: World) {
  const rules = exec(w, destination, ["nft", "-n", "list", "table", "inet", w.id]);
  const match =
    /oifname "orbitinst0" tcp dport 8080 counter packets (\d+) bytes \d+ reject with tcp reset/.exec(
      rules,
    );
  check(match, "destination readiness reject");
  return Number(match[1]);
}

async function transfer(w: World, c: Cycle, i: number) {
  const prod = i > 0,
    abort = i === 1;
  const id = prod ? c.production : c.development;
  for (const node of transferApps) await role(w, node, prod ? "app-prod" : "app-dev");
  const before = snapshot(w, id, prod);
  placement(c, before, prod, true);
  const container = before.api.container;
  const payload = payloadSize(w, prod, container);
  const disk = freeDisk(w);
  diskCheck(disk, payload);
  const peak = { ...disk };
  const channel = await subscribe(w);
  let armed = 0,
    initial = 0,
    final = 0,
    removed = 0;
  let drain: Fault["drain"] | undefined, hit: Fault["hit"] | undefined;
  const path = `/instances/${id}/transfer`;
  const key = crypto.randomUUID();
  try {
    check(channel.pong, "public subscription");
    startVisits(w, i, prod);
    const width = prod ? 2 : 4;
    await until("baseline", 15, () => visits(w, i).length >= width * 3);
    const run = async () => {
      if (abort) {
        // Atomic and exclusive. Only the destination agent's backend probes
        // cross this output hook. Peer HTTPS and source recovery stay intact.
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
        armed = Date.now();
        initial = counter(w);
        check(initial === 0, "unused fault");
      }
      const started = Date.now();
      const { status, data } = api(w, path, "POST", { node: destination }, key);
      const admitted = Date.now();
      check(status === 202 && uuid.test(data.id), "transfer admission HTTP " + status);
      const post = { path, node: destination, status, id: data.id, key };
      const read = () => get(w, "/operations/" + post.id);
      const first = read();
      const stored = { id: first.id, status: first.status };
      check(
        first.id === post.id &&
          first.kind === "instance.transfer" &&
          Bun.deepEquals(first.input, data.input, true),
        "stored admission",
      );
      const terminal = await observe(
        post.id,
        channel.events,
        () => {
          const op = read();
          if (op.status !== "running") return op;
          const d = freeDisk(w);
          peak.used = Math.max(peak.used, d.used);
          peak.free = Math.min(peak.free, d.free);
          peak.backing = Math.min(peak.backing, d.backing);
          if (abort && !hit) {
            if (!drain) {
              const stopped = sampleInventory(w, source, true)?.find((x) => x.name === container);
              if (
                stopped?.status === "Stopped" &&
                stopped.autostart === "false" &&
                visits(w, i).some((p) => p.target === w.ips[source] && p.status === 503)
              ) {
                const hits = counter(w);
                check(hits === 0, "source drain before fault");
                drain = { at: Date.now(), hits, container: stopped };
              }
            } else {
              const imported = sampleInventory(w, destination, true)?.find(
                (x) => x.name === container,
              );
              if (imported?.status === "Running" && imported.address) {
                const hits = counter(w);
                if (hits > 0)
                  hit = {
                    at: Date.now(),
                    hits,
                    container: imported,
                    api: readRecords(w, id, true),
                    local: readiness(w, container),
                  };
              }
            }
          }
          return op;
        },
        900000,
        250,
      );
      if (abort) final = counter(w);
      check(Bun.deepEquals(first.input, terminal.op.input, true), "stable transfer input");
      return { started, admitted, post, stored, ...terminal };
    };
    const { started, admitted, post, stored, op, readAt, transport, update } = await run().finally(
      () => {
        if (armed) {
          exec(w, destination, ["nft", "delete", "table", "inet", w.id]);
          check(!exec(w, destination, ["nft", "list", "tables"]).includes(w.id), "fault removed");
          removed = Date.now();
        }
      },
    );
    let fault: Fault | null = null;
    if (abort) {
      check(drain && hit, "observed fault");
      fault = { node: destination, armed, initial, drain, hit, final, removed };
    }
    const after = snapshot(w, id, prod);
    const resources = usage(w);
    await until(
      "post-terminal visits",
      15,
      () => visits(w, i).filter((p) => p.start >= readAt).length >= 4 * width,
    );
    const trace = visits(w, i, true);
    const effect = trace.find(
      (p) =>
        p.status === 200 &&
        p.target === w.ips[abort ? source : destination] &&
        (!fault || p.start > fault.hit.at),
    )?.end;
    check(effect, "observed peer effect");
    const stage: Stage = {
      started,
      post,
      stored,
      before,
      after,
      operation: operationFact(op),
      transport,
      event: update,
      fault,
      trace,
      payload,
      disk,
      peak,
      usage: resources,
      times: timings(started, admitted, readAt, effect, Date.now()),
    };
    const outcome = checkStage(c, stage, i);
    // Keep an independent checkpoint in the peer before either role is reused.
    exec(w, "allowed", ["tee", `/run/visits-${i}/checkpoint`], digest(JSON.stringify(stage)));
    c.stages.push(stage);
    console.log(JSON.stringify({ outcome, ...stage.times, payload, disk, peak, usage: resources }));
  } finally {
    channel.close();
  }
}

test("instance:transfer moves development and production, restoring the drained source on abort", async () => {
  const w = readWorld();
  const file = process.env.WORLD_RECEIPT || "receipt.json";
  let failed_stage = "attest";
  try {
    const identity = attest(w);
    check(
      w.transfer && w.commits && identity.digest === w.attestation_digest,
      "attested transfer world",
    );
    const station = transferApps.map((node) => installedStation(w, node));
    failed_stage = "development setup";
    for (const node of transferApps) await role(w, node, "app-dev");
    const slug = "proof-transfer";
    check(
      api(w, "/projects", "POST", {
        slug,
        type: "laravel-app",
        repository_url: `https://${w.ips.gateway}/origin.git`,
        default_branch: "main",
        root: "public",
      }).status === 201,
      "private project",
    );
    const development = await create(w, "/instances", {
      project: slug,
      node: source,
      name: "default",
      domain: transferDomain(false),
    });
    // Create can leave an active default frozen or stopped. Wake it through
    // the Gateway so the agent restores the web route as well as the guest.
    failed_stage = "development wake";
    const base = "/instances/" + development;
    const wake = await setup(w, base + "/wake");
    const container = awakeSource(development, wake, get(w, base), inventory(w, source, false));
    failed_stage = "development marker";
    putMarker(w, false, container, dataMarker(w.id, development));
    const c: Cycle = {
      chart: chartName,
      world: w.id,
      build_sha: w.build_sha,
      candidates: w.candidates,
      commits: w.commits,
      ips: w.ips,
      station,
      identity,
      development,
      production: 0,
      deploys: [],
      stages: [],
    };
    failed_stage = paths[0];
    await transfer(w, c, 0);
    failed_stage = "convert source";
    await convert(w, source);
    failed_stage = "clone";
    c.production = await create(w, base + "/clone", {
      node: source,
      name: "production",
      domain: transferDomain(true),
    });
    for (const rev of ["A", "B"] as const) {
      failed_stage = "deploy " + rev;
      const commit = c.commits[rev];
      const previous = rev === "A" ? null : name(c.production, c.commits.A);
      if (previous) publish(w, commit);
      const resources = capacity(w, c.production, previous, source);
      preflight(resources, previous);
      const op = await setup(w, `/instances/${c.production}/deploy`, { commit });
      check(
        op.kind === "instance.deploy" &&
          op.input.instance_id === c.production &&
          op.result.live === commit &&
          op.result.old === (previous ? c.commits.A : null),
        "verified deploy " + rev,
      );
      c.deploys.push({ id: op.id, commit, artifact: op.result.artifact, capacity: resources });
    }
    putMarker(w, true, name(c.production, c.commits.B), dataMarker(w.id, c.production));
    failed_stage = "remove development and convert destination";
    await setup(w, base, undefined, "DELETE");
    check(api(w, base).status === 404, "deleted development Instance");
    await convert(w, destination);
    for (const i of [1, 2]) {
      failed_stage = paths[i];
      await transfer(w, c, i);
    }
    failed_stage = "verify";
    const outcomes = evidence(c);
    check(attest(w).digest === identity.digest, "stable builds");
    writeFileSync(file, JSON.stringify({ ...c, outcomes, passed: true }));
  } catch (error) {
    writeFileSync(
      file,
      JSON.stringify({
        chart: chartName,
        passed: false,
        failed_stage,
        outcomes: [],
        exec: error instanceof ExecFailure ? error.fact : undefined,
      }),
    );
    throw error;
  }
}, 3600000);
