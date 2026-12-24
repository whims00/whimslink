// whimslink/src/launcher_update.rs
//! Bootstrap the index.js launcher from the binary.
//!
//! Launchers older than the self-updating one have no code to fetch a new
//! index.js at all, so they can never learn to. But every launcher, however
//! old, does download and run the newest whimslink binary — so the binary
//! itself checks, once per startup, whether the index.js sitting next to it
//! matches the `index.js` asset of the latest GitHub release (SHA-256
//! verified against SHA256SUMS). If it differs, the binary replaces it and
//! hands the process over to the new launcher:
//!
//! * Unix: `exec`s `node index.js` in place of this process. The old
//!   launcher is waiting on this pid either way, so no host restart is
//!   needed and nothing else changes — the new launcher takes over
//!   supervision, and its own binary child is started by it.
//! * Windows (no exec): spawns a detached copy of itself as a helper that
//!   waits for the old launcher pid to disappear, terminates that old
//!   launcher with `taskkill`, then starts `node index.js`. The launcher's
//!   single-instance lock keeps a host auto-restart from racing the helper.
//!
//! Failure at any step is non-fatal: the updated index.js is left on disk
//! for the next natural restart, and this process keeps serving. Everything
//! is silent unless index.js is actually replaced — a matching hash logs at
//! debug level only. Opt out with WHIMSLINK_UPDATE_LAUNCHER=false (or
//! WHIMSLINK_AUTO_UPDATE=false), matching the launcher's own switches.

use sha2::{Digest, Sha256};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

/// Hidden first argument: run as the detached relaunch helper (Windows
/// handoff) instead of starting the server.
pub const RELAUNCH_ARG: &str = "--whimslink-relaunch-launcher";
const LAUNCHER_CHILD_ENV: &str = "WHIMSLINK_LAUNCHER_CHILD";

/// Fire-and-forget background check, started once the logger is up. Network
/// is almost certainly available: an old launcher only just downloaded this
/// binary (or re-ran it after a periodic update) before starting it.
pub fn spawn_background_check() {
    let orig_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    tokio::spawn(async move {
        match check_and_replace_launcher().await {
            Ok(Some(launcher)) => handoff_to_new_launcher(&launcher, &orig_args),
            Ok(None) => {}
            Err(error) => {
                warn!(tag = "update", "Launcher check from the binary failed (continuing): {error}.");
            }
        }
    });
}

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| fallback.to_string())
}

/// The index.js this binary belongs to: the working directory (where the
/// launcher runs the binary from), then next to the binary (`bin/../index.js`
/// for the installed layout) or in the binary's own directory.
fn locate_launcher() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("index.js"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("..").join("index.js"));
            candidates.push(dir.join("index.js"));
        }
    }
    for candidate in candidates {
        if candidate.is_file() {
            // Canonicalise so ".." and symlinks (e.g. /tmp on macOS) compare
            // consistently with the git/target guards below.
            return Some(std::fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }
    None
}

/// True when index.js must not be touched: a git checkout whose index.js has
/// uncommitted changes, git is unavailable/failing, or the checkout has never
/// been installed as a server (no bin/version.txt). Mirrors the launcher's
/// own guard, so a development checkout is never overwritten by a release.
fn launcher_git_dirty(dir: &Path) -> bool {
    if !dir.join(".git").exists() {
        return false;
    }
    if !dir.join("bin").join("version.txt").exists() {
        return true;
    }
    match std::process::Command::new("git")
        .args(["-C"])
        .arg(dir)
        .args(["status", "--porcelain", "--", "index.js"])
        .output()
    {
        Ok(out) if out.status.success() => !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        _ => true,
    }
}

/// A binary built by cargo inside a checkout (`target/<triple>/...`) must
/// never replace that checkout's index.js or exec a launcher over the dev
/// server.
fn is_dev_build(launcher: &Path) -> bool {
    let Some(dir) = launcher.parent() else { return false };
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.starts_with(dir.join("target"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Expected SHA-256 for `name` in a SHA256SUMS document, if listed.
fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let entry = parts.next().unwrap_or("").trim_start_matches('*');
        (entry == name).then(|| hash.to_ascii_lowercase())
    })
}

async fn download(client: &reqwest::Client, url: &str, api_base: &str, token: &str, what: &str) -> Result<Vec<u8>, String> {
    let mut request = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "whimslink-launcher")
        .header(reqwest::header::ACCEPT, "application/octet-stream");
    // Token only ever goes to the API host, never to the CDN the asset
    // redirect lands on (mirrors index.js).
    if !token.is_empty() && url.starts_with(api_base) {
        request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("could not download {what}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("downloading {what} returned HTTP {}", response.status()));
    }
    response.bytes().await.map(|b| b.to_vec()).map_err(|error| format!("could not read {what}: {error}"))
}

fn asset_url<'a>(asset: &'a Value, token: &str) -> Option<&'a str> {
    // With a token (private repo) the API asset URL is required; for a public
    // repo the direct browser URL is a plain redirect to the file.
    let key = if token.is_empty() { "browser_download_url" } else { "url" };
    asset.get(key).and_then(Value::as_str).or_else(|| asset.get("browser_download_url").and_then(Value::as_str))
}

