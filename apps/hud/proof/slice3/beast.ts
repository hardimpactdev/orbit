import { Database } from "bun:sqlite";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { connect, type Socket } from "node:net";
import { bounded, check, errorCode, gateway, page, read, requireThat, type Row } from "./checks";

const beast = new URL(gateway).hostname;
const project = "omega-instances";
const socket = "/var/lib/incus/unix.socket";
const workspace = "/srv/workspace";
const dbServer = "beast-pg";
const proxyAddress = "10.253.2.1";
const dbPath = "/database-connections";

const fleet = [
  { slug: "nckrtl", primary: 11, copy: 14, domain: "nckrtl.omega", copyDomain: "nckrtl-feature.omega",
    db: "nckrtl", tables: ["articles", "pages", "passkeys", "users"] },
  { slug: "conn-radar", primary: 16, copy: 19, domain: "conn-radar.omega", copyDomain: "feature.conn-radar.omega",
    db: "conn-radar", tables: ["radar_sources", "radar_releases", "radar_features", "users"] },
  { slug: "treadmill-website", primary: 17, copy: 20, domain: "treadmill-website.omega", copyDomain: "feature.treadmill-website.omega",
    db: "treadmill", tables: ["cache", "job_batches", "jobs", "failed_jobs"] },
];

const targets = fleet.flatMap(({ slug, primary, copy, domain, copyDomain }) => [
  { slug, id: primary, domain, source: null }, { slug, id: copy, domain: copyDomain, source: primary },
]);

function incus(id: number, endpoint = "", query: Record<string, string> = {}) {
  requireThat(targets.some((target) => target.id === id), "Incus probe is outside the standing development allowlist");
  return fetch(`http://localhost/1.0/instances/instance-${id}${endpoint}?${new URLSearchParams({ ...query, project })}`, {
    unix: socket,
    redirect: "error",
    signal: AbortSignal.timeout(8_000),
  });
}

async function incusMetadata<T>(id: number, endpoint = "", query: Record<string, string> = {}): Promise<T> {
  const response = await incus(id, endpoint, query);
  requireThat(response.status === 200, `Incus instance-${id}${endpoint} returned HTTP ${response.status}`);
  return (await response.json() as { metadata: T }).metadata;
}

async function guestFile(id: number, path: string): Promise<Response> {
  const response = await incus(id, "/files", { path });
  requireThat(response.status === 200, `Incus instance-${id} could not read ${path} (HTTP ${response.status})`);
  return response;
}

