import { expect, test } from "bun:test";
import { request, uuid } from "../lib/api";
import { protect, withCleanup } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { exec, script, until } from "../lib/incus";
import { agentAway, agentPid, enrollment, lifecycle, restartHub } from "../lib/lifecycle";

const peer = { as: "node-b" } as const;
const stranger = { as: "allowed" } as const;
const seconds = (since: number) => (performance.now() - since) / 1000;

test(
  "a Node joins, answers, changes keys, survives its Agent and its Hub, and leaves",
  () =>
    record("control", "node/show", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, refuse, run, admit, wait, quiet, node, online } = lifecycle(w, observations);

      function tool(name: string, args: object = {}) {
        const body = { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } };
        const reply = request(w, `http://${w.ips.gateway}:8080/mcp`, "POST", body, {
          headers: ["Accept: application/json, text/event-stream"],
        });
        expect(reply.status).toBe(200);
        const { result } = JSON.parse(reply.text);
        expect(result.isError ?? false).toBe(false);
        return result.structuredContent ?? JSON.parse(result.content[0].text);
      }

      async function reads() {
        // The Agent goes to the message bus by itself and leaves NATS once nothing of its is left there.
        await until("node-a to leave NATS", 90, () => node("node-a").transport === "bus" && ok("GET", "/nodes/node-a/doctor").data.broker.reason === "not_reported");
        quiet(() => {
          const { data, meta } = ok("GET", "/nodes");
          expect(data.map((n: any) => n.name).sort()).toEqual(["gateway", "node-a", "node-b"]);
          expect(meta).toHaveProperty("next_cursor");
          for (const row of data)
            for (const key of ["id", "name", "host", "roles", "online", "transport", "health", "last_seen", "version", "created_at", "nats_key", "seal_key", "hub_public_key", "capabilities", "platform", "kernel", "reboot_required"])
              expect(row).toHaveProperty(key);
          expect(ok("GET", "/nodes").data.map((n: any) => n.name)).toEqual(data.map((n: any) => n.name));

          const first = ok("GET", "/nodes?limit=1");
          expect(first.data).toHaveLength(1);
          const second = ok("GET", "/nodes?limit=1&cursor=" + encodeURIComponent(first.meta.next_cursor));
          expect(second.data[0].name).not.toBe(first.data[0].name);

          const shown = node("node-a");
          expect(shown).toMatchObject({
            name: "node-a",
            host: w.ips["node-a"],
            wireguard_ip: w.ips["node-a"],
            online: true,
            transport: "bus",
            possibly_outdated: false,
            platform: "linux",
            roles: [],
            agent: { state: "online", since: null },
          });
          // What the Hub says about the kernel is what this kernel says about itself.
          const release = exec(w, "node-a", ["uname", "-r"]);
          expect(shown.kernel.running_release).toBe(release);
          expect(Date.parse(shown.kernel.observed_at)).toBeFinite();
          expect(shown.reboot_required).toBeBoolean();
          for (const key of ["health", "last_seen", "nats_key", "seal_key", "drift"]) expect(shown).toHaveProperty(key);

          const doctor = ok("GET", "/nodes/node-a/doctor").data;
          expect(doctor).toMatchObject({ name: "node-a", online: true, kernel: { running_release: release } });
          expect(doctor.health).toBeString();
          expect(doctor.drift.items.length).toBeGreaterThan(0);
          expect(doctor.time).toHaveProperty("synchronized");
          for (const probe of [doctor.wireguard, doctor.broker, doctor.dns_resolution.private, doctor.dns_resolution.public, doctor.private_route])
            expect(["ok", "failing", "unknown"]).toContain(probe.status);
          // Its Agent left NATS, so it says nothing about a broker and holds no connection to one.
          expect(doctor.broker).toMatchObject({ status: "unknown", reason: "not_reported" });
          expect(script(w, "node-a", "ss -Htnp state established '( dport = :4222 )' | grep -c orbit-agent || true")).toBe("0");
          facts.push({ health: doctor.health, broker: doctor.broker, time: doctor.time });

          // MCP answers from the same record.
          expect(tool("node-list").data.find((n: any) => n.name === "node-a").kernel.running_release).toBe(release);
          expect(tool("node-show", { node: "node-a" }).data.kernel.running_release).toBe(release);
          expect(tool("doctor", { node: "node-a" }).data.kernel.running_release).toBe(release);
        });
        refuse([
          [422, "validation.failed", "GET", "/nodes?limit=0"],
          [422, "validation.failed", "GET", "/nodes?limit=201"],
          [404, "not_found", "GET", "/nodes/no-such-node"],
          [404, "not_found", "GET", "/nodes/no-such-node/doctor"],
        ]);
      }

      function access() {
        const grant = "/nodes/node-a/access/node-b";
        // A Node knows itself before anyone grants it anything. A machine that is no
        // Node is nobody.
        quiet(() => expect(ok("GET", "/nodes/whoami", undefined, peer).data).toMatchObject({ node: "node-b", ip: w.ips["node-b"], platform: "linux", agent: true, online: true, hub_url: expect.stringMatching(/^http:\/\/[\d.]+:8080$/) }));
        const required = (method: string, path: string, body?: object) =>
          [403, "node_access.required", method, path, body, peer] as [number, string, string, string, object | undefined, typeof peer];
        const fresh = { name: "unauthorized", host: w.ips.denied, wireguard_ip: w.ips.denied, ssh_host_fingerprint: "SHA256:" + "A".repeat(43) };
        const beyond = [
          required("POST", "/nodes", fresh),
          required("DELETE", "/nodes/gateway/agent"),
          required("DELETE", "/nodes/node-a", { offline: true, force: true }),
          required("PATCH", "/nodes/node-a/settings", { task_instances: false }),
          required("PATCH", "/nodes/node-a/settings", { devices: true }),
          required("PATCH", "/nodes/node-a", { wireguard_public_key: "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=" }),
        ];
        const plain = [
          // Lists open with any grant at all.
          required("GET", "/nodes"),
          required("GET", "/operations"),
          required("GET", "/nodes/node-a"),
          required("GET", "/nodes/node-a/doctor"),
          required("GET", "/nodes/node-a/roles"),
          required("POST", "/nodes/node-a/credentials"),
        ];
        const settings = () => node("node-a").settings;
        refuse([...beyond, ...plain, [403, "peer.identity_unknown", "GET", "/nodes/whoami", undefined, stranger], [403, "peer.identity_unknown", "GET", "/nodes/node-a", undefined, stranger]], settings);
        quiet(() => {
          expect(ok("PUT", grant).data.already_exists).toBe(false);
          expect(ok("PUT", grant).data.already_exists).toBe(true);
          expect(ok("GET", "/nodes/node-a", undefined, peer).data.name).toBe("node-a");
          // Any grant opens the list, which still keeps to itself what it knows of the others.
          const listed = Object.fromEntries(ok("GET", "/nodes", undefined, peer).data.map((n: any) => [n.name, "drift" in n]));
          expect(listed).toMatchObject({ "node-a": true, gateway: false });
        });
        // The grant opens the Node, not the Hub.
        refuse(beyond, settings);
        quiet(() => {
          expect(ok("DELETE", grant).data.already_absent).toBe(false);
          expect(ok("DELETE", grant).data.already_absent).toBe(true);
        });
        refuse(
          [
            ...plain,
            [404, "not_found", "PUT", "/nodes/no-such-node/access/no-such-peer"],
            [404, "not_found", "DELETE", "/nodes/no-such-node/access/no-such-peer"],
          ],
          settings,
        );
      }

      async function actions() {
        const path = "/nodes/node-a/actions";
        refuse([
          [422, "validation.failed", "POST", path, { kind: "node.remove", params: {} }],
          [422, "validation.failed", "POST", path, { kind: "role.add", params: { role: "database" } }],
          [422, "validation.failed", "POST", path, { kind: "ping", params: { password: "proof-value" } }],
          [404, "not_found", "POST", "/nodes/no-such-node/actions", { kind: "ping" }],
        ]);
        await run("POST", path, { kind: "ping" }, { kind: "node.action", node: "node-a" });
      }

      function updates() {
        const path = "/nodes/node-a";
        const key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        const stable = () => {
          const { name, platform, lan_ip, settings, wireguard_public_key } = node("node-a");
          return { name, platform, lan_ip, settings, wireguard_public_key };
        };
        quiet(() => {
          expect(ok("PATCH", path, { platform: "linux" }).meta.skipped).toBe("node.unchanged");
          expect(ok("PATCH", path, { lan_ip: w.ips["node-a"] }).data.lan_ip).toBe(w.ips["node-a"]);
          expect(node("node-a").lan_ip).toBe(w.ips["node-a"]);
          expect(ok("PATCH", path, { lan_ip: null }).data.lan_ip).toBeNull();
        });
        const invalid = (body: object) => [422, "validation.failed", "PATCH", path, body] as [number, string, string, string, object];
        refuse(
          [
            [409, "node.platform_managed", "PATCH", path, { platform: "macos" }],
            [409, "node.wireguard_key_managed", "PATCH", path, { wireguard_public_key: key }],
            [409, "node.wireguard_ip_managed", "PATCH", path, { wireguard_ip: w.ips.denied }],
            [409, "dns.owner_missing", "PATCH", path, { dns_server_override: "192.168.250.250" }],
            [404, "not_found", "PATCH", "/nodes/no-such-node", { platform: "macos" }],
            ...[
              {},
              { nested_fleet: true },
              { settings: { nested_memory_cap_gib: 1025 } },
              { settings: { task_slots: 0 } },
              { settings: { task_slots: 65 } },
              { platform: "windows" },
              { wireguard_public_key: "not-a-valid-key" },
              { name: "bad name!" },
              { dns_server_override: "not-an-ip" },
              { dns_server_override: "8.8.8.8" },
            ].map(invalid),
          ],
          stable,
        );
      }

      // Another name for the same Node. Its Agent, keys and grants stay, and whoever takes the
      // former name gets none of it.
      async function renames() {
        const [path, renamed] = ["/nodes/node-a", "/nodes/node-renamed"];
        const who = (name: string) => {
          const { id, nats_key, seal_key, wireguard_ip, platform, roles, online } = node(name);
          return { id, nats_key, seal_key, wireguard_ip, platform, roles, online };
        };
        const [before, sibling] = [who("node-a"), who("node-b")];
        expect(before).toMatchObject({ id: expect.stringMatching(uuid), online: true });
        const pid = agentPid(w, "node-a");
        const serving = ok("GET", "/nodes").data.map((n: any) => n.name).find((name: string) => !name.startsWith("node-"));
        refuse(
          [
            [409, "node.serving_host", "PATCH", "/nodes/" + serving, { name: "node-renamed" }],
            [422, "validation.failed", "PATCH", path, { name: "NODE-B" }],
            [422, "validation.failed", "PATCH", path, { name: "worker_2" }],
            [409, "node.name_reserved", "PATCH", path, { name: "hub" }],
            [403, "node_access.required", "PATCH", path, { name: "node-renamed" }, peer],
          ],
          () => who("node-a"),
        );

        // The Agent holds an order, so the Node keeps the name it was given with.
        const away = agentAway(w, "node-a");
        let open: any;
        await withCleanup(
          async () => {
            open = admit("POST", path + "/actions", { kind: "ping" }, { kind: "node.action", node: "node-a" });
            refuse([[409, "operation.target_busy", "PATCH", path, { name: "node-renamed" }]], () => node("node-a").id);
          },
          () => away.resume(),
        );
        expect(await wait(open.id)).toMatchObject({ status: "succeeded", node: "node-a" });

        quiet(() => ok("PUT", path + "/access/node-b"));
        expect(ok("PATCH", path, { name: "node-renamed" }).data).toMatchObject({ ...before, name: "node-renamed" });
        outcomes.push({ id: "rename", lane: "GW", status: "200", code: "renamed" });
        refuse([[404, "not_found", "GET", path]]);
        expect(ok("GET", renamed, undefined, peer).data.id).toBe(before.id);
        await run("POST", renamed + "/actions", { kind: "ping" }, { kind: "node.action", node: "node-renamed" });

        const address = w.ips["node-a"].replace(/\d+$/, "") + 216;
        const device = ok("POST", "/nodes", { name: "node-a", agent: false, platform: "ipados", wireguard_ip: address }, { status: 201 }).data;
        expect(device.id).not.toBe(before.id);
        refuse([[403, "node_access.required", "GET", path, undefined, peer]]);
        expect(who("node-renamed")).toEqual(before);
        await run("DELETE", path, { force: true, offline: true }, { kind: "node.remove", node: "node-a" });

        ok("PATCH", renamed, { name: "node-a" });
        quiet(() => ok("DELETE", path + "/access/node-b"));
        expect(who("node-a")).toEqual(before);
        expect(who("node-b")).toEqual(sibling);
        expect(agentPid(w, "node-a")).toBe(pid);
        facts.push({ renamed: { id: before.id, pid } });
      }

      async function settings() {
        const path = "/nodes/node-a/settings";
        const current = () => node("node-a").settings;
        const original = current();
        refuse(
          [
            [404, "not_found", "PATCH", "/nodes/no-such-node/settings", { caddy_http_port: 8080 }],
            ...[
              { unknown_setting: 123 },
              { caddy_http_port: "not-a-port" },
              { release_pool_size: 536870912 },
              { nested_memory_cap_gib: 0 },
              { nested_fleet: "yes" },
              { nested_fleet_source: "default/orbit-base" },
              { task_slots: 0 },
              { task_slots: 65 },
              { task_instances: "yes" },
              { devices: true },
              { mailpit_ui_port: 18025 },
            ].map((body) => [422, "validation.failed", "PATCH", path, body] as [number, string, string, string, object]),
          ],
          current,
        );
        quiet(() => {
          ok("PATCH", path, { task_instances: true, task_slots: 4, zfs_arc_max: 1073741824, nested_memory_cap_gib: 10 });
          const set = { task_instances: true, task_slots: 4, zfs_arc_max: 1073741824, nested_memory_cap_gib: 10 };
          expect(current()).toMatchObject(set);
          refuse([[422, "validation.failed", "PATCH", path, { task_slots: 0 }]], current);
          ok("PATCH", path, { task_instances: null, task_slots: null, zfs_arc_max: null, nested_memory_cap_gib: null });
          expect(current()).toEqual(original);
        });

        // An operator's own devices have no Agent, so nothing about them is an Operation.
        const base = w.ips.gateway.replace(/\d+$/, "");
        const mac = "/nodes/proof-mac";
        quiet(() => {
          ok("POST", "/nodes", { name: "proof-mac", agent: false, platform: "macos", wireguard_ip: base + 214 }, { status: 201 });
          expect(node("proof-mac").settings).toMatchObject({ remote_control: false, devices: false, devices_allow_agents: false });
          expect(node("proof-mac").devices).toBeUndefined();
          const on = ok("PATCH", mac + "/settings", { devices: true }).data;
          expect(on.settings).toMatchObject({ remote_control: false, devices: true, devices_allow_agents: false });
          expect(on.devices.ios).toBe("offline");
          expect(ok("PATCH", mac + "/settings", { devices: null }).data.settings.devices).toBe(false);
          ok("PATCH", mac + "/settings", { task_instances: true, task_priority: -1000 });
          expect(node("proof-mac").settings).toMatchObject({ task_instances: true, task_priority: -1000 });
        });
        refuse(
          [
            [422, "validation.failed", "PATCH", mac + "/settings", { task_priority: 1001 }],
            [422, "validation.failed", "PATCH", mac + "/settings", { task_slots: 4 }],
            [409, "node.exists", "POST", "/nodes", { name: "proof-mac", agent: false, platform: "macos", wireguard_ip: base + 215 }],
            [409, "node.wireguard_ip_taken", "POST", "/nodes", { name: "proof-ipad", agent: false, platform: "ipados", wireguard_ip: base + 214 }],
          ],
          () => node("proof-mac").settings,
        );
        await run("DELETE", mac, { force: true, offline: true }, { kind: "node.remove", node: "proof-mac" });
        refuse([[404, "not_found", "GET", mac]]);
      }

      async function credentials() {
        const path = "/nodes/node-b/credentials";
        const seedFile = "/etc/orbit/nats.nkey";
        refuse([[404, "not_found", "POST", "/nodes/no-such-node/credentials"]]);
        const before = node("node-b");
        const rotated = quiet(() => ok("POST", path));
        const seed = rotated.credentials.nats_seed as string;
        protect(seed);
        expect(seed.length).toBeGreaterThan(10);
        expect(rotated.data.name).toBe("node-b");
        expect(rotated.data.nats_key).not.toBe(before.nats_key);
        expect(rotated.data.seal_key).toBeNull();

        // The Agent still holds the old seed. The broker ends its session and takes no
        // new one, neither from the running process nor from a fresh start.
        await online("node-b", false, 40);
        const since = exec(w, "node-b", ["date", "+%s"]);
        script(w, "node-b", "systemctl restart orbit-agent");
        const refused = () =>
          script(w, "node-b", `journalctl -u orbit-agent --since=@${since} -o cat --no-pager | grep -ciE 'authorization|authentication' || true`);
        await until("the old credentials' refusal", 40, () => Number(refused()) > 0);
        expect(node("node-b").online).toBe(false);
        expect(node("node-b").nats_key).toBe(rotated.data.nats_key);

        const shape = "stat -c '%U:%G:%a' " + seedFile;
        const mode = script(w, "node-b", shape);
        exec(w, "node-b", ["tee", seedFile], seed + "\n");
        expect(script(w, "node-b", shape)).toBe(mode);
        script(w, "node-b", "systemctl restart orbit-agent");
        await online("node-b");
        await until("the Node's seal key", 30, () => !!node("node-b").seal_key);
        await run("POST", "/nodes/node-b/actions", { kind: "ping" }, { kind: "node.action", node: "node-b" });
        facts.push({ rotated: { from: before.nats_key, to: node("node-b").nats_key } });
        outcomes.push({ id: "credentials", lane: "GW", status: "200", code: "rotated" });
      }

      // An Agent killed outright leaves its Node offline since one moment, which outlives
      // the Hub process that noted it.
      async function killed() {
        const dropin = "/run/systemd/system/orbit-agent.service.d";
        const pid = agentPid(w, "node-a");
        script(w, "node-a", `mkdir -p ${dropin}; printf '[Service]\\nRestart=no\\n' >${dropin}/proof.conf; systemctl daemon-reload; kill -9 ${pid}`);
        await online("node-a", false, 30);
        const down = node("node-a");
        expect(down.agent.state).toBe("offline");
        expect(Date.parse(down.agent.since)).toBeFinite();
        expect(down.possibly_outdated).toBe(true);
        const restarted = await restartHub(w);
        const after = node("node-a");
        facts.push({ since: down.agent.since, after: after.agent, restarted });
        expect(after.online).toBe(false);
        expect(after.agent).toEqual(down.agent);
        outcomes.push({ id: "offline-since-survives-restart", lane: "GW", status: "200", code: "offline" });
        return {
          at: performance.now(),
          async revive() {
            const late = node("node-a");
            expect(late).toMatchObject({ online: false, possibly_outdated: true, agent: down.agent });
            // Old news is still news: the last report stays readable while the Node is away.
            expect(late.kernel).toEqual(down.kernel);
            expect(late.reboot_required).toBeBoolean();
            expect(late.drift.items.length).toBeGreaterThan(0);
            script(w, "node-a", `rm -r ${dropin}; systemctl daemon-reload; systemctl start orbit-agent`);
            await online("node-a");
            expect(node("node-a")).toMatchObject({ possibly_outdated: false, agent: { state: "online", since: null } });
          },
        };
      }

      // The Hub's own host starts without an Agent, can take one in place, and can
      // give it back without a trace.
      async function serving() {
        const removal = "/nodes/gateway/agent";
        const agentless = () => {
          const { online, agent, nats_key, seal_key, wireguard_ip } = node("gateway");
          return { online, state: agent.state, nats_key, seal_key, wireguard_ip };
        };
        const bare = { online: false, state: "agentless", nats_key: null, seal_key: null, wireguard_ip: w.ips.gateway };
        const kept = () =>
          script(w, "gateway", "sha256sum /etc/orbit/hub.env; systemctl show orbit-hub nats-server -p MainPID --value; stat -c '%i %U:%G:%a' /var/lib/orbit/hub.db");
        const traces = () =>
          script(
            w,
            "gateway",
            `
for path in /etc/systemd/system/orbit-agent.service /etc/orbit/agent.env /etc/orbit/nats.nkey /var/lib/orbit/agent /etc/ssh/sshd_config.d/01-orbit.conf; do
  test ! -e "$path" || echo "$path"
done
{ systemctl list-units --all --plain --no-legend 'orbit-agent*' || true; } | awk '{ print $1 }'
{ systemctl list-unit-files --no-legend 'orbit-agent*' || true; } | awk '{ print $1 }'
! nft list table inet orbit_firewall >/dev/null 2>&1 || echo 'table inet orbit_firewall'
ip -br link show type wireguard`,
          );
        expect(agentless()).toEqual(bare);
        const before = kept();
        expect(traces()).toBe("");
        refuse(
          [
            [404, "not_found", "DELETE", "/nodes/no-such-node/agent"],
            [409, "node.not_serving_host", "DELETE", "/nodes/node-b/agent"],
            [409, "node.executor_unavailable", "DELETE", removal],
            [409, "node.serving_host", "DELETE", "/nodes/gateway", { force: true }],
            [409, "node.already_enrolled", "POST", "/nodes/whoami/enroll", undefined, peer],
            [403, "node_access.required", "POST", "/nodes/whoami/enroll", { reenroll: true }, peer],
            [403, "peer.identity_unknown", "POST", "/nodes/whoami/enroll", undefined, stranger],
          ],
          agentless,
        );

        const op = await run("POST", "/nodes", enrollment(w, "gateway"), { kind: "node.add", node: "gateway", seconds: 180 });
        expect(op.input.harden_ssh).toBe(false);
        expect(op.result.vpn.skipped).toBe("vpn.peer_unmanaged");
        expect(agentless()).toEqual({ online: true, state: "online", nats_key: expect.any(String), seal_key: expect.any(String), wireguard_ip: w.ips.gateway });
        expect(kept()).toBe(before);
        const adopted = traces().split("\n");
        facts.push({ adopted });
        expect(adopted).toContain("orbit-agent.service");
        // It loads the firewall before the network at the next boot, and goes with the Agent below.
        expect(adopted).toContain("orbit-agent-firewall.service");
        expect(adopted).toContain("table inet orbit_firewall");
        expect(adopted).not.toContain("/etc/ssh/sshd_config.d/01-orbit.conf");

        const removed = await run("DELETE", removal, undefined, { kind: "node.agent_remove", node: "gateway", seconds: 120 });
        expect(removed.result.agent.remove_firewall).toBe(true);
        expect(agentless()).toEqual(bare);
        await until("the Agent's last trace to go", 20, () => traces() === "");
        expect(kept()).toBe(before);
        refuse([[409, "node.executor_unavailable", "DELETE", removal]], agentless);

        // Or the host asks for itself: a key of its own, for an Agent yet to come.
        const enrolled = quiet(() => ok("POST", "/nodes/whoami/enroll"));
        protect(enrolled.credentials.nats_seed);
        expect(enrolled.data).toMatchObject({ node: "gateway", platform: "linux", agent: true });
        expect(enrolled.credentials.nats_seed.length).toBeGreaterThan(10);
        expect(agentless()).toEqual({ ...bare, state: "not_seen", nats_key: expect.any(String) });
        outcomes.push({ id: "self-enroll", lane: "GW", status: "200", code: "enrolled" });
        refuse([[409, "node.exists", "POST", "/nodes", enrollment(w, "gateway")]], agentless);
      }

      // The Node leaves, is nobody, and joins again from nothing.
      async function rejoin() {
        const path = "/nodes/node-b";
        const body = enrollment(w, "node-b", { ssh_user: "orbit" });
        const other = { ...body, name: "node-c", wireguard_ip: w.ips.denied };
        refuse(
          [
            [404, "not_found", "DELETE", "/nodes/no-such-node"],
            [409, "node.exists", "POST", "/nodes", body],
            // It still holds a role, which only an explicit force may shed.
            [422, "node.confirmation_required", "DELETE", path],
            ...[
              { ...other, name: "bad name!" },
              { ...other, ssh_host_fingerprint: "not-a-fingerprint" },
              { ...other, login_user: "root" },
              { ...other, settings: { remote_control_terminal: true } },
              { ...other, instance_proxy: "https://proxy.example/path" },
              { ...other, wireguard_ip: "192.0.2.1" },
            ].map((bad) => [422, "validation.failed", "POST", "/nodes", bad] as [number, string, string, string, object]),
          ],
          () => ok("GET", "/nodes").data.map((n: any) => n.name),
        );

        // Its Remote Control Terminal, with a stand-in for Rex, goes with the Agent. What Rex kept stays.
        script(
          w,
          "node-b",
          `
printf '[Service]\\nStateDirectory=orbit-rex/orbit\\nStateDirectoryMode=0700\\nExecStart=/bin/sleep infinity\\n' > /etc/systemd/system/orbit-rex.service
systemctl daemon-reload
systemctl start orbit-rex.service`,
        );

        const op = await run("DELETE", path, { force: true }, { kind: "node.remove", node: "node-b", seconds: 120 });
        expect(op.result).toMatchObject({ contacted: true, roles_removed: ["app-prod"] });
        refuse([
          [404, "not_found", "GET", path],
          [403, "peer.identity_unknown", "GET", "/nodes/whoami", undefined, peer],
        ]);
        await until("the removed Agent's files to go", 20, () =>
          script(
            w,
            "node-b",
            `
for path in /etc/systemd/system/orbit-agent.service /etc/systemd/system/orbit-agent-firewall.service /etc/systemd/system/orbit-rex.service /etc/orbit/agent.env /etc/orbit/nats.nkey /var/lib/orbit/agent; do
  test ! -e "$path" || echo "$path"
done
systemctl is-active orbit-agent orbit-caddy orbit-proxy orbit-rex | sort -u || true`,
          ) === "inactive",
        );
        expect(script(w, "node-b", "stat -c '%a' /var/lib/orbit-rex/orbit; rm -r /var/lib/orbit-rex")).toBe("700");

        const joined = await run("POST", "/nodes", body, { kind: "node.add", node: "node-b", seconds: 180 });
        expect(joined.result.bootstrap.agent_version).toBeString();
        // The Agent brought back the unit that loads its firewall before the network at the next boot.
        expect(script(w, "node-b", "systemctl is-enabled orbit-agent-firewall.service")).toBe("enabled");
        expect(node("node-b")).toMatchObject({ online: true, nats_key: expect.any(String), seal_key: expect.any(String), agent: { state: "online" } });
        expect(
          script(
            w,
            "node-b",
            `
ca=/usr/local/share/ca-certificates/orbit-fleet-root.crt
test ! -L "$ca"
stat -c '%U:%G:%a' "$ca"
openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt "$ca"`,
          ).split("\n"),
        ).toEqual(["root:root:644", expect.stringMatching(/: OK$/)]);
        quiet(() => expect(ok("GET", "/nodes/whoami", undefined, peer).data.node).toBe("node-b"));
        await run("POST", path + "/actions", { kind: "ping" }, { kind: "node.action", node: "node-b" });
      }

      const section = async (work: () => unknown) => {
        const start = performance.now();
        await work();
        facts.push({ section: work.name, ms: Math.round(performance.now() - start) });
      };
      for (const work of [reads, access, actions, updates, renames, settings]) await section(work);
      let down: Awaited<ReturnType<typeof killed>> | undefined;
      await section(async function kill() {
        down = await killed();
      });
      await withCleanup(
        async () => {
          await section(credentials);
          // node-a says nothing for longer than any report's age limit while its Agent is
          // gone, and the Hub host comes and goes meanwhile.
          await section(serving);
          const rest = 78 - seconds(down!.at);
          if (rest > 0) await Bun.sleep(rest * 1000);
        },
        () => down!.revive(),
      );
      await section(rejoin);
      expect(node("node-a")).toMatchObject({ online: true, health: expect.any(String) });
    }),
  480000,
);
