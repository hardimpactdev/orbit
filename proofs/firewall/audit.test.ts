import { expect, test } from "bun:test";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, type Guest } from "../lib/incus";
import { records } from "../lib/instances";
import { lifecycle } from "../lib/lifecycle";
import { tunnel } from "../lib/tunnel";

const node = "dev";
const peer = "app-a";
const path = (name: string) => `/nodes/${name}/firewall-audit`;
const host = 19500;
const published = 19501;
const denied = 19502;
const sections = ["rules", "flows", "listeners", "docker_ports", "ufw_rules", "grants"] as const;

test(
  "a firewall audit names the peers that reached a Node over WireGuard and changes nothing there",
  () =>
    record("app", "firewall/audit", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet } = lifecycle(w, observations);
      const audit = (name = node) => {
        const { data } = quiet(() => ok("GET", path(name)));
        expect(data).toMatchObject({ node: name, status: "ok", error_code: null, agent: { state: "online" } });
        for (const section of sections) {
          const { status, items, error_code } = data.audit[section];
          expect({ section, listed: Array.isArray(items), failed: error_code !== null }).toEqual({
            section,
            listed: status === "ok",
            failed: status === "error",
          });
        }
        return data.audit;
      };
      // The policy table without its counters, and everyone's grants.
      const policy = (guest: Guest) => exec(w, guest, ["nft", "--stateless", "list", "table", "inet", "orbit_firewall"]);
      const grants = () => records(w, "SELECT consumer, serving FROM node_access ORDER BY consumer, serving");
      const reach = (port: number) =>
        script(w, peer, `timeout 2 bash -c 'exec 3<>/dev/tcp/${w.ips[node]}/${port}' 2>/dev/null && echo yes || echo no`) === "yes";
      const flow = (flows: any, port: number) =>
        flows.items.filter((f: any) => f.source === w.ips[peer] && f.destination === w.ips[node] && f.port === port);

      const preview = (name = node) => quiet(() => ok("GET", `/nodes/${name}/firewall-access`)).data;

      async function observes() {
        const before = { policy: policy(node), grants: grants(), reached: [host, published].map(reach) };
        expect(before.reached).toEqual([true, true]);
        const first = audit();
        expect(first.mode).toBe("enforce");
        for (const [port, path] of [
          [host, "host"],
          [published, "docker"],
        ] as const) {
          const [seen, ...more] = flow(first.flows, port);
          expect(more).toEqual([]);
          expect(seen).toMatchObject({ protocol: "tcp", interface: "orbit", path });
          expect(seen.new_state_packets).toBeGreaterThan(0);
          expect(Date.parse(seen.last_seen)).toBeGreaterThanOrEqual(Date.parse(first.flows.observed_since) - 1000);
          facts.push({ flow: seen });
        }
        for (const [chain, comment] of [
          ["input", "floor:wireguard-if"],
          ["forward", "floor:wireguard-docker-dnat"],
        ])
          expect(first.rules.items.find((r: any) => r.chain === chain && r.comment === comment).packets).toBeGreaterThan(0);
        expect(first.listeners.items).toContainEqual({ protocol: "tcp", address: "0.0.0.0", port: host, process: "busybox" });
        // The bulk port is open for peers at the Node's own address, and at no wildcard.
        const bulk = first.listeners.items.filter((l: any) => l.port === 4460).map((l: any) => l.address);
        expect(bulk).toContain(w.ips[node]);
        expect(bulk.filter((address: string) => ["0.0.0.0", "::"].includes(address))).toEqual([]);
        expect(first.docker_ports.items).toContainEqual({
          name: "proof-audit",
          image: "proof-audit:1",
          host_address: "0.0.0.0",
          host_port: published,
          container_port: 80,
          protocol: "tcp",
        });
        expect(JSON.stringify(first)).not.toContain("synthetic-secret");
        // No record names either port, so strict access would close both. The preview says so and closes nothing.
        const { access, closed_flows, unresolved_listeners } = preview();
        expect(access.current).toBe("legacy");
        expect(closed_flows).toMatchObject({ status: "ok", error_code: null });
        for (const port of [host, published])
          expect(flow(closed_flows, port).map((f: any) => f.source_node)).toEqual([peer]);
        // The preview needs no flow to know the listeners that nobody can tell. This world has none.
        expect(unresolved_listeners).toEqual([]);
        // Reading it changed neither the table, nor who may read the Node, nor what a peer reaches.
        expect({ policy: policy(node), grants: grants(), reached: [host, published].map(reach) }).toEqual(before);
        outcomes.push({ id: "observed", lane: "N", status: "ok", code: "flows" });
      }

      // The grants are those of the kernel, so one put there by hand shows like the agent's own, until its time is over. It keeps
      // the flow of its own tuple alone. Only a VPN hub admits WireGuard's port.
      async function temporary() {
        const before = audit();
        expect(before.wireguard_ports).toEqual([]);
        const mine = (found: any) => found.grants.items.filter((g: any) => g.source === w.ips[peer] && g.port === host);
        const closes = () => flow(preview().closed_flows, host).length;
        expect([mine(before).length, closes()]).toEqual([0, 1]);
        const element = (port: number, timeout: string) =>
          `{ "orbit" . ${w.ips[peer]} . ${w.ips[node]} . ${port}${timeout} }`;
        const change = (action: string, value: string) => exec(w, node, ["nft", action, "element", "inet", "orbit_firewall", "grants", value]);
        const asked = Date.now();
        change("add", element(host, " timeout 60s"));
        const [open, ...more] = mine(audit());
        expect(more).toEqual([]);
        expect(open).toMatchObject({ interface: "orbit", destination: w.ips[node] });
        expect(Math.abs(Date.parse(open.until) - asked - 60000)).toBeLessThan(10000);
        expect(closes()).toBe(0);
        change("delete", element(host, ""));
        expect([mine(audit()).length, closes()]).toEqual([0, 1]);
        change("add", element(host, " timeout 1s"));
        await Bun.sleep(2000);
        expect([mine(audit()).length, closes()]).toEqual([0, 1]);
        facts.push({ grant: open });
        outcomes.push({ id: "grant", lane: "N", status: "ok", code: "grants" });
      }

      // A rule replaces the policy table, twice. The flows stay, and what it drops is no flow.
      async function survives() {
        const { observed_since } = audit().flows;
        const rule = await run(
          "POST",
          `/nodes/${node}/firewall-rules`,
          { action: "deny", port: String(denied), protocol: "tcp" },
          { kind: "firewall.deny", node },
        );
        expect(reach(denied)).toBe(false);
        const during = audit();
        expect(during.rules.items.find((r: any) => r.comment === "orbit:rule-" + rule.result.rule_id).packets).toBeGreaterThan(0);
        expect(flow(during.flows, denied)).toEqual([]);
        await run("DELETE", `/nodes/${node}/firewall-rules/${rule.result.rule_id}`, undefined, { kind: "firewall.remove", node });
        const after = audit().flows;
        expect(after.observed_since).toBe(observed_since);
        for (const port of [host, published]) expect(flow(after, port)).toHaveLength(1);
      }

      async function sectionsApart() {
        // This Node has no Docker, which is no empty list.
        const without = audit("app-b");
        expect(without.docker_ports).toEqual({ status: "absent", error_code: null, items: null, truncated: false });
        expect(without.rules.status).toBe("ok");
        refuse(
          [
            [404, "not_found", "GET", path("no-such-node")],
            [403, "node_access.required", "GET", path("app-a"), undefined, { as: node }],
          ],
          grants,
        );
        // Somebody deletes the observation table by hand. The audit says so instead of showing no callers.
        exec(w, "app-b", ["nft", "delete", "table", "inet", "orbit_firewall_observe"]);
        const { data } = call("GET", path("app-b"));
        expect(data.audit.flows).toMatchObject({ status: "error", error_code: "firewall_audit.observation_missing", items: null });
        expect(data.audit.rules.status).toBe("ok");
        expect(preview("app-b").closed_flows).toMatchObject({
          status: "unknown",
          error_code: "firewall_audit.observation_missing",
          items: null,
        });
        outcomes.push({ id: "unread", lane: "N", status: "error", code: "firewall_audit.observation_missing" });
      }

      // systemd keeps Docker's socket open for a stopped daemon, and any connection starts it. An audit makes none.
      async function dockerStopped() {
        const state = () => script(w, node, "systemctl is-active docker.socket docker.service || true").split("\n");
        const container = () => script(w, node, `sha256sum /var/lib/docker/containers/*/config.v2.json; ss -Hltn 'sport = :${published}'`);
        script(w, node, "systemctl start docker.socket; systemctl stop docker.service 2>/dev/null", 60);
        const before = { state: state(), container: container() };
        expect(before.state).toEqual(["active", "inactive"]);
        for (let i = 0; i < 3; i++) {
          const stopped = audit();
          expect(stopped.docker_ports).toEqual({
            status: "error",
            error_code: "firewall_audit.docker_inactive",
            items: null,
            truncated: false,
          });
          for (const section of ["rules", "flows", "listeners"]) expect(stopped[section].status).toBe("ok");
        }
        await Bun.sleep(1000);
        expect({ state: state(), container: container() }).toEqual(before);
        script(w, node, "systemctl start docker.service", 60);
        expect(audit().docker_ports.status).toBe("ok");
        outcomes.push({ id: "docker-stopped", lane: "N", status: "error", code: "firewall_audit.docker_inactive" });
      }

      await tunnel(w, [node, peer]);
      script(
        w,
        node,
        `
mkdir -p /run/proof-audit/bin
cp "$(command -v busybox)" /run/proof-audit/bin/busybox
systemd-run --quiet --unit=proof-audit --property=Type=exec --setenv=TOKEN=synthetic-secret \\
  /run/proof-audit/bin/busybox httpd -f -p 0.0.0.0:${host} -r synthetic-secret -h /run/proof-audit
tar -C /run/proof-audit -c . | docker import - proof-audit:1 >/dev/null
docker run -d --restart always --name proof-audit -p 0.0.0.0:${published}:80 proof-audit:1 /bin/busybox httpd -f -p 80 -h / >/dev/null
`,
        60,
      );
      await withCleanup(
        async () => {
          for (const step of [observes, temporary, survives, sectionsApart, dockerStopped]) await section(observations, step.name, step);
        },
        () =>
          script(
            w,
            node,
            "docker rm -f proof-audit >/dev/null; docker rmi proof-audit:1 >/dev/null; systemctl stop proof-audit; rm -rf /run/proof-audit",
          ),
      );
    }),
  240000,
);
