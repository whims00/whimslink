// whimslink/index.js — the only file you need on the server.
//
// Copy this file into an empty folder on any machine with Node.js, point your
// server/host at it as the startup file, and run `node index.js`:
//   1. downloads the right whimslink binary for this OS/arch from GitHub
//      releases (SHA-256 verified) into ./bin on first run,
//   2. runs it (config.toml and a generated password appear next to this
//      file on first start — watch the log for the password),
//   3. checks GitHub every WHIMSLINK_UPDATE_MINUTES (default 10) minutes,
//      installs binary and launcher updates in place, and rolls back if a new
//      binary crashes immediately after updating. Launcher (index.js) updates
//      verify SHA-256, syntax-check, and replace this file then relaunch it.
//
// No dependencies and no package.json needed: only Node built-ins are used
// (not even global fetch), so any reasonably modern Node works.
//
// Useful environment variables:
//   PORT / HOST                 honoured automatically (generic hosts inject
//                               these); forwarded as WHIMSLINK_PORT/HOST
//   WHIMSLINK_PORT, WHIMSLINK_PASSWORD, WHIMSLINK_HOST   passed to whimslink
//   WHIMSLINK_AUTO_UPDATE=false   never download/update, just run ./bin
//   WHIMSLINK_UPDATE_LAUNCHER=false  keep the current index.js (binary still updates)
//   WHIMSLINK_UPDATE_MINUTES=10   update check interval
//   WHIMSLINK_REPO=owner/repo     release repo (default whims00/whimslink)
//   GITHUB_TOKEN                  only needed if that repo is private
"use strict";
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const http = require("http");
const https = require("https");
const { spawn } = require("child_process");
const vm = require("vm");

const REPO = process.env.WHIMSLINK_REPO || "whims00/whimslink";
const API_BASE = (process.env.WHIMSLINK_API_BASE || "https://api.github.com").replace(/\/+$/, "");
const checkMinutes = Number(process.env.WHIMSLINK_UPDATE_MINUTES || 10);
const CHECK_MS = Math.max(1000, (checkMinutes > 0 ? checkMinutes : 10) * 60 * 1000);
const AUTO_UPDATE = process.env.WHIMSLINK_AUTO_UPDATE !== "false";
const TOKEN = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || ""; // only needed for a private repo

const WIN = process.platform === "win32";
// Asset names published by .github/workflows/release.yml. Keep in sync.
const PLATFORM_ASSETS = {
  "linux-x64": "whimslink-linux-x64",
  "linux-arm64": "whimslink-linux-arm64",
  "win32-x64": "whimslink-win32-x64.exe",
  "darwin-arm64": "whimslink-darwin-arm64",
};
const ASSET = PLATFORM_ASSETS[`${process.platform}-${process.arch}`] || null;

const ROOT = __dirname;
const BIN_DIR = path.join(ROOT, "bin");
const BIN = path.join(BIN_DIR, WIN ? "whimslink.exe" : "whimslink");
const BIN_NEW = BIN + ".new";
const BIN_OLD = BIN + ".old";
const VERSION_FILE = path.join(BIN_DIR, "version.txt");
const PREV_FILE = path.join(BIN_DIR, "version.prev.txt");
const BAD_FILE = path.join(BIN_DIR, "bad-version.txt");
const LAUNCHER = __filename;
const LAUNCHER_NEW = LAUNCHER + ".new";
const LAUNCHER_OLD = LAUNCHER + ".old";
// Skip in a git checkout so running `node index.js` locally never overwrites
// uncommitted launcher changes with the latest release asset.
const UPDATE_LAUNCHER = AUTO_UPDATE
  && process.env.WHIMSLINK_UPDATE_LAUNCHER !== "false"
  && !fs.existsSync(path.join(ROOT, ".git"));