/// Fetch the latest release's index.js and, if it differs from the one next
/// to this binary, replace it (checksum- and syntax-verified). Returns the
/// launcher path when a replacement happened.
async fn check_and_replace_launcher() -> Result<Option<PathBuf>, String> {
    if std::env::var("WHIMSLINK_AUTO_UPDATE").as_deref() == Ok("false")
        || std::env::var("WHIMSLINK_UPDATE_LAUNCHER").as_deref() == Ok("false")
    {
        debug!(tag = "update", "Launcher self-check disabled by environment; skipping.");
        return Ok(None);
    }
    let Some(launcher) = locate_launcher() else {
        debug!(tag = "update", "No index.js found next to the binary; no launcher check.");
        return Ok(None);
    };
    if is_dev_build(&launcher) {
        debug!(tag = "update", "Binary built from a checkout; not touching its index.js.");
        return Ok(None);
    }
    if let Some(dir) = launcher.parent() {
        if launcher_git_dirty(dir) {
            debug!(tag = "update", "index.js in a git checkout is dirty or unmanaged; leaving it alone.");
            return Ok(None);
        }
    }

    let repo = env_or("WHIMSLINK_REPO", "whims00/whimslink");
    let api_base = env_or("WHIMSLINK_API_BASE", "https://api.github.com").trim_end_matches('/').to_string();
    let token = std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN")).unwrap_or_default();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("could not build HTTP client: {error}"))?;
    let mut request = client
        .get(format!("{api_base}/repos/{repo}/releases/latest"))
        .header(reqwest::header::USER_AGENT, "whimslink-launcher")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if !token.is_empty() {
        request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let release: Value = request
        .send()
        .await
        .map_err(|error| format!("could not query {repo} releases: {error}"))?
        .error_for_status()
        .map_err(|error| format!("querying {repo} releases failed: {error}"))?
        .json()
        .await
        .map_err(|error| format!("could not read {repo} release info: {error}"))?;
    let tag = release.get("tag_name").and_then(Value::as_str).unwrap_or("latest").to_string();
    let assets = release.get("assets").and_then(Value::as_array).cloned().unwrap_or_default();
    let find_asset = |name: &str| assets.iter().find(|a| a.get("name").and_then(Value::as_str) == Some(name));
    let Some(launcher_asset) = find_asset("index.js") else {
        debug!(tag = "update", "Release {tag} has no index.js asset; nothing to bootstrap.");
        return Ok(None);
    };
    let Some(sums_asset) = find_asset("SHA256SUMS") else {
        return Err(format!("release {tag} has no SHA256SUMS asset, refusing to replace index.js unverified"));
    };
    let Some(launcher_url) = asset_url(launcher_asset, &token).map(str::to_owned) else {
        return Err(format!("release {tag} index.js asset has no download URL"));
    };
    let Some(sums_url) = asset_url(sums_asset, &token).map(str::to_owned) else {
        return Err(format!("release {tag} SHA256SUMS asset has no download URL"));
    };
    let sums = download(&client, &sums_url, &api_base, &token, "SHA256SUMS").await?;
    let sums = String::from_utf8_lossy(&sums).into_owned();
    let Some(expected) = checksum_for(&sums, "index.js") else {
        return Err(format!("no checksum listed for index.js in release {tag}"));
    };
    let local = std::fs::read(&launcher).map_err(|error| format!("could not read {}: {error}", launcher.display()))?;
    if hex(&Sha256::digest(&local)) == expected {
        debug!(tag = "update", "index.js already matches release {tag}; launcher is current.");
        return Ok(None);
    }

    let bytes = download(&client, &launcher_url, &api_base, &token, "index.js").await?;
    if bytes.is_empty() {
        return Err("downloaded index.js is empty, refusing to install".into());
    }
    let actual = hex(&Sha256::digest(&bytes));
    if actual != expected {
        return Err(format!("index.js checksum mismatch (expected {expected}, got {actual}), refusing to install"));
    }

    let mut new_path_os = launcher.clone().into_os_string();
    new_path_os.push(".new.js"); // not ".new": node --check rejects unknown extensions
    let new_path = PathBuf::from(new_path_os);
    let mut old_path_os = launcher.clone().into_os_string();
    old_path_os.push(".old");
    let old_path = PathBuf::from(old_path_os);

    std::fs::write(&new_path, &bytes).map_err(|error| format!("could not write {}: {error}", new_path.display()))?;
    // Syntax-check with node when available; a missing node is not fatal
    // (the checksum already proves these are the published bytes), but a
    // node that rejects the file is.
    match tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new("node").arg("--check").arg(&new_path).output(),
    )
    .await
    {
        Ok(Ok(out)) if !out.status.success() => {
            let _ = std::fs::remove_file(&new_path);
            let first_line = String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("unknown error").trim().to_string();
            return Err(format!("downloaded index.js fails `node --check` ({first_line}), refusing to install"));
        }
        _ => {}
    }

    // Swap in place, restoring the original if the second rename fails.
    let _ = std::fs::remove_file(&old_path);
    std::fs::rename(&launcher, &old_path).map_err(|error| format!("could not move old index.js aside: {error}"))?;
    if let Err(error) = std::fs::rename(&new_path, &launcher) {
        let _ = std::fs::rename(&old_path, &launcher);
        return Err(format!("could not install new index.js: {error}"));
    }
    let _ = std::fs::remove_file(&old_path);
    info!(tag = "update", ok = true, "Launcher (index.js) updated to {tag} (SHA-256 verified); handing off to the new launcher.");
    Ok(Some(launcher))
}

