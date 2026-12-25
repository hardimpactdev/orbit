import { expect, test } from "bun:test";
import { container, holds, superuser, volume } from "../lib/databases";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, settle, until } from "../lib/incus";
import { environment, inside, instances } from "../lib/instances";
import { agentPid } from "../lib/lifecycle";
import type { Node } from "../lib/topology";
import { tunnel } from "../lib/tunnel";

const [source, destination] = ["dev", "app-a"] as const;
const servers = "/database-servers";
const databases = "/database-connections";

test(
  "database:server:transfer moves a populated server with its Instance, or leaves everything where it was",
  () =>
    record("app", "database/server-transfer", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, admit, wait, refuse, project, create, awake, power, show } = instances(w, observations);
      const server = (slug: string) => ok("GET", `${servers}/${slug}`).data;
      const start = (slug: string, port: number, driver = "pgsql") =>
        run("POST", servers, { slug, node: source, port, driver }, { kind: "database_server.create", node: source, seconds: 180 });
      const add = (slug: string, on: string) =>
        run("POST", databases, { slug, server: on }, { kind: "database.create", node: source, seconds: 120 });
      const attach = (id: number, slug: string) =>
        run("PUT", `/instances/${id}/database-connections/${slug}`, {}, { kind: "instance.database_add", node: source, seconds: 120 });
      const transfer = (slug: string, more: object = {}) =>
        run("POST", `${servers}/${slug}/transfer`, { node: destination }, { kind: "database_server.transfer", seconds: 400, ...more });

      // Rows enough to fill pages, and one number that changes when any of them does.
      const populate = (slug: string, rows: number, database = "postgres") =>
        superuser(w, slug, `CREATE TABLE proof_transfer (id integer PRIMARY KEY, payload text NOT NULL);
INSERT INTO proof_transfer SELECT i, md5(i::text) FROM generate_series(1, ${rows}) AS i;
GRANT SELECT ON proof_transfer TO PUBLIC;`, source, database);
      const digest = (slug: string, node: Node, database = "postgres") =>
        superuser(w, slug, "SELECT count(*) || ':' || md5(string_agg(id || '=' || payload, ',' ORDER BY id)) FROM proof_transfer;", node, database);
      const retired = (slug: string, node: Node) => {
        const left = holds(w, node);
        expect(left.containers).not.toContain(container(slug));
        expect(left.volumes).not.toContain(volume(slug));
      };

      // Ask the way the application would: from the Instance's container, with the login its own
      // `.env` holds. PHP is there anyway, so no other client has to be.
      const ask = (instance: any, sql: string) =>
        inside(
          w,
          source,
          instance.container,
          `cd /srv/workspace
cat >/tmp/proof-ask.php <<'PHP'
<?php
$env = parse_ini_file('/srv/workspace/.env', false, INI_SCANNER_RAW);
$db = new PDO("pgsql:host={$env['DB_HOST']};port={$env['DB_PORT']};dbname={$env['DB_DATABASE']};connect_timeout=5", $env['DB_USERNAME'], $env['DB_PASSWORD']);
$db->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
echo json_encode($db->query(stream_get_contents(STDIN))->fetchAll(PDO::FETCH_NUM));
PHP
PATH=/opt/orbit-runtime/php/8.5/bin:$PATH php /tmp/proof-ask.php <<'SQL'
${sql}
SQL`,
        );

      let instance: any;
      let other: any;
      async function applications() {
        // Another Node's database server is open to the fleet's own network and to nothing else.
        await tunnel(w, [source, destination]);
        const made = await settle(
          ["proof-transfer", "proof-other"].map(async (slug) => {
            project(slug, { type: "laravel-package", root: "." });
            return awake((await create(slug)).id);
          }),
        );
        [instance, other] = made;
      }

      const slug = "proof-xfer";
      let secret: string;
      let rows: string;
      async function populated() {
        await start(slug, 15432);
        await add("proof-xfer-db", slug);
        await attach(instance.id, "proof-xfer-db");
        const env = environment(w, source, instance.container);
        secret = env.DB_PASSWORD;
        expect(secret.length).toBeGreaterThan(20);
        protect(secret);
        populate(slug, 20000, "proof_xfer_db");
        rows = digest(slug, source, "proof_xfer_db");
        expect(rows).toStartWith("20000:");
        expect(ask(instance, "SELECT count(*) FROM proof_transfer")).toBe("[[20000]]");
      }

      function refusals() {
        const path = `${servers}/${slug}/transfer`;
        refuse(
          [
            [404, "not_found", "POST", servers + "/none/transfer", { node: destination }],
            [422, "validation.failed", "POST", path, {}],
            [422, "validation.failed", "POST", path, { node: "no-such-node" }],
            [409, "database.same_node", "POST", path, { node: source }],
            [409, "database.node_role_missing", "POST", path, { node: "app-b" }],
          ],
          () => [server(slug), holds(w, source), holds(w, destination), digest(slug, source, "proof_xfer_db")],
        );
      }

      // Something on the destination already has the volume's name. The import must not touch it,
      // and the source must come back as if nothing had happened.
      async function restored() {
        const before = { server: server(slug), env: environment(w, source, instance.container) };
        exec(w, destination, ["docker", "volume", "create", "--label", "proof.planted=1", volume(slug)]);
        const failed = await transfer(slug, { status: "failed", code: "database.server_transfer_destination_exists" });
        facts.push({ restored: { error: failed.error_code } });
        expect({ ...server(slug), updated_at: null }).toEqual({ ...before.server, updated_at: null });
        expect(digest(slug, source, "proof_xfer_db")).toBe(rows);
        expect(environment(w, source, instance.container)).toEqual(before.env);
        expect(ask(instance, "SELECT count(*) FROM proof_transfer")).toBe("[[20000]]");
        expect(exec(w, destination, ["docker", "volume", "inspect", "-f", '{{index .Labels "proof.planted"}}', volume(slug)])).toBe("1");
        expect(holds(w, destination).containers).toEqual([]);
        exec(w, destination, ["docker", "volume", "rm", volume(slug)]);
      }

      async function moves() {
        const before = server(slug);
        const op = await transfer(slug);
        expect(op.result).toMatchObject({ source, destination, instances: 1, address: w.ips[destination] });
        const after = server(slug);
        expect(after).toMatchObject({ id: before.id, node: destination, status: "active", address: w.ips[destination], port: before.port, databases_count: 1 });
        expect(ok("GET", databases + "/proof-xfer-db").data).toMatchObject({ server: slug, node: destination, status: "active" });
        expect(digest(slug, destination, "proof_xfer_db")).toBe(rows);
        retired(slug, source);
        // The Instance follows by itself, with the login it had.
        const env = environment(w, source, instance.container);
        expect(env.DB_HOST).toBe(w.ips[destination]);
        expect(env.DB_PASSWORD === secret).toBe(true);
        expect(ask(instance, "SELECT count(*) FROM proof_transfer")).toBe("[[20000]]");
        expect(ok("POST", databases + "/proof-xfer-db/query", { sql: "SELECT payload FROM proof_transfer WHERE id = 7" }).data.rows).toEqual([
          { payload: "8f14e45fceea167a5a36dedd4bea2543" },
        ]);
        const outside = script(w, "denied", `rc=0; timeout 3 bash -c 'exec 3<>/dev/tcp/${w.ips[destination]}/15432' 2>/dev/null || rc=$?; echo $rc`);
        expect(outside).toBe("124");
        await run("POST", databases + "/proof-xfer-db/query", { sql: "CREATE TABLE after_move (id int)", write: true }, { kind: "database.write", node: destination });
        await run("DELETE", `/instances/${instance.id}/database-connections/proof-xfer-db`, undefined, { kind: "instance.database_remove", node: source, seconds: 120 });
        refuse([[404, "database.attachment_missing", "DELETE", `/instances/${instance.id}/database-connections/proof-xfer-db`]]);
        expect(environment(w, source, instance.container)).not.toHaveProperty("DB_PASSWORD");
      }

      // MySQL and Valkey take the same way, byte for byte.
      async function engines() {
        const kinds = [["proof-xfer-kv", "redis", 16379, "/data"], ["proof-xfer-my", "mysql", 13306, "/var/lib/mysql"]] as const;
        await settle(kinds.map(([name, driver, port]) => start(name, port, driver)));
        for (const [name, driver, , dir] of kinds) {
          const file = dir + "/proof-transfer-marker";
          const sum = (node: Node) => exec(w, node, ["docker", "exec", container(name), "sha256sum", file]);
          script(w, source, `head -c 65536 /dev/urandom | docker exec -i ${container(name)} sh -c 'cat >${file}'`);
          const before = sum(source);
          expect((await transfer(name)).result).toMatchObject({ destination, instances: 0 });
          expect(server(name)).toMatchObject({ node: destination, driver, status: "active" });
          expect(sum(destination)).toBe(before);
          retired(name, source);
        }
      }

      // A stopped Agent holds the one Operation it was sent, which keeps the overlap open for as
      // long as this needs and says nothing about luck.
      async function paused<T>(node: Node, work: () => Promise<T>) {
        const pid = agentPid(w, node);
        script(w, node, `kill -STOP ${pid}`);
        try {
          return await work();
        } finally {
          script(w, node, `kill -CONT ${pid}`);
        }
      }

      async function exclusion() {
        const name = "proof-xfer-busy";
        await start(name, 15434);
        await add("proof-busy-1", name);
        await add("proof-busy-2", name);
        await attach(instance.id, "proof-busy-1");
        populate(name, 100);
        const content = digest(name, source);

        const sleeping = await paused(source, async () => {
          const op = admit("POST", `/instances/${instance.id}/sleep`, undefined, { kind: "instance.sleep", node: source });
          refuse([[409, "instance.lifecycle_busy", "POST", `${servers}/${name}/transfer`, { node: destination }]], () => server(name));
          return op.id;
        });
        expect(await wait(sleeping, 120)).toMatchObject({ status: "succeeded", error: null });
        expect(server(name)).toMatchObject({ node: source, status: "active" });
        await power(instance.id, "wake");

        const moving = await paused(destination, async () => {
          const op = admit("POST", `${servers}/${name}/transfer`, { node: destination }, { kind: "database_server.transfer" });
          expect(server(name).status).toBe("transferring");
          refuse(
            [
              [409, "database.server_busy", "POST", `/instances/${instance.id}/transfer`, { node: "app-a" }],
              [409, "database.server_busy", "PUT", `/instances/${other.id}/database-connections/proof-busy-2`, {}],
              [409, "database.server_inactive", "POST", `${servers}/${name}/transfer`, { node: destination }],
            ],
            () => [server(name), show(instance.id).node, show(other.id).node],
          );
          return op.id;
        });
        expect(await wait(moving, 300)).toMatchObject({ status: "succeeded", error: null });
        expect(server(name)).toMatchObject({ node: destination, status: "active" });
        expect(digest(name, destination)).toBe(content);
        retired(name, source);
        await until("the Instance's new address", 10, () => environment(w, source, instance.container).DB_HOST === w.ips[destination]);
        outcomes.push({ id: "overlap", lane: "GW", status: "409", code: "database.server_busy" });
      }

      for (const part of [applications, populated, refusals, restored, moves, engines, exclusion]) await section(observations, part.name, part);
    }),
  1200000,
);
