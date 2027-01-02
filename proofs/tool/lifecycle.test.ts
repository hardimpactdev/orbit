import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { fixture, serve } from "../lib/fixture";
import { exec, script, until } from "../lib/incus";
import { lifecycle } from "../lib/lifecycle";

type Refused = [number, string, string, string, object?];

test(
  "Tools come from a signed private repository, change version, roll back and leave no trace",
  () =>
    record("control", "tool/install", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, refuse, run, quiet, wait, online } = lifecycle(w, observations);
      const node = "node-a";
      const invalid = (method: string, path: string, body?: object, code = "validation.failed") => [422, code, method, path, body] as Refused;
      const missing = (method: string, path: string, body?: object) => [404, "not_found", method, path, body] as Refused;
      const conflict = (code: string, method: string, path: string, body?: object) => [409, code, method, path, body] as Refused;
      const tools = () => ok("GET", "/tools?node=" + node).data;
      const tool = (id: number) => ok("GET", "/tools/" + id).data;
      const act = (kind: string, method: string, path: string, body?: object, more: object = {}) => run(method, path, body, { kind: "tool." + kind, node, seconds: 120, ...more });
      const packages = () => exec(w, node, ["dpkg-query", "-W", "-f", "${Package} ${Version} ${Status}\\n"]).split("\n").filter((line) => line.endsWith("install ok installed"));
      const widget = (...args: string[]) => exec(w, node, ["/usr/bin/proof-widget", ...args]);

      // Login and password of the repository. Neither may show up anywhere but in the
      // request that sets them and in one file that root alone can read.
      const [login, password] = ["proof-reader", "proof-" + crypto.randomUUID()];
      protect(password);
      // Only the Node's own hosts file knows this name, so no resolver is asked for it.
      const host = "packages.proof.test";
      const uri = `https://${host}/deb`;
      const store = "/run/proof-apt";
      const builder = fixture(w, "node-b", "apt_repository.py");
      const publish = (...list: string[]) => exec(w, "node-b", ["python3", "-I", builder, "build", store, ...list], "", 60).split("\n").at(-1)!;
      const asked = () => exec(w, "node-b", ["cat", store + "/requests"]).split("\n");
      let fingerprint = "";
      const initial = { packages: packages(), files: "" };
      const aptFiles = () => script(w, node, "find /etc/apt -type f -printf '%p %U %m\\n' | sort");
      initial.files = aptFiles();

      // The repository is a Route of this fleet: its certificate chains to the Fleet Root CA
      // that every Node trusts, so apt and the Agent check it like any other.
      async function repositoryHost() {
        script(w, "node-b", `install -d -m700 ${store}; umask 077; cat >${store}/login <<'LOGIN'\n${login}:${password}\nLOGIN`);
        fingerprint = publish("proof-widget=1.0.0", "proof-widget=2.0.0", "proof-legacy=1.0.0");
        expect(fingerprint).toMatch(/^[0-9A-F]{40}$/);
        serve(w, "node-b", "proof-apt", `python3 -I ${builder} serve ${store} 18090`);
        await run("POST", "/routes", { domain: host, node: "node-b", upstream: "http://127.0.0.1:18090" }, { kind: "route.create", node: "node-b", seconds: 60 });
        script(w, node, `echo '${w.ips["node-b"]} ${host}' >>/etc/hosts`);
        const status = (...args: string[]) => exec(w, node, ["curl", "-sS", "--noproxy", "*", "--max-time", "8", "-o", "/dev/null", "-w", "%{http_code}", ...args]);
        await until("the repository's certificate", 30, () => status(`https://${host}/key.asc`) === "200", true);
        expect(status(uri + "/dists/stable/InRelease")).toBe("401");
      }

      const definition = (more: object = {}) => ({
        uris: [uri], suites: ["stable"], components: ["main"],
        signing_key: { url: `https://${host}/key.asc`, fingerprint },
        ...more,
      });
      const repository = (name: string, more: object = {}) => ({ node, name, definition: definition(more) });

      function refusals() {
        const fake = { uris: ["https://example.com/apt"], suites: ["stable"], components: ["main"], signing_key: { url: "https://example.com/k.gpg", fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567" } };
        const badRepository = (name: string, more: object = {}) => invalid("POST", "/apt-repositories", { node, name, definition: { ...fake, ...more } }, "tool.repository_invalid");
        const release = { url: "https://example.com/c.tar.gz", sha256: "a".repeat(64), source: "conn-server" };
        const install = (code: string, body: object) => invalid("POST", "/tools", { node, ...body }, code);
        const [core] = tools();
        expect(core).toMatchObject({ node, package: "orbit-agent", core: true, needs_quit: false, available_version: null, updates_checked_at: null });
        refuse(
          [
            ...["/tools", "/tool-managers", "/tool-inventory", "/apt-repositories"].flatMap((path) => [invalid("GET", path), missing("GET", path + "?node=no-such-node")]),
            invalid("GET", "/tools/not-an-id"),
            missing("GET", "/tools/999999"),
            missing("DELETE", "/tools/999999"),
            invalid("POST", "/tools/not-an-id/update", {}),
            missing("POST", "/tools/999999/update", {}),
            invalid("PATCH", "/tools/999999", { pinned: "yes" }),
            invalid("PATCH", "/tools/999999", { pinned: true, extra: 1 }),
            missing("PATCH", "/tools/999999", { pinned: true }),
            invalid("GET", "/apt-repositories/not-an-id"),
            missing("GET", "/apt-repositories/999999"),
            invalid("DELETE", "/apt-repositories/not-an-id"),
            missing("DELETE", "/apt-repositories/999999"),
            badRepository("caddy"),
            badRepository("php"),
            badRepository("plain-http", { uris: ["http://example.com/apt"] }),
            badRepository("bad-fp", { signing_key: { url: "https://example.com/k.gpg", fingerprint: "0123456789abcdef0123456789abcdef01234567" } }),
            badRepository("bad-auth", { auth: { login: "bad login", password: "pw" } }),
            missing("POST", "/apt-repositories", { node: "no-such-node", name: "missing", definition: fake }),
            install("tool.manager_unsupported", { manager: "brew", package: "jq" }),
            install("tool.package_invalid", { manager: "apt", package: "BAD_PKG" }),
            install("tool.release_invalid", { manager: "release", package: "conn-server" }),
            install("tool.release_invalid", { manager: "agent", package: "orbit-agent" }),
            install("tool.release_invalid", { manager: "release", package: "conn-server", desired_version: "1.0.0", release: { ...release, url: "http://example.com/c.tar.gz" } }),
            install("tool.constraint_invalid", { manager: "release", package: "conn-server", desired_version: "1.0.0", version_constraint: "^1.0", release }),
            install("tool.version_constraint_blocked", { manager: "apt", package: "proof-widget", desired_version: "1.0.0", version_constraint: ">=2.0" }),
            install("tool.repository_missing", { manager: "apt", package: "proof-widget", repository: "no-such-repo" }),
            missing("POST", "/tools", { node: "no-such-node", manager: "apt", package: "proof-widget" }),
            conflict("tool.core", "POST", "/tools", { node, manager: "agent", package: "orbit-agent", enabled: false }),
            conflict("tool.package_protected", "POST", "/tools", { node, manager: "apt", package: "openssh-server" }),
            conflict("tool.package_role_owned", "POST", "/tools", { node, manager: "apt", package: "caddy" }),
            conflict("tool.core", "DELETE", "/tools/" + core.id),
            conflict("tool.core", "POST", `/tools/${core.id}/update`, { enabled: false }),
            invalid("POST", `/tools/${core.id}/update`, { desired_version: "2026.12.07-test", release: { ...release, source: "orbit-agent", unit: "orbit-agent.service" } }, "tool.release_invalid"),
            conflict("tool.core", "POST", "/tools/adopt", { node, manager: "agent", package: "orbit-agent" }),
            conflict("tool.adoption_unsupported", "POST", "/tools/adopt", { node, manager: "release", package: "conn-server" }),
            conflict("tool.adoption_unsupported", "POST", "/tools/adopt", { node, manager: "apt", package: "openssh-server" }),
            conflict("tool.package_role_owned", "POST", "/tools/adopt", { node, manager: "apt", package: "caddy" }),
            conflict("tool.package_absent", "POST", "/tools/adopt", { node, manager: "apt", package: "no-such-apt-pkg" }),
            missing("POST", "/tools/adopt", { node: "no-such-node", manager: "apt", package: "proof-legacy" }),
            invalid("POST", `/nodes/${node}/tools/converge`, { tool_ids: [] }),
            invalid("POST", `/nodes/${node}/tools/converge`, { tool_ids: [999999] }),
            missing("POST", "/nodes/no-such-node/tools/converge", {}),
            missing("GET", "/tools/search?node=no-such-node&q=ripgrep"),
            invalid("GET", `/tools/search?node=${node}&q=ripgrep&manager=apt`),
            invalid("GET", `/tools/search?node=${node}&q=%20`),
          ],
          () => [tools(), ok("GET", "/apt-repositories?node=" + node).data],
        );
      }

      function reads() {
        quiet(() => {
          const managers = ok("GET", "/tool-managers?node=" + node).data;
          facts.push({ managers });
          expect(managers.node).toBe(node);
          expect(JSON.stringify(managers.managers)).toContain("apt");
          // The scan reads what dpkg knows, and dpkg is asked here as well.
          const scan = ok("GET", "/tool-inventory?node=" + node).data;
          expect(scan.node).toBe(node);
          const seen = JSON.stringify(scan.managers);
          for (const name of ["proof-legacy", "socat"]) expect(seen).toContain(name);
          expect(seen).not.toContain("proof-widget");
          // The scan is kept: one record for each package, with its evidence, and none of them is a Tool.
          const all = ok("GET", `/tools?node=${node}&observed=true`).data;
          const legacy = all.filter((t: any) => t.package === "proof-legacy");
          expect(legacy).toHaveLength(1);
          expect(legacy[0]).toMatchObject({ managed: false, owned: false, pinned: false, status: "observed", installed_version: "1.0.0" });
          expect(legacy[0].observation).toMatchObject({ observed_at: scan.observed_at, installed: [{ version: "1.0.0", architecture: "amd64" }] });
          expect(tools().some((t: any) => t.package === "proof-legacy")).toBe(false);
          // Linux has no public catalog to search, so this answers without leaving the Hub.
          expect(ok("GET", `/tools/search?node=${node}&q=ripgrep&limit=1`).data).toEqual({ groups: [], warnings: [] });
        });
      }

      function preferences() {
        const path = "/tool-preferences";
        const mine = `${path}?node=${node}`;
        const shown = () => ok("GET", mine).data;
        quiet(() => {
          const fallback = ok("GET", path + "?platform=linux").data;
          expect(fallback).toMatchObject({ platform: "linux", muted: [] });
          expect(fallback.priority).toBeArray();
          const before = shown();
          expect(before).toMatchObject({ source: "default", muted: [] });
          expect(before.priority[0]).toBe("orbit");
          expect(ok("PUT", mine, { priority: ["release", "apt"], muted: ["apt"] }).data).toMatchObject({ source: "node", muted: ["apt"] });
          expect(shown().priority.slice(0, 2)).toEqual(["release", "apt"]);
          // One Node's choice is not the platform's.
          expect(ok("GET", path + "?platform=linux").data).toEqual(fallback);
        });
        refuse(
          [
            missing("GET", path + "?node=no-such-node"),
            missing("PUT", path + "?node=no-such-node", { priority: [], muted: [] }),
            missing("DELETE", path + "?node=no-such-node"),
            invalid("GET", `${path}?platform=macos&node=${node}`),
            invalid("PUT", mine, { priority: ["brew"], muted: [] }),
            invalid("PUT", mine, { priority: ["apt", "apt"], muted: [] }),
            invalid("DELETE", path),
          ],
          shown,
        );
        quiet(() => {
          expect(ok("DELETE", mine).data).toMatchObject({ source: "default", muted: [] });
          expect(shown().priority[0]).toBe("orbit");
        });
      }

      // The password must be missing from every place that could keep it by mistake.
      function hidden(...operations: string[]) {
        for (const path of [...operations.map((id) => "/operations/" + id), "/operations?node=" + node, "/apt-repositories?node=" + node, "/activity?limit=100", "/tools?node=" + node])
          expect(request(w, path).text).not.toContain(password);
        for (const guest of [node, "gateway"] as const) {
          // The pattern comes in as a file, so it is not on a command line either.
          const found = exec(w, guest, ["bash", "-c", "{ journalctl --no-pager -o cat; ps -eww -o args; } | { grep -cFf /dev/fd/3 || true; } 3<&0"], password + "\n", 60);
          expect([guest, found]).toEqual([guest, "0"]);
        }
      }

      let source = 0;
      async function repositories() {
        const auth = { login, password };
        // Neither a wrong key nor a wrong login leaves anything on the Node.
        for (const [name, more, code] of [
          ["proof-wrong-key", { signing_key: { url: `https://${host}/key.asc`, fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567" }, auth }, "tool.repository_key_mismatch"],
          ["proof-wrong-login", { auth: { login, password: "proof-not-the-password" } }, "tool.repository_unavailable"],
        ] as const) {
          const failed = await act("apt_repository_add", "POST", "/apt-repositories", repository(name, more), { status: "failed", code });
          const id = failed.input.repository_id;
          expect(ok("GET", "/apt-repositories/" + id).data).toMatchObject({ name, status: "failed", error_code: code });
          expect(aptFiles()).toBe(initial.files);
          refuse([conflict("tool.repository_not_ready", "POST", "/tools", { node, manager: "apt", package: "proof-widget", repository: name })]);
          await act("apt_repository_remove", "DELETE", "/apt-repositories/" + id);
        }
        expect(asked()).toContain("GET /deb/dists/stable/InRelease 401");

        const reply = request(w, "/apt-repositories", "POST", repository("proof-vendor", { auth }));
        expect(reply.status).toBe(202);
        expect(reply.text).not.toContain(password);
        const { data } = JSON.parse(reply.text);
        expect(data).toMatchObject({ kind: "tool.apt_repository_add", input: { name: "proof-vendor" } });
        for (const key of ["auth", "password", "definition"]) expect(data.input).not.toHaveProperty(key);
        source = data.input.repository_id;
        expect(await wait(data.id)).toMatchObject({ status: "succeeded", error_code: null });
        outcomes.push({ id: "tool.apt_repository_add", lane: "N", operation: data.id, status: "succeeded", code: "ready" });
        const shown = ok("GET", "/apt-repositories/" + source).data;
        expect(shown).toMatchObject({ id: source, node, name: "proof-vendor", status: "ready", tool_count: 0, definition: { uris: [uri], signing_key: { fingerprint } } });
        expect(shown.definition).not.toHaveProperty("auth");
        expect(ok("GET", "/apt-repositories?node=" + node).data).toEqual([shown]);

        // On the Node: a source that trusts this key alone, and the login where only root reads.
        const added = aptFiles().split("\n").filter((line) => !initial.files.split("\n").includes(line));
        expect(added).toEqual([
          "/etc/apt/auth.conf.d/orbit-proof-vendor.conf 0 600",
          "/etc/apt/keyrings/orbit-proof-vendor.gpg 0 644",
          "/etc/apt/preferences.d/orbit-proof-vendor.pref 0 644",
          "/etc/apt/sources.list.d/orbit-proof-vendor.sources 0 644",
        ]);
        expect(script(w, node, "grep -rlF proof-reader /etc /var/lib/orbit /opt 2>/dev/null || true")).toBe("/etc/apt/auth.conf.d/orbit-proof-vendor.conf");
        expect(exec(w, node, ["cat", "/etc/apt/sources.list.d/orbit-proof-vendor.sources"])).toContain("Signed-By: /etc/apt/keyrings/orbit-proof-vendor.gpg");
        expect(asked()).toContain("GET /deb/dists/stable/InRelease 200");
        refuse(
          [
            conflict("tool.repository_conflict", "POST", "/apt-repositories", repository("proof-vendor-dup")),
            conflict("tool.repository_conflict", "POST", "/apt-repositories", repository("proof-vendor", { uris: [`https://${host}/other`] })),
          ],
          () => ok("GET", "/apt-repositories?node=" + node).data,
        );
        hidden(data.id);
      }

      let legacy = 0;
      async function adopts() {
        const body = { node, manager: "apt", package: "proof-legacy" };
        // The Hub adopts only what the Agent's own report shows, and that comes every half minute.
        await until("the Agent to report the package", 60, () => call("POST", "/tools/adopt", { ...body, desired_version: "0.0.1" }).code === "tool.installed_version_mismatch");
        refuse([
          conflict("tool.installed_version_constraint_violated", "POST", "/tools/adopt", { ...body, version_constraint: ">=2.0" }),
        ]);
        quiet(() => {
          const first = ok("POST", "/tools/adopt", body, { status: 201 }).data;
          expect(first.tool).toMatchObject({ manager: "apt", package: "proof-legacy", status: "installed", installed_version: "1.0.0", owned: true, outcome: "applied" });
          expect(first.agent.online).toBe(true);
          legacy = first.tool.id;
          expect(ok("POST", "/tools/adopt", body, { status: 201 }).data.tool).toMatchObject({ id: legacy, outcome: "unchanged" });
        });
      }

      async function versions() {
        const wanted = { node, manager: "apt", package: "proof-widget", version_constraint: ">=1.0", repository: "proof-vendor" };
        const installed = await act("install", "POST", "/tools", { ...wanted, desired_version: "1.0.0" });
        const id: number = installed.input.tool_id;
        expect(installed.input).toMatchObject({ package: "proof-widget" });
        expect(tool(id)).toMatchObject({ status: "installed", owned: true, installed_version: "1.0.0", desired_version: "1.0.0", version_constraint: ">=1.0", repository: "proof-vendor", pinned: false, core: false, processes: [] });
        expect(widget()).toBe("1.0.0");
        expect(ok("GET", "/apt-repositories/" + source).data.tool_count).toBe(1);
        expect(asked()).toContain("GET /deb/pool/proof-widget_1.0.0_amd64.deb 200");
        refuse(
          [
            conflict("tool.constraint_conflict", "POST", "/tools", { ...wanted, version_constraint: ">=2.0" }),
            invalid("POST", `/tools/${id}/update`, { desired_version: "0.5.0" }, "tool.version_constraint_blocked"),
            conflict("tool.repository_in_use", "DELETE", "/apt-repositories/" + source),
          ],
          () => tool(id),
        );

        quiet(() => {
          for (const pinned of [true, false]) {
            expect(ok("PATCH", "/tools/" + id, { pinned }).data).toMatchObject({ id, pinned });
            expect(tool(id).pinned).toBe(pinned);
          }
        });

        // A Process runs this Tool, so every change of the Tool is a change of the Process.
        const created = await run("POST", "/processes", { target_type: "node", target_id: node, name: "widget", runtime: "systemd", command: ["/usr/bin/proof-widget", "serve"], tool: id }, { kind: "process.create", node });
        const consumer: number = created.input.process;
        const file = `orbit-process-${consumer}-widget.service`;
        const serving = () => {
          const [active, pid] = script(w, node, `systemctl is-active ${file} || true; systemctl show ${file} -p MainPID --value`).split("\n");
          const lines = exec(w, node, ["journalctl", "--no-pager", "-o", "cat", "_SYSTEMD_UNIT=" + file]).split("\n").filter((line) => /^\d+\.0\.0$/.test(line));
          return { active, pid: Number(pid), version: lines.at(-1) };
        };
        await until("the consumer", 10, () => serving().version === "1.0.0");
        const first = serving();
        expect(first).toMatchObject({ active: "active", version: "1.0.0" });
        expect(JSON.stringify(tool(id).processes)).toContain(String(consumer));
        refuse([conflict("tool.in_use", "DELETE", "/tools/" + id)], () => tool(id));

        await act("update", "POST", `/tools/${id}/update`, { desired_version: "2.0.0" });
        expect(widget()).toBe("2.0.0");
        expect(tool(id)).toMatchObject({ status: "installed", installed_version: "2.0.0", desired_version: "2.0.0", error_code: null });
        const second = serving();
        expect(second).toMatchObject({ active: "active", version: "2.0.0" });
        expect(second.pid).not.toBe(first.pid);

        // The vendor ships a version whose service dies. The old one comes back by itself.
        publish("proof-widget=1.0.0", "proof-widget=2.0.0", "proof-widget=9.0.0", "proof-legacy=1.0.0");
        const rolled = await act("update", "POST", `/tools/${id}/update`, { desired_version: "9.0.0" }, { status: "failed", code: "tool.upgrade_rolled_back" });
        expect(asked()).toContain("GET /deb/pool/proof-widget_9.0.0_amd64.deb 200");
        expect(widget()).toBe("2.0.0");
        expect(packages()).toContain("proof-widget 2.0.0 install ok installed");
        expect(tool(id)).toMatchObject({ status: "installed", installed_version: "2.0.0", desired_version: "2.0.0", error_code: "tool.upgrade_rolled_back" });
        expect(serving()).toMatchObject({ active: "active", version: "2.0.0" });
        outcomes.push({ id: "tool-rollback", lane: "N", operation: rolled.id, status: "failed", code: "tool.upgrade_rolled_back" });
        // A version nobody offers changes nothing either.
        await act("update", "POST", `/tools/${id}/update`, { desired_version: "3.1.4" }, { status: "failed", code: "tool.desired_version_unavailable" });
        expect(widget()).toBe("2.0.0");
        await act("update", "POST", `/tools/${id}/update`, { desired_version: "2.0.0" });
        expect(tool(id)).toMatchObject({ status: "installed", error_code: null });

        // Someone removes both packages by hand. A subset brings back what it names.
        exec(w, node, ["dpkg", "--remove", "proof-widget", "proof-legacy"]);
        const gone = () => script(w, node, "for name in proof-widget proof-legacy; do test -e /usr/bin/$name && echo yes || echo no; done").split("\n");
        expect(gone()).toEqual(["no", "no"]);
        await act("converge", "POST", `/nodes/${node}/tools/converge`, { tool_ids: [id] });
        expect(gone()).toEqual(["yes", "no"]);
        expect(widget()).toBe("2.0.0");
        await until("the consumer after the repair", 15, () => serving().active === "active");
        const all = await act("converge", "POST", `/nodes/${node}/tools/converge`, {});
        expect(gone()).toEqual(["yes", "yes"]);
        for (const [known, version] of [[id, "2.0.0"], [legacy, "1.0.0"]] as const) expect(tool(known)).toMatchObject({ status: "installed", installed_version: version, error_code: null });
        hidden(installed.id, rolled.id, all.id);

        await run("DELETE", "/processes/" + consumer, undefined, { kind: "process.destroy", node });
        for (const old of [id, legacy]) {
          await act("remove", "DELETE", "/tools/" + old);
          refuse([missing("GET", "/tools/" + old)]);
        }
        await act("apt_repository_remove", "DELETE", "/apt-repositories/" + source);
        refuse([missing("GET", "/apt-repositories/" + source)]);
      }

      function traceless() {
        expect(tools().map((t: any) => t.package)).toEqual(["orbit-agent"]);
        expect(ok("GET", "/apt-repositories?node=" + node).data).toEqual([]);
        expect(packages()).toEqual(initial.packages);
        expect(aptFiles()).toBe(initial.files);
        script(w, node, "! test -e /usr/bin/proof-widget; ! test -e /usr/bin/proof-legacy; ! grep -rqF proof-reader /etc /var/lib/orbit /opt 2>/dev/null");
        hidden();
        outcomes.push({ id: "traceless", lane: "N", status: "succeeded", code: "removed" });
      }

      const section = async (work: () => unknown) => {
        const start = performance.now();
        await work();
        facts.push({ section: work.name, ms: Math.round(performance.now() - start) });
      };
      await section(repositoryHost);
      // One package is on the machine before Orbit hears of it.
      exec(w, "node-b", ["cp", store + "/deb/pool/proof-legacy_1.0.0_amd64.deb", store + "/legacy.deb"]);
      const deb = exec(w, "node-b", ["base64", "-w0", store + "/legacy.deb"]);
      script(w, node, `base64 -d >/run/legacy.deb <<<'${deb}'; dpkg -i /run/legacy.deb >/dev/null`);
      for (const work of [refusals, reads, preferences, repositories, adopts, versions, traceless]) await section(work);
      await online(node);
    }),
  600000,
);