// Log lines match the binary's own logger (see src/logger.rs):
//   [12:34:56] [update] › Checking for updates...
// Grey timestamp, bold coloured [tag], coloured marker (› info, ✔ ok,
// ! warn, ✖ error). Colours only on a real terminal, and never with
// NO_COLOR — pipes/panels get the plain form, exactly like whimslink.
// Tags: "update" (check/download/install) uses the same blue as the Rust
// "update" tag; "launcher" (supervision) uses cyan — keep both in sync
// with system_color() in src/logger.rs.
// Presence of NO_COLOR disables colour even when its value is empty, matching
// no-color.org and the Rust logger's `var_os("NO_COLOR").is_none()` check.
const USE_COLOR = Boolean(process.stdout.isTTY) && process.env.NO_COLOR === undefined;
const TAG_COLORS = { update: 94, launcher: 36 }; // ANSI codes, as in logger.rs
function timestamp() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}
function paint(code, text) {
  return USE_COLOR ? `\x1b[${code}m${text}\x1b[0m` : text;
}
function logLine(tag, marker, markerColor, msg) {
  const text = String(msg).replace(/\n/g, "\n    "); // indent continuations, like logger.rs
  const time = paint(90, `[${timestamp()}]`);
  const label = paint(`1;${TAG_COLORS[tag] ?? 37}`, `[${tag}]`);
  console.log(`${time} ${label} ${paint(markerColor, marker)} ${text}`);
}
function tagLog(tag) {
  return {
    info: (m) => logLine(tag, "›", 32, m),
    ok: (m) => logLine(tag, "✔", 32, m),
    warn: (m) => logLine(tag, "!", 33, m),
    error: (m) => logLine(tag, "✖", 31, m),
  };
}
const launcherLog = tagLog("launcher");
const updateLog = tagLog("update");
function updateRule() {
  updateLog.info("──────────────────────────────────────────────");
}
const currentVersion = () => read(VERSION_FILE) || "none installed";
function formatSize(bytes) {
  if (bytes === null || bytes === undefined) return "unknown size";
  if (bytes >= 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(2)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}
// Prefer the release's title (for example "WhimsLink v0.1.0 (build 15)"),
// falling back to its tag when a release has no separate name.
function releaseTitle(rel) {
  const name = (rel.name || "").trim();
  return name || rel.tag_name;
}
// Release body as one loggable line: markdown links collapse to their text
// (no raw URLs), headings lose their #'s, and long notes are truncated so
// auto-generated changelogs don't flood the console.
function releaseDescription(rel) {
  const body = (rel.body || "").replace(/\r\n?/g, "\n").trim();
  if (!body) return "";
  const lines = body
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => l.replace(/^#{1,6}\s*/, "").replace(/\[([^\]]+)\]\([^)]*\)/g, "$1"))
    .slice(0, 12);
  let text = lines.join(" ").replace(/\s+/g, " ").trim();
  if (text.length > 600) text = text.slice(0, 597).trimEnd() + "… (truncated)";
  return text;
}
const read = (f) => {
  try { return fs.readFileSync(f, "utf8").trim(); } catch { return ""; }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---- HTTP (built-ins only, follows redirects) ----
function get(url, accept, redirectsLeft = 10) {
  return new Promise((resolve, reject) => {
    const lib = url.startsWith("http:") ? http : https;
    const headers = { "User-Agent": "whimslink-launcher", Accept: accept };
    // Only send the token to the GitHub API; asset redirects go to a CDN
    // that would reject (or leak) an Authorization header.
    let apiHost = "";
    try { apiHost = new URL(API_BASE).host; } catch { /* ignore */ }
    try {
      if (TOKEN && new URL(url).host === apiHost) headers.Authorization = `Bearer ${TOKEN}`;
    } catch { /* ignore */ }
    const req = lib.get(url, { headers }, (res) => {
      if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location && redirectsLeft > 0) {
        res.resume();
        const next = new URL(res.headers.location, url).toString();
        resolve(get(next, accept, redirectsLeft - 1));
        return;
      }
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        if (res.statusCode < 200 || res.statusCode >= 300) {
          const err = new Error(`${res.statusCode} ${res.statusMessage} (${url})`);
          err.statusCode = res.statusCode;
          reject(err);
        } else {
          resolve(Buffer.concat(chunks));
        }
      });
      res.on("error", reject);
    });
    req.setTimeout(60000, () => req.destroy(new Error(`timeout fetching ${url}`)));
    req.on("error", reject);
  });
}

async function latestRelease() {
  try {
    const buf = await get(`${API_BASE}/repos/${REPO}/releases/latest`, "application/vnd.github+json");
    return JSON.parse(buf.toString("utf8"));
  } catch (e) {
    // GitHub answers 404 (not 401/403) for a private repo when the request
    // is unauthenticated, and likewise when a repo has no release at all.
    // Retrying either case every 5s changes nothing: surface why instead.
    if (e.statusCode === 404) {
      const hint = TOKEN
        ? `a token was supplied but it cannot see ${REPO} (check it has Contents:read on this repo) or the repo has no "latest" release yet (check the Actions tab for a successful release run)`
        : `no GITHUB_TOKEN is set on this server, so a private repo looks exactly like a missing one — either set GITHUB_TOKEN to a fine-grained PAT with Contents:read on ${REPO}, or make the repo public`;
      const err = new Error(
        `404 on releases/latest: ${hint}`
      );
      err.statusCode = 404;
      err.fatal = true; // deterministic: don't burn the 5-retry loop on it
      throw err;
    }
    throw e;
  }
}

