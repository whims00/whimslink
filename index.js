// whimslink/index.js  (repo root, and the only file you need on the server)
"use strict";
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const { spawn } = require("child_process");

if (typeof fetch !== "function") {
  console.error("Node 18+ is required");
  process.exit(1);
}

const REPO = process.env.WHIMSLINK_REPO || "YOURNAME/whimslink";
const CHECK_MS = Number(process.env.WHIMSLINK_UPDATE_MINUTES || 10) * 60 * 1000;
const AUTO_UPDATE = process.env.WHIMSLINK_AUTO_UPDATE !== "false";
const TOKEN = process.env.GITHUB_TOKEN || ""; // only needed for a private repo

const WIN = process.platform === "win32";
const ASSET = `whimslink-${process.platform}-${process.arch}${WIN ? ".exe" : ""}`;
const ROOT = __dirname;
const BIN_DIR = path.join(ROOT, "bin");
const BIN = path.join(BIN_DIR, WIN ? "whimslink.exe" : "whimslink");
const BIN_NEW = BIN + ".new";
const BIN_OLD = BIN + ".old";
const VERSION_FILE = path.join(BIN_DIR, "version.txt");
const PREV_FILE = path.join(BIN_DIR, "version.prev.txt");
const BAD_FILE = path.join(BIN_DIR, "bad-version.txt");

const log = (...a) => console.log("[launcher]", ...a);
const read = (f) => {
  try { return fs.readFileSync(f, "utf8").trim(); } catch { return ""; }
};

async function gh(url, accept) {
  const headers = { "User-Agent": "whimslink-launcher", Accept: accept };
  if (TOKEN) headers.Authorization = `Bearer ${TOKEN}`;
  const res = await fetch(url, { headers });
  if (!res.ok) throw new Error(`${res.status} ${res.statusText} (${url})`);
  return res;
}

async function latestRelease() {
  const res = await gh(
    `https://api.github.com/repos/${REPO}/releases/latest`,
    "application/vnd.github+json"
  );
  return res.json();
}

async function getAsset(release, name) {
  const asset = release.assets.find((a) => a.name === name);
  if (!asset) throw new Error(`release ${release.tag_name} has no asset "${name}"`);
  const url = TOKEN ? asset.url : asset.browser_download_url;
  const res = await gh(url, "application/octet-stream");
  return Buffer.from(await res.arrayBuffer());
}

async function download(release) {
  const [bin, sums] = await Promise.all([
    getAsset(release, ASSET),
    getAsset(release, "SHA256SUMS"),
  ]);
  const line = sums.toString("utf8").split("\n").find((l) => l.trim().endsWith(ASSET));
  if (!line) throw new Error(`no checksum listed for ${ASSET}`);
  const expected = line.trim().split(/\s+/)[0].toLowerCase();
  const actual = crypto.createHash("sha256").update(bin).digest("hex");
  if (expected !== actual) throw new Error("checksum mismatch, refusing to install");
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.writeFileSync(BIN_NEW, bin, { mode: 0o755 });
}

function swapIn(tag) {
  fs.writeFileSync(PREV_FILE, read(VERSION_FILE));
  if (fs.existsSync(BIN)) fs.renameSync(BIN, BIN_OLD);
  fs.renameSync(BIN_NEW, BIN);
  fs.writeFileSync(VERSION_FILE, tag);
}

function rollback() {
  const bad = read(VERSION_FILE);
  log(`${bad} crashed right after updating, rolling back`);
  fs.writeFileSync(BAD_FILE, bad);
  fs.renameSync(BIN_OLD, BIN);
  fs.writeFileSync(VERSION_FILE, read(PREV_FILE));
}

// ---- process supervision ----
let child = null;
let startedAt = 0;
let stopping = false;
let updating = false;
let freshlyUpdated = false;
let restartDelay = 1000;

function start() {
  log("starting version", read(VERSION_FILE) || "unknown");
  child = spawn(BIN, [], { cwd: ROOT, stdio: "inherit" });
  startedAt = Date.now();
  child.on("error", (e) => log("spawn error:", e.message));
  child.on("exit", (code, sig) => {
    child = null;
    if (stopping || updating) return;
    const lived = Date.now() - startedAt;
    log(`exited (${code ?? sig}) after ${Math.round(lived / 1000)}s`);
    if (freshlyUpdated && lived < 20000 && fs.existsSync(BIN_OLD)) rollback();
    freshlyUpdated = false;
    restartDelay = lived > 60000 ? 1000 : Math.min(restartDelay * 2, 30000);
    setTimeout(() => { if (!stopping && !child) start(); }, restartDelay);
  });
}

function stopChild() {
  return new Promise((resolve) => {
    if (!child) return resolve();
    const c = child;
    const t = setTimeout(() => c.kill("SIGKILL"), 10000);
    c.once("exit", () => { clearTimeout(t); resolve(); });
    c.kill("SIGTERM");
  });
}

// ---- updating ----
let busy = false;
async function checkForUpdate(initial) {
  if (busy) return;
  busy = true;
  try {
    const rel = await latestRelease();
    const tag = rel.tag_name;
    if (tag === read(VERSION_FILE) || tag === read(BAD_FILE)) return;
    log("new version", tag, "found, downloading");
    await download(rel);
    if (!initial) {
      updating = true;
      await stopChild();
    }
    swapIn(tag);
    freshlyUpdated = true;
    if (!initial) {
      updating = false;
      start();
    }
  } catch (e) {
    log("update failed:", e.message);
    if (updating) {
      updating = false;
      if (!child && !stopping) start();
    }
    if (initial && !fs.existsSync(BIN)) {
      log("nothing installed and download failed, exiting");
      process.exit(1);
    }
  } finally {
    busy = false;
  }
}

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, async () => {
    stopping = true;
    await stopChild();
    process.exit(0);
  });
}

(async () => {
  if (!fs.existsSync(BIN) || AUTO_UPDATE) await checkForUpdate(true);
  start();
  if (AUTO_UPDATE) setInterval(() => checkForUpdate(false), CHECK_MS);
})();