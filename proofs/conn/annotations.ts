import { expect } from "bun:test";
import { createHash } from "node:crypto";
import { request, type Request } from "../lib/api";
import { matches } from "../lib/evidence";
import { exec, script, type Guest, type World } from "../lib/incus";
import { inside, records, type instances } from "../lib/instances";

type Steps = ReturnType<typeof instances>;
type Context = { w: World; steps: Steps; project: any; instance: any; environment: string; as: Guest };
const path = "/annotations";
// A real 4x3 PNG and a real JPEG of another size.
const png = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAYAAAC09K7GAAAADElEQVR4nGNgIBkAAAAzAAGHXpxVAAAAAElFTkSuQmCC";
const jpeg = "/9j/4AAQSkZJRgABAQAAAQABAAD/wAARCAAGAAgDASIAAhEBAxEB/9oAAhI0/9k=";
export const pngDigest = createHash("sha256").update(Buffer.from(png, "base64")).digest("hex");

// Calls one peer makes for one Conn environment. Annotations are records: none starts an Operation.
export function annotations({ w, steps, project, environment, as }: Context) {
  const { ok, call } = steps;
  const origin = "https://proof-annotate.example.com";
  const owner = (thread: string) => ({ environment_id: environment, thread_id: thread });
  const query = (thread: string, more = "") => `?environment_id=${environment}&thread_id=${thread}${more}`;
  const intake = (thread: string, capture: string, comment: string, more: any = {}, details?: object) => ({
    ...owner(thread),
    capture: { environment_id: environment, capture_id: capture, comment, ...(details && { details }) },
    target: { surface: "chrome", origin },
    ...more,
  });
  const create = (thread: string, capture: string, comment: string, more: object = {}, details?: object) =>
    ok("POST", path, intake(thread, capture, comment, more, details), { as, status: 201 }).data;
  const list = (thread: string, cursor?: string) => ok("GET", path + query(thread, cursor === undefined ? "" : "&cursor=" + encodeURIComponent(cursor)), undefined, { as });
  const act = (id: number, action: string, thread: string, more: object = {}) => ok("POST", `${path}/${id}/${action}`, { ...owner(thread), ...more }, { as }).data;
  const edit = (id: number, thread: string, expected_revision: number, comment: string) =>
    ok("PATCH", `${path}/${id}`, { ...owner(thread), expected_revision, comment }, { as }).data;
  const remove = (id: number, thread: string) => ok("DELETE", `${path}/${id}${query(thread)}`, undefined, { as }).data;
  return { ok, call, origin, owner, query, intake, create, list, act, edit, remove, project, as };
}
type Calls = ReturnType<typeof annotations>;
const refusal = (status: number, code: string, method: string, at: string, body?: object, options: object = {}) => [status, code, method, at, body, options] as any;

