#!/usr/bin/env node
// Records the README demo video: the recorder window (app/ui browser
// preview, simulated engine) and the dashboard (?demo=1 sample data),
// framed by scripts/demo/stage.html with captions. See docs/media/README.md.
//
//   node scripts/demo/record-demo.mjs [--out docs/media]
//
// Needs node_modules in app/ and dashboard/ (npm ci), Playwright with
// Chromium, and ffmpeg on PATH. Starts both Vite dev servers if they are
// not already running on ports 1420 and 5173.

import { createRequire } from "node:module";
import { spawn, execFileSync } from "node:child_process";
import { createServer } from "node:http";
import { createReadStream, existsSync, mkdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { extname, join, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");

const ROOT = resolve(fileURLToPath(new URL("../..", import.meta.url)));
const outArg = process.argv.indexOf("--out");
// --out is resolved against the current directory; the default is docs/media in the repository.
const OUT = outArg > 0 ? resolve(process.cwd(), process.argv[outArg + 1]) : join(ROOT, "docs/media");
const WORK = join(tmpdir(), `segcap-demo-${process.pid}`);
const FRAMES = join(WORK, "frames");
const APP = "http://localhost:1420";
const DASH = "http://localhost:5173";
const STAGE_PORT = 4317;
const W = 1280;
const H = 800;
const FPS = 30;

// Sample session ids from dashboard/src/api/demo.ts.
const LIVE = "0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55";
const CRASHED = "0193a3b0-1f52-7c88-8e21-94d0b6f3a210";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------- servers ----------

const TYPES = { ".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".woff2": "font/woff2", ".svg": "image/svg+xml" };
function serveStage() {
  // Serves only what the stage needs: itself, the tokens and the fonts.
  const allowed = ["/scripts/demo/", "/design/", "/app/node_modules/@fontsource-variable/"];
  const server = createServer((req, res) => {
    const path = normalize(decodeURIComponent(new URL(req.url, "http://x").pathname));
    const file = join(ROOT, path);
    if (!allowed.some((a) => path.startsWith(a)) || !existsSync(file) || !statSync(file).isFile()) {
      res.writeHead(404).end();
      return;
    }
    res.writeHead(200, { "content-type": TYPES[extname(file)] ?? "application/octet-stream" });
    createReadStream(file).pipe(res);
  });
  return new Promise((r) => server.listen(STAGE_PORT, "127.0.0.1", () => r(server)));
}

async function up(url) {
  try {
    return (await fetch(url)).ok;
  } catch {
    return false;
  }
}

const children = [];
async function ensureVite(url, cwd, args) {
  if (await up(url)) return;
  const child = spawn("npx", ["vite", ...args], { cwd, stdio: "ignore", detached: true });
  children.push(child);
  for (let i = 0; i < 120; i++) {
    if (await up(url)) return;
    await sleep(500);
  }
  throw new Error(`Vite did not start at ${url}`);
}

// ---------- capture ----------

let frames = [];
let capturing = false;
async function captureLoop(page) {
  capturing = true;
  const t0 = Date.now();
  while (capturing) {
    const at = Date.now() - t0;
    // A step that hangs should not fill the disk with frames.
    if (at > 180_000) throw new Error("The walkthrough took over 3 minutes; a step is probably stuck.");
    // High-quality JPEG keeps a run's frames to a few hundred MB on disk.
    const file = join(FRAMES, `f${String(frames.length).padStart(5, "0")}.jpg`);
    await page.screenshot({ path: file, type: "jpeg", quality: 95, animations: "allow" });
    frames.push({ file, at });
  }
  frames.push({ file: frames[frames.length - 1].file, at: Date.now() - t0 });
}

function encode() {
  // Real-time frame timestamps -> variable-duration concat list -> 30 fps CFR.
  const lines = ["ffconcat version 1.0"];
  for (let i = 0; i < frames.length - 1; i++) {
    lines.push(`file '${frames[i].file}'`, `duration ${((frames[i + 1].at - frames[i].at) / 1000).toFixed(4)}`);
  }
  lines.push(`file '${frames[frames.length - 1].file}'`);
  const list = join(WORK, "frames.txt");
  writeFileSync(list, lines.join("\n") + "\n");

  mkdirSync(OUT, { recursive: true });
  const mp4 = join(OUT, "segcap-demo.mp4");
  const gif = join(OUT, "segcap-demo.gif");
  const ff = (args) => execFileSync("ffmpeg", ["-hide_banner", "-loglevel", "error", "-y", ...args], { stdio: "inherit" });

  ff(["-f", "concat", "-safe", "0", "-i", list, "-vf", `fps=${FPS},format=yuv420p`, "-c:v", "libx264", "-preset", "slow", "-crf", "22", "-tune", "stillimage", "-movflags", "+faststart", mp4]);

  // GIF: a highlight loop (recording live, then the dashboard timeline),
  // 800 px wide, 10 fps, one palette for the whole clip.
  const cut = [];
  for (const [name, len] of [["title", 3], ["record", 9.5], ["timeline", 4.8]]) {
    const m = marks[name];
    if (m !== undefined) cut.push(`between(t,${(m / 1000).toFixed(2)},${(m / 1000 + len).toFixed(2)})`);
  }
  const sel = `select='${cut.join("+")}',setpts=N/(${FPS}*TB),`;
  const filt = `${sel}fps=10,scale=800:-1:flags=lanczos`;
  const pal = join(WORK, "palette.png");
  ff(["-i", mp4, "-vf", `${filt},palettegen=max_colors=128:stats_mode=diff`, pal]);
  ff(["-i", mp4, "-i", pal, "-lavfi", `${filt}[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle`, "-loop", "0", gif]);
  return { mp4, gif };
}

// ---------- the walkthrough ----------

const marks = {};
let tStart = 0;
const mark = (name) => (marks[name] = Date.now() - tStart);

async function main() {
  rmSync(WORK, { recursive: true, force: true });
  mkdirSync(FRAMES, { recursive: true });
  await ensureVite(APP, join(ROOT, "app"), ["ui", "--port", "1420", "--strictPort"]);
  await ensureVite(DASH, join(ROOT, "dashboard"), ["--port", "5173", "--strictPort"]);
  const stageServer = await serveStage();

  const browser = await chromium.launch();
  const ctx = await browser.newContext({ viewport: { width: W, height: H }, deviceScaleFactor: 1, colorScheme: "light", reducedMotion: "no-preference" });
  const page = await ctx.newPage();
  page.on("pageerror", (e) => console.error("page error:", e.message));
  await page.goto(`http://127.0.0.1:${STAGE_PORT}/scripts/demo/stage.html`);
  await page.evaluate(() => document.fonts.ready);

  const stage = (fn, ...a) => page.evaluate(([fn, a]) => window.stage[fn](...a), [fn, a]);
  const hold = (ms) => page.waitForTimeout(ms);
  const frame = async (id) => (await page.$(`#${id}`)).contentFrame();
  // Waits for the scene's own content (`ready`) and two painted frames,
  // so a cut never shows a half-loaded page.
  const load = async (id, url, ready) => {
    await stage("load", id, url);
    const f = await frame(id);
    await f.locator(ready).first().waitFor({ state: "attached" });
    await f.evaluate(() => document.fonts.ready);
    // A hidden iframe (a scene loaded ahead) paints nothing, so it has no frames to wait for.
    if (await page.locator(`#${id}`).isVisible()) await f.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    return f;
  };
  // Moves the pointer to an element, then clicks it.
  const click = async (loc, opts = {}) => {
    await loc.scrollIntoViewIfNeeded();
    const b = await loc.boundingBox();
    await stage("pointer", true, b.x + b.width / 2, b.y + b.height / 2, false);
    await hold(550);
    await stage("pointer", true, b.x + b.width / 2, b.y + b.height / 2, true);
    await loc.click(opts);
    await hold(180);
    await stage("pointer", true, b.x + b.width / 2, b.y + b.height / 2, false);
  };
  const scrollTo = (f, top) => f.evaluate((top) => window.scrollTo({ top, behavior: "smooth" }), top);
  const cut = async (fn) => {
    await stage("fade", true);
    await hold(320);
    await fn();
    await stage("fade", false);
    await hold(320);
  };

  // Load the first scene before the capture starts, so no frame is blank.
  await stage("show", "title");
  await hold(300);
  tStart = Date.now();
  const capture = captureLoop(page).catch((e) => {
    console.error(e.message);
    for (const c of children) process.kill(-c.pid);
    rmSync(WORK, { recursive: true, force: true });
    process.exit(1);
  });

  // Title card.
  mark("title");
  await hold(4600);

  // First run: enroll.
  let rec;
  await cut(async () => {
    await stage("show", "window", {
      label: "First run",
      title: "Connect to a server",
      body: "The server address and a one-time enrollment key give this PC its own upload token. Builds with the real recorder also offer Record without a server; the simulated recorder always enrolls.",
    });
    rec = await load("win-frame", `${APP}/`, "#server-url");
  });
  await hold(1600);
  const url = rec.locator("#server-url");
  await click(url);
  await url.pressSequentially("https://capture.example.com", { delay: 20 });
  const key = rec.locator("#enroll-key");
  await click(key);
  await key.pressSequentially("demo-enroll-key", { delay: 20 });
  await click(rec.getByRole("button", { name: "Enroll this device" }));
  await rec.getByRole("button", { name: "Record", exact: true }).waitFor();
  await stage("pointer", false);
  await hold(1300);

  // Record.
  await stage("caption", "window", {
    label: "Record",
    title: "Segments leave as they are sealed",
    body: "Every 4 seconds, the default segment length, a segment is sealed, checksummed and queued. A cell fills in steps as it uploads and is checked, and turns solid cobalt once the server has verified it.",
  });
  await click(rec.getByRole("button", { name: "Record", exact: true }));
  await stage("pointer", false);
  mark("record");
  await hold(9000);

  // A longer recording with a never-recorded program in front.
  await cut(async () => {
    await stage("caption", "window", {
      label: "While recording",
      title: "Upload backlog and redaction",
      body: "A recording a minute and a half in, with a program from the never-recorded list in front: the window says the video is black, audio silent and input not saved. Backlog and upload rate sit under the segments.",
    });
    rec = await load("win-frame", `${APP}/?recording=95&redaction=blocked_app`, ".redacting:not([hidden])");
  });
  await hold(5000);

  // Settings.
  await stage("caption", "window", {
    label: "Settings",
    title: "Frame rate, blocklist, startup",
    body: "Choose 15, 24, 30 or 60 fps, list the programs that are never recorded, start segcap when you sign in to Windows, and resume a recording after a restart or power loss.",
  });
  await click(rec.getByRole("button", { name: "Settings" }));
  await hold(600);
  const fps = rec.getByLabel("Frame rate");
  await click(fps);
  await fps.selectOption("60");
  await hold(700);
  await stage("pointer", false);
  // Centred on the list, so the storage section (data folder path) stays out of view.
  await rec.locator("textarea").first().evaluate((el) => el.scrollIntoView({ behavior: "smooth", block: "center" }));
  await hold(2000);
  await rec.locator("legend", { hasText: "Startup" }).evaluate((el) => el.scrollIntoView({ block: "start" }));
  await hold(500);
  await click(rec.getByText("Start segcap when I sign in to Windows"));
  await click(rec.getByText("Resume recording after a restart"));
  await hold(500);
  await click(rec.getByRole("button", { name: "Save settings" }));
  await stage("pointer", false);
  await hold(1100);

  // Stop.
  await cut(async () => {
    await stage("caption", "window", {
      label: "Stop",
      title: "Stop seals the last segment",
      body: "The partial last segment is sealed and queued. Uploads finish in the background, and the session joins Recent sessions.",
    });
    const back = rec.getByRole("button", { name: "Back" });
    if (await back.isVisible()) await back.click();
    await rec.evaluate(() => window.scrollTo(0, 0));
  });
  await hold(900);
  await click(rec.locator(".rec-key"));
  await stage("pointer", false);
  // Load the dashboard behind this scene, so the cut to it is quick.
  const shown = Date.now();
  let dash = await load("full-frame", `${DASH}/?demo=1`, `a[href*="${CRASHED}"]`);
  await hold(Math.max(0, 4000 - (Date.now() - shown)));

  // Dashboard: sessions.
  await cut(() =>
    stage("show", "full", {
      title: "Dashboard: every session at a glance",
      body: "Duration, state and segment health per session, drawn in the same state language as the recorder.",
    }),
  );
  await hold(2600);

  // The crashed session: true time scale.
  await click(dash.locator(`a[href*="${CRASHED}"]`).first());
  await dash.locator("canvas").first().waitFor();
  await hold(600);
  await stage("pointer", false);
  await stage("caption", "full", {
    title: "One cell per segment, at true time scale",
    body: "The lost segment is a hatched gap as wide as the time it lost. The amber notch marks the segment recovered after the crash. Input and focused app run underneath.",
  });
  await scrollTo(dash, 470);
  await hold(1200);
  mark("timeline");
  await click(dash.getByRole("button", { name: "Play" }));
  await stage("pointer", false);
  await hold(3300);

  // The live session: verification and upload status.
  await scrollTo(dash, 0);
  await hold(500);
  await click(dash.getByRole("link", { name: "Sessions" }).first());
  await stage("caption", "full", {
    title: "Verification and upload status",
    body: "A session still recording: verified, verifying and uploading counts, how far the server has processed, and the live edge growing on the timeline.",
  });
  await click(dash.locator(`a[href*="${LIVE}"]`).first());
  await stage("pointer", false);
  await dash.locator("canvas").first().waitFor();
  await hold(1000);
  await scrollTo(dash, 400);
  await hold(4000);

  // Devices.
  await scrollTo(dash, 0);
  await hold(500);
  await click(dash.getByRole("link", { name: "Devices" }));
  await stage("pointer", false);
  await stage("caption", "full", {
    title: "Devices",
    body: "Heartbeat, upload backlog, processing lag and capture overhead for each recorder.",
  });
  await hold(3300);

  // Export is a command-line step, so it gets a card, not a screen.
  await cut(() =>
    stage("show", "card", {
      label: "Export",
      title: "A session as a training dataset",
      body: "segcap-sim export repackages a recorded session from the recorder's data folder without re-encoding, checks every segment against its journaled checksum and writes the input events aligned to video frames. It is a command-line tool, so it is not shown here; see docs/dataset.md.",
    }),
  );
  await hold(6500);

  await cut(() => stage("show", "end"));
  await hold(3200);

  capturing = false;
  await capture;
  await browser.close();
  stageServer.close();
  for (const c of children) process.kill(-c.pid);

  const { mp4, gif } = encode();
  const mb = (f) => (statSync(f).size / 1e6).toFixed(2);
  console.log(`frames ${frames.length} over ${(frames.at(-1).at / 1000).toFixed(1)} s`);
  console.log(`${mp4} ${mb(mp4)} MB`);
  console.log(`${gif} ${mb(gif)} MB`);
  if (!process.env.KEEP_FRAMES) rmSync(WORK, { recursive: true, force: true });
  else console.log(`frames kept in ${WORK}`);
}

main().catch((e) => {
  for (const c of children) {
    try {
      process.kill(-c.pid);
    } catch {}
  }
  console.error(e);
  process.exit(1);
});
