import { expect } from "bun:test";
import { inventory, snapshots } from "../lib/containers";
import { protect, withCleanup } from "../lib/diagnostics";
import type { Observations } from "../lib/evidence";
import { startPeer, type Sample } from "../lib/https";
import { exec, script, until, type World } from "../lib/incus";
import { inside, instances, production, records } from "../lib/instances";
import { agentPid } from "../lib/lifecycle";
import type { Node } from "../lib/topology";
import { digest, domain, marker, name, type Revision } from "./fixtures";

// Everything about a production Instance around its deploys: the candidate it is cloned from,
// its steps, sources, history and policy, the way back, and a Route that changes its Instance.
// `source` is the Project's default on `dev`. `candidates` makes the production Instance.
export function releases(w: World, observations: Observations, slug: string, source: number, dev: Node, node: Node) {
  const { facts, outcomes } = observations;
  const steps = instances(w, observations);
  const { ok, run, refuse, quiet, show } = steps;
  const commits = w.commits!;
  let id = 0;
  let base = "";

  const visit = () =>
    script(
      w,
      node,
      `curl -sS --noproxy '*' --max-time 5 --cacert /var/lib/orbit/caddy/orbit-ca/root.crt --resolve ${domain}:443:127.0.0.1 -o /run/proof-visit -w '%{http_code} ' https://${domain}/; cat /run/proof-visit`,
    );

  // Production takes a commit, so a candidate with anything else in it is refused, on the Node
  // that holds it and before a visitor could be sent anywhere.
  async function candidates() {
    const path = `/instances/${source}/clone`;
    const clone = (more: object = {}) =>
      run("POST", path, { node, name: "production", domain }, { kind: "instance.clone", seconds: 300, ...more });
    refuse(
      [
        [404, "not_found", "POST", "/instances/999999/clone", { node, name: "production", domain: "missing.test" }],
        [422, "validation.failed", "POST", path, { node, name: "default", domain: "bad-name.test" }],
        [422, "validation.failed", "POST", path, { node, name: "production" }],
        [409, "instance.host_unavailable", "POST", path, { node: dev, name: "production", domain: "wrong-node.test" }],
        // What only a production Instance has.
        [409, "deployment_config.unavailable", "GET", `/instances/${source}/deploy-steps`],
        [409, "deployment_config.unavailable", "GET", `/instances/${source}/deployment-source/head`],
        [409, "instance.rollback_unsupported", "POST", `/instances/${source}/rollback`],
        [404, "not_found", "GET", "/deployments/999999"],
      ],
      () => ok("GET", "/instances").data.length,
    );
    expect(ok("GET", `/instances/${source}/releases`).data).toMatchObject({ releases: [], selected_release: null });
    const { container } = await steps.awake(source);
    inside(w, dev, container, "echo dirty >>/srv/workspace/public/index.php");
    const failed = await clone({ status: "failed", code: "instance.clone_source_dirty" });
    const left = failed.input.instance_id;
    expect(show(left)).toMatchObject({ status: "failed", kind: "production", release: { live: null, old: null } });
    expect(ok("GET", "/routes?instance=" + left).data.filter((r: any) => r.status === "active")).toEqual([]);
    await run("DELETE", "/instances/" + left, undefined, { kind: "instance.destroy", node, seconds: 120 });
    inside(w, dev, container, "cd /srv/workspace; git checkout -q -- public/index.php", { user: "agent" });

    const cloned = await clone();
    id = cloned.input.instance_id;
    base = "/instances/" + id;
    expect(cloned.result).toMatchObject({ candidate_instance_id: source, branch: "main", commit: commits.A });
    expect(show(id)).toMatchObject({ kind: "production", status: "active", domain, candidate_instance_id: source, release: { live: null, old: null } });
    // The Route is there at once and says that nothing is behind it yet.
    expect(visit()).toBe("503 Orbit Route unavailable");
    refuse(
      [
        [409, "instance.production_exists", "POST", path, { node, name: "second", domain: "second.test" }],
        [409, "rollback.release_not_retained", "POST", base + "/rollback"],
      ],
      () => show(id),
    );
    expect(ok("GET", base + "/releases").data).toMatchObject({ releases: [], selected_release: null });
    return id;
  }

  // What a deploy runs, in order, per phase. The commands may hold secrets.
  function deploySteps() {
    const path = base + "/deploy-steps";
    const names = () => ok("GET", path).data.map((s: any) => s.name);
    const secret = "proof-step-" + crypto.randomUUID();
    protect(secret);
    const add = (body: object) => ok("POST", path, body, { status: 201 }).data;
    quiet(() => {
      expect(names()).toEqual([]);
      add({ name: "second", phase: "before_activation", command: "echo " + secret, timeout_seconds: 120 });
      add({ name: "first", phase: "before_activation", before: "second", command: "true" });
      expect(add({ name: "warm", phase: "after_activation", command: "true", required: false })).toMatchObject({ phase: "after_activation", required: false });
      expect(names()).toEqual(["first", "second", "warm"]);
      expect(ok("PATCH", path + "/warm", { required: true, timeout_seconds: 90 }).data).toMatchObject({ required: true, timeout_seconds: 90 });
    });
    refuse(
      [
        [422, "validation.failed", "POST", path, { name: "first", phase: "before_activation", command: "true" }],
        [422, "validation.failed", "POST", path, { name: "slow", phase: "before_activation", command: "true", timeout_seconds: 901 }],
      ],
      () => ok("GET", path).data,
    );
    const stored = records(w, `SELECT command FROM instance_deploy_steps WHERE instance_id = ${id}`);
    expect(stored).toHaveLength(3);
    for (const { command } of stored) expect(command).not.toContain(secret);
    for (const step of ["first", "second", "warm"]) ok("DELETE", `${path}/${step}`);
    expect(names()).toEqual([]);
  }

  // Where the next release comes from. The Gateway reads that from GitHub's own API, which knows
  // nothing of this origin, and says so instead of guessing.
  function sources() {
    const path = base + "/deployment-source";
    quiet(() => expect(ok("GET", `${path}/checks?commit=${commits.A}`).data).toEqual({ gate: null, checks: [] }));
    refuse(
      [
        [502, "source.head_unavailable", "GET", path + "/head"],
        [422, "validation.failed", "GET", path + "/commits?base=not-a-sha"],
        [422, "validation.failed", "GET", path + "/checks?commit=not-a-sha"],
        [409, "instance.auto_deploy_gate_unreadable", "GET", `${path}/commits?base=${commits.A}`],
      ],
      () => show(id),
    );
  }

  const auto = (of: number, action: "enable" | "disable") => ok("POST", `/instances/${of}/auto-deploy/${action}`).data;
  // Who may take new commits by itself: production, and a Project's default, but not a copy.
  async function policies() {
    const policy = (of: number, merge_check: string | null) => ok("PUT", `/instances/${of}/auto-deploy/policy`, { merge_check }).data.auto_deploy;
    const copy = await steps.create(slug, "feat-policy");
    const mine = `/instances/${copy.id}/auto-deploy`;
    refuse(
      [
        [409, "deployment_config.unavailable", "PUT", mine + "/policy", { merge_check: "Required checks" }],
        [409, "deployment_config.unavailable", "POST", mine + "/enable"],
        [409, "deployment_config.unavailable", "POST", mine + "/disable"],
        [422, "validation.failed", "PUT", base + "/auto-deploy/policy", { merge_check: "" }],
      ],
      () => [show(copy.id).auto_deploy, show(id).auto_deploy],
    );
    for (const of of [source, id]) {
      // A gate is read from GitHub, so a Project of another origin cannot name one.
      refuse(
        [[409, "instance.auto_deploy_gate_unreadable", "PUT", `/instances/${of}/auto-deploy/policy`, { merge_check: "Required checks" }]],
        () => show(of).auto_deploy,
      );
      expect(policy(of, null)).toMatchObject({ enabled: false, merge_check: null });
      const on = auto(of, "enable");
      expect(on.auto_deploy).toMatchObject({ enabled: true, merge_check: null });
      expect(on.warning).toContain("merge check");
      expect(auto(of, "disable").auto_deploy.enabled).toBe(false);
    }
    await steps.destroy(copy.id);
  }

  // Every probe the application saw: straight from the Node, or through its web server.
  const probes = (rev: Revision) =>
    inside(w, node, show(id).container, "cat /srv/shared/storage/proof-up", { project: production })
      .split("\n")
      .filter((line) => line.startsWith(rev + " "))
      .map((line) => line.slice(2));
  // One good answer does not count after a bad one. It takes three in a row, and only then does
  // a request come through the web server.
  function readiness() {
    const seen = probes("B");
    facts.push({ probes: seen, refused: probes("F") });
    expect(seen.slice(0, 5)).toEqual(["direct 200", "direct 500", "direct 200", "direct 200", "direct 200"]);
    expect(seen.findIndex((line) => line.startsWith("public"))).toBeGreaterThanOrEqual(5);
    expect(new Set(probes("F"))).toEqual(new Set(["direct 500"]));
  }

  const selected = () => {
    const { release, container, address } = show(id);
    return { live: release.live, old: release.old, container, address };
  };

  async function refusedDeploys() {
    const release = (commit: string, code: string) =>
      run("POST", base + "/deploy", { commit }, { kind: "instance.deploy", node, seconds: 300, status: "failed", code });
    const before = selected();
    expect([before.live, before.old]).toEqual([commits.D, commits.C]);
    for (const commit of [commits.D, commits.C]) await release(commit, "deployment.selection_invalid");
    expect(selected()).toEqual(before);
    ok("POST", base + "/deploy-steps", { name: "breaks", phase: "before_activation", command: "echo deliberate >&2; exit 42", timeout_seconds: 30 }, { status: 201 });
    const failed = await release(commits.B, "deployment.step_failed");
    expect(failed.error).toContain("breaks");
    expect(selected()).toEqual(before);
    ok("DELETE", base + "/deploy-steps/breaks");
    // Nothing of a release that never served stays, and its build waits for the next one.
    const list = inventory(w, node, true);
    expect(list.some((c) => c.name === name(id, commits.B))).toBe(false);
    expect(["Stopped", "Frozen"]).toContain(list.find((c) => c.name === "prepare-instance-" + id)!.status);
    expect(snapshots(w, node, id)).toHaveLength(0);

    const history = ok("GET", base + "/deployments").data;
    expect(history.map((d: any) => [d.status, d.error_code])).toEqual([
      ["failed", "deployment.step_failed"],
      ["failed", "deployment.selection_invalid"],
      ["failed", "deployment.selection_invalid"],
      ["succeeded", null],
      ["failed", "deployment.step_failed"],
      ["succeeded", null],
      ["failed", "deployment.not_ready"],
      ["succeeded", null],
    ]);
    for (const listed of history) {
      const shown = ok("GET", "/deployments/" + listed.id).data;
      expect(shown).toMatchObject({ id: listed.id, instance_id: id, status: listed.status, commit: listed.commit, error_code: listed.error_code, triggered_by: "manual" });
      expect(Array.isArray(shown.events)).toBe(true);
    }
  }

  // Read a visitor's trace: no request may have failed, and the pages came in this order.
  function continuous(trace: Sample[], pages: string[]) {
    const seen: string[] = [];
    for (const p of trace) {
      expect([p.exit, p.status]).toEqual([0, 200]);
      if (seen.at(-1) !== p.body_sha256) seen.push(p.body_sha256);
    }
    expect(seen).toEqual(pages);
  }
  async function watched(host: string, on: Node, run: number, work: (loop: ReturnType<typeof startPeer>) => Promise<void>) {
    const loop = startPeer(w, host, [on], ["/"], run, facts, { pause: 0.05 });
    let trace: Sample[] = [];
    await withCleanup(() => work(loop), () => (trace = loop.stop()));
    return trace;
  }

  // Back to the release that waits, and forward again, under a visitor who never stops.
  async function rollbacks() {
    expect(auto(id, "enable").auto_deploy.enabled).toBe(true);
    const trace = await watched(domain, node, 1, async (loop) => {
      await until("baseline HTTPS", 15, () => loop.samples().length > 0);
      for (const [from, to] of [["D", "C"], ["C", "D"]] as const) {
        const op = await run("POST", base + "/rollback", undefined, { kind: "instance.rollback", node, seconds: 180 });
        const ended = Date.now();
        expect(op.result).toMatchObject({ action: "rollback", live: commits[to], old: commits[from] });
        const now = selected();
        expect([now.live, now.old]).toEqual([commits[to], commits[from]]);
        const list = inventory(w, node, true);
        expect(list.find((c) => c.name === now.container)).toMatchObject({ status: "Running", autostart: "true", address: now.address });
        expect(list.find((c) => c.name === name(id, commits[from]))).toMatchObject({ status: "Stopped", autostart: "false" });
        await until("HTTPS after the rollback", 15, () => loop.samples().some((p) => p.start >= ended));
        const [last] = ok("GET", base + "/deployments").data;
        expect(last).toMatchObject({ kind: "rollback", status: "succeeded", from_commit: commits[from], commit: commits[to] });
        // Automatic deployment waits from here on, until somebody enables it again.
        expect(show(id).auto_deploy.resumed_after).toBeLessThan(last.id);
        expect(auto(id, "enable").auto_deploy.resumed_after).toBe(last.id);
      }
    });
    expect(auto(id, "disable").auto_deploy.enabled).toBe(false);
    continuous(trace, (["D", "C", "D"] as const).map((rev) => marker(w, rev)));
    outcomes.push({ id: "rollback", lane: "A", status: "succeeded", code: "no_request_failed" });
  }

  // A Route moves only away from an Instance that is no longer active. A Node that is gone for a
  // moment while its Instance is destroyed leaves exactly that: the Instance failed, its
  // container and its Route untouched.
  async function targets() {
    const host = "proof-target.test";
    const page = (instance: any, body: string) =>
      inside(w, dev, instance.container, `echo '<?php header("Cache-Control: no-store"); echo "${body}";' >/srv/workspace/public/index.php`, { user: "agent" });
    const first = await steps.create(slug, "feat-first", { domain: host });
    const second = await steps.create(slug, "feat-second");
    page(first, "first");
    page(second, "second");
    const [route] = ok("GET", "/routes?instance=" + first.id).data;
    const path = `/routes/${route.id}/target`;
    refuse([[409, "route.target_conflict", "PUT", path, { instance_id: second.id }]], () => ok("GET", "/routes/" + route.id).data);

    const vacate = async (instance: any) => {
      const pid = agentPid(w, dev);
      script(w, dev, `kill -STOP ${pid}`);
      try {
        // A Node is offline ten seconds after its connection closed. A stopped Agent keeps its
        // own open, so the Gateway's end goes.
        script(w, "gateway", `ss -K state established src ${w.ips.gateway}:4222 dst ${w.ips[dev]} >/dev/null`);
        await steps.online(dev, false, 40);
        const op = await steps.wait(steps.admit("DELETE", "/instances/" + instance.id, undefined, { kind: "instance.destroy" }).id, 60);
        expect(op.status).toBe("failed");
      } finally {
        script(w, dev, `kill -CONT ${pid}`);
      }
      await steps.online(dev);
      expect(show(instance.id).status).toBe("failed");
      expect(ok("GET", "/routes/" + route.id).data).toMatchObject({ status: "active", instance_id: instance.id });
    };
    const move = async (to: any) => {
      const op = await run("PUT", path, { instance_id: to.id }, { kind: "route.target_set", node: dev, seconds: 60 });
      expect(op.result).toMatchObject({ route_id: route.id, changed: true });
      expect(ok("GET", "/routes/" + route.id).data).toMatchObject({ id: route.id, domain: host, instance_id: to.id, status: "active" });
    };
    const trace = await watched(host, dev, 2, async (loop) => {
      const served = (body: string) => until("HTTPS from " + body, 15, () => loop.samples().at(-1)?.body_sha256 === digest(body));
      await served("first");
      await vacate(first);
      await move(second);
      await served("second");
      // What is left of the first one goes without taking the Route along. Built again, it gets
      // the Route back.
      await steps.destroy(first.id);
      expect(ok("GET", "/routes/" + route.id).data).toMatchObject({ status: "active", instance_id: second.id });
      const back = await steps.create(slug, "feat-first");
      page(back, "first");
      await vacate(second);
      await move(back);
      await served("first");
    });
    // The Route switches first. The Instance then learns its new address, and that restarts its
    // web server: for a moment, and only right after a switch, visitors get a 502.
    const pages = trace.filter((p) => p.status === 200);
    continuous(pages, ["first", "second", "first"].map(digest));
    const switches = pages.filter((p, i) => i && p.body_sha256 !== pages[i - 1].body_sha256).map((p) => p.start);
    const missed = trace.filter((p) => p.status !== 200);
    facts.push({ switches, missed: missed.map((p) => ({ status: p.status, after: Math.round(p.start - switches.findLast((at) => at <= p.start)!) })) });
    for (const p of missed) {
      expect([p.exit, p.status]).toEqual([0, 502]);
      expect(switches.some((at) => p.start >= at && p.end <= at + 2000)).toBe(true);
    }
    outcomes.push({ id: "route-target", lane: "N", status: "active", code: "moved_and_returned" });
  }

  return { candidates, deploySteps, sources, policies, readiness, refusedDeploys, rollbacks, targets };
}
