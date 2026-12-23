// The browser mock uses the native client's palette and icons, with local fixture data.
import { fileURLToPath } from "node:url";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { buildLogger } from "../buildLogger";

const base = process.env.VITE_BASE?.trim() || undefined;
const allowedHosts = process.env.VITE_ALLOWED_HOSTS?.split(",")
  .map((host) => host.trim())
  .filter(Boolean);
const hmrClientPort = process.env.VITE_HMR_CLIENT_PORT
  ? Number(process.env.VITE_HMR_CLIENT_PORT)
  : undefined;
const hmr =
  process.env.VITE_HMR_PROTOCOL ||
  process.env.VITE_HMR_HOST ||
  process.env.VITE_HMR_PATH ||
  hmrClientPort
    ? {
        ...(process.env.VITE_HMR_PROTOCOL ? { protocol: process.env.VITE_HMR_PROTOCOL } : {}),
        ...(process.env.VITE_HMR_HOST ? { host: process.env.VITE_HMR_HOST } : {}),
        ...(process.env.VITE_HMR_PATH ? { path: process.env.VITE_HMR_PATH } : {}),
        ...(hmrClientPort ? { clientPort: hmrClientPort } : {}),
      }
    : undefined;

export default defineConfig({
  ...(base ? { base } : {}),
  customLogger: buildLogger(),
  root: fileURLToPath(new URL("./", import.meta.url)),
  cacheDir: "../node_modules/.vite-lab-gpui",
  plugins: [react()],
  server: {
    host: process.env.HOST?.trim() || "127.0.0.1",
    port: Number(process.env.PORT ?? 5800),
    strictPort: true,
    ...(allowedHosts?.length ? { allowedHosts } : {}),
    ...(hmr ? { hmr } : {}),
    // The mock reads GPUI's icons and fonts and the shared themes in crates/.
    fs: { allow: [fileURLToPath(new URL("../../..", import.meta.url))] },
  },
  build: {
    outDir: process.env.LAB_OUT_DIR ?? "dist",
    emptyOutDir: true,
    rolldownOptions: { input: ["index.html", "image-preview/index.html"] },
  },
});
