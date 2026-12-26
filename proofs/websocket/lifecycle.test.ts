import { expect, test } from "bun:test";
import { protect } from "../lib/diagnostics";
import { matches, record, section } from "../lib/evidence";
import { broker, fixture } from "../lib/fixture";
import { exec, script, until } from "../lib/incus";
import { environment, inside, instances, records } from "../lib/instances";
import { agentAway } from "../lib/lifecycle";

const node = "dev";
const apps = "/websocket-apps";
const KEYS = ["BROADCAST_CONNECTION", "REVERB_APP_ID", "REVERB_APP_KEY", "REVERB_APP_SECRET", "REVERB_HOST", "REVERB_PORT", "REVERB_SCHEME"];

test(
  "Reverb serves each WebSocket app to its Instance, follows every credential change without a restart, and forgets nothing else",
  () =>
    record("app", "websocket/app-create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, power, online, destroy } = instances(w, observations);
      const show = (name: string) => ok("GET", `${apps}/${name}`).data;
      const registry = () => ok("GET", "/websocket-registry").data;
      const change = (method: string, path: string, kind: string, body?: object, more: object = {}) =>
        run(method, path, body, { kind, seconds: 60, ...more });
      const add = (name: string) => change("POST", apps, "websocket.app_create", { name });
      const remove = (name: string) => change("DELETE", `${apps}/${name}`, "websocket.app_destroy");
      const rotate = (name: string) => change("POST", `${apps}/${name}/rotate`, "websocket.app_rotate");
      const attachment = (id: number, name: string) => `/instances/${id}/websocket-apps/${name}`;
      const attach = (id: number, name: string) => change("PUT", attachment(id, name), "instance.websocket_add");
      const detach = (id: number, name: string) => change("DELETE", attachment(id, name), "instance.websocket_remove");

      // The server's own registry, without the secrets it holds, and the container that reads it.
      const projection = () =>
        JSON.parse(
          exec(w, node, ["python3", "-c", "import json; r = json.load(open('/var/lib/orbit/reverb/apps.json')); print(json.dumps({'revision': r['revision'], 'apps': {a['app_id']: a['key'] for a in r['apps']}}))"]),
        ) as { revision: number; apps: Record<string, string> };
      const serves = (app: any, there = true) =>
        until(`Reverb ${there ? "serves" : "drops"} ${app.name}`, 15, () => (projection().apps[app.app_id] === app.key) === there, true);
      const reverb = () => exec(w, node, ["docker", "inspect", "--format", "{{.Id}} {{.State.StartedAt}} {{.State.Running}}", "orbit-websocket"]);
      const secretless = (value: unknown) => expect(JSON.stringify(value)).not.toMatch(/"(previous_)?secret"/);

      // Be the application and one of its visitors, from the Instance's own container, with what its `.env` holds.
      const credentials = (container: string) => {
        const env = environment(w, node, container);
        protect(env.REVERB_APP_SECRET);
        return env;
      };
      const client = fixture(w, node, "pusher.py");
      const talk = (container: string, env: Record<string, string>, data: unknown) => {
        const ask = {
          host: env.REVERB_HOST, port: Number(env.REVERB_PORT), ca: "/etc/ssl/certs/ca-certificates.crt",
          app_id: env.REVERB_APP_ID, key: env.REVERB_APP_KEY, secret: env.REVERB_APP_SECRET, channel: "private-proof", data,
        };
        // The container finds the server by the name in its own hosts file, as the application does.
        const address = inside(w, node, container, `getent ahostsv4 ${env.REVERB_HOST} | awk 'NR == 1 { print $1 }'`);
        const reply = JSON.parse(
          inside(w, node, container, `python3 -I /run/pusher.py <<'ASK'\n${JSON.stringify({ ...ask, address })}\nASK`, { seconds: 60 }),
        );
        facts.push({ client: container, ...reply });
        return reply;
      };
      const heard = (data: unknown) => ({ connected: true, subscribed: true, published: 200, received: data, error: null });

      const first = await section(observations, "registry and names", async () => {
        const start = registry();
        matches(start, { epoch: expect.stringMatching(/./), revision: expect.any(Number), pending: [] });
        expect(start.nodes).toEqual([
          { node, epoch: start.epoch, revision: expect.any(Number), address: w.ips.dev, bridge_address: expect.stringMatching(/^10\./), applied_at: expect.any(String) },
        ]);
        const op = await add("proof-chat");
        expect(op.input).toEqual({ name: "proof-chat", app_id: expect.any(String), revision: start.revision + 1 });
        expect(op.result.revision).toBe(op.input.revision);
        secretless(op);
        const chat = show("proof-chat");
        expect(chat).toEqual({ id: expect.any(Number), name: "proof-chat", app_id: op.input.app_id, key: expect.any(String), credential_generation: 1, created_at: expect.any(String), revision: op.result.revision, instance_ids: [] });
        expect(registry()).toMatchObject({ epoch: start.epoch, revision: op.result.revision, pending: [] });
        await serves(chat);
        await add("proof-other");
        quiet(() => {
          const page = call("GET", `${apps}?limit=1`);
          expect(page.data.map((app: any) => app.name)).toEqual(["proof-chat"]);
          const rest = call("GET", `${apps}?limit=1&cursor=${encodeURIComponent(page.meta.next_cursor)}`);
          expect([rest.data.map((app: any) => app.name), rest.meta.next_cursor]).toEqual([["proof-other"], null]);
          expect(registry().epoch).toBe(start.epoch);
          secretless(page.data);
        });
        // Orbit's own app is reserved, wherever a name can be given. It is stored under its former name, `gateway`,
        // which nobody may take either.
        exec(w, "gateway", ["sqlite3", "/var/lib/orbit/hub.db", ".timeout 10000", "INSERT INTO websocket_apps (name, app_id, key, secret, credential_generation, created_at) SELECT 'gateway', 'proof-reserved', 'proof-reserved', secret, 1, created_at FROM websocket_apps WHERE name = 'proof-chat'"]);
        refuse(
          [
            ...["BAD_NAME", "gateway", "hub", "proof-chat", "-dash", ""].map((name) => [422, "validation.failed", "POST", apps, { name }] as [number, string, string, string, object]),
            [422, "validation.failed", "POST", apps, { name: "proof-extra", extra: true }],
            [422, "validation.failed", "GET", apps + "?limit=0"],
            [404, "not_found", "GET", apps + "/no-such-app"],
            [404, "not_found", "DELETE", apps + "/no-such-app"],
            [404, "not_found", "POST", apps + "/no-such-app/rotate"],
            [409, "websocket.app_reserved", "POST", apps + "/hub/rotate"],
            [409, "websocket.app_reserved", "DELETE", apps + "/hub"],
            [403, "peer.identity_unknown", "GET", "/websocket-registry", undefined, { as: "denied" }],
          ],
          registry,
        );
        exec(w, "gateway", ["sqlite3", "/var/lib/orbit/hub.db", ".timeout 10000", "DELETE FROM websocket_apps WHERE name = 'gateway'"]);
        return chat;
      });

      const { instance, served } = await section(observations, "attach and talk", async () => {
        project("proof-ws");
        const instance = await awake((await create("proof-ws")).id);
        script(w, node, `incus file push --project orbit-instances --mode 0644 ${client} ${instance.container}/run/pusher.py`);
        refuse([
          [404, "not_found", "PUT", attachment(instance.id, "no-such-app")],
          [404, "websocket.attachment_missing", "DELETE", attachment(instance.id, "proof-chat")],
        ]);
        const op = await attach(instance.id, "proof-chat");
        secretless(op);
        expect(show("proof-chat").instance_ids).toEqual([instance.id]);
        const env = credentials(instance.container);
        expect(Object.keys(env)).toEqual(expect.arrayContaining(KEYS));
        expect(env).toMatchObject({ REVERB_APP_ID: first.app_id, REVERB_APP_KEY: first.key, REVERB_SCHEME: "https", REVERB_HOST: "reverb.test" });
        const said = { text: crypto.randomUUID() };
        expect(talk(instance.container, env, said)).toEqual(heard(said));
        // The same attachment again changes nothing, and an attached app stays.
        quiet(() => expect(ok("PUT", attachment(instance.id, "proof-chat")).data).toMatchObject({ code: "websocket.attachment_unchanged" }));
        refuse([
          [409, "websocket.app_in_use", "DELETE", apps + "/proof-chat"],
          [404, "websocket.attachment_missing", "DELETE", attachment(instance.id, "proof-other")],
        ]);
        return { instance, served: env };
      });

      await section(observations, "rotate", async () => {
        const server = reverb();
        expect(server).toEndWith(" true");
        const op = await rotate("proof-chat");
        expect(op.input).toMatchObject({ name: "proof-chat", app_id: first.app_id, credential_generation: 2 });
        expect(op.result.instance_rollout).toEqual([{ instance_id: instance.id, changed: true }]);
        secretless(op);
        const next = show("proof-chat");
        expect(next).toMatchObject({ app_id: first.app_id, credential_generation: 2 });
        expect(next.key).not.toBe(first.key);
        await serves(next);
        const env = credentials(instance.container);
        expect(env).toMatchObject({ REVERB_APP_ID: first.app_id, REVERB_APP_KEY: next.key });
        expect(env.REVERB_APP_SECRET).not.toBe(served.REVERB_APP_SECRET);
        const said = { text: crypto.randomUUID() };
        expect(talk(instance.container, env, said)).toEqual(heard(said));
        // The old key and secret open nothing, not even beside each other's successor.
        for (const [label, old] of Object.entries({ both: served, secret: { ...env, REVERB_APP_SECRET: served.REVERB_APP_SECRET } })) {
          const reply = talk(instance.container, old, said);
          expect({ label, ...reply }).toMatchObject({ label, subscribed: false, published: 401, received: null });
        }
        // Not even the server's process changed. It read the file it was given.
        expect(reverb()).toBe(server);

        // A sleeping Instance takes no write. It has the new credentials by the time it serves again.
        await power(instance.id, "sleep");
        expect((await rotate("proof-chat")).result.instance_rollout).toEqual([{ instance_id: instance.id, status: "skipped", changed: false, reason: "asleep" }]);
        await power(instance.id, "wake");
        const woken = credentials(instance.container);
        expect(woken.REVERB_APP_KEY).toBe(show("proof-chat").key);
        expect(talk(instance.container, woken, said)).toEqual(heard(said));
      });

      await section(observations, "disconnect and recover", async () => {
        const server = reverb();
        const away = agentAway(w, node);
        try {
          // The Node still counts as online, so the change is admitted. Its Agent hears nothing of it.
          await add("proof-late");
          expect(projection().apps).not.toHaveProperty(show("proof-late").app_id);
          away.cut();
          await online(node, false, 60);
          refuse([
            [409, "websocket.runtime_unavailable", "POST", apps, { name: "proof-offline" }],
            [409, "websocket.runtime_unavailable", "POST", apps + "/proof-late/rotate"],
            [409, "websocket.runtime_unavailable", "DELETE", apps + "/proof-late"],
            [409, "websocket.runtime_unavailable", "POST", "/websocket-sync"],
          ]);
          // Reverb keeps what it had meanwhile.
          expect(projection().apps).toMatchObject({ [first.app_id]: show("proof-chat").key });
          expect(reverb()).toBe(server);
        } finally {
          away.resume();
        }
        await online(node);
        await serves(show("proof-late"));
        const said = { text: "after the reconnect" };
        expect(talk(instance.container, credentials(instance.container), said)).toEqual(heard(said));
      });

      await section(observations, "repair the bucket", async () => {
        const held = () => broker(w, "keys", "websocket_apps") as string[];
        const late = show("proof-late");
        const good = held();
        expect(good).toEqual(expect.arrayContaining([first.app_id, late.app_id]));
        const orphan = "proof0orphan0proof00";
        const drifted = broker(w, "drift", "websocket_apps", late.app_id, orphan) as string[];
        expect(drifted).toContain(orphan);
        expect(drifted).not.toContain(late.app_id);
        const before = registry();
        const op = await change("POST", "/websocket-sync", "websocket.sync");
        expect(op.input).toMatchObject({ epoch: before.epoch, revision: before.revision });
        const { applied_at: _, ...after } = registry();
        expect(after).toMatchObject({ epoch: before.epoch, revision: before.revision, pending: [] });
        // The sync also leaves the marker that tells every Agent to read the registry again.
        expect(held().filter((key) => key !== "_refresh")).toEqual(good.filter((key) => key !== "_refresh"));
        await serves(late);
        expect(projection().apps).not.toHaveProperty(orphan);
        facts.push({ bucket: { good, drifted, repaired: held() } });
      });

      await section(observations, "detach, destroy and use the name again", async () => {
        const last = credentials(instance.container);
        await detach(instance.id, "proof-chat");
        expect(show("proof-chat").instance_ids).toEqual([]);
        const bare = environment(w, node, instance.container);
        for (const key of KEYS) expect(bare).not.toHaveProperty(key);
        const old = show("proof-chat");
        await remove("proof-chat");
        await serves(old, false);
        refuse([[404, "not_found", "GET", apps + "/proof-chat"]]);
        expect(broker(w, "keys", "websocket_apps")).not.toContain(old.app_id);
        await add("proof-chat");
        const again = show("proof-chat");
        expect(again).toMatchObject({ credential_generation: 1, instance_ids: [] });
        expect([again.app_id, again.key]).not.toContain(old.app_id);
        await serves(again);
        await attach(instance.id, "proof-chat");
        const env = credentials(instance.container);
        expect(env.REVERB_APP_ID).toBe(again.app_id);
        const said = { text: "a new app" };
        expect(talk(instance.container, env, said)).toEqual(heard(said));
        expect(talk(instance.container, { ...last, REVERB_HOST: env.REVERB_HOST }, said)).toMatchObject({ subscribed: false, received: null });
        outcomes.push({ id: "the old app's credentials", lane: "LIVE", status: "refused", code: "unknown app" });
      });

      await section(observations, "without a server", async () => {
        await destroy(instance.id);
        expect(show("proof-chat").instance_ids).toEqual([]);
        await run("DELETE", `/nodes/${node}/roles/websocket`, { force: true }, { kind: "node.role_remove", node, seconds: 180 });
        const gone = () => exec(w, node, ["bash", "-c", "docker ps -aq --filter name=orbit-websocket; ls -d /var/lib/orbit/reverb /etc/tmpfiles.d/orbit-reverb.conf 2>/dev/null || true"]);
        expect(gone()).toBe("");
        refuse([
          [409, "websocket.runtime_unavailable", "POST", apps, { name: "proof-nowhere" }],
          [409, "websocket.runtime_unavailable", "POST", "/websocket-sync"],
        ]);
        // The apps are the Gateway's. A server that comes back serves every one of them.
        await run("POST", `/nodes/${node}/roles`, { role: "websocket" }, { kind: "node.role_add", node, seconds: 300 });
        for (const name of ["proof-chat", "proof-late", "proof-other"]) await serves(show(name));
        for (const name of ["proof-chat", "proof-late", "proof-other"]) await remove(name);
        expect(projection().apps).toEqual({});
        expect(records(w, "SELECT count(*) AS n FROM websocket_apps")).toEqual([{ n: 0 }]);
      });
    }),
  900_000,
);
