import { expect, test } from "bun:test";
import { api } from "../lib/api";
import { candidateConnServer } from "../lib/conn-server";
import { matches, record, section } from "../lib/evidence";
import { exec, until } from "../lib/incus";
import { inside, instances, records } from "../lib/instances";
import { restartHub } from "../lib/lifecycle";
import { approved, claude, routerKeys, scriptedModel, taskModels } from "../lib/models";
import { brief, objective, tasks } from "../lib/tasks";
import { githubApp, taskRecords, taskSettings } from "./records";

const node = "dev";
const missing = "f".repeat(40);
const unconfigured = "Warning — No Project check configured. Verified the clean checkout of the candidate commit and 1 passing objective command.";

test(
  "a task waits for its turn, works on a copy of its own behind a private preview, is reviewed once, and takes everything along",
  () =>
    record("app", "task/start", async (w, observations) => {
      const { facts, outcomes } = observations;
      const steps = instances(w, observations);
      const { ok, run, wait, refuse, project, extend, create, awake, show, power } = steps;
      // One more way to run Codex, under a name of its own.
      const server = await candidateConnServer(w, node, { "codex-work": { driver: "codex" } });
      facts.push({ conn_server: { sha256: server.sha256, over: server.promoted } });

      const slug = "proof-tasks";
      await section(observations, "records and settings", async () => {
        refuse([[409, "extension.disabled", "GET", "/tasks"], [409, "extension.disabled", "GET", "/ci/runners"]]);
        extend("ai-router", "tasks");
        const own = project(slug);
        await taskRecords(w, steps, own);
        await taskSettings(w, steps, slug);
      });
      await section(observations, "signed webhooks", () => githubApp(w, steps));

      const shop = ok("GET", "/projects/" + slug).data;
      const { task, todo, edits, start } = tasks(steps);
      const cancel = (id: number) => run("POST", `/tasks/${id}/cancel`, { force: true }, { kind: "tasks.cancel", seconds: 180 });
      const turn = (id: number, prompt: string, request_id: string) => run("POST", `/tasks/${id}/turns`, { prompt, request_id }, { kind: "tasks.turn", seconds: 90 });
      const kinds = (kind: string) => ok("GET", "/operations?limit=200&kind=" + kind).data as any[];
      const places = (more: object) => ok("PATCH", `/nodes/${node}/settings`, more);
      const slots = (task_slots: number) => places({ task_instances: true, task_slots });
      const root = "/var/lib/orbit/caddy/orbit-ca/root.crt";
      // What the preview serves, over HTTPS and by its own name. Empty when nothing does.
      const page = (host: string) =>
        exec(w, node, ["bash", "-c", `curl -qfsS --noproxy '*' --max-time 40 --cacert ${root} --resolve "$1:443:127.0.0.1" "https://$1/orbit-proof.html" 2>/dev/null || true`, "page", host], "", 60);
      const marks = (host: string) => [...page(host).matchAll(/orbit-proof-marker-([A-D])/g)].map((m) => m[1]).join("");

      const model = scriptedModel(w, "finish");
      ok("POST", "/ai-router", { cliproxy_url: model.url, ...routerKeys });
      ok("PATCH", "/task-models", taskModels);
      // The review and the delivery see Orbit's own policy, never what a Project's owner wrote for other eyes.
      ok("PATCH", "/projects/" + slug, { instructions: "PROOF-PRIVATE routing" });
      const { web, next, copy } = await section(observations, "a place, a seed and a slot", async () => {
        const home = await awake((await create(slug)).id);
        places({ task_instances: false, task_slots: null });
        const web = await edits(shop.id, "Proof web task", brief("The proof page lacks PROOF-EDIT-A."));
        expect(await start(web)).toMatchObject({ status: "failed", error_code: "instance.no_eligible_task_node" });
        expect(task(web)).toMatchObject({ status: "todo", instance_id: null, start_waiting: null });
        slots(1);
        // A default whose refresh failed is no seed. The start waits for the one that repairs it.
        const broken = steps.admit("POST", `/instances/${home.id}/deploy`, { commit: missing }, { kind: "instance.deploy" });
        expect((await wait(broken.id, 120)).status).toBe("failed");
        expect((await start(web)).result).toMatchObject({ task_id: web, waiting: { code: "instance.default_seed_in_flight" } });
        expect(task(web)).toMatchObject({ status: "todo", instance_id: null, start_waiting: { code: "instance.default_seed_in_flight" }, interactive: { preview: null } });
        refuse([
          [409, "tasks.provisioning", "PATCH", "/tasks/" + web, { title: "Too late" }],
          [409, "tasks.provisioning", "DELETE", "/tasks/" + web],
        ]);
        await run("POST", `/instances/${home.id}/deploy`, undefined, { kind: "instance.deploy", seconds: 180 });
        await until("the waiting task's copy", 180, () => task(web).instance_id !== null && !!task(web).interactive.preview);
        const own = task(web);
        expect(own).toMatchObject({ status: "running", start_waiting: null, interactive: { preview: { node } } });
        const copy = show(own.instance_id);
        matches(copy, { node, status: "active", name: expect.stringMatching(new RegExp(`^task-${web}-`)), source_instance_id: home.id });
        const [route, ...others] = ok("GET", "/routes?instance=" + copy.id).data;
        expect([others, route.publication, route.status, "https://" + route.domain]).toEqual([[], "private", "active", own.interactive.preview.url]);
        // The Node has one place, and it is taken. The next task stands first in line, with nothing made for it.
        const next = todo(shop.id, "Proof next task", brief("The proof page lacks PROOF-EDIT-A."));
        expect((await start(next)).result.waiting.code).toBe("instance.task_capacity_reached");
        expect(task(next)).toMatchObject({ status: "todo", instance_id: null, start_waiting: { code: "instance.task_capacity_reached", position: 1 } });
        return { web, next, copy: { ...copy, home, domain: route.domain as string } };
      });

      await section(observations, "two turns", async () => {
        const at = "/tasks/" + web;
        // The first turn still works: it cannot be finished, and starting again changes neither copy nor turn.
        const early = api(w, at + "/finish", "POST");
        expect([early.status, ["tasks.turn_in_progress", "tasks.dispatch_unacknowledged"].includes(early.code)]).toEqual([409, true]);
        const copies = () => ok("GET", "/instances?project=" + slug).data.map((row: any) => row.id).toSorted();
        const before = copies();
        expect((await start(web)).result.instance_id).toBe(copy.id);
        expect(copies()).toEqual(before);
        expect(show(copy.id)).toMatchObject({ name: copy.name, branch: copy.branch, status: "active" });
        inside(w, node, copy.container, "touch /srv/workspace/.git/orbit-proof-release");
        const idle = (turns: number) => until(`turn ${turns}`, 180, () => task(web).interactive.phase === "idle" && task(web).interactive.turns === turns);
        await idle(1);
        const first = task(web).interactive;
        matches(first, { ready_to_finish: true, last_run_id: `run:${first.agent.thread_id}:1`, candidate_commit: expect.stringMatching(/^[0-9a-f]{40}$/) });
        expect(marks(copy.domain)).toBe("A");

        const id = "6d1f6c2e-4b7a-4c51-9a35-2f0e8b1d7c42", prompt = "PROOF-EDIT-B: add marker B beside marker A on the proof page.";
        refuse([[422, "validation_failed", "POST", at + "/turns", { prompt: "  " }], [422, "validation_failed", "POST", at + "/turns", { prompt, request_id: "not-a-uuid" }]]);
        // The next turn replaces a receipt helper that is not the Hub's, before its prompt, and leaves the current skill file alone.
        const helper = () => inside(w, node, copy.container, "cd /home/agent/.orbit && sha256sum orbit-receipt receipt/SKILL.md && stat -c '%n %U %a' orbit-receipt receipt/SKILL.md && stat -c %i receipt/SKILL.md");
        const current = helper();
        inside(w, node, copy.container, "cd /home/agent/.orbit && echo '# stale' >> orbit-receipt && chmod 0600 orbit-receipt");
        expect(helper()).not.toBe(current);
        const second = await turn(web, prompt, id);
        expect(helper()).toBe(current);
        expect(second.result).toMatchObject({ deduplicated: false, thread_id: first.agent.thread_id, run_id: `run:${first.agent.thread_id}:2` });
        await idle(2);
        expect(task(web).interactive.candidate_commit).not.toBe(first.candidate_commit);
        // A lost reply asks again and gets the run it already has.
        expect((await turn(web, prompt, id)).result).toMatchObject({ deduplicated: true, run_id: second.result.run_id });
        refuse([[409, "tasks.idempotency_conflict", "POST", at + "/turns", { prompt: "PROOF-EDIT-B, but different.", request_id: id }]]);
        expect([marks(copy.domain), model.hits()]).toEqual(["AB", { review: 0, "edit-b": 1, "edit-a": 1 }]);
        // Nothing is checked or published before somebody finishes the task.
        expect([kinds("tasks.check"), kinds("tasks.publish"), kinds("tasks.sync")]).toEqual([[], [], []]);
      });

      await section(observations, "a command in the copy", async () => {
        const at = `/instances/${copy.id}/exec`, of = { kind: "instance.exec", seconds: 60 };
        const done = await run("POST", at, { command: "pwd; id -un; echo API_SECRET=proof-value >&2; exit 7" }, of);
        matches(done.result, { exit_code: 7, timed_out: false, truncated: false, stdout: "/srv/workspace\nagent\n", stderr: "API_SECRET=[REDACTED]\n" });
        expect(JSON.stringify(done)).not.toContain("proof-value");
        // Out of time, the command and what it started are gone from the copy, also when it ignores SIGTERM.
        const late = steps.admit("POST", at, { command: "trap '' TERM; echo begun; sleep 4242", timeout_seconds: 1 }, of);
        matches(await wait(late.id, 60), { status: "failed", error_code: "instance.exec_timeout", result: { exit_code: null, timed_out: true, stdout: "begun\n" } });
        expect(inside(w, node, copy.container, "pgrep -xfc 'sleep 4242' || true").trim()).toBe("0");
        // A command keeps its own status, also one that `timeout` uses.
        expect((await run("POST", at, { command: "exit 124", timeout_seconds: 5 }, of)).result).toMatchObject({ exit_code: 124, timed_out: false });
        // Once the cancel is reported, nothing the command started writes any more, and the copy takes the next one at once.
        const file = "/tmp/orbit-proof-exec", loop = `trap "" TERM; while :; do echo x >> ${file}; sleep 0.05; done`;
        const held = steps.admit("POST", at, { command: `setsid bash -c '${loop}' & ${loop}` }, of);
        const size = () => Number(inside(w, node, copy.container, `stat -c %s ${file} 2>/dev/null || echo 0`));
        await until("the command to write", 30, () => size() > 0);
        ok("POST", `/operations/${held.id}/cancel`, undefined, { status: 202 });
        expect((await wait(held.id, 90)).status).toBe("cancelled");
        const written = size();
        await run("POST", at, { command: "sleep 1" }, of);
        expect(size()).toBe(written);
        refuse([[409, "instance.restricted_required", "POST", `/instances/${copy.home.id}/exec`, { command: "true" }]]);
      });

      await section(observations, "asleep and restarted", async () => {
        const before = task(web).interactive;
        // A sleeping copy gives up its place. The Node takes no new task meanwhile, so the next one keeps waiting.
        ok("PATCH", `/nodes/${node}/settings`, { task_instances: false });
        await power(copy.id, "sleep");
        // The visitor who opens the page wakes it.
        expect(marks(copy.domain)).toBe("AB");
        await until("the Hub to hear of it", 20, () => show(copy.id).power === "awake");
        slots(1);
        facts.push({ hub: await restartHub(w) });
        await steps.online(node);
        await until("the task after a restart", 60, () => task(web).status === "running", true);
        expect(task(next)).toMatchObject({ status: "todo", instance_id: null });
        expect(task(web).interactive).toMatchObject({ phase: "idle", turns: 2, candidate_commit: before.candidate_commit, preview: { url: before.preview.url } });
      });

      await section(observations, "check, review and publication", async () => {
        const at = "/tasks/" + web;
        const candidate = task(web).interactive.candidate_commit;
        const finish = () => run("POST", at + "/finish", undefined, { kind: "tasks.finish" });
        const first = await finish();
        matches(first.result, { candidate_commit: candidate, already_finishing: false, check_operation_id: expect.any(String) });
        let late: ReturnType<typeof api>;
        // The check holds the task for a moment of its own.
        await until("the refusal", 20, () => (late = api(w, at + "/turns", "POST", { prompt: "PROOF-EDIT-C: a late edit." })).code !== "extension.busy");
        expect([late!.status, late!.code]).toEqual([409, "tasks.already_finishing"]);
        const check = await wait(first.result.check_operation_id, 180);
        expect(check).toMatchObject({ kind: "tasks.check", status: "succeeded" });
        await until("the approval", 240, () => task(web).status === "waiting_for_review");
        // The reviewer's approval, not Finish, starts the one publication.
        await until("the publication", 60, () => kinds("tasks.sync").length > 0);
        let again: ReturnType<typeof api>;
        // The publication holds the task as well.
        await until("the second Finish", 30, () => (again = api(w, at + "/finish", "POST")).code !== "extension.busy");
        expect([again!.status, again!.data.kind]).toEqual([202, "tasks.finish"]);
        expect(await wait(again!.data.id)).toMatchObject({ status: "succeeded", result: { candidate_commit: candidate, already_finishing: true } });
        // This Hub has no GitHub App any more, so the publication ends there and says so.
        await until("the end of the publication", 30, () => kinds("tasks.publish").length > 0 && kinds("tasks.publish").every((op) => op.status !== "running"));
        matches(kinds("tasks.publish")[0], { status: "failed", error: expect.stringContaining("no GitHub App") });
        const reviewed = task(web);
        expect(reviewed).toMatchObject({ status: "waiting_for_review", instance_id: copy.id, interactive: { phase: "finishing", turns: 2, candidate_commit: candidate, ready_to_finish: false } });
        expect(reviewed.evidence.checks).toHaveLength(1);
        // This Project has no check command, so the check is a warning that says what was verified, never a pass.
        expect(reviewed.evidence.checks[0]).toMatchObject({ kind: "command", status: "unconfigured", exit_code: null, report: null, summary: unconfigured, objective_results: [{ id: "tests", status: "passed" }] });
        expect(check.result).toMatchObject({ commit: candidate, status: "unconfigured", exit_code: null });
        // One review of the exact candidate, with nothing left to resolve.
        expect(reviewed.evidence.reviews).toMatchObject([{ verdict: "approved", commit: candidate, blocking_findings: [] }]);
        expect(reviewed.evidence.findings).toEqual([]);
        expect(kinds("tasks.check").map((op) => op.id)).toEqual([check.id]);
        // Each prompt reached a model once: two edits and one review, whatever was asked again meanwhile.
        expect(model.hits()).toEqual({ review: 1, "edit-b": 1, "edit-a": 1 });
        expect(model.calls()).toEqual([["edit-a", "medium"], ["edit-b", "medium"], ["review", "high"]].map(([rule, effort]) => ({ rule, effort, model: claude.opus }) as any));
        const handoffs = records(w, `SELECT count(*) AS n, count(DISTINCT id) AS ids FROM task_handoffs WHERE task_id = ${web}`)[0];
        expect(handoffs.n).toBe(handoffs.ids);
        // The one review says which objectives it assessed and against which base. Its approval was carried nowhere: no pull request exists.
        expect(records(w, `SELECT length(objectives_sha256) AS assessed, length(assessed_base) AS base FROM task_handoffs WHERE task_id = ${web} AND kind = 'review'`)).toEqual([{ assessed: 64, base: 40 }]);
        expect(records(w, `SELECT count(*) AS n FROM task_approval_carries WHERE task_id = ${web}`)).toEqual([{ n: 0 }]);
        facts.push({ handoffs, syncs: kinds("tasks.sync").length });
        expect(marks(copy.domain)).toBe("AB");
      });

      await section(observations, "a cancelled task leaves its place", async () => {
        // The one behind it is to run on a choice its Conn Server cannot serve.
        const at = `/tasks/${next}/models/implementer`;
        const choose = (revision: number, more: object) => ok("PUT", at, { provider_instance_id: "claudeAgent", expected_revision: revision, ...more }).data;
        expect(choose(0, { provider_instance_id: "proof-absent", model: "proof-unavailable-model" })).toMatchObject({ source: "task", revision: 1 });
        const other = scriptedModel(w, "models", 8112);
        ok("POST", "/ai-router", { cliproxy_url: other.url, ...routerKeys });

        // Its two commits are nowhere else, so the copy goes only when somebody says so.
        await run("POST", `/tasks/${web}/cancel`, undefined, { kind: "tasks.cancel", status: "failed", code: "tasks.unsaved_work", seconds: 60 });
        expect([show(copy.id).status, marks(copy.domain)]).toEqual(["active", "AB"]);
        await cancel(web);
        expect(task(web)).toMatchObject({ status: "cancelled", interactive: { phase: "ended", preview: null } });
        expect([api(w, "/instances/" + copy.id).status, ok("GET", "/routes?instance=" + copy.id).data, page(copy.domain)]).toEqual([404, [], ""]);
        expect(exec(w, node, ["bash", "-c", "incus info --project orbit-instances \"$1\" >/dev/null 2>&1 && echo there || echo gone", "copy", copy.container])).toBe("gone");
        refuse([[409, "tasks.not_finishable", "POST", `/tasks/${web}/finish`]]);

        // Nobody starts the next task again. The free place does.
        await until("the next task's copy", 180, () => task(next).instance_id !== null);
        const own = task(next).instance_id as number;
        const attention = (kind: string) =>
          until(kind, 180, () => {
            const { needs_attention, attention } = task(next);
            return needs_attention && attention.reason === "turn_failed" && new RegExp(`^${kind} [^\\s]`).test(attention.message);
          });
        const turns = () => records(w, `SELECT t.model, t.effort, t.state FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id WHERE a.task_id = ${next} ORDER BY t.id`);
        await attention("model_refused");
        expect([turns(), other.calls()]).toEqual([[{ model: "proof-unavailable-model", effort: null, state: "refused" }], []]);

        // An operator puts the stuck copy to sleep. Reads leave it there, and a wake names it exactly once.
        await power(own, "sleep");
        expect(task(next).hub).toMatchObject({ instance_state: "asleep", instance_id: own, available_actions: expect.arrayContaining(["wake"]) });
        const request_id = "7a1c3e5f-9b2d-4f6a-8c0e-1d3b5f7a9c11";
        refuse([[409, "tasks.instance_unavailable", "POST", `/tasks/${next}/wake`, { request_id, instance_id: 999999999 }]], () => show(own).power);
        const wake = () => run("POST", `/tasks/${next}/wake`, { request_id, instance_id: own }, { kind: "tasks.wake", seconds: 120 });
        const woken = await wake();
        expect(woken.result).toMatchObject({ outcome: "woken", task_id: next, instance_id: own });
        expect((await wake()).id).toBe(woken.id);
        expect([show(own).power, kinds("tasks.wake").length]).toEqual(["awake", 1]);

        // Asleep again, it is woken by the start that sends its interrupted turn once more.
        await power(own, "sleep");
        choose(1, { model: claude.sonnet, effort: "proof-absent-effort" });
        expect((await start(next)).result.instance_id).toBe(own);
        await attention("effort_refused");
        expect(show(own).power).toBe("awake");
        expect([turns(), other.calls()]).toEqual([[{ model: claude.sonnet, effort: "proof-absent-effort", state: "refused" }], []]);
        choose(2, { model: claude.sonnet, effort: "low" });
        refuse([[409, "tasks.model_revision_conflict", "PUT", at, { provider_instance_id: "claudeAgent", model: claude.opus, expected_revision: 1 }]]);
        await start(next);
        await until("the turn that was sent again", 180, () => task(next).manual_gate === "implement_finished");
        expect(task(next)).toMatchObject({ needs_attention: false, attention: null, instance_id: own });
        // One request, one row and one call, with the choice that held when it was finally taken.
        expect([turns(), other.calls()]).toEqual([
          [{ model: claude.sonnet, effort: "low", state: "accepted" }],
          [{ rule: "edit", model: claude.sonnet, effort: "low" }],
        ]);
        await cancel(next);
        expect(api(w, "/instances/" + own).status).toBe(404);
      });

      await section(observations, "a handoff corrected once", async () => {
        const worker = scriptedModel(w, "handoff", 8118);
        ok("POST", "/ai-router", { cliproxy_url: worker.url, ...routerKeys });
        const earlier = kinds("tasks.check").map((op) => op.id);
        // Nobody stands beside an autopilot task. Its first turn leaves a file uncommitted and writes no receipt.
        const body = { project_id: shop.id, title: "Proof handoff task", mode: "autopilot", brief: brief("The proof page lacks PROOF-HANDOFF."), objectives: [objective] };
        const { id } = ok("POST", "/tasks", body, { status: 201 }).data;
        ok("PATCH", "/tasks/" + id, { status: "todo" });
        // The corrected commit is checked. This Hub has no GitHub App any more, so its publication ends the run.
        await until("the end of the corrected handoff", 300, () => task(id).attention?.reason === "publish_failed");
        const [check, ...others] = kinds("tasks.check").filter((op) => !earlier.includes(op.id));
        expect([check.status, others]).toEqual(["succeeded", []]);
        const deliveries = records(w, `SELECT commit_sha FROM task_handoffs WHERE task_id = ${id} AND kind = 'delivery'`);
        expect(deliveries).toEqual([{ commit_sha: check.result.commit }]);
        // One worker, two turns: the work, and the one correction that named both the path and the missing receipt.
        const turns = records(w, `SELECT a.id, a.role, t.state FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id WHERE a.task_id = ${id} ORDER BY t.id`);
        expect(turns.map(({ role, state }) => [role, state])).toEqual([["implementer", "accepted"], ["implementer", "accepted"]]);
        expect(turns[0].id).toBe(turns[1].id);
        expect(worker.hits()).toEqual({ correct: 1, leave: 1 });
        await cancel(id);
      });

      await section(observations, "a failed objective corrected once", async () => {
        const worker = scriptedModel(w, "objective", 8120);
        ok("POST", "/ai-router", { cliproxy_url: worker.url, ...routerKeys });
        // The first turn commits, writes a complete receipt and reports success. Only the command shows that marker B lacks.
        const wants = { ...objective, title: "Both markers are on the page.", verify_command: "grep -q orbit-proof-marker-B public/orbit-proof.html" };
        const body = { project_id: shop.id, title: "Proof objective task", mode: "autopilot", brief: brief("The proof page lacks PROOF-OBJECTIVE."), objectives: [wants] };
        const { id } = ok("POST", "/tasks", body, { status: 201 }).data;
        ok("PATCH", "/tasks/" + id, { status: "todo" });
        // As above, the publication that this Hub cannot finish ends the run.
        await until("the end of the corrected objective", 300, () => task(id).attention?.reason === "publish_failed");
        const checks = records(w, `SELECT status, exit_code, commit_sha FROM task_checks WHERE task_id = ${id} ORDER BY id`);
        expect(checks.map(({ status, exit_code }) => [status, exit_code])).toEqual([["failed", 1], ["unconfigured", null]]);
        expect(task(id).evidence.checks[1].summary).toBe(unconfigured);
        const deliveries = records(w, `SELECT commit_sha, json_extract(receipt, '$.assumptions') AS assumptions FROM task_handoffs WHERE task_id = ${id} AND kind = 'delivery' ORDER BY id`);
        // Each delivery was checked once, and only the second, on a new commit, went on.
        expect(deliveries).toEqual([
          { commit_sha: checks[0].commit_sha, assumptions: null },
          { commit_sha: checks[1].commit_sha, assumptions: '["Put marker B below marker A."]' },
        ]);
        expect(checks[0].commit_sha).not.toBe(checks[1].commit_sha);
        // One worker, two turns and no review of the failed commit. The public evidence keeps the assumptions to itself.
        const turns = records(w, `SELECT a.id, a.role, t.state FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id WHERE a.task_id = ${id} ORDER BY t.id`);
        expect(turns.map(({ role, state }) => [role, state])).toEqual([["implementer", "accepted"], ["implementer", "accepted"]]);
        expect(turns[0].id).toBe(turns[1].id);
        expect(worker.hits()).toEqual({ fix: 1, short: 1 });
        expect(task(id).evidence.reviews).toEqual([]);
        expect(JSON.stringify(task(id).evidence.deliveries)).not.toContain("Put marker B");
        await cancel(id);
      });

      await section(observations, "a failed turn keeps its typed reason", async () => {
        // The provider refuses the request itself, so nothing passes by waiting and Orbit does not try again.
        const refusing = scriptedModel(w, "refused", 8116);
        ok("POST", "/ai-router", { cliproxy_url: refusing.url, ...routerKeys });
        const failed = todo(shop.id, "Proof failed task", brief("The proof page lacks PROOF-EDIT-A."));
        await until("the failed turn", 240, () => task(failed).attention?.reason === "turn_failed" && !!task(failed).attention.failure);
        const { attention, interactive } = task(failed);
        const thread = interactive.agent.thread_id;
        expect(attention.failure).toMatchObject({ run_id: `run:${thread}:1`, reason: "fatal", error_class: "provider_error", error_code: "api_error_400", retries: 0 });
        const insights = ok("GET", `/task-insights?period=1h&project_id=${shop.id}`).data;
        // No task here waited for a blocker, so every start of the Project is a measured zero beside its queue time.
        const waits = insights.projects.find((row: any) => row.project_id === shop.id);
        expect(waits.unblocked_queue_wait_seconds.samples).toBeGreaterThan(0);
        expect(waits.blocked_by_wait_seconds).toEqual({ samples: waits.unblocked_queue_wait_seconds.samples, p50: 0, p90: 0, p95: 0 });
        const sum = (counts: Record<string, number>) => Object.values(counts).reduce((total, count) => total + count, 0);
        for (const side of ["active", "cleared", "total"]) expect(sum(insights.turn_failures[side])).toBe(insights.attention_causes[side].turn_failed ?? 0);
        const { run_id, reason, failed_at } = attention.failure;
        const run = insights.turn_failures.runs.find((row: any) => row.run_id === run_id);
        expect(run).toMatchObject({ task_id: failed, reason, outcome: "stopped", retries: 0, recovered_at: null });
        expect(Date.parse(run.failed_at)).toBe(Math.floor(Date.parse(failed_at) / 1000) * 1000);
        expect(records(w, `SELECT count(*) AS n FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id WHERE a.task_id = ${failed}`)[0].n).toBe(1);
        facts.push({ failed_turn: { run_id, reason, hits: refusing.hits() } });
        await cancel(failed);
      });

      await section(observations, "a provider under its own name", async () => {
        // The Conn Server translates the effort for the driver behind the name, which is Codex.
        const codex = scriptedModel(w, "models", 8114);
        ok("POST", "/ai-router", { cliproxy_url: codex.url, ...routerKeys });
        const choice = { provider_instance_id: "codex-work", model: approved.models.codex.sol, effort: "high" };
        ok("PATCH", "/task-models", { ...taskModels, implementer: choice });
        const last = todo(shop.id, "Proof Codex task", brief("The proof page lacks PROOF-EDIT-A."));
        await until("the call", 180, () => codex.calls().length > 0);
        expect(codex.calls()[0]).toEqual({ rule: "responses", model: choice.model, effort: "high" });
        const turns = records(w, `SELECT t.provider, t.model, t.effort, t.state FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id WHERE a.task_id = ${last} ORDER BY t.id`);
        expect(turns[0]).toEqual({ provider: "codex-work", model: choice.model, effort: "high", state: "accepted" });
        await cancel(last);
      });

      await section(observations, "a node that cannot make the copy", async () => {
        // The Node loses the seed's snapshot, so it proves itself unable. No other Node may take the task's one other copy.
        const { container, seed } = show(copy.home.id);
        const rename = (from: string, to: string) => exec(w, node, ["incus", "snapshot", "rename", "--project", "orbit-instances", container, from, to]);
        rename(seed.snapshot, seed.snapshot + "-away");
        const stuck = todo(shop.id, "Proof stuck task", brief("The proof page lacks PROOF-EDIT-A."));
        await until("the failed start", 180, () => task(stuck).needs_attention);
        expect(task(stuck)).toMatchObject({ status: "todo", instance_id: null, start_waiting: null, attention: { reason: "start_failed" } });
        expect(task(stuck).attention.message).toMatch(/node dev \(instance\.default_seed_moved, .*No other healthy Linux task node/);
        const copies = () => ok("GET", "/instances?project=" + slug).data.filter((row: any) => row.id !== copy.home.id);
        const [failed, ...others] = copies();
        expect([others, failed.status, failed.node]).toEqual([[], "failed", node]);
        // Repaired, the Node makes the same copy for a new start.
        rename(seed.snapshot + "-away", seed.snapshot);
        expect((await start(stuck)).result.instance_id).toBe(failed.id);
        expect(copies().map((row: any) => [row.id, row.status])).toEqual([[failed.id, "active"]]);
        await cancel(stuck);
        expect(ok("GET", "/instances?project=" + slug).data.map((row: any) => row.id)).toEqual([copy.home.id]);
        outcomes.push({ id: "tasks", lane: "LIVE", status: "cancelled", code: "only the default is left" });
      });
    }, { restarts: true }),
  900_000,
);
