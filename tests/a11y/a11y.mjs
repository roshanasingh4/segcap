// Accessibility checks of the two user interfaces, on their built output:
//
//   dashboard   dashboard/dist, in its sample-data mode (?demo=1) and on the
//               token page a viewer sees first
//   recorder    app/ui/dist, the Tauri window's UI in its browser preview
//               (app/ui/src/preview.ts), which mirrors the app's mock engine
//
// Every page is loaded in Chromium through Playwright, in the light and in
// the dark colour scheme (design/tokens.css has both), and checked with
// axe-core against WCAG 2.0, 2.1 and 2.2 at levels A and AA. Any violation
// fails the run. Build both first:
//
//   (cd dashboard && npm ci && npm run build)
//   (cd app && npm ci && npm run build)
//   (cd tests/a11y && npm ci && npm test)
//
// Results (one JSON file per page and scheme, plus a summary) go to
// tests/a11y/results or to the directory in A11Y_OUT. Playwright records
// no trace. A Content Security Policy on the built dashboard forbids
// inline scripts; the browser context bypasses it so that axe can be
// injected. Nothing else about the pages is changed.

import { chromium } from "playwright";
import { createServer } from "node:http";
import { readFile, mkdir, writeFile, stat } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, extname, join, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "..", "..");
const out = resolve(process.env.A11Y_OUT ?? join(here, "results"));
const axeSource = await readFile(createRequire(import.meta.url).resolve("axe-core/axe.min.js"), "utf8");
const TAGS = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"];

const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript",
  ".css": "text/css",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json",
  ".woff2": "font/woff2",
  ".woff": "font/woff",
  ".map": "application/json",
};

/** A static file server for one built directory; resolves to its base URL. */
async function serve(root) {
  try {
    await stat(join(root, "index.html"));
  } catch {
    throw new Error(`${root}/index.html is missing: build it first (see the top of tests/a11y/a11y.mjs)`);
  }
  const server = createServer(async (req, res) => {
    const path = decodeURIComponent(new URL(req.url, "http://x").pathname);
    const file = normalize(join(root, path === "/" ? "index.html" : path));
    if (!file.startsWith(root)) {
      res.writeHead(403).end();
      return;
    }
    try {
      const body = await readFile(file);
      res.writeHead(200, { "content-type": TYPES[extname(file)] ?? "application/octet-stream" }).end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
  return { server, base: `http://127.0.0.1:${server.address().port}` };
}

/** Pages to check: a name, a path, and what to do once it has loaded. */
const PAGES = [
  { ui: "dashboard", name: "token page", path: "/" },
  { ui: "dashboard", name: "sessions", path: "/?demo=1#/" },
  { ui: "dashboard", name: "devices", path: "/?demo=1#/devices" },
  { ui: "dashboard", name: "ledger", path: "/?demo=1#/ledger" },
  {
    ui: "dashboard",
    name: "session",
    path: "/?demo=1#/",
    async then(page) {
      await page.locator('a[href^="#/s/"]').first().click();
      await page.waitForURL(/#\/s\//);
    },
  },
  { ui: "recorder", name: "first run (enrol)", path: "/" },
  { ui: "recorder", name: "idle", path: "/?demo=1" },
  { ui: "recorder", name: "recording", path: "/?recording=30" },
  { ui: "recorder", name: "crash recovery", path: "/?recovery=1" },
  { ui: "recorder", name: "missing files", path: "/?files=1" },
  { ui: "recorder", name: "shortcut taken", path: "/?demo=1&hotkey=0" },
  { ui: "recorder", name: "update required", path: "/?demo=1&update=required" },
  {
    ui: "recorder",
    name: "recent sessions",
    path: "/?demo=1",
    async then(page) {
      await page.getByRole("button", { name: "Recent sessions" }).click();
    },
  },
  {
    ui: "recorder",
    name: "settings",
    path: "/?demo=1",
    async then(page) {
      await page.getByRole("button", { name: "Settings" }).click();
    },
  },
];

const ROOTS = {
  dashboard: join(repo, "dashboard", "dist"),
  recorder: join(repo, "app", "ui", "dist"),
};

const only = process.argv.slice(2);
const servers = {};
for (const ui of Object.keys(ROOTS)) servers[ui] = await serve(ROOTS[ui]);
await mkdir(out, { recursive: true });

const browser = await chromium.launch();
const results = [];
let failed = 0;
try {
  for (const scheme of ["light", "dark"]) {
    // The recorder window is small; the dashboard is used on a desktop.
    for (const page of PAGES) {
      if (only.length && !only.includes(page.ui)) continue;
      const viewport = page.ui === "recorder" ? { width: 420, height: 720 } : { width: 1280, height: 900 };
      const context = await browser.newContext({ colorScheme: scheme, viewport, bypassCSP: true, reducedMotion: "reduce" });
      const p = await context.newPage();
      const errors = [];
      p.on("pageerror", (e) => errors.push(String(e)));
      await p.goto(servers[page.ui].base + page.path, { waitUntil: "networkidle" });
      if (page.then) await page.then(p);
      // Let views that render after a first fetch or a timer settle.
      await p.waitForTimeout(700);
      await p.evaluate(axeSource);
      const r = await p.evaluate(async (tags) => {
        // eslint-disable-next-line no-undef
        return await axe.run(document, { runOnly: { type: "tag", values: tags }, resultTypes: ["violations"] });
      }, TAGS);
      const label = `${page.ui}: ${page.name} (${scheme})`;
      const file = `${page.ui}-${page.name.replace(/[^a-z0-9]+/gi, "-")}-${scheme}.json`.toLowerCase();
      await writeFile(join(out, file), JSON.stringify({ label, url: p.url(), violations: r.violations, errors }, null, 2));
      const nodes = r.violations.reduce((n, v) => n + v.nodes.length, 0);
      results.push({ label, violations: r.violations.length, nodes, errors: errors.length });
      if (r.violations.length || errors.length) {
        failed++;
        console.log(`FAIL ${label}`);
        for (const v of r.violations) {
          console.log(`  ${v.id} (${v.impact}): ${v.help}`);
          for (const n of v.nodes.slice(0, 5)) console.log(`    ${n.target.join(" ")}: ${n.failureSummary?.split("\n").slice(1).join("; ")}`);
          if (v.nodes.length > 5) console.log(`    and ${v.nodes.length - 5} more`);
        }
        for (const e of errors) console.log(`  page error: ${e}`);
      } else {
        console.log(`ok   ${label}`);
      }
      await context.close();
    }
  }
} finally {
  await browser.close();
  for (const s of Object.values(servers)) s.server.close();
}

const lines = [
  "### Accessibility (axe-core, WCAG 2 A and AA)",
  "",
  "| Page | Violations | Elements | Page errors |",
  "| --- | ---: | ---: | ---: |",
  ...results.map((r) => `| ${r.label} | ${r.violations} | ${r.nodes} | ${r.errors} |`),
  "",
];
await writeFile(join(out, "summary.md"), lines.join("\n"));
if (process.env.GITHUB_STEP_SUMMARY) await writeFile(process.env.GITHUB_STEP_SUMMARY, lines.join("\n") + "\n", { flag: "a" });
console.log(failed ? `${failed} of ${results.length} pages have accessibility violations or page errors` : `all ${results.length} pages pass`);
process.exit(failed ? 1 : 0);
