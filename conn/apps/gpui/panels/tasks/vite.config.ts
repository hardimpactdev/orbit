import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { managedPreview } from "./managed-preview";

// Local `bun run dev` serves on 5184 with ws://localhost HMR. As an Orbit `vite` preset Process the command line sets
// `--base=/__orbit/vite/ --port=5173 --strictPort`, and `managedPreview` adds the Instance's HTTPS origin and wss HMR
// (conn/docs/apps/desktop.mdx, "Preview a panel's dev server in an Orbit Instance").
export default defineConfig({
  base: "./",
  plugins: [react(), tailwindcss(), managedPreview()],
  resolve: {
    alias: {
      "@": new URL("./src", import.meta.url).pathname,
    },
  },
  server: {
    port: 5184,
    strictPort: false,
  },
  // Orbit's static panel recipe (crates/gateway-core/src/presets.rs) builds this with `bun install --frozen-lockfile`
  // and `bun run build`, then serves only `dist/`: `index.html` revalidates and the content-hashed files under
  // `assets/` are immutable, so every file there must keep its hash in its name.
  build: {
    outDir: "dist",
    assetsDir: "assets",
    sourcemap: false,
    rollupOptions: {
      output: {
        // Third-party code (React, the Markdown stack) in its own chunk keeps each chunk under
        // Vite's 500 kB warning; `base: "./"` loads it relative to `dist/index.html`.
        manualChunks: (id) => (id.includes("/node_modules/") ? "vendor" : undefined),
      },
    },
  },
});