async function getAsset(release, name) {
  const asset = (release.assets || []).find((a) => a.name === name);
  if (!asset) throw new Error(`release ${release.tag_name} has no asset "${name}"`);
  // With a token (private repo) the API asset URL is required; for a public
  // repo the direct browser URL is a plain redirect to the file.
  const url = TOKEN ? asset.url : asset.browser_download_url;
  return get(url, "application/octet-stream");
}

function makeExecutable(file) {
  if (!WIN) { try { fs.chmodSync(file, 0o755); } catch { /* best effort */ } }
}

function sha256(data) {
  return crypto.createHash("sha256").update(data).digest("hex");
}
function checksumFor(sums, name) {
  const line = sums.toString("utf8").split("\n").find((l) => {
    const entry = (l.trim().split(/\s+/).pop() || "").replace(/^\*/, "");
    return entry === name;
  });
  return line ? line.trim().split(/\s+/)[0].toLowerCase() : "";
}
function verifyChecksum(name, data, sums) {
  if (!data.length) throw new Error(`downloaded ${name} is empty, refusing to install`);
  const expected = checksumFor(sums, name);
  if (!expected) throw new Error(`no checksum listed for ${name}`);
  const actual = sha256(data);
  if (expected !== actual) throw new Error(`checksum mismatch for ${name}, refusing to install`);
}

async function download(release) {
  const [bin, sums] = await Promise.all([
    getAsset(release, ASSET),
    getAsset(release, "SHA256SUMS"),
  ]);
  verifyChecksum(ASSET, bin, sums);
  updateLog.ok(`Download complete: ${ASSET} (${formatSize(bin.length)}, SHA-256 verified).`);
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.writeFileSync(BIN_NEW, bin);
  makeExecutable(BIN_NEW);
}

// ---- installing / rolling back ----
// Move src onto dst, replacing dst if it already exists (Windows rename
// refuses to overwrite, and a stale .old is never the running binary here).
function replaceFile(src, dst) {
  try { fs.unlinkSync(dst); } catch { /* dst may not exist */ }
  fs.renameSync(src, dst);
}

function swapIn(tag) {
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.writeFileSync(PREV_FILE, read(VERSION_FILE));
  if (fs.existsSync(BIN)) replaceFile(BIN, BIN_OLD);
  replaceFile(BIN_NEW, BIN);
  makeExecutable(BIN);
  fs.writeFileSync(VERSION_FILE, tag);
}

function rollback() {
  const bad = read(VERSION_FILE);
  updateLog.warn(
    `${bad} crashed right after updating; rolling back to ${read(PREV_FILE) || "the previous version"} ` +
    `and marking ${bad} bad so it won't be installed again.`
  );
  fs.writeFileSync(BAD_FILE, bad);
  if (fs.existsSync(BIN_OLD)) replaceFile(BIN_OLD, BIN);
  fs.writeFileSync(VERSION_FILE, read(PREV_FILE));
}

// ---- launcher (index.js) self-update ----
function localLauncherHash() {
  try { return sha256(fs.readFileSync(LAUNCHER)); } catch { return ""; }
}
function verifyLauncherSyntax(source) {
  try {
    new vm.Script(source, { filename: "index.js" });
  } catch (error) {
    throw new Error(`downloaded index.js has a syntax error (${error.message}), refusing to install`);
  }
}
async function updateLauncherIfNeeded(release, sums, title) {
  if (!UPDATE_LAUNCHER) return false;
  if (!(release.assets || []).some((asset) => asset.name === "index.js")) return false;
  const expected = checksumFor(sums, "index.js");
  const local = localLauncherHash();
  if (!expected || !local || expected === local) return false;
  updateLog.info(`Launcher update found in ${title}; downloading index.js...`);
  const source = await getAsset(release, "index.js");
  verifyChecksum("index.js", source, sums);
  verifyLauncherSyntax(source.toString("utf8"));
  fs.writeFileSync(LAUNCHER_NEW, source);
  try {
    if (fs.existsSync(LAUNCHER)) replaceFile(LAUNCHER, LAUNCHER_OLD);
    replaceFile(LAUNCHER_NEW, LAUNCHER);
  } catch (error) {
    if (!fs.existsSync(LAUNCHER) && fs.existsSync(LAUNCHER_OLD)) {
      try { fs.renameSync(LAUNCHER_OLD, LAUNCHER); } catch { /* best effort */ }
    }
    throw error;
  }
  try { fs.unlinkSync(LAUNCHER_OLD); } catch { /* best effort */ }
  updateLog.ok(`Launcher updated: ${title} (index.js, SHA-256 verified).`);
  return true;
}