/// Replace this process with the new launcher (Unix) or arrange for it to be
/// started and this process's parent (the old launcher) to be replaced
/// (Windows). On failure the updated index.js stays on disk for the next
/// restart and this process keeps serving.
fn handoff_to_new_launcher(launcher: &Path, orig_args: &[std::ffi::OsString]) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        for node in ["node", "nodejs"] {
            let mut cmd = std::process::Command::new(node);
            cmd.arg(launcher)
                .args(orig_args)
                .env(LAUNCHER_CHILD_ENV, "1") // the old launcher still holds the singleton lock
                .current_dir(launcher.parent().unwrap_or(Path::new(".")));
            let error = cmd.exec(); // only returns on failure
            warn!(tag = "update", "index.js is updated on disk, but could not exec the new launcher via {node} ({error}); it will be used on the next restart.");
        }
    }
    #[cfg(windows)]
    {
        handoff_windows(launcher, orig_args);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (launcher, orig_args);
        warn!(tag = "update", "index.js is updated on disk; it will be used on the next restart.");
    }
}

#[cfg(windows)]
fn handoff_windows(launcher: &Path, orig_args: &[std::ffi::OsString]) {
    let Some(ppid) = parent_pid() else {
        warn!(tag = "update", "index.js is updated on disk, but the old launcher's pid could not be determined; it will be used on the next restart.");
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        warn!(tag = "update", "index.js is updated on disk, but this binary's path could not be determined; it will be used on the next restart.");
        return;
    };
    let mut helper = std::process::Command::new(exe);
    helper
        .arg(RELAUNCH_ARG)
        .arg(launcher)
        .arg(ppid.to_string())
        .args(orig_args.iter().map(|a| a.to_string_lossy().into_owned()))
        .stdin(std::process::Stdio::null());
    match helper.spawn() {
        Ok(_) => {}
        Err(error) => {
            warn!(tag = "update", "index.js is updated on disk, but the relaunch helper could not be started ({error}); it will be used on the next restart.");
            return;
        }
    }
    // Terminate the old launcher; the helper starts the new one once the
    // pid is gone (and the new launcher's lock arbitrates a host restart).
    match std::process::Command::new("taskkill").args(["/PID", &ppid.to_string(), "/F"]).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            warn!(tag = "update", "index.js is updated on disk, but terminating the old launcher failed ({}); the new launcher will be used on the next restart.", String::from_utf8_lossy(&out.stderr).trim());
        }
        Err(error) => {
            warn!(tag = "update", "index.js is updated on disk, but taskkill could not be run ({error}); the new launcher will be used on the next restart.");
        }
    }
}

