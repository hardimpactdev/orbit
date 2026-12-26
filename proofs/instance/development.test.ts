import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { operationFact, request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, settle, until } from "../lib/incus";
import { inside, instances, records } from "../lib/instances";
import { tunnel } from "../lib/tunnel";

const node = "dev";
type Refused = [number, string, string, string, object?];

test(
  "development Instances are built from Git, copied, set up, renamed and removed without touching each other",
  () =>
    record("app", "instance/create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, destroy, show, power } = instances(w, observations);
      const commits = w.commits!;
      const slug = "proof-development";
      const at = (instance: any, source: string, user?: string) => inside(w, node, instance.container, "cd /srv/workspace\n" + source, { user });
      const invalid = (method: string, path: string, body?: object) => [422, "validation.failed", method, path, body] as Refused;

      function projects() {
        const path = "/projects/" + slug;
        const made = project(slug, { external_domains: ["Shop.Example.com", "admin.example.com", "shop.example.com"] });
        expect(made).toMatchObject({ slug, type: "laravel-app", root: "public", default_branch: "main", external_domains: ["admin.example.com", "shop.example.com"], php_version: "8.5", bun_version: null });
        quiet(() => {
          expect(ok("PATCH", path, { name: "Proof Development", instructions: "Keep it clean." }).data).toMatchObject({ name: "Proof Development", instructions: "Keep it clean." });
          expect(ok("PATCH", path, { icon: { kind: "lucide", name: "rocket", color: "sky" }, expected_icon_revision: 0 }).data.icon_revision).toBe(1);
          ok("POST", "/projects", { slug: "proof-generic", type: "generic" }, { status: 201 });
        });
        refuse(
          [
            invalid("POST", "/projects", { slug: "bad slug!", type: "generic" }),
            invalid("POST", "/projects", { slug: "generic-with-repo", type: "generic", repository_url: made.repository_url }),
            [409, "project.identity_conflict", "POST", "/projects", { slug, type: "generic" }],
            [404, "not_found", "PATCH", "/projects/none", { name: "Renamed" }],
            invalid("PATCH", path, { php_version: "7.4" }),
            invalid("PATCH", path, { external_domains: ["*.example.com"] }),
            [404, "not_found", "POST", "/projects/none/source", { node }],
            invalid("POST", path + "/source", { node, commit: "abc" }),
            [409, "project.repository_required", "POST", "/projects/proof-generic/source", { node }],
            [409, "instance.host_unavailable", "POST", path + "/source", { node: "app-b" }],
          ],
          () => ok("GET", path).data,
        );
      }

      async function sources() {
        const read = (body: object) => run("POST", `/projects/${slug}/source`, { node, ...body }, { kind: "project.detect", node });
        const head = await read({});
        expect(head.result).toMatchObject({ branch: "main", head: commits.A, laravel: false });
        expect(head.result).not.toHaveProperty("files");
        expect((await read({ commit: commits.A })).result.head).toBe(commits.A);
      }

      // The bytes of a backup never reach a bucket unless they look like one.
      function archives() {
        const raw = { headers: ["Content-Type: application/octet-stream"] };
        refuse([
          [422, "validation.failed", "POST", "/seed-archives", "", raw],
          [422, "validation.failed", "POST", "/seed-archives", "not a valid incus backup archive", raw],
        ] as any);
        const content = "hsqs-proof-seed-archive-bytes";
        const kept = quiet(() => ok("POST", "/seed-archives", content, { ...raw, status: 201 }).data);
        expect(kept).toMatchObject({ bytes: content.length, sha256: createHash("sha256").update(content).digest("hex") });
        expect(kept.name).toMatch(/^seed-[0-9a-f]{32}$/);
      }

      // Ordered steps of either kind: added, moved, changed and removed, with no Node asked.
      function steps(kind: "setup" | "teardown", added: number) {
        const path = `/projects/${slug}/${kind}-steps`;
        const names = () => ok("GET", path).data.map((s: any) => s.name);
        quiet(() => {
          expect(names()).toEqual([]);
          expect(ok("POST", path, { name: "first", command: "true", timeout_seconds: 180 }, { status: added }).data).toMatchObject({ name: "first", timeout_seconds: 180 });
          ok("POST", path, { name: "third", command: "true" }, { status: added });
          ok("POST", path, { name: "second", command: "true", after: "first" }, { status: added });
          expect(names()).toEqual(["first", "second", "third"]);
          expect(ok("PATCH", path + "/third", { timeout_seconds: 120, before: "first" }).data).toMatchObject({ name: "third", timeout_seconds: 120 });
          expect(names()).toEqual(["third", "first", "second"]);
          ok("DELETE", path + "/third");
          ok("DELETE", path + "/second");
        });
        refuse(
          [
            [404, kind + "_step.not_found", "DELETE", path + "/third"],
            [404, kind + "_step.not_found", "PATCH", path + "/third", { timeout_seconds: 60 }],
            invalid("POST", path, { name: "Invalid_Name", command: "true" }),
            invalid("POST", path, { name: "slow", command: "true", timeout_seconds: 901 }),
            invalid("POST", path, { name: "empty", command: "" }),
            [404, "not_found", "GET", `/projects/none/${kind}-steps`],
          ],
          () => ok("GET", path).data,
        );
        ok("DELETE", path + "/first");
      }

      let original: any;

      async function mail() {
        await tunnel(w, [node, "app-a"]);
        await run("POST", "/nodes/app-a/roles", { role: "mail-dev" }, { kind: "node.role_add", node: "app-a", seconds: 120 });
        await run("POST", "/nodes/dev/converge", { roles: ["app-dev"] }, { kind: "node.converge", seconds: 120 });
      }

      function publish(project: string, branch: string, commit: string) {
        exec(w, "gateway", ["runuser", "-u", "www-data", "--", "git", "--git-dir=/srv/" + project + ".git", "update-ref", "refs/heads/" + branch, commit]);
      }

      async function built() {
        refuse(
          [
            invalid("POST", "/instances", {}),
            invalid("POST", "/instances", { project: "none", node, name: "default" }),
            invalid("POST", "/instances", { project: slug, node: "no-such-node", name: "default" }),
            [409, "instance.host_unavailable", "POST", "/instances", { project: slug, node: "app-b", name: "default" }],
            [404, "not_found", "POST", "/instances", { project: slug, node, name: "default", databases: ["none"] }],
            [404, "not_found", "GET", "/instances/999999"],
            [404, "not_found", "DELETE", "/instances/999999"],
            [404, "not_found", "POST", "/instances/999999/setup", {}],
            invalid("PATCH", "/instances/999999", {}),
            [404, "not_found", "PATCH", "/instances/999999", { never_sleep: true }],
            invalid("GET", "/instances/999999/logs?lines=0"),
            invalid("GET", "/instances/999999/logs?lines=1001"),
            [404, "not_found", "GET", "/instances/999999/logs?lines=50"],
          ],
          () => ok("GET", "/instances").data,
        );
        ok("POST", `/projects/${slug}/setup-steps`, { name: "write-marker", command: "echo built-by-$(id -un) >.proof-setup" });
        const body = { project: slug, node, name: "default", domain: "proof-dev.test" };
        original = await create(slug, "default", { domain: body.domain });
        expect(original).toMatchObject({ default: true, purpose: "default", branch: "main", starting_commit: commits.A, domain: body.domain, power: "asleep", kind: "development" });
        expect(original.seed).toEqual({ snapshot: "seed-" + commits.A, commit: commits.A });
        // The same request again names the same Operation, and another branch is another Instance.
        const first = outcomes.find((o) => o.id === "instance.create")!.operation;
        const again = ok("POST", "/instances", body, { status: 202 }).data;
        expect(again).toMatchObject({ id: first, status: "succeeded", input: { instance_id: original.id } });
        refuse([[409, "instance.placement_conflict", "POST", "/instances", { project: slug, node, name: "default", branch: "other" }]], () => show(original.id));
        original = await awake(original.id);
        // The agent owns the checkout, the web server's group reads it, and strangers do not.
        expect(at(original, "stat -c '%U:%G %a %n' . public public/index.php .env .proof-setup; git rev-parse HEAD; git branch --show-current; git status --porcelain; cat .proof-setup", "agent").split("\n")).toEqual([
          "agent:www-data 2770 .",
          "agent:www-data 2770 public",
          "agent:www-data 660 public/index.php",
          "agent:www-data 640 .env",
          expect.stringMatching(/^agent:www-data 6[46]0 \.proof-setup$/),
          commits.A,
          "main",
          "?? .proof-setup",
          "built-by-agent",
        ]);
        expect(at(original, "curl -fsS --noproxy '*' http://127.0.0.1:8080/")).toBe(w.id + "-A");
      }

      let copies: any[];
      async function copied() {
        at(original, "echo only-here >.proof-late; git -c user.name=p -c user.email=p@example.test commit -q --allow-empty -m later", "agent");
        publish(slug, "main", commits.B);
        publish(slug, "topic-two", commits.C);
        copies = await settle([create(slug, "feat-one"), create(slug, "feat-two", { branch: "topic-two" })]);
        expect(copies.map((c) => [c.branch, c.purpose, c.source_instance_id, c.starting_commit, c.power])).toEqual([
          ["feat-one", "feature", original.id, commits.B, "awake"],
          ["topic-two", "feature", original.id, commits.C, "awake"],
        ]);
        expect(new Set([original, ...copies].map((i) => i.address)).size).toBe(3);
        const ids = [original, ...copies].map((c) => at(c, "cat /etc/machine-id"));
        for (const id of ids) expect(id).toMatch(/^[a-f0-9]{32}$/);
        expect(new Set(ids).size).toBe(3);
        for (const [i, copy] of copies.entries()) {
          // A copy starts from the seed, not from what the default did since.
          expect(at(copy, "git branch --show-current; git rev-parse HEAD; git status --porcelain; cat .proof-setup; ls .proof-late 2>/dev/null || true; stat -c %U:%G public/index.php", "agent").split("\n")).toEqual([
            copies[i].branch,
            copy.starting_commit,
            "?? .proof-setup",
            "built-by-agent",
            "agent:www-data",
          ]);
          at(copy, `echo '<?php echo "copy-${i}";' >public/index.php; rm -f .proof-setup`, "agent");
          expect(at(copy, "curl -fsS --noproxy '*' http://127.0.0.1:8080/")).toBe("copy-" + i);
        }
        expect(at(original, "curl -fsS --noproxy '*' http://127.0.0.1:8080/; echo; cat .proof-setup .proof-late")).toBe(w.id + "-A\nbuilt-by-agent\nonly-here");
        expect(ok("GET", "/instances?project=" + slug).data.map((i: any) => i.name).toSorted()).toEqual(["default", "feat-one", "feat-two"]);
      }

      async function reboot(feature: any) {
        const { container, address } = feature;
        const incus = (...args: string[]) => exec(w, node, ["incus", "--project", "orbit-instances", ...args]);
        const machine = at(feature, "cat /etc/machine-id");
        const boot = () => at(feature, "cat /proc/sys/kernel/random/boot_id");
        const before = boot();
        exec(w, node, ["incus", "restart", "--project", "orbit-instances", container], "", 90);
        await until("copy reboot", 60, () => boot() !== before, true);
        await until("copy address after reboot", 45, () => at(feature, "ip -4 -o addr show dev eth0").includes(" " + address + "/"), true);
        expect(boot()).not.toBe(before);
        at(feature, "(systemctl is-system-running --wait || true) | grep -Ex 'running|degraded'");
        expect(at(feature, "cat /etc/machine-id")).toBe(machine);
        expect(incus("config", "device", "get", container, "eth0", "ipv4.address")).toBe(address);
        at(feature, 'for p in 1025 2525; do timeout 10 bash -c \'read -r code rest </dev/tcp/127.0.0.1/$1; test "$code" = 220\' _ "$p"; done');
      }

      async function setups() {
        const [copy] = copies;
        const path = `/projects/${slug}/setup-steps`;
        const setup = (more: object = {}) => run("POST", `/instances/${copy.id}/setup`, {}, { kind: "instance.setup", node, seconds: 120, ...more });
        ok("PATCH", path + "/write-marker", { command: "echo first >.proof-order; echo again-by-$(id -un) >.proof-setup" });
        ok("POST", path, { name: "then", command: "cat .proof-order >.proof-second; echo second >>.proof-order", after: "write-marker" });
        await setup();
        expect(at(copy, "cat .proof-setup .proof-order .proof-second")).toBe("again-by-agent\nfirst\nsecond\nfirst");
        // Setup stops at the first step that fails, says which, and leaves the Instance in use.
        ok("POST", path, { name: "breaks", command: "echo deliberate >&2; exit 42", before: "then" });
        at(copy, "rm .proof-second");
        const failed = await setup({ status: "failed", code: "instance.setup_step_failed" });
        expect(failed.error).toContain("breaks");
        expect(at(copy, "ls .proof-second 2>/dev/null || echo not-reached; curl -fsS --noproxy '*' http://127.0.0.1:8080/")).toBe("not-reached\ncopy-0");
        expect(show(copy.id)).toMatchObject({ status: "active", power: "awake" });
        ok("DELETE", path + "/breaks");
        await setup();
        expect(at(copy, "cat .proof-second")).toBe("first");
      }

      function overrides() {
        const [, copy] = copies;
        const path = "/instances/" + copy.id;
        const patch = (body: object) => ok("PATCH", path, body).data;
        quiet(() => {
          expect(patch({ never_sleep: true }).never_sleep).toBe(true);
          expect(patch({ metrics: true }).metrics).toBe(true);
          expect(patch({ metrics: null }).metrics).toBe(false);
          expect(patch({ php_version: "8.5" })).toMatchObject({ php_version: "8.5", runtime: { php: "8.5" } });
          expect(patch({ php_version: null, never_sleep: null })).toMatchObject({ php_version: null, never_sleep: false });
        });
        refuse(
          [
            invalid("PATCH", path, { metrics: "yes" }),
            invalid("PATCH", path, { metrics: false, unknown_field: true }),
            invalid("PATCH", path, { bun_version: "0.1" }),
            [409, "deployment_config.unavailable", "PATCH", path, { branch: "main" }],
            [409, "deployment_config.unavailable", "PATCH", path, { shared_paths: ["storage"] }],
          ],
          () => ({ ...show(copy.id), updated_at: null }),
        );
        expect(show(original.id).metrics).toBe(false);
      }

      // Which Instance serves a name, which one a coding thread belongs to, and who may ask.
      async function resolves() {
        const domain = (host: string) => "/instances/resolve?domain=" + host;
        const place = (environment: string, path: string) =>
          `/project-destinations/resolve?environment_id=${environment}&path=${encodeURIComponent(path)}`;
        const environment = original.conn.environment_id;
        quiet(() => {
          expect(ok("GET", domain("PROOF-DEV.test")).data).toEqual({ instance_id: original.id });
          for (const path of ["/srv/workspace", "/srv/workspace/public/index.php", "//srv//workspace/"])
            expect(ok("GET", place(environment, path)).data).toMatchObject({ project_slug: slug, instance_id: original.id, effective_root: "public" });
          expect(ok("GET", place(copies[0].conn.environment_id, "/srv/workspace")).data.instance_id).toBe(copies[0].id);
        });
        const missing = [domain("unserved.test"), place(environment, "/srv/workspace-other"), place(environment, "/srv/workspace/../../etc/passwd"), place("env-unknown", "/srv/workspace")];
        const malformed = ["/instances/resolve", domain("https://a.test"), domain("*.a.test"), domain("a.test&domain=b.test"), "/project-destinations/resolve?path=/srv/workspace"];
        refuse([...missing.map((path) => [404, "not_found", "GET", path] as Refused), ...malformed.map((path) => invalid("GET", path))]);

        // Another Node sees what its grants show, as they are at that moment.
        const as = "app-b" as const;
        const asked = () => call("GET", domain("proof-dev.test"), undefined, { as }).status;
        const synced = () => ok("GET", "/project-sync", undefined, { as }).data;
        const lists = () => JSON.stringify(synced().environments).includes(environment);
        const grants = ok("GET", "/nodes/dev").data;
        facts.push({ access: grants.access });
        for (const from of ["gateway", node]) call("DELETE", `/nodes/${from}/access/${as}`);
        ok("PUT", `/nodes/${as}/access/${as}`);
        expect([asked(), lists()]).toEqual([404, false]);
        ok("PUT", `/nodes/${node}/access/${as}`);
        expect([asked(), lists()]).toEqual([200, true]);
        const listed = synced().projects.find((p: any) => p.slug === slug);
        expect(listed).toMatchObject({ icon: { kind: "lucide", name: "rocket", color: "sky" }, icon_revision: 1 });
        ok("DELETE", `/nodes/${node}/access/${as}`);
        expect([asked(), lists()]).toEqual([404, false]);
        expect(ok("GET", "/project-sync").data.limits).toEqual({ projects: 5000, filings: 50000 });
      }

      async function renames() {
        const path = `/instances/${original.id}/rename`;
        refuse(
          [
            invalid("POST", path, {}),
            [404, "not_found", "POST", "/instances/999999/rename", { domain: "missing.test" }],
            [409, "instance.branch_not_checked_out", "POST", path, { branch: "not-checked-out" }],
          ],
          () => show(original.id),
        );
        const serves = (host: string) => {
          const ca = exec(w, node, ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]);
          exec(w, "allowed", ["tee", "/run/proof-ca.crt"], ca + "\n");
          return script(w, "allowed", `curl -sS --noproxy '*' --max-time 5 --cacert /run/proof-ca.crt --resolve ${host}:443:${w.ips.dev} -w ' %{http_code}' https://${host}/ 2>/dev/null || echo "refused"`);
        };
        expect(serves("proof-dev.test")).toBe(w.id + "-A 200");
        await run("POST", path, { domain: "proof-renamed.test" }, { kind: "route.update", node, seconds: 60 });
        expect(show(original.id)).toMatchObject({ domain: "proof-renamed.test" });
        expect(serves("proof-renamed.test")).toBe(w.id + "-A 200");
        expect(serves("proof-dev.test")).not.toContain("200");
        refuse([[404, "not_found", "GET", "/instances/resolve?domain=proof-dev.test"]]);
        expect(ok("GET", "/instances/resolve?domain=proof-renamed.test").data.instance_id).toBe(original.id);
        // A branch is only recorded once the checkout is on it.
        at(copies[0], "git checkout -q -b moved-on", "agent");
        expect(ok("POST", `/instances/${copies[0].id}/rename`, { branch: "moved-on" }).data).toMatchObject({ branch: "moved-on" });
      }

      async function logs() {
        const [copy] = copies;
        const secret = "proof-" + crypto.randomUUID();
        protect(secret);
        await run("PUT", `/instances/${copy.id}/environment/PROOF_LOG_SECRET`, { value: secret }, { kind: "instance.sync_environment", node });
        at(copy, `mkdir -p storage/logs; for i in $(seq 1 60); do echo "[2026-01-01 00:00:00] local.INFO: line-$i key=${secret}"; done >storage/logs/laravel.log`, "agent");
        const answer = ok("GET", `/instances/${copy.id}/logs?lines=50`).data;
        expect(answer).toMatchObject({ id: copy.id, lines: 50 });
        expect(answer.logs).toContain("line-60 ");
        expect(answer.logs).toContain("line-11 ");
        expect(answer.logs).not.toContain("line-10 ");
        expect(request(w, `/instances/${copy.id}/logs?lines=50`).text).not.toContain(secret);
        for (const row of records(w, "SELECT value FROM instance_environment")) expect(row.value).not.toContain(secret);
      }

      // A teardown that fails keeps its Instance for another try. Nothing else notices.
      async function teardowns() {
        const [one, two] = copies;
        const path = `/projects/${slug}/teardown-steps`;
        ok("POST", path, { name: "leave-word", command: "echo torn-down-by-$(id -un) >.proof-teardown" }, { status: 201 });
        ok("POST", path, { name: "refuses", command: "test -e /tmp/proof-may-go" }, { status: 201 });
        const before = { original: { ...show(original.id), updated_at: null }, two: { ...show(two.id), updated_at: null } };
        refuse([[409, "instance.default_has_copies", "DELETE", "/instances/" + original.id]], () => show(original.id));
        const failed = await run("DELETE", "/instances/" + one.id, undefined, { kind: "instance.destroy", node, seconds: 120, status: "failed", code: "instance.teardown_step_failed" });
        expect(failed.error).toContain("refuses");
        expect(show(one.id).status).toBe("failed");
        expect(at(one, "cat .proof-teardown")).toBe("torn-down-by-agent");
        expect({ original: { ...show(original.id), updated_at: null }, two: { ...show(two.id), updated_at: null } }).toEqual(before);
        at(one, "touch /tmp/proof-may-go");
        await destroy(one.id);
        const names = () => exec(w, node, ["incus", "list", "--project", "orbit-instances", "--format=csv", "--columns=n"]).split("\n").filter(Boolean).toSorted();
        expect(names()).toEqual([original.container, two.container].toSorted());
        at(two, "touch /tmp/proof-may-go");
        await destroy(two.id);
        expect(at(original, "ls .proof-teardown 2>/dev/null || echo untouched; curl -fsS --noproxy '*' http://127.0.0.1:8080/")).toBe("untouched\n" + w.id + "-A");
        ok("DELETE", path + "/refuses");
        await power(original.id, "sleep");
        // A sleeping Instance wakes for its teardown.
        const removed = await destroy(original.id);
        expect(removed.result).toMatchObject({ container: original.container, removed: true });
        expect(removed.result.teardown.map((step: { name: string }) => step.name)).toEqual(["leave-word"]);
        expect(names()).toEqual([]);
        const acls = JSON.parse(exec(w, node, ["incus", "network", "acl", "list", "--format=json"])).map((acl: { name: string }) => acl.name);
        for (const { id } of [original, one, two]) {
          expect(acls).not.toContain("orbit-instance-" + id);
          expect(script(w, node, `cd /var/lib/orbit
for item in instance-repositories/${id}.git agent/power/${id} agent/mail/${id}; do
  if test -e "$item" || test -L "$item"; then echo "$item"; fi
done`)).toBe("");
        }
        for (const { id } of [original, one, two]) refuse([[404, "not_found", "GET", "/instances/" + id]]);
        expect(ok("GET", "/routes").data).toEqual([]);
        quiet(() => ok("DELETE", "/projects/" + slug));
        refuse([[404, "not_found", "GET", "/projects/" + slug]]);
        outcomes.push({ id: "destroyed", lane: "N", status: "succeeded", code: "absent" });
      }

      let source: any, feature: any;
      // Composer source is indexed before the seed, so a copy needs no index build.
      async function indexed() {
        project("proof-seed-source");
        ok("POST", "/projects/proof-seed-source/setup-steps", {
          name: "prepare-seed",
          command: `mkdir -p src
cat >composer.json <<'JSON'
{"name":"proof/seed","autoload":{"psr-4":{"Proof\\\\":"src/"}}}
JSON
cat >src/Seed.php <<'PHP'
<?php
namespace Proof;
final class Seed { public function marker(): string { return 'indexed'; } }
PHP
printf 'exported-from-source\\n' >.proof-archive-marker
printf 'PROOF_ARCHIVE=kept\\n' >>.env`,
        });
        source = await awake((await create("proof-seed-source")).id);
        feature = await create("proof-seed-source", "fresh-copy");
        expect(feature.source_instance_id).toBe(source.id);
        expect(feature.starting_commit).toBe(source.seed.commit);
        const fingerprint = (instance: any) => at(instance, `set -- /home/agent/.cache/phpactor/index/*/.orbit-fingerprint
test "$#" -eq 1
test -s "$1"
cat "$1"`, "agent");
        const original = fingerprint(source);
        expect(original).toMatch(/^[a-f0-9]{64}$/);
        expect(fingerprint(feature)).toBe(original);
        facts.push({ phpactor: { default: source.id, feature: feature.id, fingerprint: original } });
      }

      // One node address and port leads to the running Conn Server over TCP and over UDP, for QUIC.
      function connProxies() {
        const proxy = (device: string, key: string) =>
          exec(w, node, ["incus", "--project", "orbit-instances", "config", "device", "get", feature.container, device, key]);
        const listen = proxy("conn", "listen");
        expect(listen).toMatch(/^tcp:[0-9.]+:[0-9]+$/);
        expect(proxy("conn-udp", "listen")).toBe(listen.replace("tcp:", "udp:"));
        expect(proxy("conn-udp", "connect")).toBe("udp:127.0.0.1:3773");
        at(feature, `pid=$(systemctl show --property=MainPID --value conn-server.service)
test "$pid" -gt 0
if grep -zFxq CONN_QUIC=0 /proc/$pid/environ; then exit 1; fi
grep -q ' 0100007F:0EBD ' /proc/net/udp # 127.0.0.1:3773`);
        facts.push({ conn_proxies: { feature: feature.id, listen } });
      }

      // The running Conn Server's PATH and both runtime paths must select the same release.
      function claude() {
        const { packages } = Bun.YAML.parse(readFileSync("crates/core-yaml/core.yaml", "utf8")) as { packages: Record<string, { version: string }> };
        const version = packages["claude-code"].version;
        const release = `/opt/orbit-runtime/claude/${version}/claude`;
        const found = at(feature, `pid=$(systemctl show --property=MainPID --value conn-server.service)
test "$pid" -gt 0
host=$(ip route show default | awk 'NR==1 {print $3}')
test -n "$host"
for key in HTTP_PROXY HTTPS_PROXY http_proxy https_proxy; do
  grep -zFxq "$key=http://$host:3128" /proc/$pid/environ
done
for key in NO_PROXY no_proxy; do
  grep -zFxq "$key=localhost,127.0.0.1,::1,$host,.orbit,.test,.prod" /proc/$pid/environ
done
cd /home/agent
INNER='
set -eu
test "$(id -un)" = agent
check() {
  p=$(command -v claude)
  case "$p" in /usr/local/*) exit 1;; esac
  echo "$1-resolved=$(readlink -f "$p")"
  echo "$1-version=$(claude --version)"
}
check conn
(PATH=/opt/orbit-runtime/bin:/usr/bin:/bin; check bin)
(PATH=/opt/orbit-runtime/current/bin:/usr/bin:/bin; check current)
test ! -e /usr/local/bin/claude
test ! -L /usr/local/bin/claude
'
xargs -0 -a /proc/$pid/environ sh -c 'exec env -i "$@" setpriv --reuid=agent --regid=agent --init-groups sh -c "$0"' "$INNER"`).split("\n");
        expect(found).toEqual(["conn", "bin", "current"].flatMap((path) => [`${path}-resolved=${release}`, `${path}-version=${version} (Claude Code)`]));
        expect(exec(w, node, ["stat", "-c", "%U %a %n", release])).toBe(`root 755 ${release}`);
        expect(exec(w, node, ["readlink", "/opt/orbit-runtime/claude/current", "/opt/orbit-runtime/bin/claude"]).split("\n")).toEqual([version, "../claude/current/claude"]);
        facts.push({ claude: { feature: feature.id, release, found } });
      }

      // Import real seed bytes after their source is gone. Destination setup sees its saved data.
      async function adopted() {
        const removed = await destroy(feature.id);
        expect(removed.result).toMatchObject({ container: feature.container, removed: true, teardown: [] });
        const archive = "/var/tmp/proof-seed.tar.zst";
        const stage = "proof-archive-" + source.container;
        script(w, node, `trap 'incus --project orbit-instances delete ${stage} >/dev/null' EXIT
incus --project orbit-instances copy ${source.container}/${source.seed.snapshot} ${stage} >&2
devices=$(incus --project orbit-instances config device list ${stage})
if ! printf '%s\\n' "$devices" | grep -qx root; then
  incus --project orbit-instances config device override ${stage} root >&2
fi
for device in $devices; do
  if [ "$device" != root ]; then incus --project orbit-instances config device remove ${stage} "$device" >&2; fi
done
incus --project orbit-instances export ${stage} ${archive} --instance-only --compression zstd >&2`, 600);
        const bytes = Number(exec(w, node, ["stat", "-c", "%s", archive]));
        const sha256 = exec(w, node, ["sha256sum", archive]).split(" ")[0];
        expect(bytes).toBeGreaterThan(262);
        ok("PUT", "/nodes/gateway/access/dev");
        const uploaded = ok("POST", "/seed-archives", undefined, { as: node, file: archive, headers: ["Content-Type: application/octet-stream"], status: 201, seconds: 300 }).data;
        expect(uploaded).toMatchObject({ bytes, sha256 });
        expect(uploaded.name).toMatch(/^seed-[0-9a-f]{32}$/);
        exec(w, node, ["rm", archive]);
        await destroy(source.id);
        ok("DELETE", "/projects/proof-seed-source");
        refuse([[404, "not_found", "GET", "/instances/" + source.id], [404, "not_found", "GET", "/projects/proof-seed-source"]]);
        expect(exec(w, node, ["incus", "list", "--project", "orbit-instances", "--format=csv", "--columns=n"])).toBe("");
        project("proof-seed-destination");
        ok("POST", "/projects/proof-seed-destination/setup-steps", {
          name: "check-adoption",
          command: "test \"$(cat .proof-archive-marker)\" = exported-from-source && grep -qx PROOF_ARCHIVE=kept .env && printf 'destination-setup\\n' >.proof-adoption-setup",
        });
        const imported = await awake((await create("proof-seed-destination", "default", { seed_archive: uploaded })).id);
        expect(imported).toMatchObject({ status: "active", default: true, seed: { snapshot: "seed-" + commits.A, commit: commits.A } });
        expect(at(imported, "cat .proof-archive-marker; grep -x PROOF_ARCHIVE=kept .env; cat .proof-adoption-setup", "agent").split("\n")).toEqual(["exported-from-source", "PROOF_ARCHIVE=kept", "destination-setup"]);
        expect(exec(w, node, ["incus", "snapshot", "list", "--project", "orbit-instances", imported.container, "--format=csv", "--columns=n"]).split("\n")).toContain(imported.seed.snapshot);
        facts.push({ seed_archive: uploaded, source: source.id, imported: imported.id, seed: imported.seed });
        // The local HTTPS origin has no GitHub checks API. Seed only the policy, then exercise real admission and checkout.
        publish("proof-seed-destination", "main", commits.B);
        exec(w, "gateway", ["sqlite3", "/var/lib/orbit/hub.db", `UPDATE instances SET auto_deploy=1, auto_deploy_merge_check='required' WHERE id=${imported.id}`]);
        const gated = await create("proof-seed-destination", "gated");
        expect(gated.starting_commit).toBe(commits.A);
        expect(at(gated, "git branch --show-current; git rev-parse HEAD; git diff --exit-code HEAD", "agent")).toBe("gated\n" + commits.A);
        await reboot(gated);
        await destroy(gated.id);
        await destroy(imported.id);
        ok("DELETE", "/projects/proof-seed-destination");
      }

      for (const [name, part] of [
        ["projects", projects],
        ["sources", sources],
        ["archives", archives],
        ["setup steps", () => steps("setup", 200)],
        ["teardown steps", () => steps("teardown", 201)],
        ["built", built],
        ["copied", copied],
        ["setups", setups],
        ["overrides", overrides],
        ["resolves", resolves],
        ["renames", renames],
        ["logs", logs],
        ["teardowns", teardowns],
        ["fleet mail", mail],
        ["indexed seed", indexed],
        ["Conn Server over TCP and UDP", connProxies],
        ["pinned Claude", claude],
        ["adopted seed", adopted],
      ] as const)
        await section(observations, name, part);

      const children = ok("GET", "/operations?kind=schedule.install_instance_definitions&limit=50").data
        .map(({ id }: { id: string }) => operationFact(ok("GET", "/operations/" + id).data));
      const creates = outcomes.filter((o) => o.id === "instance.create").map((o) => o.operation);
      expect(children.map((op: any) => op.input.parent_operation_id).sort()).toEqual(creates.sort());
      for (const op of children) expect(op.status).toBe("succeeded");
      facts.push(...children);
      const withMail = (facts as any[]).filter((op) => op.kind === "instance.create").slice(3);
      expect(withMail).toHaveLength(4);
      for (const op of withMail) expect(["applied", "unchanged"]).toContain(op.result.mail.proxy.status);
      await run("DELETE", "/nodes/app-a/roles/mail-dev", { force: true }, { kind: "node.role_remove", node: "app-a", seconds: 120 });
    }),
  900000,
);
