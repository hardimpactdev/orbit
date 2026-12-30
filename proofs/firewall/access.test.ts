import { expect, test } from "bun:test";
import { get } from "../lib/api";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { fixture, serve } from "../lib/fixture";
import { exec, script, until, type Guest } from "../lib/incus";
import { inside, instances } from "../lib/instances";
import { address6, addressIPv6, type Family } from "../lib/traffic";
import { tunnel } from "../lib/tunnel";

// The Node that becomes strict, the one whose Instance uses it, and one that has nothing to do with it.
const node = "app-a";
const consumer = "dev";
const stranger = "app-b";
const outside = "denied";
const path = `/nodes/${node}/firewall-access`;
const kind = "firewall.access";
const service = 19520;
const undeclared = { host: 19510, docker: 19521 };
// SSH on its usual port and on one of its own.
const ssh = [22, 2222];

test(
  "a Node with strict access lets in what Orbit declares, an attachment while it lasts, and no new public SSH connection",
  () =>
    record("app", "node/firewall-access-set", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, admit, wait, refuse, quiet, project, create, awake, destroy, online } = instances(w, observations);
      const current = () => quiet(() => ok("GET", path)).data;
      const access = () => current().access.current;
      const rules = () => get(w, `/firewall-rules?node=${node}`)[0].rules;
      const switches = (to: "legacy" | "strict", more: object = {}) =>
        run("PUT", path, { access: to }, { kind, node, seconds: 90, ...more });
      // A closed port answers nothing, so the attempt runs into its limit. A port that is let through without a listener refuses.
      const connect = (from: Guest, port: number, host = w.ips[node]) => {
        const attempt = `rc=0; out=$(timeout 2 bash -c 'exec 3<>/dev/tcp/$1/$2' connect "$1" "$2" 2>&1) || rc=$?
case "$rc $out" in 0*) echo open;; 124*) echo closed;; *refused*) echo refused;; *) echo "$rc $out" >&2; exit 1;; esac`;
        return exec(w, from, ["bash", "-c", attempt, "connect", host, String(port)], "", 10);
      };
      // A new connection to every SSH port from a machine outside WireGuard, over both families.
      const publicSsh = () =>
        ([4, 6] as Family[]).flatMap((family) =>
          ssh.map((port) => connect(outside, port, family === 6 ? address6(w, node) : w.ips[node])),
        );
      const everywhere = (state: string) => [state, state, state, state];
      const privateSsh = () => ssh.map((port) => connect(consumer, port));

      // The operator's own block, in a table that Orbit never touches: no new SSH connection comes in outside WireGuard.
      const guard = {
        up: () =>
          script(
            w,
            node,
            `nft 'add table inet proof_guard; add chain inet proof_guard in { type filter hook input priority -10; };
             add rule inet proof_guard in iifname "eth0" tcp dport { ${ssh.join(", ")} } ct state new drop'`,
          ),
        down: () => script(w, node, "nft delete table inet proof_guard 2>/dev/null || true"),
      };
      // No new connection reaches the broker. The one the Agent has stays open.
      const cut = () =>
        script(
          w,
          node,
          `nft 'add table inet proof_cut; add chain inet proof_cut out { type filter hook output priority 0; };
           add rule inet proof_cut out tcp dport 4222 ct state new drop'`,
        );
      const mend = () => script(w, node, "nft delete table inet proof_cut 2>/dev/null || true");

      let instance: any;
      let targets: string;
      let process: number;
      const attach = () =>
        ok("POST", targets, { process_id: process, host_env_key: "SVC_HOST", port_env_key: "SVC_PORT" }).data;
      const ready = () => until("a Node that is ready", 30, () => current().access.in_sync, true);
      async function prepares() {
        await tunnel(w, [node, consumer, stranger]);
        await addressIPv6(w, [node, outside]);
        // A grant to the Node shows its preview. It neither switches the Node nor makes an administrator.
        ok("PUT", `/nodes/${node}/access/${consumer}`);
        const registry = fixture(w, node, "registry.py");
        script(w, node, "install -d -m700 /run/proof-registry; systemctl enable --now docker.service", 60);
        serve(w, node, "proof-registry", `python3 -I ${registry} /run/proof-registry one`);
        const { one: image } = JSON.parse(exec(w, node, ["cat", "/run/proof-registry/images.json"]));
        const made = await run(
          "POST",
          "/processes",
          { target_type: "node", target_id: node, name: "service", runtime: "docker", image, ports: [`${w.ips[node]}:${service}:80`] },
          { kind: "process.create", node, seconds: 120 },
        );
        process = made.input.process;
        script(
          w,
          node,
          `docker run -d --name proof-undeclared -p 0.0.0.0:${undeclared.docker}:80 ${image} >/dev/null
systemd-run --quiet --collect --unit=proof-undeclared socat TCP4-LISTEN:${undeclared.host},reuseaddr,fork EXEC:/bin/cat
install -d /run/sshd /etc/ssh/sshd_config.d
printf 'Port 22\\nPort 2222\\n' >/etc/ssh/sshd_config.d/proof.conf
systemctl disable --now ssh.socket 2>/dev/null || true
systemctl restart ssh.service`,
          60,
        );
        await until("the Node's second SSH port", 60, () => current().ssh_ports?.includes(2222), true);
        const slug = "proof-access";
        project(slug, { type: "laravel-package", root: "." });
        instance = await awake((await create(slug)).id);
        targets = `/instances/${instance.id}/node-service-targets`;
      }

      function refusals() {
        refuse(
          [
            [403, "node_access.required", "PUT", path, { access: "strict" }, { as: consumer }],
            [404, "not_found", "PUT", "/nodes/no-such-node/firewall-access", { access: "strict" }],
            [422, "validation.failed", "PUT", path, {}],
            [422, "validation.failed", "PUT", path, { access: "strict", force: true }],
          ],
          access,
        );
      }

      // An administrator comes from a Node with a grant to the Hub. The unrelated Node gets none.
      async function administers() {
        const admins = () => current().admin.map((admin: any) => admin.node);
        // Until then the Hub's own Node is the only one.
        const [hub, ...more] = admins();
        expect({ hub: [node, consumer, stranger].includes(hub), more }).toEqual({ hub: false, more: [] });
        ok("PUT", `/nodes/${hub}/access/${consumer}`);
        await until("the new administrator", 30, () => admins().includes(consumer), true);
        expect(admins().toSorted()).toEqual([hub, consumer].toSorted());
      }

      // Legacy access opens WireGuard whole, and SSH to the internet. Only the operator's own block keeps that closed.
      function legacy() {
        expect(access()).toBe("legacy");
        for (const port of Object.values(undeclared)) expect([port, connect(stranger, port)]).toEqual([port, "open"]);
        expect(publicSsh()).toEqual(everywhere("open"));
        guard.up();
        expect(publicSsh()).toEqual(everywhere("closed"));
        expect(privateSsh()).toEqual(["open", "open"]);
      }

      // The Node cannot reach the Hub with the strict table. It has its former one again, and the block never went away.
      async function putBack() {
        await ready();
        cut();
        const failed = await switches("strict", { status: "failed", code: "firewall.unconfirmed" });
        mend();
        expect(failed.result).toEqual({ access: "legacy", requested: "strict" });
        expect(access()).toBe("legacy");
        expect(connect(stranger, undeclared.host)).toBe("open");
        expect(publicSsh()).toEqual(everywhere("closed"));
        expect(privateSsh()).toEqual(["open", "open"]);
        await online(node);
      }

      const use = () =>
        inside(
          w,
          consumer,
          instance.container,
          `curl -sS --noproxy '*' --max-time 3 http://${w.ips[node]}:${service}/ 2>/dev/null || echo "refused $?"`,
        );
      // Somebody attaches the service while the switch is on its way. The attachment is done only when the strict Node admits it.
      async function attachesDuringTheSwitch() {
        await ready();
        const { id } = admit("PUT", path, { access: "strict" }, { kind, node });
        const attached = attach();
        expect(attached).toMatchObject({ process_id: process, node, address: w.ips[node], port: service, changed: true });
        const before = get(w, "/operations/" + id);
        expect({ status: before.status, code: before.error_code }).toEqual({ status: "succeeded", code: null });
        expect(before.result.access).toBe("strict");
        const { access: now } = current();
        expect(now).toMatchObject({ current: "strict", in_sync: true });
        expect(now.applied_revision).toBeGreaterThanOrEqual(before.result.revision);
        facts.push({ switched: before.result, access: now });
        outcomes.push({ id: kind, lane: "N", operation: id, status: before.status, code: "succeeded" });
      }

      // Its consumer needs no rule, and nobody else gets in by the same address and port.
      function isolates() {
        expect(rules()).toEqual([]);
        expect(use()).toBe("one");
        expect(connect(consumer, service)).toBe("open");
        expect(connect(stranger, service)).toBe("closed");
        expect(connect(outside, service)).toBe("closed");
        const exposure = current().exposures.find((e: any) => e.port === service);
        expect(exposure.path).toBe("docker");
        expect(exposure.consumers.map((c: any) => c.node)).toEqual([consumer]);
        facts.push({ exposure });
      }

      function declared() {
        // Everyone on WireGuard gets to the Node's web port, whether or not Caddy serves a site there.
        for (const from of [consumer, stranger] as const) {
          expect(connect(from, 443)).not.toBe("closed");
          for (const port of Object.values(undeclared)) expect([from, port, connect(from, port)]).toEqual([from, port, "closed"]);
        }
        // They still listen, and the Node itself reaches them.
        for (const port of Object.values(undeclared)) expect(connect(node, port, "127.0.0.1")).toBe("open");
        expect(privateSsh()).toEqual(["open", "open"]);
        expect(ssh.map((port) => connect(stranger, port))).toEqual(["closed", "closed"]);
        // Strict access closes public SSH by itself, also without the operator's block.
        guard.down();
        expect(publicSsh()).toEqual(everywhere("closed"));
        guard.up();
      }

      async function detaches() {
        const [target] = ok("GET", targets).data;
        await run("DELETE", `${targets}/${target.id}`, undefined, { kind: "instance.node_service_detach", node: consumer });
        await until("the closed path", 30, () => connect(consumer, service), "closed");
        expect(use()).toMatch(/^refused (7|28)$/);
        // The same again on a Node that is strict already.
        attach();
        isolates();
      }

      // A deliberate return opens the Node again. The block is what keeps public SSH closed.
      async function goesBack() {
        const { result } = await switches("legacy");
        expect(result.access).toBe("legacy");
        expect(connect(stranger, undeclared.host)).toBe("open");
        expect(use()).toBe("one");
        expect(publicSsh()).toEqual(everywhere("closed"));
        expect(privateSsh()).toEqual(["open", "open"]);
        // The same access again sends no order and keeps the revision.
        expect((await switches("legacy")).result.revision).toBe(result.revision);
      }

      async function gone() {
        await destroy(instance.id);
        await run("DELETE", "/processes/" + process, undefined, { kind: "process.destroy", node, seconds: 60 });
      }

      const parts = [prepares, refusals, administers, legacy, putBack, attachesDuringTheSwitch, isolates, declared, detaches, goesBack, gone];
      await withCleanup(
        async () => {
          for (const part of parts) await section(observations, part.name, part);
        },
        async () => {
          mend();
          if (access() !== "legacy") await wait(admit("PUT", path, { access: "legacy" }, { kind, node }).id, 90);
          guard.down();
          script(
            w,
            node,
            `docker rm -f proof-undeclared >/dev/null 2>&1 || true
systemctl stop proof-undeclared proof-registry 2>/dev/null || true
rm -f /etc/ssh/sshd_config.d/proof.conf
systemctl restart ssh.service`,
            60,
          );
        },
      );
    }),
  900000,
);