export function intakeAndClaims(context: Context, a: Calls) {
  const { w, steps, project } = context;
  const as = { as: a.as };
  const details = { selector: "#pay" };
  const body = a.intake("thread-one", "cap-1", "Proof", {}, details);
  const made = request(w, path, "POST", body, { ...as, key: "annotation-1" });
  const first = JSON.parse(made.text).data;
  expect(made.status).toBe(201);
  matches(first, { project_id: project.id, instance_id: null, number: 1, revision: 1, status: "todo", owner: { thread_id: "thread-one" }, capture: { origin: a.origin } });
  const again = JSON.parse(request(w, path, "POST", body, { ...as, key: "annotation-2" }).text);
  expect([again.meta.replayed, again.data.id]).toEqual([true, first.id]);
  const at = `${path}/${first.id}`;
  steps.refuse(
    [
      refusal(409, "annotation.idempotency_conflict", "POST", path, a.intake("thread-one", "cap-2", "Other"), { ...as, key: "annotation-1" }),
      refusal(409, "annotation.capture_conflict", "POST", path, a.intake("thread-one", "cap-1", "Edited"), as),
      refusal(409, "annotation.target_unavailable", "POST", path, { ...a.intake("thread-one", "cap-3", "Nowhere"), target: { surface: "chrome", origin: "https://nowhere.example.com" } }, as),
      refusal(409, "annotation.capture_moved", "POST", path, a.intake("thread-two", "cap-1", "Proof", {}, details), as),
      refusal(404, "not_found", "POST", at + "/claim", a.owner("thread-two"), as),
      refusal(422, "validation.failed", "POST", path, { ...a.intake("thread-one", "cap-4", "Raw"), target_project_id: 1 }, as),
      refusal(422, "validation.failed", "POST", path, a.intake("thread-one", "cap 4", "Space"), as),
      refusal(422, "validation.failed", "GET", path + "?thread_id=thread-one", undefined, as),
    ],
    () => a.list("thread-one").data,
  );
  expect(a.list("thread-two").data).toEqual([]);
  expect(a.act(first.id, "claim", "thread-one", { claimant_thread_id: "agent" })).toMatchObject({ status: "in_progress", claim: { thread_id: "agent" }, revision: 2 });
  const to = { environment_id: context.environment, thread_id: "thread-next" };
  steps.refuse([
    refusal(409, "annotation.claimed", "POST", at + "/claim", a.owner("thread-one"), as),
    refusal(409, "annotation.revision_conflict", "POST", at + "/reassign", { ...a.owner("thread-one"), expected_revision: 1, to }, as),
  ]);
  expect(a.act(first.id, "reassign", "thread-one", { expected_revision: 2, to })).toMatchObject({ owner: { thread_id: "thread-next" }, status: "todo", claim: null, number: 1, capture: { capture_id: "cap-1" } });
  expect([a.list("thread-one").data.length, a.list("thread-next").data.length]).toEqual([0, 1]);
  expect([a.remove(first.id, "thread-next").removed, a.remove(first.id, "thread-next").removed]).toEqual([true, false]);
  steps.refuse([refusal(409, "annotation.capture_removed", "POST", path, a.intake("thread-next", "cap-1", "Proof", {}, details), as)]);
  // A number is never given twice.
  expect(a.create("thread-next", "cap-4", "Next").number).toBe(2);
  expect(records(w, "SELECT number FROM annotation_tombstones WHERE capture_id = 'cap-1'")).toEqual([{ number: 1 }]);
}

export function completeAndRelease({ steps }: Context, a: Calls) {
  const as = { as: a.as };
  const thread = "thread-complete";
  const { id } = a.create(thread, "cap-complete", "Proof");
  const at = `${path}/${id}`;
  expect(a.edit(id, thread, 1, "  Edited proof  ")).toMatchObject({ comment: "Edited proof", revision: 2 });
  const patch = (owner: string, expected_revision: number, comment: string) => [at, { ...a.owner(owner), expected_revision, comment }] as const;
  steps.refuse([
    refusal(422, "validation.failed", "PATCH", ...patch(thread, 2, " \t "), as),
    refusal(409, "annotation.revision_conflict", "PATCH", ...patch(thread, 1, "Stale"), as),
    refusal(404, "not_found", "PATCH", ...patch("thread-sibling", 2, "Mine"), as),
  ]);
  const { cursor } = a.list(thread).meta;
  expect(a.act(id, "claim", thread, { claimant_thread_id: "agent" }).revision).toBe(3);
  const released = { status: "todo", summary: "Which button?", question: true, claim: null, revision: 4 };
  expect(a.act(id, "release", thread, { claimant_thread_id: "agent", summary: "  Which button?  ", question: true })).toMatchObject(released);
  expect(a.act(id, "release", thread)).toMatchObject(released);
  steps.refuse([refusal(409, "annotation.not_claimed", "POST", at + "/complete", a.owner(thread), as), refusal(422, "validation.failed", "POST", at + "/release", { ...a.owner(thread), question: true }, as)]);
  const changes = a.list(thread, cursor);
  expect([changes.meta.mode, changes.data.length, changes.data[0].question]).toEqual(["changes", 1, true]);
  expect(a.act(id, "claim", thread, { claimant_thread_id: "agent" })).toMatchObject({ question: false, summary: null });
  steps.refuse([
    refusal(409, "annotation.claimed", "POST", at + "/complete", { ...a.owner(thread), claimant_thread_id: "agent-other" }, as),
    refusal(404, "not_found", "POST", at + "/complete", { ...a.owner("thread-sibling"), claimant_thread_id: "agent" }, as),
  ]);
  const done = { status: "done", summary: "Fixed", claim: null, revision: 6 };
  expect(a.act(id, "complete", thread, { claimant_thread_id: "agent", summary: " Fixed " })).toMatchObject(done);
  expect(a.act(id, "complete", thread, { summary: "Other" })).toMatchObject(done);
  steps.refuse([refusal(409, "annotation.not_claimed", "POST", at + "/release", a.owner(thread), as), refusal(409, "annotation.done", "PATCH", ...patch(thread, 6, "Too late"), as)]);
}

