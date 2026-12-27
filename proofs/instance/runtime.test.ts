import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { php } from "../lib/fixture";
import { exec, script, settle, until } from "../lib/incus";
import { environment, inside, instances, records } from "../lib/instances";
import { tunnel } from "../lib/tunnel";

const node = "dev";
const holder = "app-a";

test(
  "a development Instance serves real frameworks, keeps its environment, delivers mail, and sleeps until a visit",
  () =>
    record("app", "instance/wake", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, refuse, project, create, awake, power, show } = instances(w, observations);
      const at = (instance: any, source: string, user?: string) => inside(w, node, instance.container, source, { user });
      const apps = ["laravel", "symfony"] as const;
      const domain = (app: string) => `proof-${app}.test`;
      const instance = {} as Record<(typeof apps)[number], any>;

      function refusals() {
        refuse(
          [
            ...["sleep", "wake", "mailpit/setup"].map((action) => [404, "not_found", "POST", "/instances/999999/" + action] as [number, string, string, string]),
            [404, "not_found", "PUT", "/instances/999999/environment/APP_NAME", { value: "proof" }],
            [404, "not_found", "POST", "/instances/999999/environment/sync", {}],
          ],
          () => ok("GET", "/instances").data,
        );
      }

      async function served() {
        await settle(
          apps.map(async (app) => {
            project("proof-" + app, { type: app + "-app" });
            const made = await create("proof-" + app, "default", { domain: domain(app) });
            // An idle default goes to sleep by itself, and stays asleep when its Node starts.
            expect(made.power).toBe("asleep");
            instance[app] = await awake(made.id);
          }),
        );
      }

      // A same-commit deploy repairs the web bridge, while PHP CLI stays outside it.
      async function repaired() {
        const current = instance.laravel;
        // Check the deploy's repair before any wake can repair it too.
        ok("PATCH", "/instances/" + current.id, { never_sleep: true });
        const { packages } = Bun.YAML.parse(readFileSync("crates/core-yaml/core.yaml", "utf8")) as { packages: Record<string, { version: string }> };
        const version = packages["php-data-bridge"].version;
        const probe = "/srv/workspace/public/bridge-test.php";
        const write = `printf '%s' '<?php echo PHP_SAPI, " ", defined("PHP_DATA_BRIDGE_VERSION") ? PHP_DATA_BRIDGE_VERSION : "off";' >${probe}
chown agent:www-data ${probe}`;
        at(current, write);
        const web = "curl -fsS --noproxy '*' http://127.0.0.1:8080/bridge-test.php";
        expect(at(current, "php " + probe)).toBe("cli off");
        expect(at(current, web)).toBe("frankenphp " + version);
        const commit = at(current, "cd /srv/workspace; git rev-parse HEAD", "agent");
        expect(commit).toBe(w.commits!.A);
        at(current, "rm /etc/orbit/php-data-bridge/*.tar.gz");
        expect(at(current, web)).toBe("frankenphp off");
        expect(at(current, "find /etc/orbit/php-data-bridge -name '*.tar.gz' -type f | wc -l")).toBe("0");
        at(current, "rm " + probe);
        const deployed = await run("POST", `/instances/${current.id}/deploy`, { commit }, { kind: "instance.deploy", node, seconds: 180 });
        expect(deployed.result).toMatchObject({ deployed: false, commit });
        expect(show(current.id).power).toBe("awake");
        expect(at(current, "cd /srv/workspace; git rev-parse HEAD", "agent")).toBe(commit);
        expect(at(current, "find /etc/orbit/php-data-bridge -name '*.tar.gz' -type f | wc -l")).toBe("1");
        at(current, write);
        expect(at(current, web)).toBe("frankenphp " + version);
        expect(at(current, "php " + probe)).toBe("cli off");
        at(current, "rm " + probe);
        ok("PATCH", "/instances/" + current.id, { never_sleep: null });
        facts.push({ bridge_repair: { instance: current.id, commit, version, deployed: deployed.result.deployed } });
      }

      // Both frameworks answer through the managed PHP Data Bridge and, from a sibling that has
      // it switched off, without it. The receipt keeps facts and digests of what they said.
      async function bridges() {
        await settle(
          apps.map(async (app) => {
            const { container } = await awake(instance[app].id);
            const staged = await php(w, node, "stage", app, container);
            facts.push({ staged });
            expect(staged.failures).toEqual([]);
            const checked = await php(w, node, "check", app, container);
            facts.push({ checked });
            expect(checked.failures).toEqual([]);
            expect(checked.passes).toEqual({ enabled: 3, disabled: 3 });
            const stopped = await php(w, node, "stop", app, container);
            expect(stopped.failures).toEqual([]);
            outcomes.push({ id: "bridge-" + app, lane: "N", status: "200", code: staged.framework_installed });
          }),
        );
      }

      async function environments() {
        const { id, container } = instance.laravel;
        const path = `/instances/${id}/environment`;
        const kind = { kind: "instance.sync_environment", node };
        const secret = "proof-" + crypto.randomUUID();
        protect(secret);
        const env = () => environment(w, node, container);
        const stat = () => at(instance.laravel, "stat -c '%U:%G %a' /srv/workspace/.env");
        // The frameworks took the whole checkout, its `.env` included. Orbit writes that anew.
        await run("POST", path + "/sync", { force: true }, kind);
        const owner = stat();
        expect(owner).toBe("agent:www-data 640");
        const before = env();
        expect(before).toMatchObject({ APP_ENV: "development", APP_URL: "https://" + domain("laravel") });
        const stored = await run("PUT", path + "/PROOF_SECRET", { value: secret }, kind);
        expect(stored.result).toMatchObject({ keys: ["PROOF_SECRET"], environment: { added: ["PROOF_SECRET"], removed: [] } });
        await run("PUT", path + "/PROOF_PLAIN", { value: "with spaces" }, kind);
        expect(env()).toEqual({ ...before, PROOF_SECRET: secret, PROOF_PLAIN: "with spaces" });
        expect(stat()).toBe(owner);
        // The value is on the machine and nowhere else in the open.
        for (const open of ["/operations/" + stored.id, "/instances/" + id, "/activity?limit=50", "/operations?limit=50"])
          expect(request(w, open).text).not.toContain(secret);
        const rows = records(w, `SELECT key, value FROM instance_environment WHERE instance_id = ${id} AND key = 'PROOF_SECRET'`);
        expect(rows).toHaveLength(1);
        expect(rows[0].value).not.toContain(secret);
        refuse(
          [
            [422, "env.configuration_invalid", "PUT", path + "/not-a-valid-key", { value: "bad" }],
            [422, "env.configuration_invalid", "PUT", path + "/PROOF_LINES", { value: "a\nb" }],
            [422, "validation.failed", "PUT", path + "/PROOF_EXTRA", { value: "a", extra: 1 }],
          ],
          env,
        );

        // Somebody edits the file by hand: one line of their own, and one that Orbit owns.
        at(instance.laravel, "cd /srv/workspace; echo UNMANAGED_LOCAL=1 >>.env; sed -i 's/^PROOF_PLAIN=.*/PROOF_PLAIN=edited/' .env");
        await run("POST", path + "/sync", { force: false }, kind);
        expect(env()).toEqual({ ...before, PROOF_SECRET: secret, PROOF_PLAIN: "with spaces", UNMANAGED_LOCAL: "1" });
        const forced = await run("POST", path + "/sync", { force: true }, kind);
        expect(env()).not.toHaveProperty("UNMANAGED_LOCAL");
        expect(env()).toMatchObject({ PROOF_SECRET: secret, PROOF_PLAIN: "with spaces" });
        const again = await run("POST", path + "/sync", { force: true }, kind);
        facts.push({ sync: { forced: forced.result.changed, again: again.result.changed } });
        expect(again.result.changed).toBe(false);

        await power(id, "sleep");
        refuse(
          [
            [409, "process.target_inactive", "PUT", path + "/PROOF_SLEEPING", { value: "proof" }],
            [409, "process.target_inactive", "POST", path + "/sync", {}],
          ],
          () => [show(id).power, records(w, `SELECT count(*) AS n FROM instance_environment WHERE instance_id = ${id}`)],
        );
        expect(show(id).power).toBe("asleep");
        await power(id, "wake");
      }

      // The fleet's one Mailpit runs on another Node, on the address its tunnel holds.
      async function mail() {
        const { id, container } = instance.laravel;
        const setup = () => run("POST", `/instances/${id}/mailpit/setup`, undefined, { kind: "instance.mailpit_setup", node, seconds: 60 });
        const skipped = await setup();
        expect(skipped.result).toMatchObject({ mailpit: null, proxy: { status: "skipped", reason: "no_fleet_mailpit" } });
        await tunnel(w, [node, holder]);
        await run("POST", `/nodes/${holder}/roles`, { role: "mail-dev" }, { kind: "node.role_add", node: holder, seconds: 120 });
        await run("POST", `/nodes/${node}/converge`, { roles: ["app-dev"] }, { kind: "node.converge", seconds: 120 });
        const units = () =>
          at(instance.laravel, "for p in 1025 2525; do systemctl show orbit-mail-$p.socket orbit-mail-$p.service -p Id -p ActiveState -p InvocationID --value; done");
        const send = (label: string, port: number) =>
          at(instance.laravel, `printf 'Subject: ${label}-${port}\\r\\n\\r\\nproof\\r\\n' | curl -fsS --noproxy '*' --max-time 10 smtp://127.0.0.1:${port} --mail-from proof@orbit.test --mail-rcpt proof@orbit.test -T -`);
        const inbox = () => JSON.parse(exec(w, holder, ["curl", "-fsS", "--noproxy", "*", "http://127.0.0.2:8026/api/v1/messages"])).messages.map((m: any) => m.Subject).toSorted();
        const arrived = (...subjects: string[]) => until("the mail " + subjects, 10, () => subjects.every((s) => inbox().includes(s)));

        // Something stopped one of its ways out. Setup repairs that one.
        at(instance.laravel, "systemctl stop orbit-mail-1025.socket orbit-mail-1025.service");
        const repaired = await setup();
        expect(repaired.result.mailpit).toEqual({ address: w.ips[holder], port: 1025 });
        expect(["applied", "unchanged"]).toContain(repaired.result.proxy.status);
        for (const port of [1025, 2525]) send("repaired", port);
        await arrived("repaired-1025", "repaired-2525");
        // Doing it again restarts nothing, and the mail still goes.
        const running = units();
        const replay = await setup();
        expect(replay.result).toMatchObject({ mailpit: { address: w.ips[holder], port: 1025 }, proxy: { status: "unchanged" }, restarted: [] });
        expect(units()).toBe(running);
        for (const port of [1025, 2525]) send("replayed", port);
        await arrived("replayed-1025", "replayed-2525");
        expect(inbox()).toHaveLength(4);
        await run("DELETE", `/nodes/${holder}/roles/mail-dev`, { force: true }, { kind: "node.role_remove", node: holder, seconds: 120 });
        expect((await setup()).result).toMatchObject({ mailpit: null, proxy: { status: "skipped", reason: "no_fleet_mailpit" } });
        expect(inside(w, node, container, "cat /etc/systemd/system/orbit-mail-1025.service")).toContain(w.ips[holder] + ":1025");
        outcomes.push({ id: "mail", lane: "N", status: "succeeded", code: "delivered" });
      }

      const container = (name: string) => {
        const [found] = JSON.parse(exec(w, node, ["incus", "list", "--project", "orbit-instances", "--format=json", `^${name}$`]));
        return { status: found.status as string, autostart: found.config["boot.autostart"] ?? null, pid: found.state?.pid as number };
      };

      // Copies come from the seed on disk. Making one never wakes the default they come from.
      async function seeds() {
        const { id, container: name } = instance.symfony;
        await power(id, "sleep");
        expect(show(id).power).toBe("asleep");
        const asleep = container(name);
        expect(asleep).toMatchObject({ status: "Frozen", autostart: "false" });
        const one = await create("proof-symfony", "from-frozen");
        expect(one.power).toBe("awake");
        expect(container(one.container)).toMatchObject({ status: "Running", autostart: null });
        expect(container(name)).toEqual(asleep);
        // A machine that starts again finds its defaults stopped.
        exec(w, node, ["incus", "stop", "--force", "--project", "orbit-instances", name], "", 60);
        await create("proof-symfony", "from-stopped");
        expect(container(name).status).toBe("Stopped");
        expect(show(id).power).toBe("asleep");
        // A deploy of the default needs it, and lets it go back to sleep.
        const deployed = await run("POST", `/instances/${id}/deploy`, undefined, { kind: "instance.deploy", node, seconds: 180 });
        expect(deployed.result.power).toBe("asleep");
      }

      // Twenty-four visitors at once find it asleep. One wake serves them all.
      async function visits() {
        const { id, container: name } = instance.laravel;
        const version = `echo '<?php header("Cache-Control: no-store"); echo defined("PHP_DATA_BRIDGE_VERSION") ? PHP_DATA_BRIDGE_VERSION : "off";' >/srv/workspace/public/proof.php; chown agent:www-data /srv/workspace/public/proof.php`;
        at(instance.laravel, version);
        const ask = "curl -fsS --noproxy '*' http://127.0.0.1:8080/proof.php";
        const bridge = at(instance.laravel, ask);
        expect(bridge).toMatch(/^\d+\.\d+\.\d+$/);
        // Its bridge's archive disappears before it sleeps. The wake puts it back first.
        at(instance.laravel, "rm /etc/orbit/php-data-bridge/*.tar.gz");
        await power(id, "sleep");
        expect(container(name).status).toBe("Frozen");
        const operations = ok("GET", "/operations?limit=50").data.filter((o: any) => o.kind === "instance.wake").length;
        const ca = exec(w, node, ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]);
        exec(w, "allowed", ["tee", "/run/proof-ca.crt"], ca + "\n");
        const host = domain("laravel");
        const replies = script(
          w,
          "allowed",
          `cd /run
for i in $(seq 1 24); do
  curl -sS --noproxy '*' --max-time 30 --cacert proof-ca.crt --resolve ${host}:443:${w.ips.dev} -o visit-$i -w '%{http_code} %{time_total}\\n' https://${host}/proof.php >visit-$i.code 2>&1 &
done
wait
for i in $(seq 1 24); do echo "$(cat visit-$i.code) $(cat visit-$i)"; done`,
          60,
        ).split("\n");
        facts.push({ replies });
        expect(replies).toHaveLength(24);
        for (const reply of replies) expect(reply).toMatch(new RegExp(`^200 [\\d.]+ ${bridge.replaceAll(".", "\\.")}$`));
        await until("the Hub to know", 15, () => show(id).power === "awake");
        expect(container(name).status).toBe("Running");
        // The visit woke it on its own Node. Nobody had to ask the Hub for a wake.
        expect(ok("GET", "/operations?limit=50").data.filter((o: any) => o.kind === "instance.wake")).toHaveLength(operations);
        expect(at(instance.laravel, "ls /etc/orbit/php-data-bridge/*.tar.gz | wc -l")).toBe("1");
        expect(at(instance.laravel, ask)).toBe(bridge);
        // Waking what is awake changes nothing.
        const { pid } = container(name);
        await power(id, "wake");
        expect(container(name).pid).toBe(pid);
        outcomes.push({ id: "visits", lane: "N", status: "200", code: "woken" });
      }

      // Frozen as an Orbit Agent from before QUIC left it. An ordinary wake brings its idle Conn Server up to date.
      async function upgraded() {
        const { id, container: name } = instance.laravel;
        const unit = "/etc/systemd/system/conn-server.service";
        const device = (...args: string[]) => exec(w, node, ["incus", "--project", "orbit-instances", "config", "device", ...args]);
        const quic = () =>
          at(instance.laravel, `pid=$(systemctl show --property=MainPID --value conn-server.service)
test "$pid" -gt 0
if grep -zFxq CONN_QUIC=0 /proc/$pid/environ; then echo off; else echo on; fi`);
        const listen = device("get", name, "conn", "listen");
        at(instance.laravel, `sed -i '/^\\[Service\\]$/a Environment=CONN_QUIC=0' ${unit}
systemctl daemon-reload
systemctl restart conn-server.service`);
        device("remove", name, "conn-udp");
        expect(quic()).toBe("off");
        await power(id, "sleep");
        expect(container(name).status).toBe("Frozen");
        await power(id, "wake");
        expect(device("get", name, "conn-udp", "listen")).toBe(listen.replace("tcp:", "udp:"));
        expect(device("get", name, "conn", "listen")).toBe(listen);
        expect(at(instance.laravel, `grep -c CONN_QUIC ${unit} || true`)).toBe("0");
        await until("the idle Conn Server to restart", 90, () => quic() === "on", true);
        outcomes.push({ id: "upgraded", lane: "N", status: "200", code: "woken" });
      }

      // A Node without a grant neither puts it to sleep nor wakes it.
      function strangers() {
        const { id } = instance.laravel;
        const as = "app-b" as const;
        for (const from of ["gateway", node]) ok("DELETE", `/nodes/${from}/access/${as}`);
        refuse(["sleep", "wake"].map((action) => [403, "node_access.required", "POST", `/instances/${id}/${action}`, undefined, { as }]), () => show(id).power);
      }

      for (const part of [refusals, served, repaired, seeds, bridges, environments, mail, visits, upgraded, strangers]) await section(observations, part.name, part);
    }),
  900000,
);
