import { expect } from "bun:test";
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { request, tool } from "../lib/api";
import { matches } from "../lib/evidence";
import { ask, daemon, fixture, fixtures } from "../lib/fixture";
import { exec, until, type Guest, type World } from "../lib/incus";
import { records, type instances } from "../lib/instances";
import { brief, objective } from "../lib/tasks";

type Steps = ReturnType<typeof instances>;
type Refusal = Parameters<Steps["refuse"]>[0][number];
// What a task says about itself before anything runs it, and what each command refuses then.
export async function taskRecords(w: World, steps: Steps, project: any) {
  const { ok, run, refuse, quiet } = steps;
  const draft = (title: string, more: object = {}) => ok("POST", "/tasks", { project_id: project.id, title, brief: "Draft.", objectives: [objective], ...more }, { status: 201 }).data;
  const show = (id: number) => ok("GET", "/tasks/" + id).data;
  const cancel = (id: number) => run("POST", `/tasks/${id}/cancel`, undefined, { kind: "tasks.cancel" });
  const invalid = (method: string, path: string, body?: object): Refusal => [422, "validation_failed", method, path, body];
  const uuid = "7d1c0f5e-2b4a-4c6e-9f3d-8a2b1c4d5e6f";

  const first = draft("Proof draft");
  const at = "/tasks/" + first.id;
  matches(first, { number: 1, status: "backlog", project: { id: project.id } });
  quiet(() => {
    const [row] = ok("GET", `/tasks?project_id=${project.id}`).data;
    matches(row, { id: first.id, objective_counts: { checked: 0, total: 1 }, link: expect.stringContaining(`(orbit://task/${first.id})`), last_activity_at: expect.any(String) });
    const summary = ok("GET", `/tasks?project_id=${project.id}&view=summary&lane=open&limit=1`);
    expect(summary.data[0]).toMatchObject({ id: first.id, todo_since: null, merged_at: null, pull_request: null });
    expect(show(first.id)).toMatchObject({ todo_readiness: { ready: false }, hub: { instance_state: "unassigned", instance_id: null, available_actions: ["cancel"] } });
    expect(ok("GET", at + "/agents").data).toEqual([]);
    expect(ok("PATCH", at, { title: "Proof draft again" }).data.title).toBe("Proof draft again");
  });
  // A retry of one submission is one task, however often it comes.
  const submission = { submission_id: uuid, base_ref: "main", base_commit: "0123456789abcdef0123456789abcdef01234567", source_link: "conn:thread/proof-draft" };
  const kept = draft("Proof submission", submission);
  expect(draft("Proof submission", submission).id).toBe(kept.id);
  expect(show(kept.id)).toMatchObject({ provenance: { base_ref: "main", source_link: "conn:thread/proof-draft" }, start_requested_at: null });
  const asked = draft("Proof submission", { ...submission, start: true });
  expect([asked.id, asked.status, typeof asked.start_requested_at]).toEqual([kept.id, "backlog", "string"]);
  expect(draft("Proof submission", submission).start_requested_at).toBe(asked.start_requested_at);

  const correction = { head_sha: "0".repeat(40), feedback: "Fix it", request_id: uuid };
  const wake = { request_id: uuid, instance_id: 1 };
  const model = { provider_instance_id: "claudeAgent", model: "claude-opus-5-5", expected_revision: 0 };
  const body = { project_id: project.id, title: "Refused", brief: "Draft.", objectives: [objective] };
  refuse(
    [
      [409, "tasks.not_ready", "POST", at + "/start"],
      [409, "tasks.not_completable", "POST", at + "/complete"],
      [409, "tasks.not_completable", "POST", at + "/complete", { force: true }],
      [409, "tasks.not_ready", "DELETE", at],
      [409, "tasks.not_archivable", "POST", at + "/archive"],
      [409, "tasks.instance_unavailable", "POST", at + "/wake", wake],
      [409, "tasks.not_correctable", "POST", at + "/request-changes", correction],
      [422, "tasks.head_sha_required", "POST", at + "/request-changes", { feedback: "Fix it", request_id: uuid, review_approval_id: "x" }],
      [409, "tasks.merge_round_unavailable", "POST", at + "/resolve-conflicts"],
      [409, "tasks.submission_conflict", "POST", "/tasks", { ...body, submission_id: uuid }],
      [422, "tasks.repository_mismatch", "POST", "/tasks", { ...body, repo: "proof-elsewhere/not-this-project" }],
      invalid("POST", "/tasks", { ...body, objectives: [] }),
      invalid("POST", "/tasks", { ...body, start: true }),
      invalid("POST", "/tasks", { parent_id: first.id, title: "Child", brief: "Draft." }),
      invalid("PATCH", at, { blocked_by: [first.id] }),
      invalid("PATCH", at, { blocked_by: [999999999] }),
      invalid("GET", "/tasks?status=backlog&lane=open"),
      invalid("POST", at + "/wake", { ...wake, request_id: "not-a-uuid" }),
      invalid("PUT", at + "/models/planner", model),
      invalid("PUT", at + "/models/implementer", { ...model, expected_revision: -1 }),
      invalid("PUT", at + "/models/implementer", { ...model, provider_instance_id: "-bad" }),
      invalid("GET", at + "/history?limit=21"),
      invalid("GET", at + "/history?cursor=zz"),
      ...["", "/history"].map((path): Refusal => [404, "not_found", "GET", "/tasks/999999999" + path]),
      ...([["wake", wake], ["request-changes", correction], ["resolve-conflicts", undefined]] as const).map(([action, body]): Refusal => [404, "not_found", "POST", `/tasks/999999999/${action}`, body]),
    ],
    () => [show(first.id), show(kept.id)].map(({ updated_at, status, title, blocked_by }) => ({ updated_at, status, title, blocked_by })),
  );

  // An agent asks for the same things as tools, and is refused the same way.
  quiet(() => {
    expect(tool(w, "task-show", { task: first.id }).data.hub).toMatchObject({ instance_state: "unassigned", instance_id: null });
    expect(tool(w, "task-history", { task: first.id, limit: 20 }).data).toMatchObject({ task_id: first.id, attempts: [] });
    for (const [name, args, code] of [
      ["task-wake", { task: first.id, ...wake }, "tasks.instance_unavailable"],
      ["task-wake", { task: first.id, ...wake, request_id: "not-a-uuid" }, "validation_failed"],
      ["task-request-changes", { task: first.id, ...correction }, "tasks.not_correctable"],
      ["task-resolve-conflicts", { task: first.id }, "tasks.merge_round_unavailable"],
      ["task-resolve-conflicts", { task: 999999999 }, "not_found"],
    ] as const)
      expect({ name, ...tool(w, name, args) }).toMatchObject({ name, failed: true, code });
  });

  // A verdict belongs to one version of the brief.
  const reviewed = draft("Proof reviewed brief", { brief: brief("It is broken.") });
  const review = (version: number, verdict: string, more: object = {}) => [`/tasks/${reviewed.id}/brief-reviews`, { version, verdict, reviewer: "proof-reviewer", ...more }] as const;
  quiet(() => {
    expect(ok("PATCH", "/tasks/" + reviewed.id, { objectives: [objective, { id: "look", position: 2, title: "Review", verify_note: "Reads well." }] }).data.brief_review).toMatchObject({ version: 2, state: "pending" });
    expect(ok("POST", ...review(2, "changes_requested", { findings: "Name the file." })).data.brief_review.state).toBe("changes_requested");
  });
  refuse([
    [409, "tasks.brief_review_stale", "POST", ...review(1, "approved")],
    [422, "validation_failed", "POST", ...review(2, "changes_requested")],
    [422, "validation_failed", "POST", ...review(2, "approved", { reviewer: "system:create_ready" })],
    [422, "tasks.brief_invalid", "PATCH", "/tasks/" + reviewed.id, { brief: "Draft.", status: "todo" }],
  ]);
  expect(ok("POST", ...review(2, "approved")).data.brief_review.state).toBe("approved");
  // A blocked task is ready and still waits, for the one it names.
  const blocked = ok("PATCH", "/tasks/" + reviewed.id, { status: "todo", blocked_by: [first.id] }).data;
  expect(blocked).toMatchObject({ status: "todo", start_waiting: { code: "tasks.blocked" } });
  expect(ok("DELETE", "/tasks/" + reviewed.id).data.blocked_by[0].id).toBe(first.id);

  // An ended task answers its reads, and is archived once.
  await cancel(kept.id);
  await cancel(first.id);
  const done = `/tasks?project_id=${project.id}&lane=done&limit=1`;
  const latest = ok("GET", done + "&view=summary");
  expect(latest.data[0].id).toBe(first.id);
  expect(latest.meta.next_cursor).toBeString();
  expect(ok("GET", done + "&cursor=" + latest.meta.next_cursor).data[0].id).toBe(kept.id);
  expect(show(first.id)).toMatchObject({ status: "cancelled", archived_at: null, hub: { instance_state: "unknown", available_actions: [] } });
  const { archived_at } = ok("POST", at + "/archive").data;
  expect(archived_at).toBeString();
  expect(ok("POST", at + "/archive").data.archived_at).toBe(archived_at);
  expect(tool(w, "task-archive", { task: first.id }).data.archived_at).toBe(archived_at);
  expect(ok("GET", at + "/history")).toMatchObject({ data: { task_id: first.id, attempts: [], archived_at: expect.any(String) }, meta: { next_cursor: null } });
  refuse([[409, "tasks.ended", "PUT", at + "/models/implementer", model]]);
}