export function cursors({ environment }: Context, a: Calls) {
  const [one, next] = ["thread-cursor", "thread-cursor-next"];
  const start = a.list(one), nextStart = a.list(next);
  matches(start.meta, { mode: "full", full_refresh_required: false, cursor: expect.stringMatching(/./) });
  const [first, second] = [a.create(one, "cap-c1", "One"), a.create(one, "cap-c2", "Two")];
  a.create("thread-cursor-sibling", "cap-c3", "Sibling");
  a.act(first.id, "claim", one);
  const claimed = a.list(one, start.meta.cursor);
  expect([claimed.meta.mode, claimed.meta.removed, claimed.data.map((x: any) => [x.id, x.status])]).toEqual(["changes", [], [[first.id, "in_progress"], [second.id, "todo"]]]);
  a.act(first.id, "reassign", one, { expected_revision: 2, to: { environment_id: environment, thread_id: next } });
  a.remove(second.id, one);
  const gone = a.list(one, claimed.meta.cursor);
  expect([gone.meta.mode, gone.data, gone.meta.removed.length]).toEqual(["changes", [], 2]);
  const arrived = a.list(next, nextStart.meta.cursor);
  expect([arrived.meta.mode, arrived.data.map((x: any) => x.id), arrived.meta.removed]).toEqual(["changes", [first.id], []]);
  // A cursor nobody gave out, and one of another thread, get the whole list again.
  for (const cursor of ["not-a-cursor", nextStart.meta.cursor]) expect(a.list(one, cursor).meta).toMatchObject({ mode: "full", full_refresh_required: true });
}

export function screenshots({ w, steps }: Context, a: Calls) {
  const as = a.as;
  const thread = "thread-shot";
  script(w, as, `umask 022; base64 -d >/run/proof.png <<<'${png}'; base64 -d >/run/proof.jpg <<<'${jpeg}'; head -c 60 /run/proof.png >/run/proof-cut.png`);
  const { id } = a.ok("POST", path, a.intake(thread, "cap-shot", "Proof", { notify_owner: true, screenshot: "expected" }), { as, status: 201 }).data;
  const at = (which: number, owner = thread) => `${path}/${which}/screenshot${a.query(owner)}`;
  type Upload = [path: string, body: undefined, options: Request & { status?: number }];
  const put = (which: number, file: string, type: string, more: object = {}, owner = thread): Upload => [at(which, owner), undefined, { as, file: "/run/" + file, headers: ["Content-Type: " + type], ...more }];
  const stored = { annotation_id: id, sha256: pngDigest, bytes: 69, mime: "image/png", width: 4, height: 3 };
  const saved = a.ok("PUT", ...put(id, "proof.png", "image/png", { status: 201 })).data;
  matches(saved, stored);
  expect(saved).not.toHaveProperty("storage_key");
  const again = a.ok("PUT", ...put(id, "proof.png", "image/png", { key: "screenshot-retry" }));
  expect([again.meta.replayed, again.data.sha256]).toEqual([true, pngDigest]);
  // The very bytes come back, under a tag that names them.
  const headers = request(w, at(id), "GET", undefined, { as }).headers;
  expect([headers["content-type"], headers["content-length"], headers.etag]).toEqual(["image/png", "69", `"${pngDigest}"`]);
  expect(exec(w, as, ["bash", "-c", 'curl -qfsS --noproxy "*" "$1" | sha256sum', "get", w.WORLD_API_URL + at(id)])).toStartWith(pngDigest);
  const [row] = a.list(thread).data;
  expect([row.screenshot_state, row.screenshot.sha256, "storage_key" in row.screenshot]).toEqual(["stored", pngDigest, false]);
  const second = a.create(thread, "cap-shot-2", "Second").id;
  steps.refuse([
    refusal(409, "annotation_asset.conflict", "PUT", ...(put(id, "proof.jpg", "image/jpeg"))),
    refusal(404, "not_found", "PUT", ...(put(id, "proof.png", "image/png", {}, "thread-sibling"))),
    refusal(404, "not_found", "GET", at(id, "thread-sibling"), undefined, { as }),
    refusal(422, "annotation_asset.truncated", "PUT", ...(put(second, "proof-cut.png", "image/png"))),
    refusal(422, "annotation_asset.type_mismatch", "PUT", ...(put(second, "proof.jpg", "image/png"))),
    refusal(415, "annotation_asset.unsupported_type", "PUT", ...(put(second, "proof.png", "image/gif"))),
    refusal(404, "not_found", "GET", at(second), undefined, { as }),
  ]);
  a.remove(second, thread);
  steps.refuse([refusal(409, "annotation.removed", "PUT", ...(put(second, "proof.png", "image/png"))), refusal(409, "annotation.removed", "GET", at(second), undefined, { as })]);
  expect(files(w, id)).toEqual({ stored: 1, unfinished: 0 });
  return { at: at(id), put: put(id, "proof.png", "image/png") };
}
export function files(w: World, id: number) {
  const [stored, unfinished] = script(w, "gateway", `cd /var/lib/orbit/annotation-assets
for folder in ${id} .tmp; do { find "$folder" -type f 2>/dev/null || true; } | wc -l; done`).split("\n").map(Number);
  return { stored, unfinished };
}

