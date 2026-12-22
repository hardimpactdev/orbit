import { test, expect } from "bun:test";
import { writeFileSync } from "node:fs";
import { attest, root } from "../lib/world";
import { readWorld, script, until, type World } from "../lib/incus";
import { api, get, subscribe, observe, Events } from "../lib/api";
import { listen, probe } from "../lib/traffic";
import { brokerSample, gatewaySample, health, processSample } from "../lib/probes";
import { timings } from "../lib/evidence";
import {
  agentFact,
  chartName,
  checkGateway,
  checkIdentity,
  checkStage,
  collection,
  firewall,
  firstPort,
  outcomeRows,
  paths,
  releaseFact,
  requireFact,
  ruleFact,
  uuid,
  type Cycle,
  type Stage,
  type Transition,
} from "./release";

const now = () => performance.now();
const operation = (w: World, id: string) => get(w, "/operations/" + id);

async function traffic(w: World, i: number) {
  const port = firstPort + i;
  listen(w, port);
  const listener = probe(w, "app-dev", port).output;
  const before = probe(w, "allowed", port).output;
  requireFact(listener === "connect=0" && before === "connect=124", "blocked live listener");
  const channel = await subscribe(w);
  try {
    requireFact(channel.pong, "subscription PONG");
    const body = {
      action: "allow",
      protocol: "tcp",
      port: String(port),
      source: w.ips.allowed + "/32",
      label: i === 1 ? "sentinel-on-b" : "release-" + i,
    };
    const start = now();
    const { status, data } = api(w, firewall, "POST", body);
    const admitted = now();
    requireFact(status === 202 && uuid.test(data.id), "firewall admission");
    const { id } = data;
    const { op, transport, terminalAt } = await observe(
      id,
      channel.events,
      () => operation(w, id),
      60000,
      10000,
    );
    requireFact(transport === "operation.updated", "WebSocket terminal event");
    const after = probe(w, "allowed", port).output;
    const effect = now();
    const denied = probe(w, "denied", port).output;
    return {
      post: { path: firewall, body, status, id, rule_id: data.input.rule_id },
      operation: agentFact(op),
      pong: channel.pong,
      transport,
      event: channel.events.updates.get(id),
      before,
      after,
      listener,
      denied,
      times: timings(start, admitted, terminalAt, effect, now()),
    };
  } finally {
    channel.close();
  }
}

function readRelease(w: World, post: Transition["post"]) {
  const record = get(w, collection + "/" + post.id);
  return releaseFact(record, operation(w, post.operation));
}

async function sample(w: World, cycle: Cycle, transition?: Transition): Promise<Stage> {
  const i = cycle.stages.length;
  const gateway = gatewaySample(w);
  const broker = brokerSample(w);
  const { version, database_ok, nats_connected } = get(w, "/gateway/status");
  const { current_sha, pause } = get(w, "/gateway/release-automation");
  const prior = cycle.stages.slice(1).map((s) => readRelease(w, s.transition!.post));
  await until("enrolled Agent presence", 90, () => get(w, "/nodes/app-dev").online === true);
  const action = await traffic(w, i);
  const stored = get(w, "/firewall-rules?node=app-dev")[0].rules;
  const actions = [...cycle.stages.map((s) => s.action), action];
  const rules = actions.map(({ post }) => ruleFact(stored.find((r: any) => r.id === post.rule_id)));
  const operations = actions.map(({ post }) => agentFact(operation(w, post.id)));
  const online = get(w, "/nodes/app-dev").online;
  return {
    gateway,
    broker,
    api: { version, database_ok, nats_connected, current_sha },
    pause: i >= 2 && pause ? { reason: pause.reason, record: pause.record } : null,
    agent: processSample(w, "orbit-agent"),
    online,
    transition,
    prior,
    action,
    rules,
    operations,
  };
}

function fault(w: World, cycle: Cycle) {
  const a = root + "/" + cycle.build_sha.slice(0, 12);
  const b = root + "/" + cycle.release.commit.slice(0, 12);
  script(
    w,
    "gateway",
    `
test -d ${b} && test ! -L ${b} || exit 1
test ! -e ${a}/proof.env
set -C
echo 'ORBIT_LISTEN=${w.ips.gateway}:8080' >${b}/proof.env
test ! -e ${a}/proof.env
`,
  );
}

