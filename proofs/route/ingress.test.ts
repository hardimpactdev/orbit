import { createHash } from "node:crypto";
import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect, withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { fixture, serve } from "../lib/fixture";
import { startPeer } from "../lib/https";
import { exec, script, settle, until, type Guest } from "../lib/incus";
import { lifecycle, restartHub } from "../lib/lifecycle";
import { domain as fleet, startVpn, tunnelAddress } from "../lib/vpn";

type Refused = [number, string, string, string, object?, { as?: Guest }?];
const digest = (text: string) => createHash("sha256").update(text).digest("hex");
const storage = "/var/lib/orbit/caddy";

test(
  "names keep answering while their target, their Router and their cache change",
  () =>
    record("control", "route/create", async (w, observations) => {
      const { facts, outcomes } = observations;
      // A change of the Cluster sends the tunnel's policy again, a moment later.
      const { ok, refuse, run, quiet, node } = lifecycle(w, observations, "vpn.converge");
      const invalid = (method: string, path: string, body?: object) => [422, "validation.failed", method, path, body] as Refused;
      const missing = (method: string, path: string, body?: object) => [404, "not_found", method, path, body] as Refused;
      const conflict = (code: string, method: string, path: string, body?: object) => [409, code, method, path, body] as Refused;
      const app = "app." + fleet;
      // `client` is a peer of the tunnel and of no Cluster. The hub asks no resolver of its own.
      const [hub, owner, client] = ["node-a", "node-b", "denied"] as const;
      const vpn = (guest: Guest) => tunnelAddress(w, guest);
      const route = (id: number) => ok("GET", "/routes/" + id).data;
      const change = (kind: string, method: string, path: string, body?: object, more: object = {}) =>
        run(method, path, body, { kind: "route." + kind, node: owner, seconds: 90, ...more });
      const create = async (body: object, more: object = {}) => (await change("create", "POST", "/routes", body, more)).input.route_id as number;

      const site = "www.proof-public.example";
      const publicSite = { domain: site, publication: "public", node: owner, upstream: "http://127.0.0.1:18082", edge_cache: true };

      // A Cluster that holds no Router is only a record, and no Node hears of it.
      function records() {
        refuse(
          [
            invalid("POST", "/clusters", { name: "" }),
            invalid("POST", "/clusters", { name: "bad-tld", tld: "orbit" }),
            invalid("POST", "/clusters", { name: "extra", nodes: [] }),
            missing("GET", "/clusters/999999"),
            missing("PATCH", "/clusters/999999", { name: "renamed" }),
            missing("DELETE", "/clusters/999999"),
            [403, "node_access.required", "GET", "/clusters", undefined, { as: owner }],
          ],
          () => ok("GET", "/clusters").data,
        );
        quiet(() => {
          const made = ok("POST", "/clusters", { name: "proof-record" }, { status: 201 }).data;
          expect(made).toMatchObject({ name: "proof-record", state: "inactive", nodes: [] });
          const path = "/clusters/" + made.id;
          expect(ok("GET", "/clusters").data.map((c: any) => c.id)).toContain(made.id);
          expect(ok("PATCH", path, { name: "proof-renamed" }).data.name).toBe("proof-renamed");
          expect(ok("PATCH", path, { name: "proof-renamed" }).meta).toMatchObject({ skipped: "cluster.update_unchanged" });
          expect(ok("PUT", path + "/nodes/" + hub).data.nodes).toEqual([hub]);
          expect(ok("POST", path + "/activate").data.state).toBe("active");
          expect(ok("POST", path + "/activate").meta).toMatchObject({ skipped: "cluster.state_unchanged" });
          expect(ok("POST", path + "/deactivate").data.state).toBe("inactive");
          refuse([invalid("DELETE", `${path}/nodes/${hub}`, { force: false }), conflict("cluster.not_empty", "DELETE", path)], () => ok("GET", path).data);
          expect(ok("DELETE", `${path}/nodes/${hub}`, { force: true }).data.nodes).toEqual([]);
          expect(ok("DELETE", path).data.id).toBe(made.id);
          refuse([missing("GET", path)]);
        });
        const at = (more: object) => ({ domain: "x." + fleet, node: owner, upstream: "http://127.0.0.1:18080", ...more });
        refuse(
          [
            missing("GET", "/routes/999999"),
            missing("PATCH", "/routes/999999", { domain: "moved." + fleet }),
            missing("PUT", "/routes/999999/target", { instance_id: 1 }),
            missing("DELETE", "/routes/999999"),
            missing("POST", "/routes/999999/cache/purge", { soft: true }),
            missing("GET", "/routes/999999/cache/token"),
            missing("POST", "/routes/999999/cache/token/rotate"),
            missing("POST", "/routes", { domain: "x." + fleet, instance_id: 999999 }),
            missing("POST", "/routes", at({ node: "no-such-node", publication: "public" })),
            missing("POST", "/routes/converge", { node: "no-such-node" }),
            invalid("POST", "/routes/converge", {}),
            invalid("POST", "/routes", at({ domain: "not a domain!" })),
            invalid("POST", "/routes", { domain: "x." + fleet }),
            invalid("POST", "/routes", { domain: "x." + fleet, node: owner }),
            invalid("POST", "/routes", { domain: "x." + fleet, upstream: "http://127.0.0.1:18080" }),
            invalid("POST", "/routes", { domain: "x." + fleet, web_root: "public" }),
            invalid("POST", "/routes", at({ extra: 1 })),
            invalid("POST", "/routes", at({ edge_cache: true })),
            [422, "route.upstream_invalid", "POST", "/routes", at({ upstream: "http://127.0.0.1:18080/path" })],
            // node-a holds no role that brings a web server.
            conflict("route.executor_unavailable", "POST", "/routes/converge", { node: hub }),
            // node-b serves names already, but only an ingress role brings the cache.
            conflict("route.executor_unavailable", "POST", "/routes", publicSite),
            [403, "node_access.required", "GET", "/routes", undefined, { as: owner }],
          ],
          () => ok("GET", "/routes").data,
        );
      }

      // Private names, certificates and Routers all stand on a real tunnel.
      async function build() {
        // This fleet's private names end in the VPN's own domain.
        script(w, "gateway", `sed -i 's/^ORBIT_DOMAIN_SUFFIX=.*/ORBIT_DOMAIN_SUFFIX=${fleet}/' /etc/orbit/hub.env`);
        await restartHub(w);
        const net = await startVpn(w, observations);
        await settle<unknown>([net.enroll(owner, owner, { lan_ip: w.ips[owner], roles: ["ingress"] }), net.enroll(client, "node-c", { lan_ip: null })]);
        const origin = fixture(w, owner, "origin.py");
        for (const [name, port] of [["blue", 18080], ["green", 18081], ["press", 18082]] as const)
          serve(w, owner, "proof-" + name, `python3 -I ${origin} ${port} ${name}`);
        for (const from of [owner, client]) await until("the tunnel and its names", 40, () => resolve(from, `${hub}.${fleet}`) === vpn(hub));
      }

      // The fleet's own resolver, asked over the tunnel and past every cache.
      function resolve(from: Guest, name: string) {
        const output = script(w, from, `timeout 5 resolvectl query --legend=no --cache=no --type=A ${name} 2>/dev/null || true`, 15);
        return /IN A (\S+)/.exec(output)?.[1] ?? null;
      }
      // A new connection, checked against the Fleet Root CA that each Node trusts. curl says
      // 35 when the server has no certificate for the name and hangs up.
      function visit(from: Guest, name: string, options: { at?: string; path?: string; args?: string[] } = {}) {
        const { at, path = "/", args = [] } = options;
        const [code, ...body] = exec(w, from, [
          "bash", "-c", 'out=$(curl -sS --noproxy "*" --max-time 8 "$@" 2>/dev/null); printf "%s\\n%s" "$?" "$out"', "visit",
          ...(at ? ["--resolve", `${name}:443:${at}`] : []), ...args, `https://${name}${path}`,
        ]).split("\n");
        const seen = { body: body.join("\n"), exit: Number(code) };
        facts.push({ visit: { from, name, at, path }, ...seen });
        return seen;
      }

      let cluster = "";
      const shown = () => ok("GET", cluster).data;
      const routing = (action: string, method: string, path: string, body?: object, more: object = {}) =>
        run(method, cluster + path, body, { kind: "cluster." + action, seconds: 180, ...more });
      const settings = async (port: number | null) => {
        quiet(() => expect(ok("PATCH", `/nodes/${owner}/settings`, { caddy_https_port: port }).data.settings.caddy_https_port ?? null).toBe(port));
        await run("POST", `/nodes/${owner}/converge`, {}, { kind: "node.converge", node: owner, seconds: 180 });
      };
      const zone = () => ok("GET", "/vpn").data.zone_digest;

      async function router() {
        cluster = "/clusters/" + ok("POST", "/clusters", { name: "proof-edge", tld: "proof-edge" }, { status: 201 }).data.id;
        refuse([conflict("cluster.router_node_invalid", "PUT", `${cluster}/router/${hub}`)], shown);
        for (const name of [hub, owner]) ok("PUT", `${cluster}/nodes/${name}`);
        refuse(
          [
            invalid("PUT", cluster + "/mode", { mode: "sideways" }),
            invalid("PUT", cluster + "/mode", { mode: "router" }),
            invalid("PUT", cluster + "/mode", { mode: "direct", router: hub }),
            conflict("cluster.inactive", "PUT", cluster + "/mode", { mode: "direct" }),
            missing("PUT", cluster + "/router/no-such-node"),
          ],
          shown,
        );
        // The later candidate serves HTTPS on a port no client uses.
        await settings(8444);
        const set = await routing("router_set", "PUT", "/router/" + hub);
        expect(set.result.router).toBe(hub);
        expect(shown()).toMatchObject({ router: hub, router_status: "active", state: "inactive", mode: "router" });
        quiet(() => expect(ok("PUT", `${cluster}/router/${hub}`).meta).toMatchObject({ skipped: "cluster.router_unchanged" }));
        // Its web server signs with a CA of its own, below the one root of the fleet.
        script(w, hub, `openssl verify -CAfile /usr/local/share/ca-certificates/orbit-fleet-root.crt ${storage}/orbit-ca/intermediate.crt >/dev/null; systemctl is-active --quiet orbit-caddy`);

        await routing("activate", "POST", "/activate");
        const id = await create({ domain: "trial." + fleet, node: owner, upstream: "http://127.0.0.1:18080" });
        await until("the trial name", 30, () => visit(owner, "trial." + fleet, { at: vpn(hub) }).body === "blue");
        await section(observations, "members", () => members("trial." + fleet));
        const before = { zone: zone(), shown: shown() };
        // No client-facing listener, no Router: the old one keeps the name and its answer.
        await routing("router_set", "PUT", "/router/" + owner, undefined, { status: "failed", code: "route.probe_failed" });
        expect(zone()).toBe(before.zone);
        expect(shown()).toMatchObject({ state: "active", router: hub, router_status: "active", retiring_router: null });
        expect(visit(owner, "trial." + fleet, { at: vpn(hub) })).toEqual({ body: "blue", exit: 0 });
        outcomes.push({ id: "bad-listener", lane: "N", status: "failed", code: "route.probe_failed" });
        await change("destroy", "DELETE", "/routes/" + id);
        await routing("deactivate", "POST", "/deactivate");
        quiet(() => expect(ok("PATCH", cluster, { tld: null }).data.tld).toBeNull());
        await settings(null);
        await routing("activate", "POST", "/activate");
      }

      async function members(name: string) {
        const { updated_at, ...original } = shown();
        expect(original).toMatchObject({ state: "active", tld: "proof-edge", router: hub, router_status: "active", nodes: [hub, owner] });
        const config = () => JSON.parse(exec(w, hub, ["curl", "-qfsS", "--unix-socket", "/run/orbit-caddy/admin.sock", "http://localhost/config/"]));
        const before = config();
        expect(JSON.stringify(before)).toContain(name);
        expect(JSON.stringify(before)).toContain(`${w.ips[owner]}:8444`);
        const peer = startPeer(w, name, [hub], ["/"], 1, facts, { from: client, address: vpn, pause: 0.01 });
        let trace: ReturnType<typeof peer.samples> = [];
        await withCleanup(async () => {
          expect(peer.broken()).toMatchObject({ exit: 7, status: 0 });
          await until("the Router before membership changes", 15, () => peer.samples().length >= 8);
          const added = await routing("node_add", "PUT", "/nodes/node-c", undefined, { node: hub });
          expect(added.result).toEqual({ cluster_id: original.id, node: "node-c", router: hub });
          expect(shown()).toMatchObject({ ...original, nodes: [...original.nodes, "node-c"] });
          // A member without Routes keeps the same Router sites and access rules.
          expect(config()).toEqual(before);
          expect(visit(client, name)).toEqual({ body: "blue", exit: 0 });
          const removed = await routing("node_remove", "DELETE", "/nodes/node-c", { force: true }, { node: hub });
          expect(removed.result).toEqual({ cluster_id: original.id, node: "node-c", router: hub });
          expect(shown()).toMatchObject(original);
          expect(config()).toEqual(before);
          refuse([conflict("cluster.active_router_required", "DELETE", cluster + "/router", { force: true })], shown);
          expect(visit(client, name)).toEqual({ body: "blue", exit: 0 });
          expect(visit(client, "ghost.proof-edge", { at: vpn(hub) })).toEqual({ body: "", exit: 35 });
        }, () => (trace = peer.stop()));
        expect(trace.length).toBeGreaterThanOrEqual(8);
        for (const sample of trace) expect([sample.exit, sample.status, sample.body_sha256]).toEqual([0, 200, digest("blue")]);
        outcomes.push({ id: "active-cluster-membership", lane: "N", status: "succeeded", code: "no-request-lost" });
      }

      let id = 0;
      async function serves() {
        id = await create({ domain: app, publication: "private", node: owner, upstream: "http://127.0.0.1:18080" });
        expect(route(id)).toMatchObject({ id, domain: app, publication: "private", node: owner, status: "active", upstream: "http://127.0.0.1:18080", instance_id: null });
        expect(ok("GET", "/routes?node=" + owner).data.map((r: any) => r.id)).toEqual([id]);
        refuse(
          [
            conflict("route.domain_conflict", "POST", "/routes", { domain: app, node: owner, upstream: "http://127.0.0.1:18081" }),
            invalid("PATCH", "/routes/" + id, {}),
            invalid("PATCH", "/routes/" + id, { unknown_member: true }),
            invalid("PATCH", "/routes/" + id, { web_root: "public" }),
            invalid("PATCH", "/routes/" + id, { domain: "bad domain!" }),
            invalid("PATCH", "/routes/" + id, { edge_cache: true }),
            invalid("PUT", `/routes/${id}/target`, {}),
            missing("PUT", `/routes/${id}/target`, { instance_id: 1 }),
            conflict("route.edge_cache_disabled", "POST", `/routes/${id}/cache/purge`, {}),
            conflict("route.edge_cache_disabled", "GET", `/routes/${id}/cache/token`),
            conflict("route.edge_cache_disabled", "POST", `/routes/${id}/cache/token/rotate`),
            conflict("cluster.routes_require_router", "DELETE", cluster + "/router", { force: true }),
          ],
          () => route(id),
        );
        // The name leads every Node to the Router, which hands on to the owner.
        for (const from of [owner, client]) await until("the name", 20, () => resolve(from, app) === vpn(hub));
        for (const from of [client, owner]) expect(visit(from, app)).toEqual({ body: "blue", exit: 0 });
        // It has no certificate for a name it does not serve, and asks nobody for one.
        for (const at of [hub, owner] as const) expect(visit(owner, "ghost." + fleet, { at: vpn(at) })).toEqual({ body: "", exit: 35 });
        // Somebody else's trust store does not know this fleet.
        expect(visit(owner, app, { at: vpn(hub), args: ["--capath", "/run", "--cacert", "/usr/local/share/ca-certificates/proof-outside.crt"] }).exit).toBe(60);
        // The owner answers its Router alone.
        expect(visit("allowed", app, { at: w.ips[owner], args: ["-k", "-o", "/dev/null", "-w", "%{http_code}"] }).body).toBe("421");
      }

      // A peer asks over the tunnel without a pause while the Route gets another
      // target and its first one back, three times over.
      async function switches() {
        const peer = startPeer(w, app, [hub], ["/"], 0, facts, { from: client, address: vpn, pause: 0.01 });
        const steady = 8;
        const seen = (body: string) =>
          until("the peer to see " + body, 15, () => {
            const last = peer.samples().slice(-steady);
            return last.length === steady && last.every((sample) => sample.body_sha256 === digest(body));
          });
        let trace: ReturnType<typeof peer.samples> = [];
        await withCleanup(
          async () => {
            expect(peer.broken()).toMatchObject({ exit: 7, status: 0 });
            await seen("blue");
            for (const [body, port] of Array(3).fill([["green", 18081], ["blue", 18080]]).flat() as [string, number][]) {
              const done = await change("update", "PATCH", "/routes/" + id, { upstream: "http://127.0.0.1:" + port });
              facts.push({ switched: body, caddy: done.result.caddy });
              expect(route(id).upstream).toBe("http://127.0.0.1:" + port);
              await seen(body);
            }
          },
          () => (trace = peer.stop()),
        );
        const bodies: string[] = [];
        for (const sample of trace) {
          expect([sample.exit, sample.status]).toEqual([0, 200]);
          if (bodies.at(-1) !== sample.body_sha256) bodies.push(sample.body_sha256);
        }
        expect(trace.length).toBeGreaterThanOrEqual(7 * steady);
        expect(bodies).toEqual(["blue", "green", "blue", "green", "blue", "green", "blue"].map(digest));
        outcomes.push({ id: "target-switch", lane: "N", status: "succeeded", code: "no-request-lost" });
      }

      async function survives() {
        // Caddy starts from what it saved, on the Router and on the owner.
        for (const guest of [hub, owner] as const) script(w, guest, "systemctl restart orbit-caddy", 40);
        await until("the name after a restart", 20, () => visit(owner, app).body === "blue");
        const again = await run("POST", "/routes/converge", { node: owner }, { kind: "route.caddy_converge", node: owner, seconds: 60 });
        expect(again.result).toEqual({ applied: "unchanged", sites: [id] });
        expect(visit(owner, app)).toEqual({ body: "blue", exit: 0 });
        const moved = "moved." + fleet;
        await change("update", "PATCH", "/routes/" + id, { domain: moved });
        expect(route(id)).toMatchObject({ domain: moved, status: "active" });
        await until("the new name", 20, () => resolve(owner, moved) === vpn(hub) && visit(owner, moved).body === "blue");
        expect(visit(owner, app, { at: vpn(hub) }).exit).toBe(35);
        await change("update", "PATCH", "/routes/" + id, { domain: app });
        await until("the first name", 20, () => visit(owner, app).body === "blue");
      }

      // Two peers keep opening the name as any client would: ask the resolver, trust the
      // answer for its lifetime, connect. Nothing they do may fail while the Cluster moves.
      function follow(guest: Guest) {
        exec(w, guest, ["tee", "/run/proof-follow.sh"], `
while ! test -e /run/proof-follow.stop; do
  out=$(curl -sS --noproxy '*' --max-time 5 -w ' %{http_code} %{remote_ip}' https://${app}/ 2>/dev/null); echo "$? $out" >>/run/proof-follow
  sleep 0.2
done
`);
        exec(w, guest, ["systemd-run", "--quiet", "--unit=proof-follow", "bash", "/run/proof-follow.sh"]);
        return () => {
          script(w, guest, "touch /run/proof-follow.stop; timeout 10 bash -c 'while systemctl is-active --quiet proof-follow; do sleep 0.1; done'", 15);
          const lines = exec(w, guest, ["cat", "/run/proof-follow"]).split("\n");
          const where = lines.map((line) => line.split(" ").at(-1)!).filter((ip, i, all) => ip !== all[i - 1]);
          facts.push({ follow: guest, samples: lines.length, where, failed: lines.filter((line) => !line.startsWith("0 blue 200 ")) });
          return { samples: lines.length, where, failed: lines.filter((line) => !line.startsWith("0 blue 200 ")) };
        };
      }

      async function modes() {
        const followers = [follow(client), follow(owner)];
        const seen: ReturnType<(typeof followers)[number]>[] = [];
        await withCleanup(
          async () => {
            const direct = await routing("mode_set", "PUT", "/mode", { mode: "direct" });
            expect(direct.result.mode).toBe("direct");
            expect(shown()).toMatchObject({ mode: "direct", router: null, router_status: null });
            for (const from of [client, owner]) expect(resolve(from, app)).toBe(vpn(owner));
            expect(visit(client, app)).toEqual({ body: "blue", exit: 0 });
            refuse(
              [
                conflict("cluster.direct_mode_active", "PUT", `${cluster}/router/${hub}`),
                conflict("cluster.direct_mode_active", "POST", cluster + "/deactivate"),
                conflict("cluster.direct_mode_active", "POST", "/routes", { domain: "late." + fleet, node: owner, upstream: "http://127.0.0.1:18080" }),
              ],
              shown,
            );
            quiet(() => expect(ok("PUT", cluster + "/mode", { mode: "direct" }).meta).toMatchObject({ skipped: "cluster.mode_unchanged" }));

            const back = await routing("mode_set", "PUT", "/mode", { mode: "router", router: owner });
            expect(back.result.router).toBe(owner);
            expect(shown()).toMatchObject({ mode: "router", router: owner, router_status: "active" });
            const moved = await routing("router_set", "PUT", "/router/" + hub);
            expect(moved.result.router).toBe(hub);
            expect(shown()).toMatchObject({ router: hub, router_status: "active", retiring_router: null });
            for (const from of [client, owner]) expect(resolve(from, app)).toBe(vpn(hub));
          },
          () => seen.push(...followers.map((stop) => stop())),
        );
        for (const { samples, where, failed } of seen) {
          expect(samples).toBeGreaterThan(100);
          expect(failed).toEqual([]);
          expect(where).toEqual([vpn(hub), vpn(owner), vpn(hub)]);
        }
        outcomes.push({ id: "cluster-cutovers", lane: "N", status: "succeeded", code: "no-request-lost" });
      }

      async function cache() {
        // A public name gets its certificate from Let's Encrypt, which cannot reach this
        // world. So the certificate is there already, from a CA that one guest trusts.
        const issued = `${storage}/certificates/acme-v02.api.letsencrypt.org-directory/${site}`;
        script(w, owner, `
cd /run
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -days 60 -subj /CN=proof-public -addext basicConstraints=critical,CA:TRUE -keyout public-ca.key -out public-ca.crt 2>/dev/null
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -subj /CN=${site} -keyout site.key -out site.csr 2>/dev/null
openssl x509 -req -in site.csr -CA public-ca.crt -CAkey public-ca.key -days 60 -extfile <(echo 'subjectAltName=DNS:${site}') -out site.crt 2>/dev/null
install -d ${issued}
install -m600 site.crt ${issued}/${site}.crt; install -m600 site.key ${issued}/${site}.key
echo '{"sans":["${site}"],"issuer_data":{"ca":"https://acme-v02.api.letsencrypt.org/directory"}}' >${issued}/${site}.json
chown -R --reference=${storage} ${storage}/certificates`);
        exec(w, "allowed", ["tee", "/run/proof-public.crt"], exec(w, owner, ["cat", "/run/public-ca.crt"]) + "\n");
        const press = await create(publicSite);
        expect(route(press)).toMatchObject({ domain: site, publication: "public", status: "active" });

        // Headers and body as a visitor outside the fleet gets them.
        const open = (path: string, args: string[] = []) => {
          const raw = exec(w, "allowed", ["curl", "-sS", "-i", "--http1.1", "--noproxy", "*", "--max-time", "8", "--cacert", "/run/proof-public.crt", "--resolve", `${site}:443:${w.ips[owner]}`, "-K", "-", "https://" + site + path], args.map((a) => a + "\n").join(""));
          const [head, ...body] = raw.split(/\r?\n\r?\n/);
          return { status: Number(head.split(" ")[1]), cache: /^x-cache: (\w+)/im.exec(head)?.[1], body: body.join("\n\n") };
        };
        await until("the public site", 30, () => open("/").body === "press", true);
        const get = (path: string) => { const { body, cache } = open(path); return [body, cache]; };
        expect(get("/shared/a")).toEqual(["press 1", "MISS"]);
        for (let i = 0; i < 3; i++) expect(get("/shared/a")).toEqual(["press 1", "HIT"]);
        expect(get("/shared/b")).toEqual(["press 1", "MISS"]);
        for (const n of [1, 2]) expect(get("/personal/a")).toEqual(["press " + n, "MISS"]);

        refuse(
          [
            invalid("POST", `/routes/${press}/cache/purge`, { keys: ["has space"] }),
            invalid("POST", `/routes/${press}/cache/purge`, { keys: Array(101).fill("k") }),
            invalid("PATCH", "/routes/" + press, { publication: "private" }),
          ],
          () => route(press),
        );
        // By key, only what carries it goes. Without one, the whole site does.
        const purge = (body: object) => change("cache_purge", "POST", `/routes/${press}/cache/purge`, body);
        expect((await purge({ keys: ["path:/shared/a"] })).result).toMatchObject({ route_id: press, domain: site, purged: 1, soft: false });
        expect(get("/shared/a")).toEqual(["press 2", "MISS"]);
        expect(get("/shared/b")).toEqual(["press 1", "HIT"]);
        expect((await purge({})).result.purged).toBe(2);
        expect(get("/shared/a")).toEqual(["press 3", "MISS"]);
        expect(get("/shared/b")).toEqual(["press 2", "MISS"]);

        // The application purges for itself, with a secret of this Route alone.
        const secret = () => {
          const reply = request(w, `/routes/${press}/cache/token`);
          expect([reply.status, reply.headers["cache-control"]]).toEqual([200, "no-store"]);
          const { data } = JSON.parse(reply.text);
          protect(data.token);
          expect(data).toMatchObject({ route_id: press, domain: site, method: "POST", url: `https://${site}/_orbit/edge-cache/purge` });
          return data as { header: string; token: string };
        };
        const ask = ({ header, token }: { header: string; token: string }, key = "path:/shared/a") =>
          open("/_orbit/edge-cache/purge", ["request = POST", `header = "${header}: ${token}"`, `header = "X-Purge-Keys: ${key}"`]);
        const first = secret();
        expect(first.token).toMatch(/^[0-9a-f]{64}$/);
        expect(request(w, "/routes/" + press).text).not.toContain(first.token);
        expect(ask({ ...first, token: "0".repeat(64) }).status).toBe(404);
        expect(get("/shared/a")).toEqual(["press 3", "HIT"]);
        expect(ask(first)).toMatchObject({ status: 200 });
        expect(get("/shared/a")).toEqual(["press 4", "MISS"]);
        const rotated = await change("cache_token_rotate", "POST", `/routes/${press}/cache/token/rotate`);
        expect(request(w, "/operations/" + rotated.id).text).not.toContain(first.token);
        const second = secret();
        expect(second.token).not.toBe(first.token);
        expect(request(w, "/operations/" + rotated.id).text).not.toContain(second.token);
        await until("the old secret to end", 10, () => ask(first).status === 404);
        expect(get("/shared/a")).toEqual(["press 4", "HIT"]);
        expect(ask(second).status).toBe(200);
        expect(get("/shared/a")).toEqual(["press 5", "MISS"]);
        // Nobody outside may use the header the web server itself sends to the cache.
        expect(open("/shared/a", ["request = PURGE", 'header = "X-Orbit-Internal-Purge: 1"', `header = "X-Orbit-Cache-Site: ${site}"`]).status).not.toBe(200);
        expect(get("/shared/a")).toEqual(["press 5", "HIT"]);
        await change("destroy", "DELETE", "/routes/" + press);
        refuse([missing("GET", "/routes/" + press)]);
        await until("the public site to be gone", 10, () => visit("allowed", site, { at: w.ips[owner], args: ["-k"] }).exit === 35);
        outcomes.push({ id: "edge-cache", lane: "N", status: "succeeded", code: "purged" });
      }

      async function leaves() {
        await change("destroy", "DELETE", "/routes/" + id);
        refuse([missing("GET", "/routes/" + id)]);
        await until("the name to go", 20, () => resolve(owner, app) === null);
        expect(visit(owner, app, { at: vpn(hub) }).exit).toBe(35);
        refuse([invalid("DELETE", cluster + "/router", { force: false }), conflict("cluster.router_change_required", "PATCH", cluster, { tld: "proof-late" })], shown);
        const unset = await routing("router_unset", "DELETE", "/router", { force: true });
        expect(unset.result.router).toBeNull();
        // No Router is not another mode.
        expect(shown()).toMatchObject({ mode: "router", router: null });
        quiet(() => expect(ok("DELETE", cluster + "/router", { force: true }).meta).toMatchObject({ skipped: "cluster.router_unchanged" }));
        ok("POST", cluster + "/deactivate");
        for (const name of [hub, owner]) ok("DELETE", `${cluster}/nodes/${name}`, { force: true });
        ok("DELETE", cluster);
        refuse([missing("GET", cluster)]);
        for (const name of [hub, owner]) expect(node(name).online).toBe(true);
      }

      for (const section of [records, build, router, serves, switches, survives, modes, cache, leaves]) {
        const start = performance.now();
        await section();
        facts.push({ section: section.name, ms: Math.round(performance.now() - start) });
      }
    }),
  900000,
);