async function dotenv(id: number): Promise<Map<string, string>> {
  const entries = new Map<string, string>();
  for (const line of (await (await guestFile(id, `${workspace}/.env`)).text()).split("\n")) {
    const pair = line.match(/^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*?)\s*$/);
    if (pair) entries.set(pair[1], pair[2].replace(/^("|')(.*)\1$/, "$2"));
  }
  return entries;
}

/** Resolve only the standing route names to Beast, retaining the hostname for TLS and HTTP. */
async function routeTunnel() {
  const allowed = new Set(targets.map(({ domain }) => `${domain}:443`));
  const tunnel = createServer();
  const peers = new Set<Socket>();
  tunnel.on("connection", (peer) => {
    peers.add(peer);
    peer.once("close", () => peers.delete(peer));
  });
  tunnel.on("connect", (request, downstream, head) => {
    if (!request.url || !allowed.has(request.url)) {
      downstream.end("HTTP/1.1 403 Forbidden\r\n\r\n");
      return;
    }
    const upstream = connect(443, beast, () => {
      downstream.write("HTTP/1.1 200 Connection Established\r\n\r\n");
      if (head.length) upstream.write(head);
      downstream.pipe(upstream).pipe(downstream);
    });
    downstream.on("error", () => upstream.destroy()).on("close", () => upstream.destroy());
    upstream.on("error", () => downstream.destroy()).on("close", () => downstream.destroy());
  });
  await new Promise<void>((resolve, reject) => {
    tunnel.once("error", reject);
    tunnel.listen(0, "127.0.0.1", resolve);
  });
  const address = tunnel.address();
  requireThat(address && typeof address !== "string", "Cannot bind the local Beast route tunnel");
  return {
    url: `http://127.0.0.1:${address.port}`,
    close() {
      for (const peer of peers) peer.destroy();
      tunnel.close();
    },
  };
}

async function siteResponse(domain: string, path: string, proxy: string) {
  let response: Response;
  try {
    response = await fetch(`https://${domain}${path}`, { proxy, redirect: "manual", signal: AbortSignal.timeout(8_000) });
  } catch (error) {
    requireThat(false, `GET https://${domain}${path}: ${errorCode(error)}`);
  }
  requireThat(response.status === 200, `GET https://${domain}${path} returned HTTP ${response.status}`);
  return response;
}

async function hmr(domain: string, script: string, proxy: string) {
  const token = script.match(/\bwsToken\s*=\s*"([^"]+)"/)?.[1];
  // Use the WebSocket path advertised by each served Vite client.
  const path = script.match(/\bconst socketHost = .*\$\{"(\/__orbit\/vite\/(?:hmr)?)"\}`/)?.[1];
  requireThat(token && path, `Vite client at ${domain} did not advertise its HMR token and path`);
  // Bun's WebSocket supports CONNECT proxies and custom Origin. The DOM constructor type omits them.
  const BunWebSocket = WebSocket as unknown as new (url: string, options: {
    protocols: string[]; headers: Record<string, string>; proxy: string;
  }) => WebSocket;
  const client = new BunWebSocket(`wss://${domain}${path}?token=${encodeURIComponent(token)}`, {
    protocols: ["vite-hmr"], headers: { Origin: `https://${domain}` }, proxy,
  });
  try {
    const connected = new Promise<void>((resolve, reject) => {
      client.addEventListener("message", (message) => {
        try {
          if (JSON.parse(String(message.data)).type === "connected") resolve();
        } catch {
          reject(new Error("Invalid HMR message"));
        }
      });
      client.addEventListener("error", () => reject(new Error("HMR transport failed")), { once: true });
      client.addEventListener("close", () => reject(new Error("HMR closed before connected")), { once: true });
    });
    try {
      await bounded(connected, 8_000, `Vite HMR timed out at ${domain}`);
    } catch (error) {
      requireThat(false, `Vite HMR did not deliver connected at ${domain} (${error instanceof Error ? error.message : "unknown error"})`);
    }
    requireThat(client.protocol === "vite-hmr", `Vite HMR at ${domain} negotiated the wrong protocol`);
  } finally {
    client.close();
  }
  return path;
}

async function pgRows(slug: string, sql: string) {
  const result = await read<{ rows: Record<string, string>[]; truncated: boolean }>(`${dbPath}/${slug}/query`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ sql, write: false }),
  }, 30_000);
  requireThat(Array.isArray(result.rows) && result.truncated === false, `${slug} SQL read did not return full rows`);
  return result.rows;
}

async function curlFromGuest(id: number, scratch: string, url: string, bypassNoProxy: boolean) {
  requireThat(targets.some((target) => target.id === id), "Guest egress probe is outside the development allowlist");
  const child = Bun.spawn(["/usr/bin/incus", "--project", project, "exec", `instance-${id}`, "--",
    "/usr/bin/env", "HOME=/nonexistent", "VP_HOME=/nonexistent", "/usr/bin/curl", "-q", "--silent", "--max-time", "8",
    "--output", "/dev/null", "--write-out", "%{http_connect} %{http_code} %{remote_ip} %{remote_port}\n",
    ...(bypassNoProxy ? ["--noproxy", ""] : []), url], {
    env: { HOME: scratch, VP_HOME: scratch, INCUS_CONF: `${scratch}/incus`, PATH: "/usr/bin:/bin" },
    stdin: "ignore", stdout: "pipe", stderr: "ignore", signal: AbortSignal.timeout(12_000),
  });
  const [output, exit] = await Promise.all([new Response(child.stdout).text(), child.exited]);
  const [connectStatus, httpStatus, remote, port] = output.trim().split(" ");
  return { exit, connectStatus, httpStatus, remote, port };
}

