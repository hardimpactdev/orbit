import { expect, test } from "bun:test";
import { get } from "../lib/api";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { fixture, serve } from "../lib/fixture";
import { exec, script, until, type Guest } from "../lib/incus";
import { lifecycle, restartHub } from "../lib/lifecycle";
import { tunnel } from "../lib/tunnel";

const node = "dev";
const peer = "app-a";
const stranger = "app-b";
const path = `/nodes/${node}/firewall-access`;
const kind = "firewall.access";
// What a record names: the Node's own web port, and a container that a Route on the peer proxies to.
const web = 443;
const published = 19511;
// What nothing names: a listener on the host, and a container somebody started by hand.
const host = 19512;
const stray = 19513;

test(
  "a Node opens only what is declared once it confirmed strict access, and keeps the access it had when it cannot confirm another",
  () =>
    record("app", "node/firewall-access-set", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, refuse, admit, wait, quiet } = lifecycle(w, observations);
      const preview = () => quiet(() => ok("GET", path)).data;
      const reach = (port: number, from: Guest = peer) =>
        script(w, from, `timeout 2 bash -c 'exec 3<>/dev/tcp/${w.ips[node]}/${port}' 2>/dev/null && echo yes || echo no`) === "yes";
      const policy = () => exec(w, node, ["nft", "--stateless", "list", "table", "inet", "orbit_firewall"]);
      const revisions = () =>
        [peer, stranger].map((name) => quiet(() => ok("GET", `/nodes/${name}/firewall-access`)).data.access.wanted_revision);
      const settled = () => until("a Node in sync", 60, () => preview().access.in_sync === true, true);
      const switches = (access: "strict" | "legacy", more: { status?: "failed"; code?: string } = {}) =>
        run("PUT", path, { access }, { kind, node, seconds: 150, ...more });
      // No new connection reaches the broker. The one the Agent has stays open.
      const cut = () =>
        script(
          w,
          node,
          `nft 'add table inet proof_cut; add chain inet proof_cut out { type filter hook output priority 0; };
           add rule inet proof_cut out tcp dport 4222 ct state new drop'`,
        );
      const mend = () => script(w, node, "nft delete table inet proof_cut 2>/dev/null || true");
      const declared = () => ({ web: reach(web), published: reach(published), ssh: reach(22) });
      const undeclared = () => ({ host: reach(host), stray: reach(stray), publicSsh: reach(22, stranger) });
      const all = (value: boolean) => ({
        declared: { web: true, published: true, ssh: true },
        undeclared: { host: value, stray: value, publicSsh: value },
      });
      const reached = () => ({ declared: declared(), undeclared: undeclared() });
      let route: number | undefined;
      let service: number | undefined;

      async function refused() {
        refuse(
          [
            [404, "not_found", "PUT", "/nodes/no-such-node/firewall-access", { access: "strict" }],
            [422, "validation.failed", "PUT", path, { access: "open" }],
            [422, "validation.failed", "PUT", path, { access: "strict", force: true }],
            // A grant to the Node is not enough.
            [403, "node_access.required", "PUT", path, { access: "strict" }, { as: node }],
          ],
          policy,
        );
      }

      // The Node loads the strict table, cannot reach the Hub with it, and goes back by itself.
      async function reverts() {
        const before = { policy: policy(), access: preview().access.current };
        expect(before.access).toBe("legacy");
        cut();
        const op = await switches("strict", { status: "failed", code: "firewall.unconfirmed" });
        expect(op.error).toContain("keeps legacy access");
        mend();
        await settled();
        expect({ policy: policy(), access: preview().access.current }).toEqual(before);
        expect(reached()).toEqual(all(true));
      }

      async function closes() {
        const others = revisions();
        const op = await switches("strict");
        expect(op.result).toMatchObject({ node, access: "strict", changed: true });
        await settled();
        expect(preview().access).toMatchObject({ current: "strict", applied_revision: op.result.revision });
        // No rule was added for the peer. Its Route names the container, and its grant to the Hub admits it to SSH.
        expect(ok("GET", `/firewall-rules?node=${node}`).data[0].rules).toEqual([]);
        expect(reached()).toEqual(all(false));
        expect(revisions()).toEqual(others);
        facts.push({ strict: reached() });
        outcomes.push({ id: "strict", lane: "N", status: "succeeded", code: "strict" });
        const again = await switches("strict");
        expect(again.result).toEqual({ ...op.result, changed: false });
      }

      // The Hub restarts while the way back waits for it. It asks the Node how that ended and sends nothing again.
      async function survivesTheHub() {
        const before = policy();
        cut();
        const { id } = admit("PUT", path, { access: "legacy" }, { kind, node });
        await until("the legacy table", 30, () => policy().includes("floor:wireguard-if"), true);
        await restartHub(w);
        const op = await wait(id, 180);
        expect({ status: op.status, code: op.error_code }).toEqual({ status: "failed", code: "firewall.unconfirmed" });
        mend();
        await settled();
        expect(policy()).toBe(before);
        expect(preview().access.current).toBe("strict");
        expect(reached()).toEqual(all(false));
      }

      // Without the Route the peer is a Node like any other, and the port closes to it.
      async function followsTheRecords() {
        await run("DELETE", `/routes/${route}`, undefined, { kind: "route.destroy", node: peer, seconds: 90 });
        route = undefined;
        await until("the closed container", 60, () => !reach(published), true);
        expect(reach(web)).toBe(true);
      }

      async function returns() {
        const op = await switches("legacy");
        expect(op.result).toMatchObject({ access: "legacy", changed: true });
        await settled();
        expect(reached()).toEqual(all(true));
        outcomes.push({ id: "legacy", lane: "N", status: "succeeded", code: "legacy" });
      }

      await tunnel(w, [node, peer]);
      // A grant to the node of the Hub makes the peer an admin, which reaches SSH.
      const [{ node: serving }] = preview().admin;
      ok("PUT", `/nodes/${serving}/access/${peer}`);
      const registry = fixture(w, node, "registry.py");
      script(w, node, "install -d -m700 /run/proof-registry; systemctl enable --now docker.service", 60);
      serve(w, node, "proof-registry", `python3 -I ${registry} /run/proof-registry one two`);
      const images = JSON.parse(exec(w, node, ["cat", "/run/proof-registry/images.json"]));
      script(
        w,
        node,
        `
mkdir -p /run/proof-access
systemd-run --quiet --unit=proof-access --property=Type=exec "$(command -v busybox)" httpd -f -p 0.0.0.0:${host} -h /run/proof-access
`,
      );
      await withCleanup(
        async () => {
          const created = await run(
            "POST",
            "/processes",
            { target_type: "node", target_id: node, runtime: "docker", image: images.one, name: "proof-access", ports: [`${w.ips[node]}:${published}:80`] },
            { kind: "process.create", node, seconds: 120 },
          );
          service = created.input.process;
          script(w, node, `docker run -d -p 0.0.0.0:${stray}:80 --name proof-stray ${images.one} >/dev/null`, 30);
          const site = { domain: "proof-access.test", publication: "public", node: peer, upstream: `http://${w.ips[node]}:${published}` };
          route = (await run("POST", "/routes", site, { kind: "route.create", node: peer, seconds: 90 })).input.route_id;
          await settled();
          const consumers = preview().exposures.find((e: any) => e.port === published && e.zone === "wireguard").consumers;
          expect(consumers.map((c: any) => c.node)).toEqual([peer]);
          expect(reached()).toEqual(all(true));
          for (const step of [refused, reverts, closes, survivesTheHub, followsTheRecords, returns])
            await section(observations, step.name, step);
        },
        async () => {
          mend();
          if (get(w, path).access.current === "strict") await switches("legacy");
          if (route) await run("DELETE", `/routes/${route}`, undefined, { kind: "route.destroy", node: peer, seconds: 90 });
          if (service) await run("DELETE", `/processes/${service}`, undefined, { kind: "process.destroy", node, seconds: 90 });
          ok("DELETE", `/nodes/${serving}/access/${peer}`);
          script(w, node, "docker rm -f proof-stray >/dev/null 2>&1; systemctl stop proof-access proof-registry; rm -rf /run/proof-access /run/proof-registry", 60);
        },
      );
    }, { restarts: true }),
  900000,
);
