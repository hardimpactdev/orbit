import { expect, test } from "bun:test";
import { request, type Body, type Request } from "../lib/api";
import { container, holds, image, login, superuser, volume, type Driver } from "../lib/databases";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, settle, until } from "../lib/incus";
import { environment, instances, records } from "../lib/instances";

const node = "dev";
const SQL = { headers: ["Content-Type: application/sql"] };

test(
  "database servers, databases, logins and test pools live and die on real engines",
  () =>
    record("app", "database/server-create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, destroy } = instances(w, observations);
      const servers = "/database-servers";
      const databases = "/database-connections";
      const secret = () => {
        const value = "Proof-" + crypto.randomUUID();
        protect(value);
        return value;
      };
      type Refused = [number, string, string, string, Body?, Request?];
      const invalid = (method: string, path: string, body?: object) => [422, "validation.failed", method, path, body] as Refused;
      const server = (slug: string) => ok("GET", `${servers}/${slug}`).data;
      const database = (slug: string) => ok("GET", `${databases}/${slug}`).data;
      const start = (slug: string, more: object = {}) =>
        run("POST", servers, { slug, node, ...more }, { kind: "database_server.create", node, seconds: 180 });
      const add = (slug: string, on: string, more: object = {}) =>
        run("POST", databases, { slug, server: on, ...more }, { kind: "database.create", node, seconds: 120 });
      const drop = (slug: string) => run("DELETE", `${databases}/${slug}`, undefined, { kind: "database.destroy", node, seconds: 120 });
      const query = (slug: string, sql: string) => ok("POST", `${databases}/${slug}/query`, { sql }).data;
      const write = (slug: string, sql: string, more: object = {}) =>
        run("POST", `${databases}/${slug}/query`, { sql, write: true }, { kind: "database.write", node, seconds: 60, ...more });
      const user = (slug: string, username: string, password: string, more: object = {}) =>
        run("POST", `${databases}/${slug}/users`, { username, password, ...more }, { kind: "database_user.create", node, seconds: 60 });

      function nothingYet() {
        expect(ok("GET", servers).data).toEqual([]);
        expect(ok("GET", databases).data).toEqual([]);
        refuse(
          [
            [404, "not_found", "GET", servers + "/none"],
            [404, "not_found", "DELETE", servers + "/none"],
            [404, "not_found", "PATCH", servers + "/none", { require_password: true }],
            [404, "not_found", "POST", servers, { slug: "proof-none", node: "no-such-node" }],
            invalid("POST", servers, { slug: "BAD_SLUG", node }),
            invalid("POST", servers, { slug: "proof-oracle", node, driver: "oracle" }),
            invalid("POST", servers, { slug: "proof-port", node, port: 0 }),
            invalid("POST", servers, { slug: "proof-tag", node, tag: "17" }),
            invalid("POST", servers, { slug: "proof-extra", node, unknown_field: 1 }),
            [409, "database.node_role_missing", "POST", servers, { slug: "proof-elsewhere", node: "app-b" }],
            [404, "database.server_missing", "POST", databases, { slug: "proof-orphan", server: "none" }],
            [404, "not_found", "GET", databases + "/none"],
            [404, "not_found", "DELETE", databases + "/none"],
            [404, "not_found", "GET", databases + "/none/tables"],
            [404, "not_found", "POST", databases + "/none/query", { sql: "SELECT 1" }],
            [404, "not_found", "POST", databases + "/none/users", { username: "reader1", password: "proof-password-1" }],
            [404, "not_found", "POST", databases + "/none/import", "SELECT 1;\n", SQL],
            [404, "not_found", "PATCH", databases + "/none", { port: 5433 }],
          ] as any,
          () => holds(w, node),
        );
      }

      const engines: [string, Driver, string, number][] = [
        ["proof-pg", "pgsql", "18", 5432],
        ["proof-my", "mysql", "8.4", 3306],
        ["proof-vk", "redis", "8.1", 6379],
      ];
      async function serve() {
        await settle(engines.map(([slug, driver]) => start(slug, { driver })));
        for (const [slug, driver, tag, port] of engines) {
          const shown = server(slug);
          expect(shown).toMatchObject({ slug, driver, tag, port, node, status: "active", address: w.ips.dev, databases_count: 0, default_open: false });
          for (const hidden of ["password", "admin_password", "root_password"]) expect(shown).not.toHaveProperty(hidden);
          const inspect = (format: string) => exec(w, node, ["docker", "inspect", "-f", format, container(slug)]);
          expect(inspect("{{.Config.Image}} {{.State.Status}} {{.HostConfig.RestartPolicy.Name}}")).toBe(`${image(driver)} running unless-stopped`);
          // The admin's password never stays in the container's settings.
          expect(inspect("{{json .Config.Env}}")).not.toMatch(/PASSWORD=[^"]/);
        }
        expect(ok("GET", servers).data.map((s: any) => s.slug).toSorted()).toEqual(engines.map(([slug]) => slug).toSorted());
        expect(holds(w, node)).toEqual({
          containers: engines.map(([slug]) => container(slug)).toSorted(),
          volumes: engines.map(([slug]) => volume(slug)).toSorted(),
        });
        // Valkey asks everybody for a password, and confirming that starts nothing.
        quiet(() => expect(ok("PATCH", servers + "/proof-vk", { require_password: true }).data).toMatchObject({ slug: "proof-vk", default_open: false }));
        const open = script(w, node, `docker run --rm --network host --entrypoint valkey-cli ${image("redis")} -h ${w.ips.dev} ping 2>&1 || true`);
        expect(open).toContain("NOAUTH");
        refuse(
          [
            [409, "database.server_slug_conflict", "POST", servers, { slug: "proof-pg", node, port: 15433 }],
            invalid("PATCH", servers + "/proof-vk", {}),
            invalid("PATCH", servers + "/proof-vk", { require_password: false }),
            invalid("PATCH", servers + "/proof-vk", { require_password: true, extra: 1 }),
            [422, "database.driver_unsupported", "PATCH", servers + "/proof-pg", { require_password: true }],
          ],
          () => engines.map(([slug]) => server(slug)),
        );
      }

      async function postgres() {
        // A server takes one change at a time.
        await add("proof-app", "proof-pg");
        await add("proof-locale", "proof-pg", { locale: "C.UTF-8" });
        const app = database("proof-app");
        expect(app).toMatchObject({ driver: "pgsql", server: "proof-pg", node, database: "proof_app", status: "active", has_password: true, users_count: 0 });
        expect(app).not.toHaveProperty("password");
        expect(database("proof-locale")).toMatchObject({ status: "active", locale: "C.UTF-8" });
        const locales = superuser(w, "proof-pg", "SELECT datname, datlocprovider, coalesce(datlocale, datcollate), pg_get_userbyid(datdba) FROM pg_database WHERE datname LIKE 'proof%' ORDER BY 1;");
        expect(locales.split("\n")).toEqual([
          `proof_app|c|en_US.utf8|${app.username}`,
          "proof_locale|b|C.UTF-8|proof_locale",
        ]);

        // Reads answer at once. A write is an Operation that never repeats its SQL.
        quiet(() => {
          expect(query("proof-app", "SELECT 1 AS ok")).toMatchObject({ columns: ["ok"], rows: [{ ok: "1" }], row_count: 1, truncated: false });
          expect(ok("GET", databases + "/proof-app/tables").data.tables).toEqual([]);
        });
        const made = await write("proof-app", "CREATE TABLE proof_items (id INT PRIMARY KEY, label TEXT NOT NULL)");
        await write("proof-app", "INSERT INTO proof_items (id, label) VALUES (1, 'alpha-marker')");
        const many = await write("proof-app", "INSERT INTO proof_items VALUES (2, 'a'); INSERT INTO proof_items VALUES (3, 'b')", {
          status: "failed",
          code: "operation.failed",
        });
        expect(many.error).toContain("database.sql_multiple_statements");
        for (const op of [made, many]) {
          expect(op.input).not.toHaveProperty("sql");
          expect(request(w, "/operations/" + op.id).text).not.toMatch(/proof_items|INSERT INTO|CREATE TABLE/);
        }
        const rows = () => query("proof-app", "SELECT id, label FROM proof_items ORDER BY id").rows;
        quiet(() => {
          expect(rows()).toEqual([{ id: "1", label: "alpha-marker" }]);
          expect(ok("GET", databases + "/proof-app/tables").data.tables).toEqual(["proof_items"]);
          const [table] = ok("GET", databases + "/proof-app/tables?include=columns").data.tables;
          expect(table.name).toBe("proof_items");
          expect(table.columns[0]).toEqual({ name: "id", type: "integer", nullable: false, default: null, primary: true });
        });

        // Three logins, tried with PostgreSQL's own client over the network.
        const [reading, writing, copying] = [secret(), secret(), secret()];
        await user("proof-app", "proof_ro", reading, { read_only: true });
        await user("proof-app", "proof_rw", writing, { read_only: false });
        await user("proof-app", "proof_repl", copying, { replication: true });
        const users = ok("GET", databases + "/proof-app/users");
        expect(users.data.map((u: any) => u.username).toSorted()).toEqual(["proof_repl", "proof_ro", "proof_rw"]);
        for (const u of users.data) expect(u).not.toHaveProperty("password");
        const as = (who: string, password: string, sql: string, db = "proof_app") =>
          login(w, "pgsql", { user: who, password, database: db, port: 5432 }, sql);
        expect(as("proof_ro", reading, "SELECT label FROM proof_items;")).toEqual({ exit: 0, out: "alpha-marker" });
        const forbidden = as("proof_ro", reading, "INSERT INTO proof_items VALUES (9, 'no');");
        expect([forbidden.exit, forbidden.out]).toEqual([3, expect.stringContaining("permission denied for table proof_items")]);
        expect(as("proof_rw", writing, "INSERT INTO proof_items VALUES (2, 'beta'); SELECT count(*) FROM proof_items;")).toEqual({ exit: 0, out: "2" });
        const wrong = as("proof_rw", secret(), "SELECT 1;");
        expect([wrong.exit, wrong.out]).toEqual([2, expect.stringContaining("password authentication failed")]);
        const stranger = as("proof_ro", reading, "SELECT 1;", "proof_locale");
        facts.push({ stranger: stranger.exit });
        expect(stranger.exit).toBe(2);
        expect(superuser(w, "proof-pg", "SELECT rolname FROM pg_roles WHERE rolreplication AND rolname LIKE 'proof%';")).toBe("proof_repl");
        expect(rows()).toHaveLength(2);

        refuse(
          [
            [409, "database.slug_conflict", "POST", databases, { slug: "proof-app", server: "proof-pg" }],
            invalid("POST", databases, { slug: "BAD_SLUG", server: "proof-pg" }),
            invalid("POST", databases, { slug: "proof-l", server: "proof-pg", locale: "en_US.UTF-8" }),
            invalid("POST", databases, { slug: "proof-t", server: "proof-pg", test_processes: 2 }),
            [422, "database.system_database", "POST", databases, { slug: "postgres", server: "proof-pg" }],
            [422, "database.user_reserved", "POST", databases, { slug: "public", server: "proof-pg" }],
            invalid("POST", databases + "/proof-app/query", { write: true }),
            invalid("POST", databases + "/proof-app/query", { sql: "SELECT 1", write: "maybe" }),
            invalid("POST", databases + "/proof-app/query", { sql: "SELECT 1", extra: true }),
            [422, "database.write_required", "POST", databases + "/proof-app/query", { sql: "CREATE TABLE denied(id int)" }],
            invalid("GET", databases + "/proof-app/tables?include=indexes"),
            invalid("POST", databases + "/proof-app/users", { username: "9bad", password: "proof-password-1" }),
            invalid("POST", databases + "/proof-app/users", { username: "reader1", password: "" }),
            [422, "database.user_reserved", "POST", databases + "/proof-app/users", { username: "postgres", password: "proof-password-1" }],
            [409, "database.name_conflict", "POST", databases + "/proof-app/users", { username: app.username, password: "proof-password-1" }],
            invalid("PATCH", databases + "/proof-app", {}),
            invalid("PATCH", databases + "/proof-app", { port: 0 }),
            [409, "database.server_connection_managed", "PATCH", databases + "/proof-app", { port: 5433 }],
            [409, "database.test_pool_missing", "GET", databases + "/proof-app/test-pool"],
            [409, "database.test_pool_missing", "POST", databases + "/proof-app/test-pool/lease", {}],
            invalid("POST", databases + "/proof-app/test-pool/lease", { ttl_seconds: 5 }),
            [409, "database.server_in_use", "DELETE", servers + "/proof-pg"],
          ],
          () => [database("proof-app"), rows(), server("proof-pg")],
        );
      }

      async function imports() {
        const load = (slug: string, dump: string, more: object = {}) =>
          run("POST", `${databases}/${slug}/import`, dump, { kind: "database.import", node, seconds: 120, as: SQL, ...more });
        await add("proof-bad", "proof-pg");
        const done = await load("proof-locale", "CREATE TABLE imported_rows (id INT PRIMARY KEY);\nCOPY imported_rows (id) FROM stdin;\n41\n42\n\\.\n");
        expect(done.result).toMatchObject({ exit_code: 0 });
        const count = () => query("proof-locale", "SELECT count(*) AS n FROM imported_rows").rows;
        expect(count()).toEqual([{ n: "2" }]);
        const again = await load("proof-locale", "CREATE TABLE second_table (id INT);\n", { status: "failed", code: "database.not_empty" });
        expect(again.error).toContain("database.not_empty");
        expect(count()).toEqual([{ n: "2" }]);
        expect(ok("GET", databases + "/proof-locale/tables").data.tables).toEqual(["imported_rows"]);
        // A dump is never handed to a shell, and what ran before the refused line is undone.
        const refused = await load("proof-bad", "CREATE TABLE half (id INT);\n\\! touch /tmp/proof-escaped\nSELECT 1;\n", { status: "failed", code: "database.import_failed" });
        expect(refused.error).toContain("database_state empty");
        expect(ok("GET", databases + "/proof-bad/tables").data.tables).toEqual([]);
        script(w, node, `! docker exec ${container("proof-pg")} test -e /tmp/proof-escaped; ! test -e /tmp/proof-escaped`);
        await drop("proof-bad");
      }

      async function registered() {
        const password = secret();
        const body = { slug: "proof-reg", server: "proof-pg", database: "legacy_db", username: "legacy_user", password };
        refuse(
          [
            [404, "database.server_missing", "POST", databases + "/register", { ...body, server: "none" }],
            invalid("POST", databases + "/register", { ...body, slug: "BAD_SLUG" }),
            invalid("POST", databases + "/register", { ...body, password: "" }),
            [422, "database.system_database", "POST", databases + "/register", { ...body, database: "postgres" }],
            [422, "database.user_reserved", "POST", databases + "/register", { ...body, username: "postgres" }],
            [409, "database.slug_conflict", "POST", databases + "/register", { ...body, slug: "proof-app" }],
          ],
          () => ok("GET", databases).data.map((d: any) => d.slug),
        );
        const register = (more: object = {}) =>
          run("POST", databases + "/register", body, { kind: "database.register", node, seconds: 60, ...more });
        expect((await register({ status: "failed", code: "operation.failed" })).error).toContain("database.not_found");
        refuse([[404, "not_found", "GET", databases + "/proof-reg"]]);
        // Somebody else made these. Registering proves the login and records it, and changes nothing.
        superuser(w, "proof-pg", `CREATE ROLE legacy_user LOGIN PASSWORD '${password}';\nCREATE DATABASE legacy_db OWNER legacy_user;`);
        superuser(w, "proof-pg", "SET ROLE legacy_user; CREATE TABLE kept (id int); INSERT INTO kept VALUES (7);", node, "legacy_db");
        await register();
        expect(database("proof-reg")).toMatchObject({ status: "active", database: "legacy_db", username: "legacy_user", has_password: true });
        expect(query("proof-reg", "SELECT id FROM kept").rows).toEqual([{ id: "7" }]);
        await drop("proof-reg");
        refuse([[404, "not_found", "GET", databases + "/proof-reg"]]);
      }

      async function mysql() {
        await add("proof-my-app", "proof-my");
        expect(database("proof-my-app")).toMatchObject({ driver: "mysql", database: "proof_my_app", status: "active" });
        await write("proof-my-app", "CREATE TABLE proof_items (id INT PRIMARY KEY, label VARCHAR(40) NOT NULL)");
        await write("proof-my-app", "INSERT INTO proof_items VALUES (1, 'gamma')");
        const [reading, writing] = [secret(), secret()];
        await user("proof-my-app", "proof_my_ro", reading, { read_only: true });
        await user("proof-my-app", "proof_my_rw", writing, { read_only: false });
        const as = (who: string, password: string, sql: string, db = "proof_my_app") =>
          login(w, "mysql", { user: who, password, database: db, port: 3306 }, sql);
        expect(as("proof_my_ro", reading, "SELECT label FROM proof_items;")).toEqual({ exit: 0, out: "gamma" });
        expect(as("proof_my_ro", reading, "INSERT INTO proof_items VALUES (9, 'no');")).toMatchObject({ exit: 1, out: expect.stringContaining("command denied") });
        expect(as("proof_my_rw", writing, "INSERT INTO proof_items VALUES (2, 'delta'); SELECT COUNT(*) FROM proof_items;")).toEqual({ exit: 0, out: "2" });
        expect(as("proof_my_rw", secret(), "SELECT 1;")).toMatchObject({ exit: 1, out: expect.stringContaining("Access denied") });
        expect(as("proof_my_rw", writing, "SELECT 1;", "mysql")).toMatchObject({ exit: 1, out: expect.stringContaining("Access denied") });
        quiet(() => expect(query("proof-my-app", "SELECT id, label FROM proof_items ORDER BY id").rows).toEqual([{ id: "1", label: "gamma" }, { id: "2", label: "delta" }]));
      }

      // Only an Instance ever receives a generated password, so one takes the Valkey login and
      // owns the test pool.
      let instance: any;
      async function owner() {
        project("proof-databases", { type: "laravel-package", root: "." });
        instance = await awake((await create("proof-databases")).id);
      }

      async function valkey() {
        await add("proof-vk-app", "proof-vk", { patterns: ["app:*"], allow: ["@read", "@write", "ping"] });
        expect(database("proof-vk-app")).toMatchObject({ driver: "redis", username: "proof-vk-app", status: "active" });
        await run("PUT", `/instances/${instance.id}/database-connections/proof-vk-app`, { prefix: "CACHE" }, { kind: "instance.database_add", node, seconds: 120 });
        const env = environment(w, node, instance.container);
        const password = env.CACHE_PASSWORD;
        expect(password?.length).toBeGreaterThan(20);
        protect(password);
        expect(env).toMatchObject({ CACHE_USERNAME: "proof-vk-app", CACHE_PORT: "6379" });
        const as = (secret: string, commands: string) => login(w, "redis", { user: "proof-vk-app", password: secret, port: 6379 }, commands);
        expect(as(password, "SET app:one 1\nGET app:one\nPING")).toEqual({ exit: 0, out: "OK\n1\nPONG" });
        const outside = as(password, "GET other:one\nCONFIG GET dir").out;
        expect(outside.match(/NOPERM/g)).toHaveLength(2);
        expect(as(secret(), "PING").out).toMatch(/WRONGPASS|NOAUTH/);
        refuse([[409, "database.connection_attached", "DELETE", databases + "/proof-vk-app"]], () => database("proof-vk-app"));
        await run("DELETE", `/instances/${instance.id}/database-connections/proof-vk-app`, { prefix: "CACHE" }, { kind: "instance.database_remove", node, seconds: 120 });
        await drop("proof-vk-app");
        expect(as(password, "PING").out).toMatch(/WRONGPASS|NOAUTH/);
      }

      async function pool() {
        const slug = "proof-pool";
        await add(slug, "proof-pg", { instance_id: instance.id, test_processes: 2 });
        const path = `${databases}/${slug}/test-pool`;
        const shown = () => ok("GET", path).data;
        expect(shown()).toMatchObject({ total_slots: 2, free_slots: 2, active_leases: 0, owner_instance_id: instance.id });
        const lease = (holder: string, more: object = {}) => ok("POST", path + "/lease", { holder, ttl_seconds: 300, ...more }, { status: 201 }).data;
        const [first, second] = quiet(() => [lease("proof-run-1"), lease("proof-run-2")]);
        expect([first.slot, second.slot]).toEqual([1, 2]);
        expect([first.database, second.database]).toEqual(["proof_pool_test_test_1", "proof_pool_test_test_2"]);
        expect(first.env).toMatchObject({ DB_DATABASE: first.database });
        expect(first.env).not.toHaveProperty("DB_PASSWORD");
        refuse(
          [
            [409, "database.test_pool_exhausted", "POST", path + "/lease", { holder: "proof-run-3" }],
            [409, "database.test_pool_leased", "DELETE", `${databases}/${slug}`],
            [404, "not_found", "DELETE", path + "/leases/999999"],
          ],
          shown,
        );
        // A run leaves tables behind. Release hands the slot back empty, and leaves the other alone.
        for (const { database } of [first, second])
          superuser(w, "proof-pg", `SET ROLE ${first.env.DB_USERNAME}; CREATE TABLE leftover (id int);`, node, database);
        const tables = (name: string) => superuser(w, "proof-pg", "SELECT count(*) FROM pg_tables WHERE schemaname = 'public';", node, name);
        await run("DELETE", `${path}/leases/${first.id}`, undefined, { kind: "database.test_pool_release", node, seconds: 60 });
        expect([tables(first.database), tables(second.database)]).toEqual(["0", "1"]);
        expect(shown()).toMatchObject({ free_slots: 1, active_leases: 1 });
        // Cleanup takes what expired, and with `force` what is still leased.
        const kept = await run("POST", path + "/cleanup", {}, { kind: "database.test_pool_cleanup", seconds: 60 });
        expect(kept.result).toMatchObject({ reclaimed: 0 });
        expect(shown().free_slots).toBe(1);
        expect(lease("proof-run-4").slot).toBe(1);
        const forced = await run("POST", path + "/cleanup", { force: true }, { kind: "database.test_pool_cleanup", seconds: 60 });
        expect(forced.result).toMatchObject({ reclaimed: 2 });
        expect(tables(second.database)).toBe("0");
        expect(shown()).toMatchObject({ free_slots: 2, active_leases: 0 });
        await drop(slug);
        expect(superuser(w, "proof-pg", "SELECT datname FROM pg_database WHERE datname LIKE 'proof_pool%';")).toBe("");
      }

      // A destroyed server leaves its data. The next one of that name finds it, under a new admin.
      async function keptVolume() {
        const slug = "proof-kept";
        const old = secret();
        await start(slug, { port: 15434 });
        superuser(w, slug, `CREATE TABLE proof_keep (id integer PRIMARY KEY);\nINSERT INTO proof_keep VALUES (9342);\nALTER ROLE postgres PASSWORD '${old}';`);
        const admin = () => login(w, "pgsql", { user: "postgres", password: old, database: "postgres", port: 15434 }, "SELECT id FROM proof_keep;");
        expect(admin()).toEqual({ exit: 0, out: "9342" });
        await run("DELETE", `${servers}/${slug}`, undefined, { kind: "database_server.destroy", node, seconds: 120 });
        refuse([[404, "not_found", "GET", `${servers}/${slug}`]]);
        const between = holds(w, node);
        expect(between.containers).not.toContain(container(slug));
        expect(between.volumes).toContain(volume(slug));
        await start(slug, { port: 15434 });
        expect(superuser(w, slug, "SELECT id FROM proof_keep;")).toBe("9342");
        expect(admin()).toMatchObject({ exit: 2, out: expect.stringContaining("password authentication failed") });
        // The Hub's own new login works: it makes a database with it.
        await add("proof-new-login", slug);
        await drop("proof-new-login");
        await run("DELETE", `${servers}/${slug}`, undefined, { kind: "database_server.destroy", node, seconds: 120 });
      }

      // The agent reads the sizes by itself within a minute or two, and leaves every server running as it is.
      async function measured() {
        const runs = () => engines.map(([slug]) => exec(w, node, ["docker", "inspect", "-f", "{{.Id}} {{.State.StartedAt}}", container(slug)]));
        const before = runs();
        const sizes = () => Object.fromEntries(ok("GET", databases).data.map((d: any) => [d.slug, d.size]));
        await until("the sizes of the databases", 150, () => ["proof-app", "proof-my-app"].every((slug) => sizes()[slug].reason === null));
        const { "proof-app": pg, "proof-my-app": my, "proof-vk-app": vk } = sizes();
        expect(pg.bytes).toBeGreaterThan(1_000_000);
        expect(my.bytes).toBeGreaterThan(0);
        for (const { observed_at } of [pg, my]) expect(Date.parse(observed_at)).not.toBeNaN();
        if (vk) expect(vk).toEqual({ bytes: null, observed_at: null, reason: "not_told" });
        // A server that Orbit creates can tell its slow queries.
        expect(superuser(w, "proof-pg", "SHOW shared_preload_libraries; SELECT extname FROM pg_extension WHERE extname LIKE 'pg_stat%';")).toBe("pg_stat_statements\npg_stat_statements");
        expect(runs()).toEqual(before);
        // The list says how large a database is and how many users it has, and names no login.
        for (const row of ok("GET", databases).data) for (const hidden of ["username", "users", "password"]) expect(row).not.toHaveProperty(hidden);
      }

      // Only a person restarts a server. It gets a new container on the same data, and the others keep running.
      async function restarted() {
        const runs = (slug: string) => exec(w, node, ["docker", "inspect", "-f", "{{.Id}} {{.State.StartedAt}}", container(slug)]);
        const others = () => ["proof-my", "proof-vk"].map(runs);
        refuse([[404, "not_found", "POST", servers + "/none/restart"]], others);
        const [before, kept] = [runs("proof-pg"), others()];
        const done = await run("POST", servers + "/proof-pg/restart", undefined, { kind: "database_server.restart", node, seconds: 180 });
        expect(done.result).toMatchObject({ restarted: true, changed: true });
        expect(runs("proof-pg")).not.toBe(before);
        expect(others()).toEqual(kept);
        expect(server("proof-pg")).toMatchObject({ status: "active" });
        expect(query("proof-app", "SELECT count(*) AS n FROM proof_items").rows).toEqual([{ n: "2" }]);
        expect(superuser(w, "proof-pg", "SHOW shared_preload_libraries;")).toBe("pg_stat_statements");
      }

      async function gone() {
        // Whatever the Hub keeps of a password, it does not keep it in the open.
        const stored = records(w, "SELECT password FROM database_connections");
        expect(stored.length).toBeGreaterThan(0);
        for (const { password } of stored) expect(password).toMatch(/^eyJ/);
        await destroy(instance.id);
        for (const slug of ["proof-app", "proof-locale", "proof-my-app"]) await drop(slug);
        expect(ok("GET", databases).data).toEqual([]);
        await settle(
          engines.map(([slug]) => run("DELETE", `${servers}/${slug}`, undefined, { kind: "database_server.destroy", node, seconds: 120 })),
        );
        expect(ok("GET", servers).data).toEqual([]);
        const left = holds(w, node);
        expect(left).toEqual({ containers: [], volumes: [...engines.map(([slug]) => slug), "proof-kept"].map(volume).toSorted() });
        expect(call("GET", servers + "/proof-pg").code).toBe("not_found");
        outcomes.push({ id: "destroyed", lane: "D", status: "succeeded", code: "volumes_kept" });
      }

      for (const part of [nothingYet, serve, postgres, imports, registered, mysql, owner, valkey, pool, keptVolume, measured, restarted, gone]) await section(observations, part.name, part);
    }),
  900000,
);
