import { fileURLToPath } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  root: fileURLToPath(new URL("./", import.meta.url)),
  cacheDir: "../node_modules/.vite-lab-macos",
  plugins: [react(), tailwindcss()],
  server: {
    host: process.env.HOST?.trim() || "127.0.0.1",
    port: Number(process.env.PORT ?? 5810),
    strictPort: true,
  },
  build: {
    outDir: process.env.LAB_OUT_DIR ?? "dist",
    emptyOutDir: true,
  },
});
