import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, until } from "../lib/incus";
import { inside, instances, records } from "../lib/instances";

const node = "dev";

test(
  "Schedules run on time on a Node and in an Instance, report every run, and leave nothing behind",
  () =>
    record("app", "schedule/create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, refuse, quiet, project, create, awake, power, destroy } = instances(w, observations);
      const path = "/schedules";
      const none = path + "/00000000-0000-4000-8000-000000000099";
      const show = (id: string) => ok("GET", `${path}/${id}`).data;
      const text = (path: string) => request(w, path).text;
      const marker = (name: string) => {
        const value = `${name}-${crypto.randomUUID()}`;
        protect(value);
        return value;
      };

      // Where a Schedule's units live: on the Node itself, or in the Instance's container.
      type Place = { name: string; target: object; user: string; prefix: string; sh: (source: string, seconds?: number) => string };
      const onNode: Place = {
        name: "node",
        target: { target_type: "node", node, user: "proof-runner", working_directory: "/var/tmp" },
        user: "proof-runner",
        prefix: "orbit-node",
        sh: (source, seconds) => script(w, node, source, seconds),
      };
      const units = (place: Place, id: string) => {
        const unit = `${place.prefix}-schedule-${id}`;
        const [enabled, active] = place.sh(`systemctl is-enabled ${unit}.timer 2>/dev/null || true; systemctl is-active ${unit}.timer || true`).split("\n");
        const files = place.sh(`ls /etc/systemd/system/${unit}.* /etc/${place.prefix}/schedules/${id}.sh 2>/dev/null || true`);
        return { unit, enabled, active, files: files ? files.split("\n").length : 0 };
      };

      function refusals() {
        const body = { target_type: "node", node, name: "ok-name", calendar: "daily", command: "true" };
        expect(ok("GET", path).data).toEqual([]);
        refuse(
          [
            [422, "schedule.target_invalid", "POST", path, { ...body, target_type: "instance", node: undefined, target_id: 0 }],
            [422, "schedule.target_invalid", "POST", path, { ...body, target_id: 1 }],
            [422, "schedule.name_invalid", "POST", path, { ...body, name: "Bad_Name" }],
            [422, "schedule.calendar_invalid", "POST", path, { ...body, calendar: "*/5 * * * *" }],
            [422, "schedule.command_invalid", "POST", path, { ...body, command: "echo a\necho b" }],
            [422, "schedule.timeout_invalid", "POST", path, { ...body, timeout_seconds: 90000 }],
            [422, "validation.failed", "POST", path, { ...body, user: "root" }],
            [422, "validation.failed", "POST", path, { ...body, working_directory: "relative" }],
            [404, "not_found", "POST", path, { ...body, node: "no-such-node" }],
            [404, "not_found", "POST", path, { target_type: "instance", target_id: 999999, name: "proof-missing", calendar: "daily", command: "true" }],
            [404, "not_found", "GET", none],
            [404, "not_found", "DELETE", none],
            ...["run", "enable", "disable"].map((action) => [404, "not_found", "POST", `${none}/${action}`] as [number, string, string, string]),
            [404, "not_found", "GET", none + "/logs"],
            [422, "validation.failed", "GET", none + "/logs?lines=0"],
            [422, "validation.failed", "GET", none + "/logs?lines=1001"],
          ],
          () => ok("GET", path).data,
        );
      }

      // A Project's own Schedules are definitions. They reach an Instance when it is made.
      const slug = "proof-schedules";
      const digest = marker("digest");
      const nightly = "sleep 2; echo " + digest;
      function definitions() {
        const own = `/projects/${slug}/schedules`;
        project(slug, { type: "laravel-package", root: "." });
        const spec = (command: string, calendar = "daily", timeout_seconds = 300) => ({ command, calendar, timeout_seconds });
        quiet(() => {
          expect(ok("GET", own).data).toEqual([]);
          const first = ok("POST", own, { name: "nightly-b", environments: ["development"], spec: spec(nightly, "*:*:0/10") }, { status: 201 }).data;
          expect(first).toMatchObject({ name: "nightly-b", environments: ["development"], spec: { calendar: "*:*:0/10" } });
          ok("POST", own, { name: "hourly-a", environments: ["production"], spec: spec("echo production-only", "hourly", 120) }, { status: 201 });
          const list = ok("GET", own).data;
          expect(list.map((s: any) => s.name)).toEqual(["hourly-a", "nightly-b"]);
          for (const s of list) expect(s.spec).not.toHaveProperty("command");
          expect(ok("GET", own + "/nightly-b").data.spec).toMatchObject({ command: nightly, calendar: "*:*:0/10", timeout_seconds: 300 });
          const changed = ok("PUT", own + "/hourly-a", { name: "hourly-a", environments: ["production"], spec: spec("echo updated", "weekly", 600) }).data;
          expect(changed.spec).toMatchObject({ command: "echo updated", calendar: "weekly", timeout_seconds: 600 });
          expect(changed).toMatchObject({ target_kind: "command", enabled: true, concurrency: "forbid" });
          // An edit does not turn a disabled one on.
          expect(ok("POST", own + "/hourly-a/disable").data).toMatchObject({ enabled: false, timers: [] });
          expect(ok("PUT", own + "/hourly-a", { name: "hourly-a", environments: ["production"], spec: changed.spec }).data.enabled).toBe(false);
          expect(ok("POST", own + "/hourly-a/enable").data).toMatchObject({ enabled: true, timers: [] });
        });
        const good = { name: "other", environments: ["development"], spec: spec("true") };
        const operation = (bad = {}) => ({ name: "other", target_kind: "operation", spec: { operation: "provider.check", calendar: "daily", ...bad } });
        const brief = "## Problem\n- It drifts.\n## Expected outcome\n- It is current.\n## Guardrails\n- Nothing else changes.";
        const objectives = [{ id: "look", position: 1, title: "Look", verify_note: "Look at it." }];
        const task = (bad = {}) => ({ name: "other", target_kind: "task", spec: { calendar: "daily", title: "Refresh", brief, objectives, ...bad } });
        refuse(
          [
            [409, "project_schedule.name_taken", "POST", own, { ...good, name: "hourly-a" }],
            [409, "project_schedule.name_taken", "PUT", own + "/hourly-a", { ...good, name: "nightly-b" }],
            [404, "not_found", "PUT", own + "/none", good],
            [404, "not_found", "GET", own + "/none"],
            [404, "not_found", "POST", own + "/none/enable"],
            [404, "not_found", "POST", own + "/none/run"],
            [404, "not_found", "GET", own + "/none/runs"],
            [409, "schedule.target_unavailable", "POST", own + "/nightly-b/run"],
            [422, "validation.failed", "POST", own + "/nightly-b/run", { idempotency_key: "no spaces" }],
            [422, "validation.failed", "GET", own + "/nightly-b/runs?limit=0"],
            [404, "not_found", "GET", "/projects/no-such-project/schedules"],
            [404, "not_found", "POST", "/projects/no-such-project/schedules", good],
            ...[{ environments: [] }, { environments: ["staging"] }, { environments: ["development", "development"] }, { name: "Bad_Name" }, { spec: spec("true", "0 3 * * *") }, { spec: spec("true", "daily", 0) }, { target_kind: "task" }, { target_kind: "workflow" }].map(
              (bad) => [422, "validation.failed", "POST", own, { ...good, ...bad }] as [number, string, string, string, object],
            ),
            // The Hub starts an operation itself, only an allowed one, and only for the Project it belongs to.
            [409, "provider.check_project_ineligible", "POST", own, operation()],
            ...[{ operation: "node.remove" }, { calendar: "*:0/15" }, { command: "true" }].map(
              (bad) => [422, "validation.failed", "POST", own, operation(bad)] as [number, string, string, string, object],
            ),
            // Tasks judges the task that each run would create.
            ...[{ calendar: "*:0/15" }, { command: "true" }].map(
              (bad) => [422, "validation.failed", "POST", own, task(bad)] as [number, string, string, string, object],
            ),
            ...[{ title: "" }, { objectives: [] }, { mode: "interactive" }].map(
              (bad) => [422, "validation_failed", "POST", own, task(bad)] as [number, string, string, string, object],
            ),
          ],
          () => ok("GET", own).data,
        );
        for (const { spec } of records(w, "SELECT spec FROM project_schedules")) expect(spec).not.toContain(digest);
        ok("DELETE", own + "/hourly-a");
        refuse([[404, "not_found", "DELETE", own + "/hourly-a"]]);
      }

      let instance: any;
      let inInstance: Place;
      async function installed() {
        instance = await awake((await create(slug)).id);
        inInstance = {
          name: "instance",
          target: { target_type: "instance", target_id: instance.id },
          user: "www-data",
          prefix: "orbit",
          sh: (source, seconds) => inside(w, node, instance.container, source, { seconds }),
        };
        // It is there with its timer off, so a copy of a Project never starts to act by itself.
        const [own] = ok("GET", `${path}?target_id=${instance.id}`).data;
        expect(own).toMatchObject({ name: "nightly-b", status: "active", desired_timer_state: "disabled", instance_id: instance.id });
        expect(own.project_schedule_id).toBeTruthy();
        expect(units(inInstance, own.id)).toMatchObject({ enabled: "disabled", active: "inactive", files: 3 });
        // systemd may let a timer wait up to a minute to wake for several at once. Both managers
        // drop that slack, so a run comes when the calendar says. The units stay as they are.
        const exact = "install -d /etc/systemd/system.conf.d; printf '[Manager]\\nDefaultTimerAccuracySec=50ms\\n' >/etc/systemd/system.conf.d/proof.conf; systemctl daemon-reload";
        script(w, node, exact);
        inInstance.sh(exact);
        // By hand it runs with its timer off: one manual run per key. The command's own end moves the Schedule's last run only.
        const project = `/projects/${slug}/schedules/nightly-b`;
        const runs = () => ok("GET", project + "/runs").data;
        expect(runs()).toEqual([]);
        const key = { idempotency_key: "proof-run" };
        const started = ok("POST", project + "/run", key).data;
        expect(started).toMatchObject({ runs: [{ trigger: "manual", schedule_id: own.id }], unavailable: [] });
        const [{ id: first, operation_id }] = started.runs;
        await until("the manual run's command to end", 30, () => show(own.id).last_run_status === "success");
        expect(runs()).toMatchObject([{ id: first, operation_id, trigger: "manual", status: "succeeded", error: null }]);
        expect(ok("POST", project + "/run", key).data.runs).toMatchObject([{ id: first, operation_id }]);
        expect(ok("GET", project).data.last_run_status).toBe("succeeded");
        expect(units(inInstance, own.id)).toMatchObject({ enabled: "disabled", active: "inactive" });
        // Its Project schedule turns the timer on and off again. Each run of the timer is one scheduled run.
        const timed = () => runs().filter((r: any) => r.trigger === "scheduled");
        for (const [verb, enabled, active] of [["enable", "enabled", "active"], ["disable", "disabled", "inactive"]]) {
          const { timers } = ok("POST", `${project}/${verb}`).data;
          expect(timers).toMatchObject([{ schedule_id: own.id, instance_id: instance.id, skipped: null }]);
          await until(`the timer to ${verb}`, 30, () => show(own.id).desired_timer_state === enabled);
          expect(units(inInstance, own.id)).toMatchObject({ enabled, active });
          if (verb === "enable") await until("two timer runs", 40, () => timed().length >= 2);
        }
        const service = `${units(inInstance, own.id).unit}.service`;
        await until("the last timer run to end", 10, () => inInstance.sh(`systemctl is-active ${service} || true`) === "inactive");
        for (const r of timed()) {
          expect(r).toMatchObject({ schedule_id: own.id, operation_id: null, status: "succeeded" });
          const [start, end] = [r.started_at, r.finished_at].map(Date.parse);
          expect(start % 10000).toBeLessThan(2000);
          expect(end - start).toBeGreaterThanOrEqual(1000);
        }
        expect(new Set(timed().map((r: any) => r.started_at)).size).toBe(timed().length);
        expect(runs().filter((r: any) => r.trigger === "manual")).toHaveLength(1);
        expect(text(project + "/runs")).not.toContain(digest);
        await run("DELETE", `${path}/${own.id}`, undefined, { kind: "schedule.destroy", node });
        expect(units(inInstance, own.id).files).toBe(0);
        script(w, node, "useradd --system --create-home proof-runner");
      }

      async function lifecycle(place: Place) {
        const change = (id: string, action: "enable" | "disable" | "run", more: object = {}) =>
          run("POST", `${path}/${id}/${action}`, undefined, { kind: "schedule." + action, node, ...more });
        const add = (body: object, more: object = {}) => run("POST", path, { ...place.target, ...body }, { kind: "schedule.create", node, ...more });
        const secret = marker(place.name);
        const out = `/var/tmp/proof-ticks-${place.name}`;
        // Who ran it, and when, in a file of its own. The command also prints its secret.
        const command = `echo "$(id -un) $(date +%s)" >>${out}; echo "tick key=${secret}"`;
        const wanted = { name: "heartbeat", calendar: "*:*:0/2", command, timeout_seconds: 30 };
        const made = await add({ ...wanted, start: true });
        const id: string = made.result.schedule_id;
        expect(made.result.timer).toMatchObject({ enabled: true, active: true });
        expect(made.input).not.toHaveProperty("command");
        const list = () => ok("GET", place === onNode ? `${path}?node=${node}` : `${path}?target_id=${instance.id}`).data;
        expect(list().map((s: any) => s.id)).toEqual([id]);
        expect(show(id)).toMatchObject({ name: "heartbeat", status: "active", desired_timer_state: "enabled", command, calendar: wanted.calendar });

        // systemd starts it on the calendar, as the user it names, over and over.
        const ticks = () => place.sh(`cat ${out} 2>/dev/null || true`).split("\n").filter(Boolean).map((line) => line.split(" "));
        await until("three timed runs", 20, () => ticks().length >= 3);
        const seen = ticks();
        expect(new Set(seen.map(([user]) => user))).toEqual(new Set([place.user]));
        const times = seen.map(([, at]) => Number(at));
        expect(times).toEqual(times.toSorted((a, b) => a - b));
        expect(times.at(-1)! - times[0]).toBeGreaterThanOrEqual(2);
        const { unit } = units(place, id);
        expect(units(place, id)).toMatchObject({ enabled: "enabled", active: "active", files: 3 });
        expect(place.sh(`systemctl show ${unit}.service -p User --value; stat -c '%a %U' /etc/${place.prefix}/schedules/${id}.sh`).split("\n")).toEqual([
          place.user,
          "750 root",
        ]);
        expect(place.sh(`systemctl cat ${unit}.service ${unit}.timer --no-pager`)).not.toContain(secret);
        await until("the first report", 20, () => show(id).last_run_status === "success");
        expect(show(id)).toMatchObject({ last_run_exit_code: 0, timer_state: "enabled" });

        // Only the owner's own view names the command. Lists, Operations, activity and logs do not.
        const logs = (lines = 50) => ok("GET", `${path}/${id}/logs?lines=${lines}`).data;
        const answer = logs();
        expect(answer).toMatchObject({ id, name: "heartbeat", lines: 50 });
        expect(answer.output).toContain("tick key=");
        for (const open of [path, "/operations/" + made.id, "/operations?limit=100", "/activity?limit=50", `${path}/${id}/logs`]) {
          const body = text(open);
          expect(body).not.toContain(command);
          if (!open.endsWith("/logs")) expect(body).not.toContain(secret);
        }
        for (const row of records(w, "SELECT command FROM schedules")) expect(row.command).not.toContain(secret);

        // The same request again installs the same Schedule. Another one under its name does not.
        expect((await add({ ...wanted, start: true })).result.schedule_id).toBe(id);
        refuse([[409, "schedule.retry_conflict", "POST", path, { ...place.target, ...wanted, calendar: "hourly" }]], () => show(id).calendar);

        // While the Hub does not answer, runs wait on the machine. They go once it has them.
        const queue = () => exec(w, node, ["bash", "-c", "ls /var/lib/orbit/agent/schedule-runs 2>/dev/null | wc -l"]);
        const hub = exec(w, "gateway", ["systemctl", "show", "orbit-hub", "-p", "MainPID", "--value"]);
        const before = show(id).last_run_at;
        const ran = ticks().length;
        script(w, "gateway", `kill -STOP ${hub}`);
        try {
          await until("runs without a Hub", 20, () => ticks().length >= ran + 2);
          await until("a run kept for the Hub", 20, () => queue() !== "0");
        } finally {
          script(w, "gateway", `kill -CONT ${hub}`);
        }
        await until("the late report", 60, () => show(id).last_run_at > before, true);

        await change(id, "disable");
        expect(show(id)).toMatchObject({ desired_timer_state: "disabled", status: "active" });
        expect(units(place, id)).toMatchObject({ enabled: "disabled", active: "inactive", files: 3 });
        await until("an empty queue", 60, () => queue() === "0");
        await until("the last run to end", 10, () => ["inactive", "failed"].includes(place.sh(`systemctl is-active ${unit}.service || true`)));
        const still = ticks().length;
        await Bun.sleep(5000);
        expect(ticks()).toHaveLength(still);

        // By hand it runs with its timer off, and the timer stays off.
        const at = show(id).last_run_at;
        const started = await change(id, "run");
        expect(started.result).toMatchObject({ schedule_id: id, run: { service: `${unit}.service` } });
        await until("the manual run", 15, () => ticks().length === still + 1);
        await until("its report", 20, () => show(id).last_run_at > at);
        expect(show(id)).toMatchObject({ last_run_status: "success", timer_state: "disabled", desired_timer_state: "disabled" });
        expect((await change(id, "enable")).result.timer).toMatchObject({ enabled: true, active: true });
        await until("timed runs again", 15, () => ticks().length >= still + 2);

        // A run that fails says so, with the exit status its command gave.
        const failing = (await add({ name: "failing", calendar: "yearly", command: "echo about to fail; exit 7", start: false })).result.schedule_id;
        await change(failing, "run");
        await until("the failed run's report", 20, () => show(failing).last_run_status === "error");
        expect(show(failing)).toMatchObject({ last_run_exit_code: 7, status: "active" });
        expect(ok("GET", `${path}/${failing}/logs`).data.output).toContain("about to fail");
        // A calendar only systemd can judge fails the install, and a failed Schedule never runs.
        await add({ name: "misdated", calendar: "not-a-calendar", command: "true", start: false }, { status: "failed", code: "schedule.calendar_invalid" });
        const broken = list().find((s: any) => s.name === "misdated");
        expect(broken).toMatchObject({ status: "failed", error_code: "schedule.calendar_invalid" });
        refuse([[409, "schedule.state_invalid", "POST", `${path}/${broken.id}/run`]], () => show(broken.id));

        // Many lines and long ones: the reply stays within what was asked for and says so.
        const loud = (await add({ name: "loud", calendar: "yearly", command: "seq 1 3000; head -c 400000 /dev/zero | tr '\\\\0' x; echo", start: false })).result.schedule_id;
        await change(loud, "run");
        await until("the loud run", 20, () => show(loud).last_run_status === "success");
        const few = ok("GET", `${path}/${loud}/logs?lines=20`).data;
        expect(few.output.split("\n").length).toBeLessThanOrEqual(21);
        const all = ok("GET", `${path}/${loud}/logs?lines=1000`).data;
        expect(all.output.length).toBeLessThanOrEqual(2 ** 20);
        expect(all.output).not.toContain("x".repeat(256 * 1024 + 1));
        facts.push({ logs: { few: few.output.length, all: all.output.length, truncated: all.truncated } });

        // A Schedule goes only between its runs, and this one runs every other second.
        await change(id, "disable");
        await until("the last timed run to end", 10, () => ["inactive", "failed"].includes(place.sh(`systemctl is-active ${unit}.service || true`)));
        for (const gone of [id, failing, broken.id, loud]) {
          const op = await run("DELETE", `${path}/${gone}`, undefined, { kind: "schedule.destroy", node });
          expect(op.result.removed).toBe(gone !== broken.id);
          refuse([[404, "not_found", "GET", `${path}/${gone}`]]);
        }
        expect(place.sh(`ls /etc/systemd/system | grep -- '-schedule-[0-9a-f]' || true; ls -A /etc/${place.prefix}/schedules /etc/${place.prefix}/schedule-candidates 2>/dev/null | grep -v ':$' | grep . || true`)).toBe("");
        const last = ticks().length;
        await Bun.sleep(3000);
        expect(ticks()).toHaveLength(last);
        outcomes.push({ id: place.name, lane: "N", status: "succeeded", code: "destroyed" });
      }

      // The container's restart brings the timer back. Sleep stops it, and refuses every change.
      async function restarts() {
        const op = await run("POST", path, { ...inInstance.target, name: "lasting", calendar: "*:*:0/2", command: "date +%s >>/var/tmp/proof-lasting" }, { kind: "schedule.create", node });
        const id = op.result.schedule_id;
        const ticks = () => Number(inInstance.sh("{ cat /var/tmp/proof-lasting 2>/dev/null || true; } | wc -l"));
        await until("a run", 15, () => ticks() > 0);
        exec(w, node, ["incus", "restart", "--project", "orbit-instances", instance.container], "", 90);
        await until("the container after its restart", 60, () => units(inInstance, id).active === "active", true);
        const now = ticks();
        await until("runs after the restart", 20, () => ticks() > now);
        await power(instance.id, "sleep");
        refuse(
          [
            [409, "schedule.target_inactive", "POST", `${path}/${id}/run`],
            [409, "schedule.target_inactive", "POST", `${path}/${id}/disable`],
            [409, "schedule.target_inactive", "GET", `${path}/${id}/logs`],
            [409, "schedule.target_inactive", "DELETE", `${path}/${id}`],
          ],
          () => show(id),
        );
        await power(instance.id, "wake");
        const awakened = ticks();
        await until("runs after the wake", 20, () => ticks() > awakened);
        // The Instance takes its Schedules with it.
        await destroy(instance.id);
        refuse([[404, "not_found", "GET", `${path}/${id}`]]);
        expect(ok("GET", path).data).toEqual([]);
      }

      for (const [name, part] of [
        ["refusals", refusals],
        ["definitions", definitions],
        ["installed", installed],
        ["node", () => lifecycle(onNode)],
        ["instance", () => lifecycle(inInstance)],
        ["restarts", restarts],
      ] as const)
        await section(observations, name, part);
    }),
  900000,
);