// Settings a task is run with, beside the task itself.
export async function taskSettings(w: World, steps: Steps, project: string) {
  const { ok, run, refuse, quiet } = steps;
  quiet(() => {
    const set = (body: object) => ok("PATCH", "/task-models", body).data;
    const codex = { provider_instance_id: "codex", model: "gpt-6.3-astra", effort: "medium" };
    expect(ok("GET", "/task-models").data).toMatchObject({ implementer: { source: "default" }, reviewer: { source: "default" } });
    expect(set({ implementer: codex })).toMatchObject({ implementer: { source: "hub", model: codex.model }, reviewer: { source: "default" } });
    refuse([[422, "validation_failed", "PATCH", "/task-models", { implementer: null, reviewer: { ...codex, model: "bad model" } }]], () => ok("GET", "/task-models").data);
    expect(set({ implementer: null }).implementer.source).toBe("default");
    const price = { model: "proof-model", effective_from: "2026-01-01T00:00:00Z", input: 3, cached_input: 0.3, cache_creation: 3.75, output: 15 };
    expect(ok("POST", "/model-prices", price, { status: 201 }).data).toMatchObject({ model: "proof-model", input: 3 });
    expect(ok("GET", "/model-prices?model=proof-model").data).toHaveLength(1);
    refuse([[409, "model_price.exists", "POST", "/model-prices", price], [422, "validation_failed", "POST", "/model-prices", { ...price, model: "proof-bad", input: -1 }]]);

    // The steps of a development deploy, in the order they run.
    const steps = `/projects/${project}/dev-deploy-steps`;
    const add = (body: object) => ok("POST", steps, body, { status: 201 }).data;
    expect(add({ name: "build", command: "true", inputs: ["package-lock.json"] })).toMatchObject({ name: "build", timeout_seconds: 300, required: true, inputs: ["package-lock.json"] });
    add({ name: "deps", command: "true", before: "build" });
    const names = () => ok("GET", steps).data.map((step: any) => step.name);
    expect(names()).toEqual(["deps", "build"]);
    expect(ok("PATCH", steps + "/build", { timeout_seconds: 900, required: false, inputs: null }).data).toMatchObject({ timeout_seconds: 900, required: false, inputs: [] });
    refuse(
      [
        [422, "validation.failed", "PATCH", steps + "/build", {}],
        [422, "validation.failed", "POST", steps, { name: "BAD NAME", command: "true" }],
        [422, "validation.failed", "POST", steps, { name: "empty", command: "" }],
        [404, "development_deploy_step.not_found", "PATCH", steps + "/no-such-step", { timeout_seconds: 60 }],
        [404, "development_deploy_step.not_found", "DELETE", steps + "/no-such-step"],
        [404, "not_found", "GET", "/projects/no-such-project/dev-deploy-steps"],
        [404, "not_found", "POST", "/projects/no-such-project/dev-deploy-steps", { name: "build", command: "true" }],
      ],
      names,
    );
    for (const name of ["build", "deps"]) expect(ok("DELETE", `${steps}/${name}`).data.name).toBe(name);
    expect(names()).toEqual([]);
  });

  // The runners' places, the Tasks report and what it says about packages it cannot read.
  const reconcile = (projects: (number | null)[]) => run("PUT", "/ci/runners/dev", { projects }, { kind: "ci.runners_reconcile" });
  await reconcile([null]);
  expect(ok("GET", "/ci/runners").data).toEqual([expect.objectContaining({ node: "dev", place: 1, runner: null })]);
  refuse(
    [
      [422, "validation.failed", "PUT", "/ci/runners/dev", { projects: [0] }],
      [404, "not_found", "PUT", "/ci/runners/no-such-node", { projects: [] }],
      [422, "validation_failed", "GET", "/task-insights?period=2h"],
      [422, "validation_failed", "GET", "/task-insights?project_id=0"],
      [404, "project.not_found", "GET", "/projects/no-such-project/dependencies"],
      [404, "instance.not_found", "GET", "/instances/999999/dependencies"],
    ],
    () => ok("GET", "/ci/runners").data,
  );
  await reconcile([]);
  expect(ok("GET", "/ci/runners").data).toEqual([]);
  // The node that runs Metrics computes the report and what Prometheus scrapes. Without one there is no answer, and no empty one either.
  const report = () => {
    const { status, text } = request(w, "/task-insights?period=1h");
    const { data, error } = JSON.parse(text);
    return { status, data, code: error?.code, reason: error?.details?.reason };
  };
  expect(report()).toEqual({ status: 503, data: undefined, code: "task_insights.unavailable", reason: "metrics_missing" });
  ok("POST", "/extensions/metrics/enable");
  const scrape = () => request(w, "/metrics/task-insights");
  expect(scrape().status).toBe(503);
  await run("POST", "/metrics", { node: "dev" }, { kind: "metrics.enable", seconds: 240 });
  await until("the Metrics node's copy of the task facts", 90, () => report().status === 200);
  expect(scrape().status).toBe(200);
  for (const [period, hours] of [["1h", 12], ["3h", 12], ["6h", 24], ["12h", 24]] as const)
    expect(ok("GET", "/task-insights?period=" + period).data).toMatchObject({ period, daily: [], hourly: { length: hours } });
  const month = ok("GET", "/task-insights?period=30d").data;
  expect(month).toMatchObject({ period: "30d", hourly: [] });
  for (const numbers of [month.current, month.previous, ...month.daily])
    for (const wait of ["unblocked_queue_wait_ms", "blocked_by_wait_ms"]) expect(numbers).toHaveProperty(wait);
}