// ---- process supervision ----
let child = null;
let startedAt = 0;
let stopping = false;
let updating = false;
let freshlyUpdated = false;
let restartDelay = 1000;
let updateTimer = null;
let relaunchChild = null;
let relaunching = false;

// After replacing index.js on disk, run the new launcher as a child and mirror
// its lifetime. Keeping this process alive avoids relying on the host to
// restart the startup command (panels often just mark the server offline) and
// avoids two launchers running at once.
function relaunchLauncher(reason) {
  if (relaunching) return;
  relaunching = true;
  if (updateTimer) { clearInterval(updateTimer); updateTimer = null; }
  updateLog.info(`Restarting launcher (${reason})...`);
  relaunchChild = spawn(process.execPath, [LAUNCHER, ...process.argv.slice(2)], {
    cwd: ROOT,
    stdio: "inherit",
    env: process.env,
  });
  relaunchChild.on("error", (error) => {
    launcherLog.error(`Failed to restart launcher: ${error.message}`);
    process.exit(1);
  });
  relaunchChild.on("exit", (code, signal) => {
    process.exit(code !== null && code !== undefined ? code : signal ? 1 : 0);
  });
}

// Generic Node hosts inject PORT/HOST; whimslink reads WHIMSLINK_PORT/HOST.
function childEnv() {
  const env = { ...process.env };
  if (!env.WHIMSLINK_PORT && env.PORT) env.WHIMSLINK_PORT = env.PORT;
  if (!env.WHIMSLINK_HOST && env.HOST) env.WHIMSLINK_HOST = env.HOST;
  return env;
}

function start() {
  if (!fs.existsSync(BIN)) {
    launcherLog.error(`No binary at ${BIN} to start, exiting so the host restarts the launcher.`);
    process.exit(1);
  }
  makeExecutable(BIN);
  launcherLog.info(`Starting whimslink ${read(VERSION_FILE) || "unknown"}...`);
  let done = false;
  const onDone = (code, sig) => {
    // A failed spawn emits "error" and may or may not also emit "exit";
    // handle whichever arrives first, exactly once.
    if (done) return;
    done = true;
    child = null;
    if (stopping || updating) return;
    const lived = Date.now() - startedAt;
    launcherLog.warn(
      `whimslink exited (${code !== null && code !== undefined ? code : sig}) after ${Math.round(lived / 1000)}s.`
    );
    if (freshlyUpdated && lived < 20000 && fs.existsSync(BIN_OLD)) rollback();
    freshlyUpdated = false;
    if (!fs.existsSync(BIN)) {
      launcherLog.error("Binary is gone, exiting so the host restarts the launcher (which reinstalls).");
      process.exit(1);
    }
    restartDelay = lived > 60000 ? 1000 : Math.min(restartDelay * 2, 30000);
    launcherLog.info(`Restarting whimslink in ${restartDelay / 1000}s...`);
    setTimeout(() => { if (!stopping && !child) start(); }, restartDelay);
  };
  child = spawn(BIN, process.argv.slice(2), { cwd: ROOT, stdio: "inherit", env: childEnv() });
  startedAt = Date.now();
  child.on("error", (e) => { launcherLog.error(`Failed to start whimslink: ${e.message}`); onDone(null, e.message); });
  child.on("exit", (code, sig) => onDone(code, sig));
}

function stopChild() {
  return new Promise((resolve) => {
    if (!child) return resolve();
    const c = child;
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => { try { c.kill("SIGKILL"); } catch { /* already gone */ } }, 10000);
    c.once("exit", finish);
    c.once("close", finish);
    try { c.kill("SIGTERM"); } catch { finish(); }
  });
}

