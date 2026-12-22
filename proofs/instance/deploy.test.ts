import { test } from "bun:test";
import { writeFileSync } from "node:fs";
import { api, Events, get, observe, subscribe } from "../lib/api";
import { installedStation, publish, revisions, type Revision } from "../lib/apps";
import { backend, capacity, containers, snapshots } from "../lib/containers";
import { timings } from "../lib/evidence";
import { domain, samples, startPeer, stopPeer } from "../lib/https";
import { readWorld, until, type World } from "../lib/incus";
import { attest } from "../lib/world";
import {
  chartName,
  check,
  checkStage,
  evidence,
  marker,
  name,
  operationFact,
  preflight,
  records,
  successful,
  uuid,
  type Cycle,
  type Stage,
} from "./evidence";

async function create(w: World, path: string, body: object) {
  const { status, data } = api(w, path, "POST", body);
  check(status === 202 && uuid.test(data.id), "Instance admission");
  const read = () => get(w, "/operations/" + data.id);
  const { op } = await observe(data.id, new Events(), read, 600000, 0);
  const id = op.input.instance_id;
  check(
    op.status === "succeeded" &&
      Number.isSafeInteger(id) &&
      id > 0 &&
      get(w, "/instances/" + id).status === "active",
    "Instance setup",
  );
  return id;
}

function hook(w: World, base: string, rev: Revision) {
  if (rev !== "C" && rev !== "D") return null;
  const path = base + "/deploy-steps";
  const { status, data } =
    rev === "C"
      ? api(w, path, "POST", {
          name: "post-check",
          phase: "after_activation",
          command: "exit 42",
          required: true,
        })
      : api(w, path + "/post-check", "PATCH", { required: false });
  check(status === (rev === "C" ? 201 : 200), "hook admission");
  return {
    name: data.name,
    phase: data.phase,
    required: data.required,
    exits42: data.command === "exit 42",
  };
}

async function deploy(
  w: World,
  cycle: Pick<Cycle, "instance" | "commits" | "stages">,
  revision: Revision,
): Promise<Stage> {
  const id = cycle.instance;
  const base = "/instances/" + id;
  const path = base + "/deploy";
  const commit = cycle.commits[revision];
  const step = hook(w, base, revision);
  if (revision !== "A") publish(w, commit);
  const previous = cycle.stages.at(-1)?.active.name ?? null;
  const resources = capacity(w, id, previous);
  preflight(resources, previous);
  const channel = await subscribe(w);
  try {
    check(channel.pong, "public subscription");
    const started = Date.now();
    const { status, data } = api(w, path, "POST", { commit });
    const admitted = Date.now();
    check(status === 202 && uuid.test(data.id), "deploy admission");
    const post = {
      path,
      status,
      id: data.id,
      commit: data.input.commit,
      instance_id: data.input.instance_id,
    };
    const read = () => get(w, "/operations/" + post.id);
    // Always read stored state first. A terminal event only wakes the readback.
    const first = read();
    const stored = { id: first.id, status: first.status };
    check(stored.id === post.id && ["running", "queued"].includes(stored.status), "stored Operation");
    let candidate: Stage["candidate"] = null;
    const { op, transport } = await observe(
      post.id,
      channel.events,
      () => {
        const current = read();
        if (revision === "F" && !candidate && current.status === "running") {
          const c = containers(w).find((c) => c.name === name(id, commit));
          if (c?.status === "Running" && c.address) {
            // Incus reports Running before FrankenPHP starts. Retain the actual
            // failing HTTP response, never infer readiness from container state.
            try {
              const response = backend(w, c, "/up");
              if (response.status_code === 500) candidate = response;
            } catch {
              /* still booting, bounded by the Operation deadline */
            }
          }
        }
        return current;
      },
      420000,
    );
    const terminal = Date.now();
    const facts = records(
      get(w, base),
      get(w, base + "/releases"),
      get(w, base + "/deployments")[0],
      get(w, "/routes?instance=" + id),
    );
    const list = containers(w);
    const serving = list.find((c) => c.name === facts.instance.container);
    check(serving, "recorded container present");
    const active = backend(w, serving, "/");
    const seals = snapshots(w, id);
    let effect = active.at;
    if (revision !== "A") {
      const target = marker(w.id, revision === "F" ? "A" : revision);
      await until("sustained HTTPS after terminal", 10, () => {
        const trace = samples(w, "trace");
        const tail = trace.slice(-5);
        if (revision !== "F") effect = trace.find((p) => p.body_sha256 === target)?.end ?? 0;
        return (
          tail.length === 5 &&
          tail.every((p) => p.start >= terminal && successful(p) && p.body_sha256 === target)
        );
      });
    }
    if (revision === "F") {
      check(candidate, "observed F before cleanup");
      effect = (candidate as ReturnType<typeof backend>).at;
    }
    return {
      revision,
      started,
      post,
      stored,
      operation: operationFact(op),
      transport,
      event: channel.events.updates.get(post.id),
      hook: step,
      capacity: resources,
      active,
      candidate,
      containers: list,
      snapshots: seals,
      records: facts,
      times: timings(started, admitted, terminal, effect, Date.now()),
    };
  } finally {
    channel.close();
  }
}

