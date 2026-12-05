import { defineConfig, type Plugin } from "vitest/config";
import { fileURLToPath } from "node:url";

const repoRoot = fileURLToPath(new URL("..", import.meta.url));

/**
 * Content Security Policy, added to the built index.html only (the dev
 * server needs inline scripts and a websocket for hot reload).
 * - media-src blob: is what hls.js uses (Media Source Extensions); https: is
 *   for the native HLS fallback, which loads media URLs directly; 'self' and
 *   loopback http cover a same-origin or local server. IPv6 literals cannot
 *   be named in CSP, so the address form refuses them.
 * - connect-src allows https APIs and plain http only on the local machine,
 *   matching the server-address validation in src/api/client.ts.
 */
export const CSP = [
  "default-src 'self'",
  "script-src 'self'",
  "style-src 'self' 'unsafe-inline'",
  "font-src 'self'",
  "img-src 'self' data:",
  "media-src 'self' blob: data: https: http://localhost:* http://127.0.0.1:*",
  "worker-src blob:",
  "connect-src 'self' https: http://localhost:* http://127.0.0.1:*",
  "object-src 'none'",
  "base-uri 'none'",
  "form-action 'none'",
].join("; ");

const csp = (): Plugin => ({
  name: "segcap-csp",
  apply: "build",
  transformIndexHtml: (html) => html.replace(`<meta charset="UTF-8" />`, `<meta charset="UTF-8" />\n    <meta http-equiv="Content-Security-Policy" content="${CSP}" />`),
});

export default defineConfig({
  plugins: [csp()],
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
