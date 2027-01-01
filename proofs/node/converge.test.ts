import { expect, test } from "bun:test";
import { withCleanup } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { boot, exec, incusAsync, script, settle, until, type Guest } from "../lib/incus";
import { agentPid, enrollment, lifecycle, restartHub } from "../lib/lifecycle";

const GiB = 2 ** 30;
type Refused = [number, string, string, string, object?];

test(
  "roles come and go on real Nodes, and converging repairs whatever drifted",
  () =>
    record("control", "node/converge", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, refuse, admit, wait, run, quiet, node, online } = lifecycle(w, observations);
      const roles = (name: string) => ok("GET", `/nodes/${name}/roles`).data.map((r: any) => [r.role, r.status]);
      const health = (name: string, wanted: string, seconds = 60) =>
        until(`${name} ${wanted}`, seconds, () => ok("GET", `/nodes/${name}/doctor`).data.health === wanted);
      const converge = (name: string, body: object, more: object = {}) =>
        run("POST", `/nodes/${name}/converge`, body, { kind: "node.converge", node: name, seconds: 600, ...more });
      const outcome = (op: any, name: string) => op.result.nodes[name];

      // What an app role leaves on its machine: its services, and the Incus project that
      // holds its Instances.
      const services = ["orbit-caddy.service", "orbit-proxy.service"];
      const installed = (name: Guest) =>
        script(
          w,
          name,
          `
for unit in ${services.join(" ")}; do echo "$unit $(systemctl is-active $unit || true)"; done
incus project list --format csv --columns n | sed 's/ (current)//' | grep '^orbit-' | sort || true`,
        ).split("\n");
      const production = [...services.map((s) => s + " active"), "orbit-releases"];
      const development = [...services.map((s) => s + " active"), "orbit-instances"];
      const nothing = services.map((s) => s + " inactive");

      function refusals() {
        const add = "/nodes/node-b/roles";
        expect(roles("node-b")).toEqual([["app-prod", "active"]]);
        expect(roles("node-a")).toEqual([]);
        expect(ok("GET", "/nodes/node-b/roles").data[0]).toHaveProperty("created_at");
        const invalid = (method: string, path: string, body?: object) => [422, "validation.failed", method, path, body] as Refused;
        refuse(
          [
            [404, "not_found", "GET", "/nodes/no-such-node/roles"],
            [404, "not_found", "POST", "/nodes/no-such-node/roles", { role: "database" }],
            [404, "not_found", "DELETE", "/nodes/no-such-node/roles/websocket", { force: true }],
            [404, "not_found", "DELETE", add + "/websocket", { force: true }],
            [409, "role.exists", "POST", add, { role: "app-prod" }],
            invalid("POST", add, { role: "app-dev" }),
            invalid("POST", add, { role: "vpn" }),
            invalid("POST", add, { role: "not-a-real-role" }),
            invalid("POST", add, {}),
            invalid("DELETE", add + "/app-prod"),
            [404, "not_found", "POST", "/nodes/no-such-node/converge", {}],
            [404, "not_found", "POST", "/nodes/converge", { nodes: ["no-such-node"] }],
            invalid("POST", "/nodes/converge", { nodes: ["node-a", "node-a"] }),
            invalid("POST", "/nodes/node-b/converge", { roles: ["not-a-role"] }),
            invalid("POST", "/nodes/node-b/converge", { roles: ["vpn"] }),
            invalid("POST", "/nodes/node-b/converge", { base: true }),
            invalid("POST", "/nodes/node-b/converge", { force: true }),
            invalid("POST", "/nodes/node-b/converge", { provider_template: "base", full: true }),
            [409, "node.busy", "POST", "/nodes/node-b/converge", { provider_template: "base" }],
            [404, "not_found", "POST", "/nodes/no-such-node/pools/expand", { size: 10 * GiB }],
            invalid("POST", "/nodes/node-b/pools/expand", { size: GiB / 2 }),
            invalid("POST", "/nodes/node-b/pools/expand", { pool: "Bad_Pool", size: 10 * GiB }),
            [404, "not_found", "POST", "/nodes/no-such-node/maintenance/run"],
            [404, "not_found", "GET", "/nodes/no-such-node/maintenance/receipts"],
          ],
          () => [roles("node-a"), roles("node-b")],
        );
        const peer = { as: "node-b" } as const;
        refuse([
          [403, "node_access.required", "GET", "/nodes/node-a/roles", undefined, peer],
          [403, "node_access.required", "DELETE", "/nodes/node-a/roles/app-prod", { force: true }, peer],
          [403, "node_access.required", "GET", "/operations", undefined, peer],
          [403, "node_access.required", "GET", "/operations/00000000-0000-0000-0000-000000000000", undefined, peer],
        ]);

        // An operator's device has no Agent to maintain or to grow anything on.
        const device = "/nodes/proof-ipad";
        quiet(() => ok("POST", "/nodes", { name: "proof-ipad", agent: false, platform: "ipados", wireguard_ip: w.ips.gateway.replace(/\d+$/, "211") }, { status: 201 }));
        refuse([
          [409, "node.maintenance_unmanaged", "POST", device + "/maintenance/run"],
          [422, "operation.kind_unavailable", "POST", device + "/pools/expand", { size: 10 * GiB }],
        ]);
        expect(node("proof-ipad").kernel).toBeNull();
        expect(ok("GET", device + "/maintenance/receipts").data).toEqual([]);
      }

      // One Node changes from serving production to hosting development while the Hub
      // and every other Node keep running.
      async function converts() {
        const name = "node-b";
        const path = `/nodes/${name}/roles`;
        expect(installed(name)).toEqual(production);

        // This Node's pool is a folder, and only a loop file of Incus's own can grow.
        const pools = () => exec(w, name, ["incus", "storage", "list", "--format", "csv"]);
        const before = pools();
        await run("POST", `/nodes/${name}/pools/expand`, { size: 10 * GiB }, { kind: "node.pool_expand", node: name, status: "failed", code: "storage.pool_not_file_backed" });
        expect(pools()).toBe(before);

        const removed = await run("DELETE", path + "/app-prod", { force: true }, { kind: "node.role_remove", node: name, seconds: 180 });
        expect(removed.input).toMatchObject({ role: "app-prod", purge_data: false, previous: "active" });
        expect(roles(name)).toEqual([]);
        expect(installed(name)).toEqual(nothing);
        refuse([[404, "not_found", "DELETE", path + "/app-prod", { force: true }]]);

        await run("POST", path, { role: "app-dev" }, { kind: "node.role_add", node: name, seconds: 900 });
        expect(roles(name)).toEqual([["app-dev", "active"]]);
        expect(installed(name)).toEqual(development);
        outcomes.push({ id: "converted", lane: "N", status: "succeeded", code: "app-dev" });
        await repairs(name);
      }

      async function repairs(name: "node-b") {
        const caddy = "/etc/systemd/system/orbit-caddy.service";
        const ca = "/usr/local/share/ca-certificates/orbit-fleet-root.crt";
        const parts = "/var/cache/orbit/runtime-parts";
        const sum = (file: string) => exec(w, name, ["sha256sum", file]).split(" ")[0];
        const serving = () => exec(w, name, ["systemctl", "show", "orbit-caddy", "orbit-proxy", "-p", "MainPID", "--value"]);

        // Nothing has converged this Node since it enrolled, so there is host work left.
        expect(outcome(await converge(name, {}), name).status).toBe("converged");
        await health(name, "healthy");
        const steady = serving();
        // Nothing drifted, so a repeat sends no work and restarts nothing.
        expect(outcome(await converge(name, {}), name).status).toBe("unchanged");
        expect(serving()).toBe(steady);

        // As a Node from before the pin: its agent runs without one, and a converge pins the Hub's key in place.
        const env = "/etc/orbit/agent.env";
        const { hub_public_key: pinned, nats_key: credentials } = node(name);
        expect(pinned).toMatch(/^[\w-]{43}$/);
        script(w, name, `sed -i '/^ORBIT_HUB_PUBLIC_KEY=/d' ${env}; systemctl restart orbit-agent`);
        await until("a report without a pinned Hub key", 60, () => node(name).hub_public_key === null);
        await online(name);
        expect(node(name).capabilities).toContain("hub_key.pin");
        expect(outcome(await converge(name, {}), name).status).toBe("converged");
        await until("the pinned Hub key", 60, () => node(name).hub_public_key === pinned);
        expect(script(w, name, `grep ^ORBIT_HUB_PUBLIC_KEY= ${env}`)).toBe("ORBIT_HUB_PUBLIC_KEY=" + pinned);
        expect(node(name).nats_key).toBe(credentials);
        // Its enrollment gave the agent the Hub's configured origin.
        expect(script(w, name, `grep ^ORBIT_HUB_URL= ${env}`)).toMatch(/^ORBIT_HUB_URL=http:\/\/[\d.]+:8080$/);
        // Its enrollment gave the agent the identity it connects as, and no converge changes that.
        expect(script(w, name, `grep ^ORBIT_NODE_ID= ${env}`)).toMatch(/^ORBIT_NODE_ID=[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/);
        expect(serving()).toBe(steady);

        const unit = sum(caddy);
        exec(w, name, ["tee", "-a", caddy], "# proof operator edit\n");
        await health(name, "drifted");
        const fixed = outcome(await converge(name, { roles: ["app-dev"] }), name);
        facts.push({ template: fixed });
        expect(fixed.status).toBe("converged");
        expect(fixed.roles["app-dev"].status).toBe("converged");
        expect(fixed.roles["app-dev"].changed).toContain("file " + caddy);
        // Every step ran again, and none downloaded a package it had installed.
        expect(fixed.roles["app-dev"].changed.filter((step: string) => /^(incus install|caddy binary )/.test(step))).toEqual([]);
        expect(exec(w, name, ["find", "/var/cache/orbit", "-name", "*.deb"])).toBe("");
        expect(sum(caddy)).toBe(unit);
        expect(exec(w, name, ["systemctl", "is-active", "orbit-caddy"])).toBe("active");
        await health(name, "healthy");

        // Leftovers of interrupted downloads are drift of their own.
        script(w, name, `cd ${parts}; echo partial >.download-0ad55e8b-c547-426d-9f2d-cb3f09d5bf76; echo stale >"$(printf '%064d' 0)"`);
        await health(name, "drifted");
        const item = ok("GET", `/nodes/${name}/doctor`).data.drift.items.find((i: any) => i.family === "role" && i.resource === "app-dev");
        expect(item).toMatchObject({ expected: "in_sync", observed: "drifted", matches: false, drift: ["reclaim runtime downloads"] });
        const reclaimed = outcome(await converge(name, {}), name);
        expect(reclaimed).toMatchObject({ status: "converged", roles: { "app-dev": { status: "unchanged" } } });
        expect(script(w, name, `find ${parts} -maxdepth 1 -type f \\( -name '.download-*' -o -regextype posix-extended -regex '.*/[0-9a-f]{64}' \\)`)).toBe("");
        await health(name, "healthy");

        // The fleet's root goes missing. Only host work brings it and its trust back.
        const root = sum(ca);
        const shown = ok("GET", `/nodes/${name}/doctor`).data.drift.items.find((i: any) => i.resource === "fleet_root_ca");
        expect(shown).toMatchObject({ family: "host", expected: root, observed: root, matches: true });
        script(w, name, `rm ${ca}; update-ca-certificates --fresh >/dev/null 2>&1; ! openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt /var/lib/orbit/caddy/orbit-ca/root.crt >/dev/null 2>&1`, 60);
        const host = outcome(await converge(name, { roles: [], full: true }), name);
        expect(host.roles).toEqual({});
        expect(sum(ca)).toBe(root);
        script(w, name, `openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt ${ca}`);

        const full = await converge(name, { full: true });
        expect(full.input.full).toBe(true);
        expect(installed(name)).toEqual(development);
        await health(name, "healthy");
        outcomes.push({ id: "repaired", lane: "N", status: "succeeded", code: "converged" });
      }

      // A bare Node takes its first role. While that runs it is an Operation to watch.
      async function installs() {
        const name = "node-a";
        const path = `/nodes/${name}/roles`;
        expect(installed(name)).toEqual(nothing);
        const op = admit("POST", path, { role: "app-prod" }, { kind: "node.role_add", node: name });
        expect(roles(name)).toEqual([["app-prod", "pending"]]);
        const shown = ok("GET", "/operations/" + op.id).data;
        for (const key of ["id", "node", "kind", "status", "input", "result", "error", "progress", "created_at", "finished_at", "poll_after_seconds"])
          expect(shown).toHaveProperty(key);
        expect(shown).toMatchObject({ id: op.id, status: "running", input: { role: "app-prod" }, finished_at: null });
        expect(shown.poll_after_seconds).toBeGreaterThanOrEqual(2);
        expect(shown.poll_after_seconds).toBeLessThanOrEqual(15);
        const list = ok("GET", `/operations?node=${name}&status=running`).data;
        expect(list.map((o: any) => o.id)).toEqual([op.id]);
        for (const key of ["input", "result", "progress"]) expect(list[0]).not.toHaveProperty(key);
        refuse(
          [
            [409, "operation.target_busy", "POST", path, { role: "app-prod" }],
            [409, "node_role.claim_busy", "DELETE", path + "/app-prod", { force: true }],
            [409, "operation.target_busy", "POST", path, { role: "database" }],
          ],
          () => roles(name),
        );
        const done = await wait(op.id, 900);
        expect([done.status, done.error, done.poll_after_seconds]).toEqual(["succeeded", null, null]);
        expect(roles(name)).toEqual([["app-prod", "active"]]);
        expect(installed(name)).toEqual(production);
        outcomes.push({ id: "installed", lane: "N", operation: op.id, status: "succeeded", code: "app-prod" });
      }

      // Growing a mounted Btrfs filesystem takes a kernel of one's own, so this Node is a
      // virtual machine. It exists only for this section.
      async function grows() {
        const name = "machine";
        const disk = "/var/lib/incus/disks/proof-pool.img";
        await withCleanup(
          async () => {
            await boot(w, name, 180);
            await until("the machine", 90, () => exec(w, name, ["systemctl", "is-active", "ssh"]) === "active", true);
            exec(w, name, ["bash", "-c", "install -d -m700 /root/.ssh; cat >/root/.ssh/authorized_keys"], exec(w, "gateway", ["cat", "/etc/orbit/ssh/hub.pub"]) + "\n");
            const joined = await run("POST", "/nodes", enrollment(w, name), { kind: "node.add", node: name, seconds: 240 });
            expect(joined.result.bootstrap.agent_version).toBeString();
            script(w, name, "incus storage volume create proof-pool kept; echo proof >/var/lib/incus/storage-pools/proof-pool/custom/default_kept/marker", 60);
            const size = () => {
              const [file, device] = script(w, name, `stat -c %s ${disk}; btrfs filesystem usage -b /var/lib/incus/storage-pools/proof-pool | awk '/Device size:/ { print $3 }'`).split("\n").map(Number);
              return { file, device };
            };
            expect(size()).toEqual({ file: GiB, device: GiB });
            const expand = (body: object, code?: string) =>
              run("POST", `/nodes/${name}/pools/expand`, body, { kind: "node.pool_expand", node: name, seconds: 120, ...(code && { status: "failed", code }) });
            await expand({ pool: "no-such-pool", size: 2 * GiB }, "storage.pool_missing");
            await expand({ pool: "proof-pool", size: GiB }, "storage.pool_shrink_unsupported");
            await expand({ pool: "proof-pool", size: 4096 * GiB }, "storage.insufficient_host_space");
            expect(size()).toEqual({ file: GiB, device: GiB });
            const { result } = await expand({ pool: "proof-pool", size: 2 * GiB });
            expect(result).toMatchObject({ pool: "proof-pool", driver: "btrfs", previous_size_bytes: GiB, new_size_bytes: 2 * GiB, total_bytes: 2 * GiB });
            expect(size()).toEqual({ file: 2 * GiB, device: 2 * GiB });
            expect(exec(w, name, ["cat", "/var/lib/incus/storage-pools/proof-pool/custom/default_kept/marker"])).toBe("proof");
            outcomes.push({ id: "pool-expanded", lane: "N", status: "succeeded", code: "expanded" });
            await run("DELETE", "/nodes/" + name, { force: true }, { kind: "node.remove", node: name, seconds: 60 });
          },
          () => incusAsync("stop", `${w.id}-${name}`, "--force"),
        );
      }

      async function operations() {
        const all = ok("GET", "/operations?limit=5");
        expect(all.data).toHaveLength(5);
        for (const row of all.data) {
          for (const key of ["id", "node", "kind", "status", "error", "created_at", "finished_at", "poll_after_seconds"]) expect(row).toHaveProperty(key);
          for (const key of ["input", "result", "progress"]) expect(row).not.toHaveProperty(key);
        }
        for (const row of ok("GET", "/operations?node=node-b&status=succeeded&limit=5").data)
          expect(row).toMatchObject({ node: "node-b", status: "succeeded", poll_after_seconds: null });
        for (const row of ok("GET", "/operations?kind=node.role_add").data) expect(row.kind).toBe("node.role_add");
        const first = ok("GET", "/operations?limit=1");
        const second = ok("GET", "/operations?limit=1&cursor=" + first.meta.next_cursor);
        expect(second.data[0].id).not.toBe(first.data[0].id);
        const missing = "00000000-0000-4000-8000-000000000099";
        refuse([
          [422, "validation.failed", "GET", "/operations?status=bogus"],
          [422, "validation.failed", "GET", "/operations?limit=0"],
          [422, "validation.failed", "GET", "/operations?limit=201"],
          [422, "validation.failed", "GET", "/operations?cursor=not-hex-z"],
          [404, "not_found", "GET", "/operations/" + missing],
          [404, "not_found", "GET", "/operations/not-a-uuid"],
          [404, "not_found", "POST", `/operations/${missing}/cancel`],
        ]);

        // The Agent stops answering, so its order waits. Cancelling keeps the Operation's
        // identity, says when to look again, and settles once the Agent is back. The woken
        // Agent finds the order and the cancellation together, and work this short may be
        // done before it stops. That is a legitimate end, so try until a cancellation wins.
        let id = "";
        for (let tries = 1, cancelled = false; !cancelled; tries++) {
          expect(tries).toBeLessThanOrEqual(5);
          const pid = agentPid(w, "node-a");
          exec(w, "node-a", ["kill", "-STOP", String(pid)]);
          await withCleanup(
            async () => {
              id = admit("POST", "/nodes/node-a/converge", { full: true }, { kind: "node.converge", node: "node-a" }).id;
              const requested = ok("POST", `/operations/${id}/cancel`, undefined, { status: 202 }).data;
              expect(requested.id).toBe(id);
              expect(requested.poll_after_seconds).toBeGreaterThanOrEqual(2);
              expect(requested.poll_after_seconds).toBeLessThanOrEqual(15);
            },
            () => exec(w, "node-a", ["kill", "-CONT", String(pid)]),
          );
          const settled = await wait(id, 60);
          expect(settled).toMatchObject({ id, poll_after_seconds: null });
          expect(["cancelled", "succeeded"]).toContain(settled.status);
          cancelled = settled.status === "cancelled";
          facts.push({ cancellation: { tries, status: settled.status } });
          await online("node-a");
        }
        refuse([[409, "operation.already_finished", "POST", `/operations/${id}/cancel`]]);
        outcomes.push({ id: "cancelled", lane: "GW", operation: id, status: "cancelled", code: "operation.cancelled" });
        await converge("node-a", {});
      }

      async function fleet() {
        const many = async (body: object) => {
          const op = await run("POST", "/nodes/converge", body, { kind: "node.converge", node: "*", seconds: 300 });
          return Object.fromEntries(Object.entries<any>(op.result.nodes).map(([name, { status }]) => [name, status]));
        };
        const both = await many({ nodes: ["node-a", "node-b"] });
        expect(Object.keys(both).sort()).toEqual(["node-a", "node-b"]);
        for (const status of Object.values(both)) expect(["converged", "unchanged"]).toContain(status);
        expect(await many({})).toEqual({ "node-a": "unchanged", "node-b": "unchanged" });

        // Admission never asks whether a Node answers. The Operation finds out.
        exec(w, "node-a", ["systemctl", "stop", "orbit-agent"]);
        await withCleanup(
          async () => {
            await online("node-a", false, 30);
            const op = await wait(admit("POST", "/nodes/node-a/converge", { full: true }, { kind: "node.converge", node: "node-a" }).id);
            facts.push({ offline: { code: op.error_code, status: op.status } });
            expect(op.status).toBe("failed");
          },
          () => exec(w, "node-a", ["systemctl", "start", "orbit-agent"]),
        );
        await online("node-a");
      }

      async function maintains() {
        const receipts = (name: string) => ok("GET", `/nodes/${name}/maintenance/receipts`).data;
        expect(receipts("node-a")).toEqual([]);
        // The Hub goes away in the middle. Its receipt must not stay open for ever.
        const lost = admit("POST", "/nodes/node-b/maintenance/run", undefined, { kind: "node.maintenance", node: "node-b" }).id;
        await until("maintenance to start", 20, () => ok("GET", "/operations/" + lost).data.status === "running");
        facts.push({ restarted: await restartHub(w) });
        for (const name of ["node-a", "node-b"]) await online(name);
        const ended = await wait(lost, 60);
        expect(ended.status).toBe("failed");
        const [closed] = receipts("node-b");
        facts.push({ interrupted: closed });
        expect(closed).toMatchObject({ id: lost, node_id: "node-b", status: "failed" });
        expect(Date.parse(closed.completed_at)).toBeFinite();
        expect(closed.errors).toContainEqual({ phase: "interrupted", code: "operation.interrupted" });
        expect(closed.changes).toBeNull();

        const ran = await settle(
          ["node-a", "node-b"].map(async (name) => {
            const op = await run("POST", `/nodes/${name}/maintenance/run`, undefined, { kind: "node.maintenance", node: name, seconds: 600 });
            const [receipt] = receipts(name);
            facts.push({ receipt });
            expect(receipt).toMatchObject({ id: op.id, node_id: name, status: "succeeded", os_status: "succeeded", doctor_status: "succeeded", errors: [] });
            expect(Date.parse(receipt.completed_at)).toBeGreaterThanOrEqual(Date.parse(receipt.started_at));
            expect(receipt.reboot_required).toBeBoolean();
            // Both scans answered, so the receipt names what changed between them, even if that is nothing.
            expect(receipt.changes).toBeArray();
            expect(Date.parse(receipt.changes_observed_at)).toBeGreaterThanOrEqual(Date.parse(receipt.started_at));
            expect(receipt.kernel.running_release).toBe(exec(w, name as Guest, ["uname", "-r"]));
            return receipt.id;
          }),
        );
        expect(receipts("node-b").map((r: any) => r.id)).toEqual([ran[1], lost]);
      }

      const section = async (work: () => unknown) => {
        const start = performance.now();
        await work();
        facts.push({ section: work.name, ms: Math.round(performance.now() - start) });
      };
      await section(refusals);
      await settle([section(converts), section(installs), section(grows)], [], "a Node's section failed");
      for (const work of [operations, fleet, maintains]) await section(work);
      expect(call("GET", "/nodes/node-a").data.online).toBe(true);
    }),
  1200000,
);