export async function beastChecks() {
  const results: Awaited<ReturnType<typeof check>>[] = [];
  results.push(await check("Beast Gateway health and running revision", async () => {
    const response = await fetch(`${gateway}/health`, { signal: AbortSignal.timeout(8_000) });
    const health = await response.json() as { status: string };
    const status = await read("/gateway/status");
    const versionFile = await Bun.file("/home/nckrtl/omega-standing/runtime/current/VERSION").text();
    const revision = versionFile.match(/^commit ([a-f0-9]{40})$/m)?.[1];
    requireThat(response.status === 200 && health.status === "ok" && status.nats_connected === true
      && status.database_ok === true && revision, "Standing Gateway health, NATS, SQLite, or running revision could not be verified");
    return { http: 200, status: health.status, revision, version: status.version, natsConnected: true };
  }));

  for (const { id, slug, domain, source } of targets) {
    results.push(await check(`Beast ${domain} Instance and Route are active`, async () => {
      const instance = await read(`/instances/${id}`);
      const guest = await incusMetadata<Row>(id);
      const { rows } = await page("/routes", { instance: String(id) });
      requireThat(instance.project === slug && instance.node === "beast" && instance.status === "active"
        && instance.power === "awake" && instance.domain === domain && instance.source_instance_id === source
        && instance.container === `instance-${id}` && guest.name === instance.container && guest.status === "Running",
      `Instance ${id} is not the expected active Beast development container`);
      const route = rows.find((row) => row.domain === domain && row.instance_id === id);
      requireThat(route?.status === "active" && route.node === "beast", `Instance ${id} is missing its active Beast Route`);
      return { instance: id, project: slug, status: instance.status, power: instance.power, incus: guest.status, route: route.id };
    }));
  }

  let tunnel: Awaited<ReturnType<typeof routeTunnel>> | undefined;
  try {
    for (const { domain } of targets) {
      results.push(await check(`Beast ${domain} HTTPS, Vite client and HMR`, async () => {
        tunnel ??= await routeTunnel();
        for (const path of ["/", "/up"]) await (await siteResponse(domain, path, tunnel.url)).body?.cancel();
        const vite = await siteResponse(domain, "/__orbit/vite/@vite/client", tunnel.url);
        requireThat(vite.headers.get("Content-Type")?.includes("javascript"), `${domain} Vite client returned a non-JavaScript response`);
        const path = await hmr(domain, await vite.text(), tunnel.url);
        return { https: 200, health: 200, vite: 200, hmrPath: path, subprotocol: "vite-hmr", message: "connected" };
      }));
    }
  } finally {
    tunnel?.close();
  }

  for (const { slug, primary, copy, db, tables } of fleet) {
    results.push(await check(`Beast ${slug} seed provenance and attachment-free copy`, async () => {
      const instance = await read<{ seed: { snapshot: string; commit: string } | null }>(`/instances/${primary}`);
      const clone = await read(`/instances/${copy}`);
      const seed = instance.seed;
      requireThat(seed && /^[0-9a-f]{40}$/.test(seed.commit) && seed.snapshot === `seed-${seed.commit}`
        && clone.source_instance_id === primary, `${slug} did not report the expected seed and copy relationship`);
      const snapshots = await incusMetadata<Row[]>(primary, "/snapshots", { recursion: "1" });
      requireThat(snapshots.some((snapshot) => snapshot.name === seed.snapshot), `${slug} seed is missing in Incus`);
      const manifestPath = "/etc/orbit-omega/seed-manifest.json";
      const manifest = await (await guestFile(copy, manifestPath)).json() as Row;
      requireThat(manifest.instance_id === primary && manifest.commit === seed.commit && manifest.workspace_clean === true,
        `${slug} copy does not carry the matching clean seed manifest`);
      const keys = [...(await dotenv(copy)).keys()];
      requireThat(!keys.some((key) => /^(?:DB_|DATABASE_URL$|REVERB_|VITE_REVERB_)/i.test(key)),
        `${slug} seed copy exposes a database or Reverb environment key`);
      const cache = await incus(copy, "/files", { path: `${workspace}/bootstrap/cache/config.php` });
      await cache.body?.cancel();
      requireThat(cache.status === 404, `${slug} seed copy has a Laravel config cache or Incus returned HTTP ${cache.status}`);
      return { primary, copy, snapshot: seed.snapshot, inheritedManifest: true, attachmentKeys: 0, cachedConfig: false };
    }));

    results.push(await check(`Beast ${slug} managed PostgreSQL`, async () => {
      const connection = await read(`${dbPath}/${db}`);
      const server = await read(`/database-servers/${dbServer}`);
      const env = await dotenv(primary);
      requireThat(connection.driver === "pgsql" && connection.status === "active" && connection.slug === db
        && connection.server_id === server.id && connection.has_password === true
        && server.slug === dbServer && server.node === "beast" && server.driver === "pgsql" && server.status === "active"
        && env.get("DB_CONNECTION") === "pgsql" && env.get("DB_DATABASE") === connection.database
        && env.get("DB_HOST") === server.bridge_address && Number(env.get("DB_PORT")) === server.port
        && env.get("DB_USERNAME") === connection.username && env.get("DB_PASSWORD"), `${slug} default is not attached to its active managed database`);
      const version = (await pgRows(db, "SHOW server_version"))[0]?.server_version;
      const readOnly = (await pgRows(db, "SHOW transaction_read_only"))[0]?.transaction_read_only;
      requireThat(/^\d+\./.test(version) && readOnly === "on", `${slug} did not confirm PostgreSQL and a read-only transaction`);
      return { instance: primary, server: dbServer, connection: db, database: connection.database,
        postgres: version.split(" ")[0], transactionReadOnly: readOnly };
    }));

    results.push(await check(`Beast ${slug} PostgreSQL schema and Laravel migration ledger`, async () => {
      const catalog = await read<{ tables: string[] }>(`${dbPath}/${db}/tables`, undefined, 30_000);
      const files = await incusMetadata<string[]>(primary, "/files", { path: `${workspace}/database/migrations` });
      const expected = files.filter((name) => name.endsWith(".php")).map((name) => name.slice(0, -4));
      const applied = (await pgRows(db, "SELECT migration FROM migrations ORDER BY migration")).map((row) => row.migration);
      requireThat(expected.length > 0 && expected.every((name) => applied.includes(name)), `${slug} PostgreSQL ledger is missing checked-in migration files`);
      requireThat(["migrations", ...tables].every((table) => catalog.tables.includes(table)), `${slug} PostgreSQL catalog is missing required tables`);
      return { database: db, tables: catalog.tables, migrationsOnDisk: expected.length, applied: applied.length };
    }));
  }

  results.push(await check("Beast nckrtl SQLite to PostgreSQL schema, migration names and retained page IDs", async () => {
    const file = await guestFile(11, `${workspace}/database/database.sqlite`);
    const bytes = new Uint8Array(await file.arrayBuffer());
    requireThat(bytes[18] === 1 && bytes[19] === 1, "nckrtl SQLite main file is not a standalone rollback-journal database");
    const sqlite = Database.deserialize(bytes, true);
    try {
      requireThat(sqlite.query<{ quick_check: string }, []>("PRAGMA quick_check").get()?.quick_check === "ok", "nckrtl SQLite snapshot failed quick_check");
      const localTables = sqlite.query<{ name: string }, []>("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .all().map(({ name }) => name).sort();
      const { tables: remoteTables } = await read<{ tables: string[] }>(`${dbPath}/nckrtl/tables`, undefined, 30_000);
      requireThat(JSON.stringify(localTables) === JSON.stringify([...remoteTables].sort()), "nckrtl SQLite and PostgreSQL table sets differ");
      const migrationQuery = "SELECT migration FROM migrations ORDER BY migration";
      const localMigrations = sqlite.query<{ migration: string }, []>(migrationQuery).all().map(({ migration }) => migration);
      const remoteMigrations = (await pgRows("nckrtl", migrationQuery)).map(({ migration }) => migration);
      requireThat(localMigrations.length > 0 && JSON.stringify(localMigrations) === JSON.stringify(remoteMigrations), "nckrtl migration ledgers differ");
      const pageQuery = "SELECT id FROM pages ORDER BY id";
      const localPages = sqlite.query<{ id: number }, []>(pageQuery).all().map(({ id }) => String(id));
      const remotePages = (await pgRows("nckrtl", pageQuery)).map(({ id }) => id);
      requireThat(localPages.length > 0 && localPages.every((id) => remotePages.includes(id)), "nckrtl PostgreSQL is missing SQLite page IDs");
      return { tables: localTables.length, matchingMigrations: localMigrations.length, sqlitePageIds: localPages.length,
        retainedPageIds: localPages.length, postgresPageIds: remotePages.length };
    } finally {
      sqlite.close();
    }
  }));

  const scratch = await mkdtemp("/fast/scratch/orbit-slice3-incus-");
  try {
    for (const { id, domain } of targets) {
      results.push(await check(`Beast ${domain} orbit-omega-proxy egress`, async () => {
        const allowed = await curlFromGuest(id, scratch, "https://registry.npmjs.org/-/ping", false);
        requireThat(allowed.exit === 0 && allowed.connectStatus === "200" && allowed.httpStatus === "200"
          && allowed.remote === proxyAddress && allowed.port === "3128", `${domain} public egress did not return CONNECT 200 and HTTPS 200 through ${proxyAddress}:3128`);
        const denied = await curlFromGuest(id, scratch, "https://127.0.0.1:443/", true);
        requireThat(denied.exit === 7 && denied.connectStatus === "403" && denied.httpStatus === "000", `${domain} proxy did not refuse a loopback CONNECT`);
        return { instance: id, proxy: `${proxyAddress}:3128`, publicConnect: 200, publicHttps: 200, privateConnect: 403 };
      }));
    }
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
  return results;
}