// A GitHub App against recorded answers: how one is made, what its webhook believes, and what it leaves.
export async function githubApp(w: World, steps: Steps) {
  const { ok, call, refuse, quiet } = steps;
  const app = "/github/app", hook = "/github/webhook";
  const secret = /^WEBHOOK_SECRET = '([^']+)'$/m.exec(readFileSync("proofs/fixtures/github_app.py", "utf8"))![1];
  const pem = readFileSync("crates/hub-test-support/fixtures/test_app_key.pem", "utf8");
  const keyFile = `${fixtures}/app.pem`;
  const server = fixture(w, "gateway", "github_app.py");
  exec(w, "gateway", ["tee", keyFile], pem);
  daemon(w, "gateway", "proof-github", 8099, `python3 -I ${server} 8099 ${keyFile}`);
  const seen = () => ask(w, "gateway", "http://127.0.0.1:8099/__stub/seen") as { hits: Record<string, number>; issuers: string[]; heads: string[] };
  const safe = (text: string) => {
    expect(text).not.toContain(secret);
    expect(text).not.toContain("PRIVATE KEY");
    expect(text).not.toContain(pem.slice(40, 80));
  };
  // Whoever sends a webhook is nobody the Hub knows. Only the signature speaks for it.
  const outside: Guest = "denied";
  const deliver = (event: string, body: object, { delivery, signature = "valid" }: { delivery?: string; signature?: "valid" | "none" | "other" } = {}) => {
    const raw = JSON.stringify(body);
    const digest = createHmac("sha256", secret).update(signature === "other" ? "{}" : raw).digest("hex");
    const headers = ["Content-Type: application/json", "X-GitHub-Event: " + event, ...(delivery ? ["X-GitHub-Delivery: " + delivery] : []), ...(signature === "none" ? [] : ["X-Hub-Signature-256: sha256=" + digest])];
    const { status, data, code } = call("POST", hook, raw, { as: outside, headers });
    return [status, code ?? data.handled];
  };

  refuse([
    [404, "github.app_missing", "GET", app],
    [404, "github.app_missing", "POST", app + "/sync"],
    [404, "github.app_missing", "DELETE", app],
    [404, "github.webhook_unconfigured", "POST", hook, { zen: "proof" }],
    [422, "validation.failed", "POST", app + "/install", { name: "-invalid-", hub_url: "https://gateway.test" }],
    [422, "validation.failed", "POST", app + "/adopt", { app_id: 77, private_key: "not-a-pem-key" }],
    [403, "peer.identity_unknown", "GET", app, undefined, { as: outside }],
  ]);
  quiet(() => {
    const install = ok("POST", app + "/install", { name: "Orbit Fixture", owner: "acme", hub_url: w.WORLD_API_URL.replace("/api/v1", ""), webhook_url: "https://hooks.example/api/v1/github/webhook" }).data;
    expect(install.step).toBe("register");
    expect(ok("GET", app).data).toMatchObject({ status: "pending", webhook_configured: false });
    const state = new URL(install.url).searchParams.get("state");
    // GitHub sends the browser back, which is no peer either.
    const page = request(w, `${app}/register?state=${state}`, "GET", undefined, { as: outside });
    expect([page.status, page.headers["cache-control"], page.text.includes("settings/apps/new")]).toEqual([200, "no-store", true]);
    refuse([[422, "github.registration_invalid", "GET", app + "/register?state=wrong"], [422, "github.registration_invalid", "GET", app + "/callback?state=wrong&code=fixture-code"]]);
    const callback = request(w, `${app}/callback?state=${state}&code=fixture-code`, "GET", undefined, { as: outside });
    expect(JSON.parse(callback.text).data).toMatchObject({ status: "registered", app_id: 77, webhook_configured: true });
    safe(callback.text);
    refuse([[422, "github.registration_invalid", "GET", `${app}/callback?state=${state}&code=fixture-code`, undefined, { as: outside }]]);
    expect(seen().hits["/app-manifests/fixture-code/conversions"]).toBe(1);
    expect(ok("POST", app + "/sync").data).toMatchObject({ installations: { length: 2 }, installations_status: "current" });
    expect([...new Set(seen().issuers)]).toEqual(["77"]);

    const installation = { action: "created", installation: { id: 8, app_id: 77 } };
    for (const signature of ["none", "other"] as const) expect(deliver("installation", installation, { signature })).toEqual([401, "github.signature_invalid"]);
    expect(deliver("ping", {})).toEqual([200, "pong"]);
    const syncs = seen().hits["/app/installations"];
    expect(deliver("installation", installation)).toEqual([200, "synced"]);
    expect(seen().hits["/app/installations"]).toBe(syncs + 1);
  });

  // A signed push to a branch a task works from starts no round by itself, and each delivery counts once.
  ok("POST", "/projects", { slug: "proof-signed-push", type: "monorepo", repository_url: "https://github.com/orbit-proof/signed-push.git", source_access: "github_app", default_branch: "main", root: "." }, { status: 201 });
  const push = (sha: string, ref = "refs/heads/main", repository: object = { full_name: "orbit-proof/signed-push" }, more: object = {}) => ({ repository, ref, after: sha.repeat(40), ...more });
  quiet(() => {
    expect(deliver("push", push("1"), { signature: "none" })).toEqual([401, "github.signature_invalid"]);
    expect(deliver("push", push("1"), { delivery: "proof-1" })).toEqual([202, "ignored"]);
    expect(deliver("push", push("1"), { delivery: "proof-1" })).toEqual([200, "duplicate"]);
    expect(deliver("push", push("2", "refs/heads/feature"), { delivery: "proof-2" })).toEqual([202, "ignored"]);
    expect(deliver("push", push("0", undefined, undefined, { deleted: true }), { delivery: "proof-3" })).toEqual([202, "ignored"]);
    expect(deliver("pull_request", { action: "synchronize", repository: { full_name: "orbit-proof/signed-push" }, pull_request: { number: 424242, state: "open", draft: false, head: { sha: "4".repeat(40), ref: "x" }, base: { ref: "main" } } }, { delivery: "proof-4" })).toEqual([202, "ignored"]);
  });
  // A delivery from the observed source asks for its commit's runs to be read: a push, and a check that
  // failed. Every other state of a check would only use up the App's quota.
  const source = { id: 1486801149, full_name: "orbit-proof/unregistered" };
  const check = (sha: string, action: string, conclusion: string | null) => ({ action, repository: source, check_run: { name: "CI", head_sha: sha.repeat(40), conclusion, check_suite: { head_branch: "main" } } });
  const reads = (sha: string) => seen().heads.filter((head) => head === sha.repeat(40)).length;
  const read = (sha: string) => until("the commit's runs to be read", 20, () => reads(sha) > 0);
  expect(deliver("check_run", check("a", "created", null), { delivery: "proof-5" })).toEqual([202, "ignored"]);
  expect(deliver("check_run", check("b", "completed", "failure"), { delivery: "proof-6", signature: "none" })).toEqual([401, "github.signature_invalid"]);
  expect(deliver("check_run", check("c", "completed", "failure"), { delivery: "proof-7" })).toEqual([202, "ignored"]);
  await read("c");
  expect(deliver("push", push("d", "refs/heads/proof", source), { delivery: "proof-8" })).toEqual([202, "ignored"]);
  await read("d");
  await Bun.sleep(2000);
  const counted = reads("c");
  expect(deliver("check_run", check("c", "completed", "failure"), { delivery: "proof-7" })).toEqual([200, "duplicate"]);
  await Bun.sleep(3000);
  expect(["a", "b", "c"].map(reads)).toEqual([0, 0, counted]);

  const [row] = records(w, "SELECT private_key || coalesce(webhook_secret, '') AS stored FROM github_app");
  safe(row.stored);
  quiet(() => {
    expect(ok("DELETE", app).data.settings_url).toBe("https://github.com/organizations/acme/settings/apps/orbit-fixture");
    const adopt = { app_id: 77, private_key: pem, webhook_secret: secret };
    const adopted = request(w, app + "/adopt", "POST", adopt);
    expect([adopted.status, JSON.parse(adopted.text).data.slug]).toEqual([200, "orbit-fixture"]);
    safe(adopted.text);
    refuse([[409, "github.app_exists", "POST", app + "/adopt", adopt]]);
    ok("DELETE", app);
    ok("DELETE", "/projects/proof-signed-push");
  });
  safe(exec(w, "gateway", ["bash", "-c", "journalctl -u orbit-hub -o cat --no-pager"]));
  exec(w, "gateway", ["systemctl", "stop", "proof-github"]);
}