// Ending a task for good takes the raw context of its annotations along, and closes them.
export async function archived({ w, steps, project }: Context, a: Calls) {
  const as = { as: a.as };
  const thread = "thread-archive";
  const task = a.ok("POST", "/tasks", { project_id: project.id, title: "Proof archived annotations", status: "backlog", brief: "Draft", objectives: [{ id: "tests", position: 1, title: "Tests pass.", verify_command: "true" }] }, { status: 201 }).data.id;
  const bound = a.create(thread, "cap-bound", "Bound", { task_id: task }, { selector: "#pay" });
  const free = a.create(thread, "cap-free", "Free");
  const shot = `${path}/${bound.id}/screenshot${a.query(thread)}`;
  const picture = { ...as, file: "/run/proof.png", headers: ["Content-Type: image/png"] };
  a.ok("PUT", shot, undefined, { ...picture, status: 201 });
  await steps.run("POST", `/tasks/${task}/cancel`, undefined, { kind: "tasks.cancel" });
  expect(a.ok("POST", `/tasks/${task}/archive`).data.archived_at).toBeString();
  const refused = (method: string, at: string, body?: object, options: object = as) => refusal(409, "annotations.task_archived", method, at, body, options);
  const to = { environment_id: a.owner(thread).environment_id, thread_id: "thread-archive-next" };
  steps.refuse(
    [
      refused("POST", path, a.intake(thread, "cap-late", "Late", { task_id: task })),
      refused("POST", `${path}/${bound.id}/claim`, a.owner(thread)),
      refused("POST", `${path}/${bound.id}/complete`, a.owner(thread)),
      refused("POST", `${path}/${bound.id}/release`, a.owner(thread)),
      refused("PATCH", `${path}/${bound.id}`, { ...a.owner(thread), expected_revision: 2, comment: "Late" }),
      refused("POST", `${path}/${bound.id}/reassign`, { ...a.owner(thread), expected_revision: 2, to }),
      refused("POST", `${path}/${free.id}/reassign`, { ...a.owner(thread), expected_revision: 1, to, task_id: task }),
      refused("PUT", shot, undefined, picture),
      refused("GET", shot),
    ],
    () => a.list(thread).data,
  );
  const [kept, other] = a.list(thread).data;
  matches(kept, { id: bound.id, comment: "Bound", number: bound.number, status: "todo", screenshot: null, binding: { task_id: task } });
  expect(kept.capture.details).toEqual({});
  for (const key of ["origin", "app_bundle_id", "panel_id"]) expect(kept.capture).not.toHaveProperty(key);
  expect([other.id, other.capture.origin, other.binding.task_id]).toEqual([free.id, a.origin, null]);
  expect(files(w, bound.id)).toEqual({ stored: 0, unfinished: 0 });
  expect(records(w, `SELECT count(*) AS n FROM archived_annotation_tasks WHERE task_id = ${task}`)).toEqual([{ n: 1 }]);
}

