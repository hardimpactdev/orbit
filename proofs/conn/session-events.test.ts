import { expect, test } from "bun:test";
import { api, request } from "../lib/api";
import { connSession, expectEvents, managedSettings, relayCut, relayIsCut, type Wanted } from "../lib/conn";
import { candidateConnServer } from "../lib/conn-server";
import { protect } from "../lib/diagnostics";
import { matches, record, section } from "../lib/evidence";
import { stub } from "../lib/fixture";
import { exec, script, until } from "../lib/incus";
import { environment as dotenv, inside, instances, records } from "../lib/instances";
import { routerKeys, scriptedModel, taskModels } from "../lib/models";
import { brief, tasks } from "../lib/tasks";
import { annotations, archived, completeAndRelease, cursors, files, intakeAndClaims, pngDigest, screenshots, servicesDoor, targets } from "./annotations";

const node = "dev", guest = "app-a";

test(
  "Conn sessions, filings and annotations follow the grant, and the Hub receives every request of a turn once and in order",
  () =>
    record("app", "decisions/conn-server-task-events", async (w, observations) => {
      const { facts, outcomes } = observations;
      const steps = instances(w, observations);
      const { ok, run, wait, refuse, quiet, project, extend, create, awake, show } = steps;

      const server = await candidateConnServer(w, node);
      facts.push({ conn_server: { sha256: server.sha256, binary: server.binary, over: server.promoted } });
      const grant = (consumer: string, serving: string = node) => ok("PUT", `/nodes/${serving}/access/${consumer}`).data;
      const revoke = (consumer: string, serving: string = node) => ok("DELETE", `/nodes/${serving}/access/${consumer}`).data;

      await section(observations, "profiles", async () => {
        const profiles = "/conn/profiles";
        refuse([[409, "extension.disabled", "GET", profiles]]);
        extend("conn", "ai-router", "tasks");
        const made = ok("POST", profiles, { name: "proof-conn" }, { status: 201 }).data;
        matches(made, { name: "proof-conn", settings_version: 1 });
        expect(ok("GET", profiles).data.map((row: any) => row.id)).toContain(made.id);
        expect(ok("PUT", "/conn/me/profile", { profile_id: made.id }).data).toMatchObject({ name: "gateway", profile: { id: made.id } });
        expect(ok("GET", "/conn/me").data).toMatchObject({ name: "gateway", profile: { name: "proof-conn" } });
        const at = `${profiles}/${made.id}/settings`;
        const patch = (section: string, version: number, value: object) => ({ sections: { [section]: { version, value } } });
        const hidden = { schema: 1, threads: [] };
        expect(ok("PATCH", at, patch("sidebarHiddenThreads", 0, hidden)).data.sections.sidebarHiddenThreads.version).toBe(1);
        const tabs = (url: string) => ({
          schema: 1,
          threads: [{ environmentId: "proof", threadId: "t1", tabs: [{ id: "page", kind: "browser", destination: { type: "url", url } }], selected: "page" }],
        });
        const page = tabs("https://app.example.test/?tab=open");
        expect(ok("PATCH", at, patch("threadTabs", 0, page)).data.settings.threadTabs).toEqual(page);
        const secret = patch("threadTabs", 1, tabs("https://app.example.test/?token=synthetic-marker"));
        project("proof-panels", { type: "generic" });
        const panels = (url: string) => ({ schema: 2, items: [{ id: "tasks", driver: "orbit", name: "Tasks", orbitProject: "proof-panels", dev: { node: "gateway", path: "/srv/workspace/tasks", url } }] });
        const local = panels("http://localhost:5173/"), secure = panels("https://tasks-status-icons.orbit.example/__orbit/vite/");
        ok("PATCH", at, patch("panels", 0, local));
        const remote = patch("panels", 1, panels("http://tasks-status-icons.orbit.example:5173/"));
        refuse(
          [
            [409, "conn.settings_version_conflict", "PATCH", at, patch("sidebarHiddenThreads", 0, hidden)],
            [422, "validation.failed", "PATCH", at, remote],
            [422, "validation.failed", "PATCH", at, secret],
            [404, "not_found", "GET", profiles + "/no-such-profile/settings"],
            [422, "validation.failed", "POST", profiles, { name: "" }],
          ],
          () => ok("GET", at).data,
        );
        expect(Object.keys(JSON.parse(request(w, at, "PATCH", remote).text).error.details)).toEqual(["sections.panels.value.items.0.dev.url"]);
        expect(request(w, at, "PATCH", secret).text).not.toContain("synthetic-marker");
        expect(ok("PATCH", at, patch("panels", 1, secure)).data.sections.panels.version).toBe(2);
        expect(ok("GET", at).data.settings.panels).toEqual(secure);
      });

      await section(observations, "a host's own Conn Server", async () => {
        const environment = "env-proof-host";
        const host = stub(w, "gateway", "host-conn", 8111, {
          "GET /.well-known/conn/environment": { body: { environmentId: environment, label: "Proof host" } },
          "GET /api/auth/session": { body: { authenticated: true, expiresAt: "2099-01-01T00:00:00Z" } },
          "GET /api/auth/clients": { body: [{ sessionId: "admin-current", subject: "cli-issued-session", current: true, client: { label: "Orbit Hub" } }] },
          "POST /api/auth/clients/revoke": { body: { ok: true } },
          "POST /api/auth/logout": { body: { ok: true } },
        });
        const secret = crypto.randomUUID();
        protect(secret);
        const body = { environment_id: environment, label: "Proof host", url: host.url, admin_session: secret, is_primary_agent: true };
        const session = `/conn/environments/${environment}/session`;
        refuse([
          [422, "validation.failed", "POST", "/conn/environments", { ...body, url: "https://not-this-node.example.test" }],
          [404, "not_found", "GET", session],
        ]);
        const made = quiet(() => ok("POST", "/conn/environments", body)).data;
        matches(made, { node: "gateway", environment_id: environment, label: "Proof host", is_primary_agent: true });
        expect(made).not.toHaveProperty("admin_session");
        // Only the Node's own Agent issues a session. This Node has none that serves this environment, and
        // the Hub asks the server for neither a pairing link nor a token instead.
        refuse([[409, "conn.environment_unavailable", "GET", session]]);
        const asked = host.requests().map((r) => r.path);
        expect(asked).toContain("/api/auth/clients");
        expect(asked.filter((path) => /pairing|oauth/.test(path))).toEqual([]);
        expect(records(w, "SELECT count(*) AS n FROM conn_node_held_sessions")).toEqual([{ n: 0 }]);
        const gone = () => quiet(() => ok("DELETE", "/conn/environments/" + environment)).data.removed;
        expect([gone(), gone()]).toEqual([true, false]);
        refuse([[404, "not_found", "GET", session]]);
        exec(w, "gateway", ["systemctl", "stop", "proof-host-conn"]);
      });

      const { shop, home, conn } = await section(observations, "an Instance's Conn Server", async () => {
        const shop = project("proof-conn");
        ok("PATCH", "/projects/proof-conn", { external_domains: ["proof-annotate.example.com"] });
        const home = await awake((await create("proof-conn")).id);
        // What runs is this checkout's build, in the place of the release the Node was given.
        const [running, version] = inside(w, node, home.container, `pid=$(systemctl show conn-server -p MainPID --value); sha256sum /proc/$pid/exe | cut -d' ' -f1; systemctl is-active conn-server`).split("\n");
        expect([running, version]).toEqual([server.binary, "active"]);
        const { conn } = show(home.id);
        matches(conn, { environment_id: expect.any(String), url: expect.any(String) });
        return { shop, home, conn: show(home.id).conn as { environment_id: string; url: string } };
      });

      const session = `/conn/environments/${conn.environment_id}/session`;
      const filings = `/conn/environments/${conn.environment_id}/thread-filings`;
      await section(observations, "sessions and filings need a grant", async () => {
        const as = { as: guest } as const;
        // Whatever this Node was given at first, it starts with nothing here.
        for (const serving of [node, "gateway", guest]) revoke(guest, serving);
        refuse([
          [403, "node_access.required", "GET", session, undefined, as],
          [403, "node_access.required", "PUT", filings + "/thread-proof", { project_id: shop.id }, as],
          [403, "node_access.required", "POST", "/annotations", annotations({ w, steps, project: shop, instance: home, environment: conn.environment_id, as: guest }).intake("t", "c", "Proof"), as],
          [404, "not_found", "GET", "/conn/environments/no-such-environment/session"],
          [404, "not_found", "GET", "/conn/environments/no-such-environment/thread-filings"],
          [404, "not_found", "PUT", "/conn/environments/no-such-environment/thread-filings/thread-proof", { project_id: 1 }],
          [404, "not_found", "DELETE", "/conn/environments/no-such-environment/thread-filings/thread-proof"],
        ]);
        expect(grant(guest)).toMatchObject({ already_exists: false });
        const held = steps.admit("GET", session, undefined, { kind: "conn.session_hold", as });
        expect((await wait(held.id)).status).toBe("succeeded");
        const reply = quiet(() => request(w, session, "GET", undefined, as));
        const { data } = JSON.parse(reply.text);
        protect(data.access_token);
        expect([reply.status, reply.headers["cache-control"], data.environment_id, data.token_type, data.expires_at, "pairing_id" in data]).toEqual([200, "no-store", conn.environment_id, "Bearer", null, false]);
        // The token opens this very server, and nothing without it does.
        // It reaches curl in a file of the Node's root, on stdin, and is on no command line.
        const file = "/run/proof-bearer";
        const opens = (token?: string) => {
          try {
            if (token) exec(w, node, ["bash", "-c", 'umask 077; cat >"$1"', "bearer", file], `Authorization: Bearer ${token}\n`);
            const headers = ["X-Conn-Orchestration-Protocol: 2", ...(token ? ["@" + file] : [])];
            return request(w, new URL("/api/orchestration/shell", conn.url).href, "GET", undefined, { as: node, headers }).status;
          } finally {
            exec(w, node, ["rm", "-f", file]);
          }
        };
        const before = [opens(data.access_token), opens()];
        expect(before).toEqual([200, 401]);

        const filed = quiet(() => ok("PUT", filings + "/thread-proof", { project_id: shop.id }, as)).data;
        matches(filed, { environment_id: conn.environment_id, thread_id: "thread-proof", project: { id: shop.id, slug: "proof-conn" } });
        expect(ok("GET", filings, undefined, as).data).toHaveLength(1);
        const unfile = () => ok("DELETE", filings + "/thread-proof", undefined, as).data.removed;
        expect([unfile(), unfile()]).toEqual([true, false]);
        expect(records(w, "SELECT count(*) AS n FROM project_thread_filings")).toEqual([{ n: 0 }]);

        // Without the grant the session ends on the server too, not only at the Hub.
        expect(revoke(guest)).toMatchObject({ already_absent: false });
        let revoked: any;
        await until("the revocation", 30, () => !!(revoked = ok("GET", "/operations?kind=conn.pairing_revoke&limit=1").data[0]));
        const done = await wait(revoked.id);
        expect(done).toMatchObject({ status: "succeeded", result: { consumer: guest, serving: node } });
        expect(done.result.instances).toEqual([{ instance_id: home.id, revoked: [expect.any(String)], absent: [] }].map((row) => expect.objectContaining(row)));
        expect(opens(data.access_token)).toBe(401);
        refuse([
          [403, "node_access.required", "GET", session, undefined, as],
          [403, "node_access.required", "GET", "/operations/" + held.id, undefined, as],
          [403, "node_access.required", "GET", filings, undefined, as],
        ]);
        expect(records(w, `SELECT count(*) AS n FROM conn_held_sessions WHERE instance_id = ${home.id}`)).toEqual([{ n: 0 }]);
      });

      await section(observations, "annotations", async () => {
        const context = { w, steps, project: shop, instance: home, environment: conn.environment_id, as: guest } as const;
        const unknown = { environment_id: "no-such-environment", thread_id: "t" };
        const query = "?environment_id=no-such-environment&thread_id=t";
        refuse([
          [404, "not_found", "GET", "/annotations" + query],
          [404, "not_found", "GET", "/annotations/1/screenshot" + query],
          [404, "not_found", "DELETE", "/annotations/1" + query],
          [404, "not_found", "PATCH", "/annotations/1", { ...unknown, expected_revision: 1, comment: "Edit" }],
          [404, "not_found", "POST", "/annotations/1/reassign", { ...unknown, expected_revision: 1, to: unknown }],
          ...["claim", "complete", "release"].map((action) => [404, "not_found", "POST", `/annotations/1/${action}`, unknown] as [number, string, string, string, object]),
        ]);
        grant(guest);
        const a = annotations(context);
        const shot = quiet(() => {
          intakeAndClaims(context, a);
          completeAndRelease(context, a);
          cursors(context, a);
          return screenshots(context, a);
        });
        await archived(context, a);
        revoke(guest);
        const as = { as: guest } as const;
        refuse([
          [403, "node_access.required", "GET", "/annotations" + a.query("thread-shot"), undefined, as],
          [403, "node_access.required", "GET", shot.at, undefined, as],
          [403, "node_access.required", "PUT", ...shot.put],
        ]);
        expect(records(w, `SELECT bytes, width, height FROM annotation_assets WHERE sha256 = '${pngDigest}'`)).toEqual([{ bytes: 69, width: 4, height: 3 }]);
        await targets(context);
        // A neighbour on the same Node is as far away as any other. A Node asks at all once it has a grant.
        grant(node, guest);
        const sibling = await create("proof-conn", "sibling");
        expect(servicesDoor(w, home.container, conn.environment_id, show(sibling.id).conn.environment_id)).toEqual(["200", "404"]);
        await steps.destroy(sibling.id);
        facts.push({ files: files(w, 1) });
      });

      // ---- what a turn asks, on its way from the Conn Server through the Agent to the Hub ----
      await section(observations, "every request of a turn", async () => {
        const model = scriptedModel(w, "event-path");
        ok("POST", "/ai-router", { cliproxy_url: model.url, ...routerKeys });
        ok("PATCH", "/task-models", taskModels);
        // The task's copy is made from this Instance's seed, which the deploy of a new commit renews. So it starts
        // with the rule that asks before this one command.
        inside(w, node, home.container, `install -d -m755 /etc/claude-code; umask 022; echo '{"permissions": {"ask": ["Bash(ls -la /srv/workspace)"]}}' >${managedSettings}`);
        script(w, "gateway", `g() { git -c safe.directory='*' -c user.name=proof -c user.email=proof@example.test -C /srv/${shop.slug}.git "$@"; }
g update-ref refs/heads/main "$(g commit-tree -p main -m 'one more' 'main^{tree}')"`);
        await run("POST", `/instances/${home.id}/deploy`, undefined, { kind: "instance.deploy", node, seconds: 180 });
        ok("PATCH", `/nodes/${node}/settings`, { task_instances: true, task_slots: 2 });
        const { task: read, todo, start } = tasks(steps);
        const task = todo(shop.id, "Proof event path", brief("PROOF-ASK: the proof needs a question and an approval open at once.", "The Hub keeps both requests and resolves each once."));
        const shown = () => read(task);
        const copy = show((await start(task)).result.instance_id);
        const attention = (reason: string | null) => ({ needs_attention: reason !== null, attention: reason === null ? null : expect.objectContaining({ reason }) });
        await until("the approval", 180, () => shown().attention?.reason === "approval");
        const thread = shown().interactive.agent.thread_id as string;
        const conn = connSession(w, node, copy);
        const first = await conn.thread(thread);
        const { pending_question: question, pending_approval: approval } = first;
        expect([question, approval]).toEqual([expect.any(String), expect.any(String)]);
        const event = (kind: string, request: string | null, type: string): Wanted => ({ id: `${thread}:${kind}:${request}`, type });
        const [asked, approve] = [event("waiting_for_input", question, "input"), event("waiting_for_input", approval, "approval")];
        // What the Hub still holds open for the accepted turn, oldest first.
        const holds = (requests: [string | null, string][], reason: string | null) => {
          const [row] = records(w, `SELECT json_extract(state, '$.step.Agent.turn.Accepted.requests') AS open FROM task_workflows WHERE task_id = ${task}`);
          expect(JSON.parse(row.open).map((r: any) => [r.id, r.reason])).toEqual(requests);
          const { needs_attention, attention: shownAttention } = shown();
          expect({ needs_attention, attention: shownAttention }).toEqual(attention(reason));
        };
        const both: [string | null, string][] = [[question, "agent_question"], [approval, "approval"]];
        facts.push({ events: await expectEvents(w, copy.id, [asked, approve]) });
        holds(both, "approval");

        // A new name and a filing are the server's own business.
        const renamed = await conn.call("conn_thread_update", { threadId: thread, action: "rename", title: "Proof renamed" });
        expect([renamed.error, renamed.result?.title]).toEqual([null, "Proof renamed"]);
        // The server itself files a thread over the fleet's tunnel, at hub.orbit. This world has neither.
        const own = `/conn/environments/${copy.conn.environment_id}/thread-filings`;
        grant(guest);
        quiet(() => ok("PUT", `${own}/${encodeURIComponent(thread)}`, { project_id: shop.id }, { as: guest }));
        expect(ok("GET", own, undefined, { as: guest }).data).toEqual([expect.objectContaining({ thread_id: thread, project: expect.objectContaining({ slug: shop.slug }) })]);
        expect(await conn.thread(thread)).toMatchObject({ title: "Proof renamed", pending_question: question, pending_approval: approval });
        await expectEvents(w, copy.id, [asked, approve]);
        holds(both, "approval");

        // The question sits hidden behind the approval. It is answered while the Agent cannot hear of it.
        const restore = relayCut(w, node, copy.container);
        try {
          const answered = await conn.call("conn_pending_request", { action: "respond", threadId: thread, requestId: question, answers: { "Proceed with the event path proof?": "Yes" } });
          expect(answered.error).toBeNull();
          await until("the answer", 60, async () => (await conn.thread(thread)).pending_question === null);
          expect((await conn.thread(thread)).pending_approval).toBe(approval);
          await expectEvents(w, copy.id, [asked, approve], { settle: 8 });
          holds(both, "approval");
        } finally {
          restore();
        }
        expect(relayIsCut(w, node)).toBe(false);
        // Back again, the Agent finds the question gone and says so once. The approval stays open.
        const cleared = event("input_resolved", question, "cleared");
        await expectEvents(w, copy.id, [asked, approve, cleared], { settle: 6 });
        holds([both[1]], "approval");

        expect((await conn.call("conn_thread_interrupt", { threadId: thread })).error).toBeNull();
        const all = [asked, approve, cleared, event("input_resolved", approval, "cleared")];
        await expectEvents(w, copy.id, all);
        holds([], null);
        await run("POST", `/tasks/${task}/cancel`, undefined, { kind: "tasks.cancel", seconds: 120 });
        expect(shown()).toMatchObject({ status: "cancelled", interactive: { phase: "ended" } });
        expect(api(w, "/instances/" + copy.id).status).toBe(404);
        facts.push({ events: await expectEvents(w, copy.id, all), model: model.hits() });
        expect(model.hits()).toEqual({ ask: 1 });
        for (const key of Object.values(routerKeys)) expect(JSON.stringify(dotenv(w, node, home.container))).not.toContain(key);
        outcomes.push({ id: "event-path", lane: "LIVE", status: "4", code: "each once, in order" });
      });
    }),
  900_000,
);