async function change(w: World, cycle: Cycle, i: number) {
  const rollback = i === 2;
  const path = rollback
    ? collection + "/" + cycle.stages[1].transition!.record.previous + "/rollback"
    : collection;
  const body = rollback ? {} : { commit: cycle.release.commit };
  if (i === 3) fault(w, cycle);
  const start = now();
  const { status, data } = api(w, path, "POST", body);
  const admitted = now();
  requireFact(
    status === 202 &&
      Number.isSafeInteger(data.id) &&
      data.id > 0 &&
      uuid.test(data.phases.run.operation_id),
    "release admission",
  );
  const post = { path, body, status, id: data.id, operation: data.phases.run.operation_id };

  // The POST is never retried. Probe independently of the release record,
  // including during the updater's 30-second failed health window.
  const target = rollback ? cycle.build_sha : cycle.release.commit;
  await until("target bridge health", 90, () => health(w, w.ips.gateway).version === target);
  const effect = now();
  const unhealthy = i === 3 ? gatewaySample(w) : undefined;
  if (unhealthy) checkGateway(unhealthy, cycle.release, true);

  // The original socket may disappear during switch-back. Only idempotent
  // reads get a bounded retry. A terminal HTTP read never counts as WSS.
  let record: ReturnType<typeof releaseFact> | undefined;
  await until("release settlement", 120, () => {
    let current;
    try {
      current = get(w, collection + "/" + post.id);
    } catch {
      return false;
    }
    if (!current.finished) return false;
    record = releaseFact(current, operation(w, post.operation));
    return true;
  });
  const terminal = now();
  const transition = {
    post,
    record: record!,
    unhealthy,
    times: timings(start, admitted, terminal, effect, terminal),
  };
  const stage = await sample(w, cycle, transition);
  transition.times.verify_ms = now() - start;
  return stage;
}

test("gateway:release:deploy verifies takeover, rollback and automatic recovery", async () => {
  const w = readWorld();
  const path = process.env.WORLD_RECEIPT || "receipt.json";
  let failed_stage = "baseline";
  try {
    const identity = attest(w);
    requireFact(!!w.release && identity.digest === w.attestation_digest, "managed world");
    const cycle: Cycle = {
      chart: chartName,
      build_sha: w.build_sha,
      release: w.release,
      candidates: w.candidates,
      identity,
      allowed: w.ips.allowed,
      wrong_digest_rejected: false,
      stages: [],
    };
    const live = gatewaySample(w);
    const original = { commit: cycle.build_sha, sha256: cycle.candidates["orbit-gateway"] };
    checkGateway(live, original);
    expect(() => checkGateway(live, { ...original, sha256: cycle.release.sha256 })).toThrow(
      "serving Gateway",
    );
    cycle.wrong_digest_rejected = true;
    checkIdentity(cycle);

    // Keep an explicit broad deny under all four source-specific exceptions.
    const deny = api(w, firewall, "POST", {
      action: "deny",
      port: firstPort + ":" + (firstPort + 3),
      protocol: "tcp",
      source: "any",
    });
    requireFact(deny.status === 202 && uuid.test(deny.data.id), "traffic control admission");
    const { op } = await observe(deny.data.id, new Events(), () => operation(w, deny.data.id));
    requireFact(op.status === "succeeded" && op.result.outcome === "applied", "traffic control");

    for (const [i, name] of ["baseline", ...paths].entries()) {
      failed_stage = name;
      const stage = i === 0 ? await sample(w, cycle) : await change(w, cycle, i);
      checkStage(cycle, stage, i);
      cycle.stages.push(stage);
      console.log(
        JSON.stringify({
          name,
          gateway: stage.gateway.process,
          activation: stage.transition?.unhealthy?.process,
          release: stage.transition?.times,
          agent: stage.action.times,
        }),
      );
    }
    const outcomes = outcomeRows(cycle);
    writeFileSync(path, JSON.stringify({ ...cycle, passed: true, outcomes }, null, 2));
  } catch (error) {
    // No raw exceptions, API payloads, grants or unvalidated observations in artifacts.
    writeFileSync(
      path,
      JSON.stringify({ chart: chartName, passed: false, failed_stage, outcomes: [] }),
    );
    throw error;
  }
}, 720000);
