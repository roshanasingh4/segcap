import { defineConfig } from "vitest/config";
import { fileURLToPath } from "node:url";

const repoRoot = fileURLToPath(new URL("..", import.meta.url));

export default defineConfig({
  // Served by segcap-server at "/", so asset URLs are absolute from the root.
  base: "/",
  server: {
    fs: { allow: [repoRoot] },
    // `npm run dev` proxies the API to a local server on :8080.
    proxy: {
      "/v1": "http://127.0.0.1:8080",
      "/healthz": "http://127.0.0.1:8080",
    },
  },
  build: {
    outDir: "dist",
    target: "es2022",
    sourcemap: true,
    // hls.js is a lazy chunk loaded only on the session view.
    chunkSizeWarningLimit: 700,
  },
  test: {
    include: ["test/**/*.test.ts"],
    environment: "node",
  },
});