#[cfg(windows)]
fn parent_pid() -> Option<u32> {
    let pid = sysinfo::get_current_pid().ok()?;
    let mut system = sysinfo::System::new();
    system.refresh_process_specifics(pid, sysinfo::ProcessRefreshKind::new());
    system.process(pid).and_then(|process| process.parent()).map(|pid| pid.as_u32())
}

fn pid_alive(pid: u32) -> bool {
    let mut system = sysinfo::System::new();
    system.refresh_process_specifics(sysinfo::Pid::from_u32(pid), sysinfo::ProcessRefreshKind::new());
    system.process(sysinfo::Pid::from_u32(pid)).is_some()
}

/// Detached-helper mode (Windows handoff): wait for the old launcher pid to
/// exit, then start `node index.js`. Never returns.
pub async fn run_relaunch_helper(args: &[String]) -> ! {
    let code = run_relaunch_helper_inner(args).await;
    std::process::exit(code);
}

async fn run_relaunch_helper_inner(args: &[String]) -> i32 {
    let Some((launcher, ppid)) = args.split_first().and_then(|(launcher, rest)| rest.first().map(|ppid| (launcher, ppid))) else {
        return 2;
    };
    let Ok(ppid) = ppid.parse::<u32>() else { return 2 };
    let orig_args: Vec<String> = args.iter().skip(2).cloned().collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while pid_alive(ppid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let launcher_path = Path::new(launcher);
    for node in ["node", "nodejs"] {
        let spawned = std::process::Command::new(node)
            .arg(launcher_path)
            .args(&orig_args)
            .env_remove(LAUNCHER_CHILD_ENV)
            .current_dir(launcher_path.parent().unwrap_or(Path::new(".")))
            .stdin(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return 0;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_for_finds_the_named_asset_only() {
        let sums = "abc123  whimslink-linux-x64\nDEF456 *index.js\n999999  index.js.new\n";
        assert_eq!(checksum_for(sums, "index.js").as_deref(), Some("def456"));
        assert_eq!(checksum_for(sums, "index.js.new").as_deref(), Some("999999"));
        assert_eq!(checksum_for(sums, "SHA256SUMS"), None);
    }

    #[test]
    fn hex_encodes_sha256() {
        assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