// Which Project, and which Instance if any, an address, an app or a panel belongs to.
export async function targets({ w, steps, project, instance, as }: Context) {
  const { ok, run, power, refuse, show } = steps;
  const at = path + "/resolve-target";
  const resolve = (body: object, from: Guest = "gateway") => ok("POST", at, body, { as: from }).data;
  const surface = "chrome";
  ok("POST", "/projects", { slug: "proof-only", type: "generic", external_domains: ["proof-only.example.com", "proof-shared.example.com"], app_bundle_ids: ["com.proof.only", "com.proof.shared"] }, { status: 201 });
  ok("POST", "/projects", { slug: "proof-twin", type: "generic", external_domains: ["proof-shared.example.com"], app_bundle_ids: ["com.proof.shared"] }, { status: 201 });
  const only = ok("GET", "/projects/proof-only").data.id;
  const external = "https://proof-only.example.com";
  expect(resolve({ origin: external, surface })).toMatchObject({ outcome: "resolved", target: { project_id: only, instance_id: null, route: "external_domain" } });
  expect(resolve({ app_bundle_id: "com.Proof.Only", surface: "native_app", expected_target: { project_id: only } }).target).toMatchObject({ project_id: only, instance_id: null, route: "app_bundle_id" });
  const says = (outcome: string, body: object, from?: Guest) => expect(resolve(body, from)).toEqual({ outcome });
  says("stale", { origin: external, surface: "commander_browser", expected_target: { project_id: only, instance_id: 999999 } });
  says("ambiguous", { origin: "https://proof-shared.example.com", surface });
  says("ambiguous", { app_bundle_id: "com.proof.shared", surface: "native_app" });
  says("unresolved", { origin: "https://www.proof-only.example.com", surface });
  says("unresolved", { panel_id: "proof-unregistered", surface: "conn_panel" });
  const invalid = [
    { origin: external + "/page", surface }, { origin: "http://proof-only.example.com", surface }, { origin: external, surface: "safari" },
    { origin: external, surface, selected_text: "x" }, { origin: external, surface, expected_target: { project_id: 0 } }, { origin: external, surface: "native_app" },
    { app_bundle_id: "com.proof.*", surface: "native_app" }, { panel_id: "tasks", surface, origin: external },
  ];
  refuse(invalid.map((body) => refusal(422, "validation.failed", "POST", at, body)));

  const direct = "https://proof-annotate.test", front = "https://proof-annotate-public.test";
  await run("POST", "/routes", { domain: "proof-annotate.test", instance_id: instance.id }, { kind: "route.create", node: "dev", seconds: 60 });
  // A public Route has its Node ask Let's Encrypt for a certificate. No proof may do that.
  script(w, "dev", "echo '127.0.0.1 acme-v02.api.letsencrypt.org' >>/etc/hosts");
  await run("POST", "/routes", { domain: "proof-annotate-public.test", publication: "public", node: "dev", upstream: direct }, { kind: "route.create", node: "dev", seconds: 60 });
  const mine = { project_id: project.id, instance_id: instance.id };
  expect(resolve({ origin: direct, surface }).target).toMatchObject({ ...mine, route: "direct" });
  expect(resolve({ origin: front, surface }).target).toMatchObject({ ...mine, route: "public_proxy" });
  says("stale", { origin: direct, surface: "commander_browser", expected_target: { project_id: 999999 } });
  // One who may not see the Node learns that much, whatever it already believes.
  ok("PUT", `/nodes/${as}/access/${as}`);
  says("unauthorized", { origin: direct, surface, expected_target: { project_id: 999999 } }, as);
  // Asking wakes nobody.
  await power(instance.id, "sleep");
  expect(resolve({ origin: direct, surface }).target.instance_id).toBe(instance.id);
  expect(show(instance.id).power).toBe("asleep");
  await power(instance.id, "wake");
  // The log keeps which route was asked, and not for whom.
  const [last] = ok("GET", "/activities?include_reads=true&command=annotation:resolve-target&status=succeeded&limit=1").data;
  const activity = ok("GET", "/activities/" + last.id).data;
  expect(activity.properties.path).toBe("/api/v1/annotations/resolve-target");
  expect(JSON.stringify(activity)).not.toContain("proof-annotate.test");
}

// The Conn Server's own way to the Hub: it may ask for its environment, and for no neighbour's.
export function servicesDoor(w: World, container: string, own: string, sibling: string) {
  const source = `pid=$(systemctl show --property=MainPID --value conn-server.service)
value() { tr '\\0' '\\n' <"/proc/$pid/environ" | sed -n "s/^$1=//p"; }
door=$(value ORBIT_SERVICES_URL); key=$(value ORBIT_MODEL_KEY)
case "$door" in http://*:8319) ;; *) exit 1 ;; esac
test -n "$key"; test -z "$(value ROUTER_TOKEN)"
for environment in ${own} ${sibling}; do
  printf 'Authorization: Bearer %s\\n' "$key" | curl -qsS --noproxy '*' -m 20 -H @- -o /dev/null -w '%{http_code}\\n' -G "$door/api/v1/annotations" \\
    --data-urlencode "environment_id=$environment" --data-urlencode thread_id=proof-services
done`;
  return inside(w, "dev", container, source, { seconds: 60 }).split("\n");
}
