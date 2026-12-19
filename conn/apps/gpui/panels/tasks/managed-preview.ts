import type { Plugin, ServerOptions, UserConfig } from "vite";

/** The same-origin path an Orbit development Instance's FrankenPHP proxies to the dev server on `127.0.0.1:5173`. */
export const MANAGED_PREVIEW_PATH = "/__orbit/vite";

/**
 * The dev-server settings for an Orbit managed preview, or `undefined` for anything else (a plain local `bun run dev`).
 *
 * A managed preview is the Project's `vite` (or `vp-dev`) preset Process in an Orbit development Instance. Both
 * signals must hold, so neither alone switches HMR away from `ws://localhost`:
 *
 * - `base` is `/__orbit/vite/`: only the preset's command line (`--base=/__orbit/vite/`) sets it.
 * - `ORBIT_DEV_SERVER_ORIGIN` is `https://<domain>/__orbit/vite`: Orbit writes it into every development Process unit
 *   (`/etc/orbit/instance.env`).
 *
 * The command line keeps owning `--base`, `--port=5173` and `--strictPort`; this adds only what the browser needs
 * behind the Instance's HTTPS route:
 *
 * - `origin`: asset URLs Vite renders load through `https://<domain>`.
 * - `hmr`: the client opens `wss://<domain>:443/__orbit/vite/`. `path` stays unset because Vite joins it onto `base`,
 *   which already is `/__orbit/vite/`, the path FrankenPHP proxies with its websocket upgrade.
 */
export function managedPreviewServer(
  base: string | undefined,
  env: Record<string, string | undefined>,
): Pick<ServerOptions, "origin" | "hmr"> | undefined {
  if (base?.replace(/\/+$/, "") !== MANAGED_PREVIEW_PATH) return undefined;
  const raw = env.ORBIT_DEV_SERVER_ORIGIN?.trim();
  if (!raw) return undefined;
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    return undefined;
  }
  if (url.protocol !== "https:" || url.pathname.replace(/\/+$/, "") !== MANAGED_PREVIEW_PATH) {
    return undefined;
  }
  return {
    origin: url.origin,
    hmr: {
      protocol: "wss",
      host: url.hostname,
      clientPort: url.port ? Number(url.port) : 443,
    },
  };
}

/**
 * Applies [`managedPreviewServer`] in `vite serve`. Plugin `config` hooks see the file config already merged with the
 * command line, so `base` here is the preset's `--base` when one is given.
 */
export function managedPreview(env: Record<string, string | undefined> = processEnv()): Plugin {
  return {
    name: "conn-orbit-managed-preview",
    apply: "serve",
    config(config: UserConfig): UserConfig | undefined {
      const server = managedPreviewServer(config.base, env);
      return server ? { server } : undefined;
    },
  };
}

/** Vite's own process environment; the panel ships no Node typings. */
function processEnv(): Record<string, string | undefined> {
  return (globalThis as { process?: { env: Record<string, string | undefined> } }).process?.env ?? {};
}