// ---- updating ----
let busy = false;
let updateFatal = false;
async function checkForUpdate(initial) {
  if (busy) return;
  busy = true;
  try {
    if (!ASSET) {
      throw new Error(
        `no whimslink binary is published for ${process.platform}-${process.arch} ` +
        `(supported: ${Object.values(PLATFORM_ASSETS).join(", ")})`
      );
    }
    const current = read(VERSION_FILE);
    updateLog.info(
      `Checking for updates... (current: ${current || "none installed"}, latest release of ${REPO})`
    );
    const rel = await latestRelease();
    const tag = rel.tag_name;
    if (!tag) throw new Error("latest release has no tag");
    const title = releaseTitle(rel);
    const published = rel.published_at ? `, published ${String(rel.published_at).slice(0, 10)}` : "";
    const binaryChanged = tag !== current;

    let launcherChanged = false;
    if (UPDATE_LAUNCHER) {
      try {
        const sums = await getAsset(rel, "SHA256SUMS");
        launcherChanged = await updateLauncherIfNeeded(rel, sums, title);
      } catch (e) {
        // A broken/absent launcher asset must not stop the node binary from
        // updating or starting.
        updateLog.warn(`Launcher update skipped: ${e.message}`);
        try { fs.unlinkSync(LAUNCHER_NEW); } catch { /* nothing written */ }
      }
    }

    if (!binaryChanged) {
      if (!launcherChanged) {
        updateLog.info(`No new version available — already up to date (${title}${published}).`);
        return;
      }
      updating = true;
      await stopChild();
      relaunchLauncher(`updated to ${title}`);
      return;
    }
    if (tag === read(BAD_FILE)) {
      updateLog.warn(
        `Latest release ${title} crashed right after updating previously and is marked bad; skipping it.`
      );
      if (launcherChanged) {
        updating = true;
        await stopChild();
        relaunchLauncher(`updated to ${title}`);
      }
      return;
    }
    updateRule();
    updateLog.info(
      `New version found: ${current ? `${current} -> ` : ""}${title}${published}.`
    );
    const description = releaseDescription(rel);
    updateLog.info(description ? `Description: ${description}` : `Description: (none provided for ${tag})`);
    updateLog.info(`Downloading update ${tag} (${ASSET})...`);
    await download(rel);
    if (!initial) {
      updating = true;
      updateLog.info(`Installing update ${tag}: stopping ${current || "whimslink"}...`);
      await stopChild();
    } else {
      updateLog.info(`Installing update ${tag}...`);
    }
    swapIn(tag);
    freshlyUpdated = true;
    updateLog.ok(
      initial ? `Installed ${title}.` : `Update installed: ${title} — restarting whimslink...`
    );
    updateRule();
    if (launcherChanged) {
      updating = true;
      await stopChild();
      relaunchLauncher(`installed ${title}`);
      return;
    }
    if (!initial) {
      updating = false;
      start();
    }
  } catch (e) {
    if (e.fatal) updateFatal = true;
    updateLog.error(`Update failed: ${e.message}`);
    try { fs.unlinkSync(BIN_NEW); } catch { /* nothing downloaded */ }
    if (updating) {
      updating = false;
      if (!child && !stopping && !relaunching) start();
    }
  } finally {
    busy = false;
  }
}

for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(sig, async () => {
    if (relaunchChild) {
      try { relaunchChild.kill(sig); } catch { /* already gone */ }
      return;
    }
    if (stopping) return;
    stopping = true;
    launcherLog.info(`Received ${sig}; stopping whimslink...`);
    await stopChild();
    process.exit(0);
  });
}

(async () => {
  if (!ASSET) {
    launcherLog.error(
      `Unsupported platform ${process.platform}-${process.arch}; ` +
      `no binary is published for it (supported: ${Object.values(PLATFORM_ASSETS).join(", ")}).`
    );
    process.exit(1);
  }
  // Unless updates are disabled, fetch the latest release before starting
  // (installing it if this is the first run). Retry a few times: hosts
  // restart us on exit, but a brief DNS/GitHub blip shouldn't need a full
  // host restart cycle. With WHIMSLINK_AUTO_UPDATE=false we never touch
  // the network and just run whatever is already in ./bin.
  if (AUTO_UPDATE) {
    for (let attempt = 1; ; attempt++) {
      await checkForUpdate(true);
      if (fs.existsSync(BIN)) break;
      if (updateFatal || attempt >= 5) {
        launcherLog.error(updateFatal
          ? "Nothing installed and the 404 above will not fix itself by retrying, exiting."
          : "Nothing installed and the download keeps failing, exiting.");
        process.exit(1);
      }
      updateLog.warn(`Retrying download in 5s (attempt ${attempt + 1}/5)...`);
      await sleep(5000);
    }
    // The launcher replaced itself during the initial check and already
    // handed off to the new process (which will start the binary).
    if (relaunching) return;
  }
  if (!AUTO_UPDATE) {
    updateLog.info(
      `Auto-update disabled (WHIMSLINK_AUTO_UPDATE=false); running installed version ${currentVersion()}.`
    );
  }
  start();
  if (AUTO_UPDATE) {
    updateLog.info(
      CHECK_MS >= 60000
        ? `Checking for updates every ${CHECK_MS / 60000} minute(s).`
        : `Checking for updates every ${CHECK_MS / 1000} second(s).`
    );
    updateTimer = setInterval(() => checkForUpdate(false), CHECK_MS);
  }
})();
