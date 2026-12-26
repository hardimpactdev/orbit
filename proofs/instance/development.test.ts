import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, settle } from "../lib/incus";
import { inside, instances, records } from "../lib/instances";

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
        const again = ok("POST", "/instances", body, { status: 202 }).data;
        expect(again).toMatchObject({ status: "succeeded", input: { instance_id: original.id } });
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
        copies = await settle([create(slug, "feat-one"), create(slug, "feat-two", { branch: "topic-two" })]);
        expect(copies.map((c) => [c.branch, c.purpose, c.source_instance_id, c.starting_commit, c.power])).toEqual([
          ["feat-one", "feature", original.id, commits.A, "awake"],
          ["topic-two", "feature", original.id, commits.A, "awake"],
        ]);
        expect(new Set([original, ...copies].map((i) => i.address)).size).toBe(3);
        for (const [i, copy] of copies.entries()) {
          // A copy starts from the seed, not from what the default did since.
          expect(at(copy, "git branch --show-current; git rev-parse HEAD; cat .proof-setup; ls .proof-late 2>/dev/null || true; stat -c %U:%G public/index.php", "agent").split("\n")).toEqual([
            copies[i].branch,
            commits.A,
            "built-by-agent",
            "agent:www-data",
          ]);
          at(copy, `echo '<?php echo "copy-${i}";' >public/index.php; rm -f .proof-setup`, "agent");
          expect(at(copy, "curl -fsS --noproxy '*' http://127.0.0.1:8080/")).toBe("copy-" + i);
        }
        expect(at(original, "curl -fsS --noproxy '*' http://127.0.0.1:8080/; echo; cat .proof-setup .proof-late")).toBe(w.id + "-A\nbuilt-by-agent\nonly-here");
        expect(ok("GET", "/instances?project=" + slug).data.map((i: any) => i.name).toSorted()).toEqual(["default", "feat-one", "feat-two"]);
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
        await destroy(original.id);
        expect(names()).toEqual([]);
        for (const { id } of [original, one, two]) refuse([[404, "not_found", "GET", "/instances/" + id]]);
        expect(ok("GET", "/routes").data).toEqual([]);
        quiet(() => ok("DELETE", "/projects/" + slug));
        refuse([[404, "not_found", "GET", "/projects/" + slug]]);
        outcomes.push({ id: "destroyed", lane: "N", status: "succeeded", code: "absent" });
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
      ] as const)
        await section(observations, name, part);
    }),
  900000,
);