test("instance:deploy serves only verified releases across readiness and activation failures", async () => {
  const w = readWorld();
  const path = process.env.WORLD_RECEIPT || "receipt.json";
  let failed_stage = "attestation";
  try {
    const identity = attest(w);
    check(w.deploy && w.commits && identity.digest === w.attestation_digest, "deploy world");
    failed_stage = "project";
    const slug = "proof-release";
    const project = api(w, "/projects", "POST", {
      slug,
      type: "laravel-app",
      repository_url: `https://${w.ips.gateway}/origin.git`,
      default_branch: "main",
      root: "public",
    });
    check(project.status === 201, "Project admission");
    failed_stage = "default";
    const dev = await create(w, "/instances", { project: slug, node: "app-dev", name: "default" });
    failed_stage = "production";
    const instance = await create(w, `/instances/${dev}/clone`, {
      node: "app-prod",
      name: "production",
      domain,
    });
    const cycle: Omit<Cycle, "broken" | "trace"> = {
      chart: chartName,
      world: w.id,
      build_sha: w.build_sha,
      candidates: w.candidates,
      commits: w.commits,
      identity,
      station: installedStation(w),
      instance,
      peer: w.ips.allowed,
      prod: w.ips["app-prod"],
      stages: [],
    };
    let broken;
    for (const [i, revision] of revisions.entries()) {
      failed_stage = revision;
      const stage = await deploy(w, cycle, revision);
      checkStage(cycle, stage, i);
      cycle.stages.push(stage);
      console.log(
        JSON.stringify({ revision, operation: stage.post.id, ...stage.times, capacity: stage.capacity }),
      );
      if (revision === "A") {
        failed_stage = "peer";
        startPeer(w);
        [broken] = samples(w, "broken");
        check(broken && !successful(broken) && broken.exit === 7, "negative control");
        await until("HTTPS baseline", 10, () => {
          const trace = samples(w, "trace");
          check(
            trace.every((p) => successful(p) && p.body_sha256 === marker(w.id, "A")),
            "baseline A",
          );
          return trace.length >= 5;
        });
      }
    }
    failed_stage = "continuity";
    check(broken, "negative control");
    const complete = { ...cycle, trace: stopPeer(w), broken };
    const result = evidence(complete);
    check(attest(w).digest === identity.digest, "stable running builds");
    console.log(JSON.stringify(result));
    writeFileSync(path, JSON.stringify({ ...complete, ...result, passed: true }));
  } catch (error) {
    writeFileSync(path, JSON.stringify({ chart: chartName, passed: false, failed_stage, outcomes: [] }));
    throw error;
  }
}, 2400000);
