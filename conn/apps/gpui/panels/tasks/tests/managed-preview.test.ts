import { afterEach, describe, expect, test } from "bun:test";
import { fileURLToPath } from "node:url";
import { createServer, type ViteDevServer } from "vite";
import { managedPreviewServer } from "../managed-preview";

const ORIGIN = "https://tasks-preview.orbit.test/__orbit/vite";
const ROOT = fileURLToPath(new URL("..", import.meta.url));
const CONFIG = fileURLToPath(new URL("../vite.config.ts", import.meta.url));

describe("managedPreviewServer", () => {
  test("a preset Process gets the Instance's origin and wss HMR on 443 under its base", () => {
    expect(managedPreviewServer("/__orbit/vite/", { ORBIT_DEV_SERVER_ORIGIN: ORIGIN })).toEqual({
      origin: "https://tasks-preview.orbit.test",
      hmr: { protocol: "wss", host: "tasks-preview.orbit.test", clientPort: 443 },
    });
    expect(
      managedPreviewServer("/__orbit/vite/", {
        ORBIT_DEV_SERVER_ORIGIN: "https://tasks-preview.orbit.test:8443/__orbit/vite/",
      })?.hmr,
    ).toEqual({ protocol: "wss", host: "tasks-preview.orbit.test", clientPort: 8443 });
  });

  test("local dev and other Instance Processes keep the local defaults", () => {
    // Plain `bun run dev`: the config's own base, no Instance.
    expect(managedPreviewServer("./", {})).toBeUndefined();
    // A non-preset Process in an Instance reads instance.env too, but runs without the preset's --base.
    expect(managedPreviewServer("./", { ORBIT_DEV_SERVER_ORIGIN: ORIGIN })).toBeUndefined();
    // The preset's base alone, outside an Instance.
    expect(managedPreviewServer("/__orbit/vite/", {})).toBeUndefined();
    for (const value of ["", "not a url", "http://tasks-preview.orbit.test/__orbit/vite", "https://x.test/other"]) {
      expect(managedPreviewServer("/__orbit/vite/", { ORBIT_DEV_SERVER_ORIGIN: value })).toBeUndefined();
    }
  });
});

/** Starts the panel's real Vite config with `inline` standing in for the command line. */
async function serve(inline: { base?: string }, origin?: string): Promise<ViteDevServer> {
  const saved = process.env.ORBIT_DEV_SERVER_ORIGIN;
  if (origin === undefined) delete process.env.ORBIT_DEV_SERVER_ORIGIN;
  else process.env.ORBIT_DEV_SERVER_ORIGIN = origin;
  try {
    const server = await createServer({
      root: ROOT,
      configFile: CONFIG,
      logLevel: "silent",
      // No dependency pre-bundling: these tests read Vite's own client and the panel's entry, not its packages.
      optimizeDeps: { noDiscovery: true, include: [] },
      ...inline,
      server: { host: "127.0.0.1", port: 0, strictPort: false },
    });
    await server.listen();
    return server;
  } finally {
    if (saved === undefined) delete process.env.ORBIT_DEV_SERVER_ORIGIN;
    else process.env.ORBIT_DEV_SERVER_ORIGIN = saved;
  }
}

function portOf(server: ViteDevServer): number {
  const address = server.httpServer?.address();
  if (!address || typeof address === "string") throw new Error("Vite is not listening");
  return address.port;
}

/** Opens Vite's HMR websocket the way the browser does, through `path`. */
function hmrSocketOpens(port: number, path: string, token: string): Promise<boolean> {
  return new Promise((resolve) => {
    const ws = new WebSocket(`ws://127.0.0.1:${port}${path}?token=${token}`, "vite-hmr");
    const timer = setTimeout(() => {
      ws.close();
      resolve(false);
    }, 5000);
    ws.onopen = () => {
      clearTimeout(timer);
      ws.close();
      resolve(true);
    };
    ws.onerror = () => {
      clearTimeout(timer);
      resolve(false);
    };
  });
}

describe("the panel's Vite config", () => {
  let server: ViteDevServer | undefined;
  afterEach(async () => {
    await server?.close();
    server = undefined;
  }, 20_000);

  test("as a managed preset it serves under /__orbit/vite/ with wss HMR through the Instance's domain", async () => {
    server = await serve({ base: "/__orbit/vite/" }, ORIGIN);
    expect(server.config.base).toBe("/__orbit/vite/");
    expect(server.config.server.origin).toBe("https://tasks-preview.orbit.test");
    const port = portOf(server);

    const page = await (await fetch(`http://127.0.0.1:${port}/__orbit/vite/`)).text();
    expect(page).toContain('src="/__orbit/vite/@vite/client"');
    const client = await (await fetch(`http://127.0.0.1:${port}/__orbit/vite/@vite/client`)).text();
    expect(client).toContain('const socketProtocol = "wss" ||');
    expect(client).toContain("const hmrPort = 443;");
    expect(client).toContain('const socketHost = `${"tasks-preview.orbit.test" ||');
    expect(client).toContain('importMetaUrl.port}${"/__orbit/vite/"}`');
    const entry = await fetch(`http://127.0.0.1:${port}/__orbit/vite/src/main.tsx`);
    expect(entry.status).toBe(200);

    // FrankenPHP forwards the upgrade on the same path the client opens.
    expect(await hmrSocketOpens(port, "/__orbit/vite/", server.config.webSocketToken)).toBe(true);
  }, 30_000);

  test("plain local dev keeps relative base and ws://localhost HMR", async () => {
    server = await serve({});
    expect(server.config.base).toBe("/");
    expect(server.config.server.origin).toBeUndefined();
    expect(server.config.server.hmr).toBeUndefined();
    const port = portOf(server);
    const client = await (await fetch(`http://127.0.0.1:${port}/@vite/client`)).text();
    expect(client).toContain("const socketProtocol = null ||");
    expect(client).toContain("const hmrPort = null;");
    expect(client).toContain('const socketHost = `${null ||');
    expect(await hmrSocketOpens(port, "/", server.config.webSocketToken)).toBe(true);
  }, 30_000);
});
