// whimslink/src/ops.rs
//
// CLI operations that run without starting the server: doctor, config check,
// init presets, managed tool install, and panel environment detection.

use crate::config::{self, Config};
use crate::tools::{self, ToolCheck};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

fn out(line: impl AsRef<str>) {
    println!("{}", line.as_ref());
}

fn status_line(kind: &str, label: &str, detail: &str, fix: Option<&str>) {
    out(format!("[{kind}] {label}: {detail}"));
    if let Some(fix) = fix {
        out(format!("       fix: {fix}"));
    }
}

/// Detects common hosting panels/containers from environment variables.
pub fn detect_panel() -> Option<&'static str> {
    let has = |name: &str| std::env::var(name).ok().is_some_and(|v| !v.trim().is_empty());
    if has("PTERODACTYL_SERVER_UUID") || has("P_SERVER_UUID") || has("SERVER_MEMORY") || has("STARTUP") {
        return Some("Pterodactyl/container panel");
    }
    if std::env::var("HOME").is_ok_and(|home| home.replace('\\', "/").contains("/home/container")) {
        return Some("container panel (/home/container)");
    }
    if has("PORT") && has("HOST") {
        return Some("generic Node/panel host (PORT/HOST injected)");
    }
    None
}

/// Short, actionable notes printed at startup and by doctor on panel hosts.
pub fn panel_notes(config: &Config) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(kind) = detect_panel() {
        let cwd = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| ".".into());
        notes.push(format!("Panel environment detected ({kind})."));
        notes.push(format!(
            "Config path: {}/{}, managed tools: {}/tools, cache: {}.",
            cwd,
            config::CONFIG_PATH,
            cwd,
            if config.cache.disk { config.cache.disk_path.as_str() } else { "off" }
        ));
    }
    if config.server.public_url.trim().is_empty() && config.server.public_host.trim().is_empty() {
        notes.push("Public links use the auto-detected public IP when available.".into());
        notes.push(
            "On NAT/panel hosts, set WHIMSLINK_PUBLIC_HOST or WHIMSLINK_PUBLIC_URL.".into(),
        );
        notes.push(
            "If the external allocation differs from server.port, also set WHIMSLINK_PUBLIC_PORT."
                .into(),
        );
    }
    if !config.server.public_url.trim().is_empty()
        && config.server.public_url.trim().starts_with("https://")
    {
        notes.push(format!(
            "server.public_url is https://{}; this node itself serves plain HTTP.",
            config.server.public_url.trim()
        ));
        notes.push(format!(
            "Terminate TLS in your reverse proxy/tunnel and forward WebSocket upgrades to {}:{}.",
            config.server.host,
            config.server.port
        ));
    }
    if let Ok(port) = std::env::var("PORT") {
        if !port.trim().is_empty()
            && port.trim().parse::<u16>().ok() != Some(config.server.port)
            && std::env::var("WHIMSLINK_PORT").ok().as_deref() != Some(port.trim())
        {
            notes.push(format!(
                "PORT={} is set but the node listens on {}.",
                port.trim(),
                config.server.port
            ));
            notes.push(format!(
                "Set WHIMSLINK_PORT={} (the index.js launcher does this) or change server.port; WebSocket and HTTP must both use the open allocation.",
                port.trim()
            ));
        }
    }
    if detect_panel().is_some() && !config.cache.disk {
        notes.push(
            "Panel restarts are common and the disk cache is off. Set cache.disk_preset = \"panel\" (or disk = true) so resolved tracks survive restarts."
                .into(),
        );
    }
    notes
}

pub fn print_panel_notes(config: &Config) {
    for note in panel_notes(config) {
        tracing::info!(tag = "panel", "{note}");
    }
}

/// `whimslink config check`: validate TOML syntax, unknown keys, env overrides
/// and semantic settings, then print a compact summary.
pub fn config_check() -> i32 {
    out(format!("Checking {}.", config::CONFIG_PATH));
    let (config, created, warnings) = match Config::load_with_warnings() {
        Ok(result) => result,
        Err(error) => {
            out(format!("[FAIL] config: {error}"));
            return 1;
        }
    };
    if created {
        status_line("WARN", "config", "config.toml did not exist; created it from the example", None);
    }
    for warning in &warnings {
        status_line("WARN", "config", warning, None);
    }
    if warnings.is_empty() {
        out("[PASS] config: no unknown keys or obvious issues.");
    }
    out(format!(
        "Summary: listen {}:{}, public {}, YouTube {}, Spotify {}, disk cache {}, rate limit {}, fallback {} source(s).",
        config.server.host,
        config.server.port,
        config.server.public_base_url().unwrap_or_else(|| "auto".into()),
        if config.sources.youtube.enabled { "on" } else { "off" },
        if config.sources.spotify.enabled { "on" } else { "off" },
        if config.cache.disk { config.cache.disk_path.as_str() } else { "off" },
        if config.rate_limit.enabled { "on" } else { "off" },
        if config.fallback.enabled { config.fallback.sources.len() } else { 0 },
    ));
    0
}

async fn check_port_bind(config: &Config) -> Result<(), (String, Option<String>)> {
    let addr = format!("{}:{}", config.server.host, config.server.port);
    match tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::TcpListener::bind(&addr),
    )
    .await
    {
        Ok(Ok(listener)) => {
            drop(listener);
            Ok(())
        }
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::AddrInUse => Err((
            format!("{addr} is already in use (a whimslink instance may already be running)"),
            Some(format!(
                "If whimslink is already running this is expected; otherwise stop the other process or change server.port/WHIMSLINK_PORT."
            )),
        )),
        Ok(Err(error)) => Err((
            format!("cannot bind {addr}: {error}"),
            Some(format!(
                "Check that host/port are valid and that this user can bind port {}. Ports below 1024 may need privileges; panels usually provide the allocated port via WHIMSLINK_PORT/PORT.",
                config.server.port
            )),
        )),
        Err(_) => Err((
            format!("timed out trying to bind {addr}"),
            Some("Check the configured host address and local firewall/container networking.".into()),
        )),
    }
}

async fn check_youtube(config: &Config) -> Result<(u16, String), String> {
    let client = if config.sources.youtube.proxies.iter().any(|p| !p.trim().is_empty()) {
        let pool = crate::http::ProxyPool::new(
            &config.sources.youtube.proxies,
            Duration::from_secs(8),
            false,
        );
        pool.client(pool.order().first().copied().unwrap_or(0))
    } else {
        crate::http::client(Duration::from_secs(8), false)
    };
    let response = client
        .get("https://www.youtube.com/generate_204")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|error| format!("could not reach YouTube: {error}"))?;
    let status = response.status().as_u16();
    if status < 500 {
        Ok((status, "reachable".into()))
    } else {
        Err(format!("YouTube returned HTTP {status}"))
    }
}

async fn check_spotify(config: &Config) -> Result<String, String> {
    if !config.sources.spotify.enabled {
        return Ok("disabled".into());
    }
    let response = crate::http::client(Duration::from_secs(8), false)
        .get("https://open.spotify.com/")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|error| format!("could not reach Spotify: {error}"))?;
    let status = response.status().as_u16();
    if status < 500 {
        Ok(format!("reachable (HTTP {status}), auth: {}", crate::sources::spotify::describe_auth(&config.sources.spotify)))
    } else {
        Err(format!("Spotify returned HTTP {status}"))
    }
}

/// `whimslink doctor`: checks config, tools, permissions, port, public host,
/// upstream reachability, auth and panel notes. One clear fix per failure.
pub async fn doctor() -> i32 {
    let mut failures = 0usize;
    out(format!("WhimsLink doctor ({})", env!("CARGO_PKG_VERSION")));
    let (config, created, warnings) = match Config::load_with_warnings() {
        Ok(result) => result,
        Err(error) => {
            status_line("FAIL", "config", &error, Some("Fix the TOML syntax error above, then run `whimslink config check`."));
            return 1;
        }
    };
    if created {
        status_line("INFO", "config", "config.toml was missing; wrote the default config", None);
    } else {
        status_line("PASS", "config", "config.toml parsed and environment overrides applied", None);
    }
    for warning in &warnings {
        status_line("WARN", "config", warning, Some("Run `whimslink config check` after editing config.toml."));
    }

    // Tools run in parallel and report real reasons.
    if config.audio.enabled {
        let checks = tools::check_tools(&config.audio, true).await;
        for check in &checks {
            report_tool(check, true, &mut failures);
        }
    } else {
        status_line("INFO", "audio", "audio.enabled = false; skipping ffmpeg/yt-dlp checks", None);
    }

    // Config/cache permissions.
    let config_path = Path::new(config::CONFIG_PATH);
    if let Ok(meta) = fs::metadata(config_path) {
        if meta.permissions().readonly() {
            status_line(
                "FAIL",
                "permissions",
                &format!("{} is read-only", config_path.display()),
                Some("Make config.toml writable by the panel user (chmod u+w config.toml) so --write-config and hot reload can save changes."),
            );
            failures += 1;
        } else {
            status_line("PASS", "permissions", "config.toml is readable and writable", None);
        }
    }
    if config.cache.disk {
        let cache_path = Path::new(&config.cache.disk_path);
        if let Some(parent) = cache_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            match fs::create_dir_all(parent) {
                Ok(()) => status_line("PASS", "cache", &format!("disk cache directory {} is ready", parent.display()), None),
                Err(error) => {
                    status_line(
                        "FAIL",
                        "cache",
                        &format!("cannot create cache directory {} ({error})", parent.display()),
                        Some("Set cache.disk_path to a writable path inside the container/panel volume, or use cache.disk_preset = \"balanced\"."),
                    );
                    failures += 1;
                }
            }
        }
    }

    // Port bind.
    match check_port_bind(&config).await {
        Ok(()) => status_line("PASS", "port", &format!("{}:{} can be bound", config.server.host, config.server.port), None),
        Err((detail, fix)) => {
            status_line("WARN", "port", &detail, fix.as_deref());
        }
    }

    // Public address.
    if let Some(base) = config.server.public_base_url() {
        status_line("PASS", "public", &format!("startup links will use {base}"), None);
        if let Some(host) = base
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split([':', '/']).next())
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .or_else(|| {
                config.server.public_host.trim().trim_matches(['[', ']']).parse::<IpAddr>().ok()
            })
        {
            if !crate::network::is_public_ip(host) {
                status_line(
                    "WARN",
                    "public",
                    &format!("configured public address {host} looks private/loopback"),
                    Some("For NAT/Pterodactyl set server.public_host to the reachable host or server.public_url to the full public URL, and server.public_port if it differs from server.port."),
                );
            }
        }
    } else {
        match crate::network::public_ip_cached(true).await {
            Some(ip) => status_line(
                "PASS",
                "public",
                &format!("auto-detected public IP {ip}; startup links will use http://{ip}:{}", config.server.advertised_port()),
                None,
            ),
            None => {
                status_line(
                    "WARN",
                    "public",
                    "could not auto-detect a public IP and no public host/url is configured",
                    Some("Set WHIMSLINK_PUBLIC_URL (e.g. https://node.example.com) or WHIMSLINK_PUBLIC_HOST and WHIMSLINK_PUBLIC_PORT."),
                );
            }
        }
    }

    // Panel environment notes.
    for note in panel_notes(&config) {
        status_line("INFO", "panel", &note, None);
    }

    // YouTube reachability and auth.
    if config.sources.youtube.enabled {
        match check_youtube(&config).await {
            Ok((status, _)) => status_line("PASS", "youtube", &format!("YouTube reachable (HTTP {status})"), None),
            Err(error) => {
                status_line(
                    "FAIL",
                    "youtube",
                    &error,
                    Some("Check DNS/firewall/outbound HTTPS. On datacenter IPs configure [sources.youtube].proxies, cookies, or OAuth."),
                );
                failures += 1;
            }
        }
        let auth = crate::ytstream::YtAuth::from_config(&config.sources.youtube);
        match auth.describe() {
            Some(summary) => status_line("PASS", "youtube-auth", &format!("session auth: {summary}"), None),
            None => status_line(
                "WARN",
                "youtube-auth",
                "no OAuth token or cookies configured (anonymous clients only)",
                Some("On datacenter IPs if playback says LOGIN_REQUIRED: run `whimslink get-oauth-token android-vr --write-config` with a burner Google account, or set cookies/cookie_file, or configure proxies."),
            ),
        }
    }
    if config.sources.spotify.enabled {
        match check_spotify(&config).await {
            Ok(detail) => status_line("PASS", "spotify", &detail, None),
            Err(error) => {
                status_line(
                    "FAIL",
                    "spotify",
                    &error,
                    Some("Check outbound HTTPS/DNS; if your host blocks Spotify set spotify.enabled = false or configure [sources.spotify].proxies."),
                );
                failures += 1;
            }
        }
        let sp = &config.sources.spotify;
        if sp.client_id.is_empty() != sp.client_secret.is_empty() {
            status_line(
                "WARN",
                "spotify-auth",
                "only one of client_id/client_secret is set; official auth is skipped",
                Some("Set both client_id and client_secret, or leave both empty for native anonymous auth."),
            );
        }
    } else {
        status_line("INFO", "spotify", "disabled", None);
    }

    status_line(
        "INFO",
        "cache",
        &format!(
            "cache {}, disk {}, preset {}, rate limit {}, fallback {}",
            if config.cache.enabled { "on" } else { "off" },
            if config.cache.disk { config.cache.disk_path.as_str() } else { "off" },
            if config.cache.disk_preset.trim().is_empty() { "custom/default" } else { config.cache.disk_preset.trim() },
            if config.rate_limit.enabled { "on" } else { "off" },
            if config.fallback.enabled { config.fallback.sources.join(",") } else { "off".into() },
        ),
        None,
    );

    if failures == 0 {
        out("\nDoctor finished: no blocking problems found.");
    } else {
        out(format!("\nDoctor finished: {failures} blocking problem(s). Apply the fixes above and re-run `whimslink doctor`."));
    }
    if failures > 0 { 1 } else { 0 }
}

fn report_tool(check: &ToolCheck, required: bool, failures: &mut usize) {
    if check.ok {
        status_line(
            "PASS",
            &check.name,
            &format!(
                "{} ({})",
                check.path,
                check.version.as_deref().unwrap_or("version unknown")
            ),
            None,
        );
    } else {
        let kind = if required { "FAIL" } else { "WARN" };
        if required {
            *failures += 1;
        }
        status_line(
            kind,
            &check.name,
            check.reason.as_deref().unwrap_or("check failed"),
            check.fix.as_deref(),
        );
    }
}

/// Builds a config.toml from the commented example for a common setup.
pub fn render_init_config(profile: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = config::example_config()
        .parse()
        .map_err(|error| format!("embedded example config is invalid: {error}"))?;
    let profile = profile.trim().to_ascii_lowercase();
    match profile.as_str() {
        "local" => {
            doc["server"]["host"] = toml_edit::value("127.0.0.1");
            doc["server"]["public_host"] = toml_edit::value("");
            doc["server"]["public_url"] = toml_edit::value("");
            doc["cache"]["disk_preset"] = toml_edit::value("balanced");
            doc["rate_limit"]["enabled"] = toml_edit::value(true);
            doc["rate_limit"]["per_ip_max_requests"] = toml_edit::value(240i64);
            doc["rate_limit"]["per_ip_burst"] = toml_edit::value(40i64);
            doc["fallback"]["enabled"] = toml_edit::value(true);
        }
        "pterodactyl" | "panel" => {
            let port = std::env::var("WHIMSLINK_PORT")
                .or_else(|_| std::env::var("PORT"))
                .ok()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(2333);
            doc["server"]["host"] = toml_edit::value("0.0.0.0");
            doc["server"]["port"] = toml_edit::value(port);
            doc["server"]["public_host"] = toml_edit::value("");
            doc["server"]["public_url"] = toml_edit::value("");
            doc["cache"]["disk_preset"] = toml_edit::value("panel");
            doc["rate_limit"]["enabled"] = toml_edit::value(true);
            doc["rate_limit"]["per_ip_max_requests"] = toml_edit::value(120i64);
            doc["rate_limit"]["per_ip_burst"] = toml_edit::value(20i64);
            doc["fallback"]["enabled"] = toml_edit::value(true);
            doc["audio"]["ffmpeg_path"] = toml_edit::value("tools/ffmpeg");
            doc["audio"]["ytdlp_path"] = toml_edit::value("tools/yt-dlp");
        }
        "vps" | "public" => {
            doc["server"]["host"] = toml_edit::value("0.0.0.0");
            doc["server"]["port"] = toml_edit::value(2333i64);
            doc["server"]["public_host"] = toml_edit::value("");
            doc["server"]["public_url"] = toml_edit::value("");
            doc["cache"]["disk_preset"] = toml_edit::value("balanced");
            doc["rate_limit"]["enabled"] = toml_edit::value(true);
            doc["rate_limit"]["per_ip_max_requests"] = toml_edit::value(120i64);
            doc["rate_limit"]["per_ip_burst"] = toml_edit::value(20i64);
            doc["rate_limit"]["max_concurrent_requests"] = toml_edit::value(128i64);
            doc["fallback"]["enabled"] = toml_edit::value(true);
        }
        "proxy" | "proxied" => {
            doc["server"]["host"] = toml_edit::value("0.0.0.0");
            doc["server"]["port"] = toml_edit::value(2333i64);
            doc["server"]["public_host"] = toml_edit::value("");
            doc["server"]["public_url"] = toml_edit::value("");
            doc["cache"]["disk_preset"] = toml_edit::value("balanced");
            doc["rate_limit"]["enabled"] = toml_edit::value(true);
            doc["rate_limit"]["per_ip_max_requests"] = toml_edit::value(120i64);
            doc["rate_limit"]["per_ip_burst"] = toml_edit::value(20i64);
            doc["rate_limit"]["max_concurrent_requests"] = toml_edit::value(128i64);
            doc["fallback"]["enabled"] = toml_edit::value(true);
            doc["logging"]["format"] = toml_edit::value("json");
        }
        other => {
            return Err(format!(
                "unknown init profile {other:?}; choose local, pterodactyl, vps, or proxy"
            ))
        }
    }
    Ok(doc.to_string())
}

/// `whimslink init <profile> [--path FILE] [--force]`.
pub fn init_config(args: &[String]) -> i32 {
    let force = args.iter().any(|arg| arg == "--force");
    let mut path = PathBuf::from(config::CONFIG_PATH);
    let mut profile = String::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--path" => {
                index += 1;
                if let Some(value) = args.get(index) {
                    path = PathBuf::from(value);
                }
            }
            "--force" | "init" => {}
            other if other.starts_with("--") => {}
            other if profile.is_empty() => profile = other.to_string(),
            _ => {}
        }
        index += 1;
    }
    if profile.is_empty() {
        profile = "local".into();
    }
    if path.exists() && !force {
        out(format!(
            "[FAIL] {} already exists; refusing to overwrite. Pass --force to replace it or use --path for a new file.",
            path.display()
        ));
        return 1;
    }
    let rendered = match render_init_config(&profile) {
        Ok(rendered) => rendered,
        Err(error) => {
            out(format!("[FAIL] {error}"));
            return 1;
        }
    };
    if let Err(error) = fs::write(&path, rendered) {
        out(format!("[FAIL] could not write {}: {error}", path.display()));
        return 1;
    }
    out(format!(
        "[PASS] wrote {} using the {} profile.",
        path.display(),
        profile.to_ascii_lowercase()
    ));
    out("Next steps:");
    out("  1. Set a strong server.password (or WHIMSLINK_PASSWORD) in the config.");
    out("  2. Run `whimslink install-tools` to download verified ffmpeg/yt-dlp into ./tools.");
    out("  3. For datacenter IPs run `whimslink get-oauth-token android-vr --write-config` with a burner Google account, or set proxies/cookies.");
    out("  4. Run `whimslink config check` and `whimslink doctor` before starting the node.");
    0
}

async fn download(client: &reqwest::Client, url: &str, label: &str) -> Result<Vec<u8>, String> {
    out(format!("Downloading {label}..."));
    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "whimslink-install-tools")
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|error| format!("download {label} failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("download {label} returned HTTP {}", response.status().as_u16()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("download {label} failed: {error}"))?;
    Ok(bytes.to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn md5_file(path: &Path) -> Result<String, String> {
    let attempts: [(&str, Vec<String>); 2] = [
        ("md5sum", vec![path.to_string_lossy().to_string()]),
        ("md5", vec!["-q".into(), path.to_string_lossy().to_string()]),
    ];
    for (program, args) in attempts {
        let Ok(output) = std::process::Command::new(program).args(&args).output() else {
            continue;
        };
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(hash) = text
                .split_whitespace()
                .find(|word| word.len() == 32 && word.chars().all(|ch| ch.is_ascii_hexdigit()))
            {
                return Ok(hash.to_ascii_lowercase());
            }
        }
    }
    Err("no md5sum/md5 command found to verify the ffmpeg download".into())
}

fn chmod_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut permissions = meta.permissions();
            permissions.set_mode(permissions.mode() | 0o755);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temp = path.with_extension("download");
    fs::write(&temp, bytes).map_err(|error| format!("could not write {}: {error}", temp.display()))?;
    fs::rename(&temp, path).map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    Ok(())
}

async fn install_ytdlp(client: &reqwest::Client, dir: &Path, force: bool) -> Result<PathBuf, String> {
    let target = dir.join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" });
    if target.exists() && !force {
        out(format!("yt-dlp already exists at {} (pass --force to reinstall).", target.display()));
        return Ok(target);
    }
    let asset_name = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "yt-dlp_linux",
        ("linux", "aarch64") => "yt-dlp_linux_aarch64",
        ("macos", "x86_64") | ("macos", "aarch64") => "yt-dlp_macos",
        ("windows", "x86_64") => "yt-dlp.exe",
        (os, arch) => return Err(format!("no standalone yt-dlp build is published for {os}-{arch}")),
    };
    let release: Value = client
        .get("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .header(reqwest::header::USER_AGENT, "whimslink-install-tools")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| format!("could not query yt-dlp releases: {error}"))?
        .json()
        .await
        .map_err(|error| format!("could not read yt-dlp release info: {error}"))?;
    let tag = release.get("tag_name").and_then(Value::as_str).unwrap_or("latest");
    let assets = release.get("assets").and_then(Value::as_array).cloned().unwrap_or_default();
    let find_url = |name: &str| -> Option<String> {
        assets
            .iter()
            .find(|asset| asset.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|asset| asset.get("browser_download_url").and_then(Value::as_str))
            .map(str::to_owned)
    };
    let asset_url = find_url(asset_name).ok_or_else(|| format!("release {tag} has no asset {asset_name}"))?;
    let sums_url = find_url("SHA2-256SUMS").ok_or("release has no SHA2-256SUMS asset")?;
    let sums = String::from_utf8(download(client, &sums_url, "yt-dlp checksums").await?)
        .map_err(|error| format!("checksum file was not UTF-8: {error}"))?;
    let expected = sums
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next().unwrap_or("").trim_start_matches('*');
            (name == asset_name).then(|| hash.to_ascii_lowercase())
        })
        .ok_or_else(|| format!("SHA2-256SUMS has no entry for {asset_name}"))?;
    let bytes = download(client, &asset_url, &format!("yt-dlp {tag} ({asset_name})")).await?;
    let actual = hex(&Sha256::digest(&bytes));
    if actual != expected {
        return Err(format!(
            "yt-dlp checksum mismatch (expected {expected}, got {actual}); refusing to install"
        ));
    }
    atomic_write(&target, &bytes)?;
    chmod_executable(&target);
    out(format!(
        "[PASS] installed yt-dlp {tag} -> {} ({} bytes, SHA-256 verified)",
        target.display(),
        bytes.len()
    ));
    Ok(target)
}

async fn install_ffmpeg(client: &reqwest::Client, dir: &Path, force: bool) -> Result<Option<PathBuf>, String> {
    let target = dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
    if target.exists() && !force {
        out(format!("ffmpeg already exists at {} (pass --force to reinstall).", target.display()));
        return Ok(Some(target));
    }
    let archive_name = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "ffmpeg-release-amd64-static.tar.xz",
        ("linux", "aarch64") => "ffmpeg-release-arm64-static.tar.xz",
        _ => {
            out(format!(
                "[WARN] managed ffmpeg download is only implemented for Linux x86_64/aarch64. Install ffmpeg with your OS package manager (for example `brew install ffmpeg` on macOS or `winget install ffmpeg` on Windows), then set audio.ffmpeg_path."
            ));
            return Ok(None);
        }
    };
    let base = format!("https://johnvansickle.com/ffmpeg/releases/{archive_name}");
    let expected_md5 = String::from_utf8(
        download(client, &format!("{base}.md5"), "ffmpeg checksum").await?,
    )
    .map_err(|error| format!("ffmpeg checksum was not UTF-8: {error}"))?
    .split_whitespace()
    .next()
    .map(str::to_ascii_lowercase)
    .ok_or("ffmpeg md5 file was empty")?;
    let bytes = download(client, &base, &format!("ffmpeg ({archive_name}, about 40 MB)")).await?;
    let temp_dir = std::env::temp_dir().join(format!("whimslink-ffmpeg-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).map_err(|error| format!("could not create temp dir: {error}"))?;
    let archive_path = temp_dir.join(archive_name);
    fs::write(&archive_path, &bytes).map_err(|error| format!("could not write archive: {error}"))?;
    let actual_md5 = md5_file(&archive_path)?;
    if actual_md5 != expected_md5 {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(format!(
            "ffmpeg checksum mismatch (expected {expected_md5}, got {actual_md5}); refusing to install"
        ));
    }
    let extract = Command::new("tar")
        .arg("-xJf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&temp_dir)
        .stdin(Stdio::null())
        .status()
        .await
        .map_err(|error| format!("could not run tar: {error}"))?;
    if !extract.success() {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err("tar failed to extract the ffmpeg archive".into());
    }
    let mut found = None;
    if let Ok(entries) = fs::read_dir(&temp_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("ffmpeg");
            if candidate.is_file() {
                found = Some(candidate);
                break;
            }
        }
    }
    let Some(binary) = found else {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err("the ffmpeg archive did not contain an ffmpeg binary".into());
    };
    let data = fs::read(&binary).map_err(|error| format!("could not read ffmpeg binary: {error}"))?;
    atomic_write(&target, &data)?;
    chmod_executable(&target);
    let _ = fs::remove_dir_all(&temp_dir);
    out(format!(
        "[PASS] installed ffmpeg -> {} ({} bytes, MD5 verified)",
        target.display(),
        data.len()
    ));
    Ok(Some(target))
}

fn write_tool_paths(config_path: &Path, ffmpeg: Option<&Path>, ytdlp: Option<&Path>) -> Result<(), String> {
    let raw = if config_path.exists() {
        fs::read_to_string(config_path).map_err(|error| format!("could not read {}: {error}", config_path.display()))?
    } else {
        config::example_config().to_string()
    };
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|error| format!("{} is not valid TOML: {error}", config_path.display()))?;
    if !doc.contains_key("audio") {
        doc.insert("audio", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let audio = doc["audio"].as_table_mut().ok_or("config has a non-table [audio] section")?;
    if let Some(path) = ffmpeg {
        audio["ffmpeg_path"] = toml_edit::value(path.to_string_lossy().to_string());
    }
    if let Some(path) = ytdlp {
        audio["ytdlp_path"] = toml_edit::value(path.to_string_lossy().to_string());
    }
    let updated = doc.to_string();
    let temp = config_path.with_extension("toml.tmp");
    fs::write(&temp, updated).map_err(|error| format!("could not write {}: {error}", temp.display()))?;
    fs::rename(&temp, config_path).map_err(|error| format!("could not replace {}: {error}", config_path.display()))?;
    Ok(())
}

/// `whimslink install-tools [--dir tools] [--force] [--ytdlp-only] [--ffmpeg-only] [--write-config]`.
pub async fn install_tools(args: &[String]) -> i32 {
    let dir = args
        .windows(2)
        .find(|pair| pair[0] == "--dir")
        .map(|pair| PathBuf::from(&pair[1]))
        .or_else(|| std::env::var("WHIMSLINK_TOOLS_DIR").ok().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("tools"));
    let force = args.iter().any(|arg| arg == "--force");
    let ytdlp_only = args.iter().any(|arg| arg == "--ytdlp-only");
    let ffmpeg_only = args.iter().any(|arg| arg == "--ffmpeg-only");
    let write_config = args.iter().any(|arg| arg == "--write-config");
    if let Err(error) = fs::create_dir_all(&dir) {
        out(format!("[FAIL] could not create {}: {error}", dir.display()));
        return 1;
    }
    let client = crate::http::client(Duration::from_secs(300), false);
    let mut failed = false;
    let mut ytdlp_path = None;
    let mut ffmpeg_path = None;
    if !ffmpeg_only {
        match install_ytdlp(&client, &dir, force).await {
            Ok(path) => ytdlp_path = Some(path),
            Err(error) => {
                out(format!("[FAIL] yt-dlp: {error}"));
                failed = true;
            }
        }
    }
    if !ytdlp_only {
        match install_ffmpeg(&client, &dir, force).await {
            Ok(path) => ffmpeg_path = path,
            Err(error) => {
                out(format!("[FAIL] ffmpeg: {error}"));
                failed = true;
            }
        }
    }
    if write_config && (ytdlp_path.is_some() || ffmpeg_path.is_some()) {
        match write_tool_paths(
            Path::new(config::CONFIG_PATH),
            ffmpeg_path.as_deref(),
            ytdlp_path.as_deref(),
        ) {
            Ok(()) => out(format!("[PASS] updated audio paths in {}.", config::CONFIG_PATH)),
            Err(error) => {
                out(format!("[FAIL] could not update {}: {error}", config::CONFIG_PATH));
                failed = true;
            }
        }
    } else if ytdlp_path.is_some() || ffmpeg_path.is_some() {
        out("Config uses ./tools automatically when audio paths are bare \"ffmpeg\"/\"yt-dlp\". Pass --write-config to pin the paths in config.toml.");
    }
    if failed { 1 } else { 0 }
}

/// Used by `get-oauth-token --write-config`.
pub fn write_oauth_token(kind: &str, token: &str, path: Option<&Path>) -> Result<PathBuf, String> {
    let key = match kind {
        "tv" => "tv_refresh_tokens",
        "android-vr" | "androidvr" | "vr" => "android_vr_refresh_tokens",
        other => return Err(format!("unknown OAuth client {other:?}; use tv or android-vr")),
    };
    let path = path.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(config::CONFIG_PATH));
    config::write_refresh_token(&path, key, token)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_init_profile_renders_a_valid_config() {
        for profile in ["local", "pterodactyl", "vps", "proxy"] {
            let raw = render_init_config(profile).unwrap();
            let warnings = Config::validate_raw(&raw);
            assert!(warnings.is_empty(), "{profile}: {warnings:?}");
            let mut parsed: Config = toml::from_str(&raw).unwrap_or_else(|e| panic!("{profile}: {e}"));
            parsed.apply_cache_preset().unwrap();
            assert!(parsed.rate_limit.enabled, "{profile}");
            assert!(parsed.fallback.enabled, "{profile}");
            assert!(parsed.cache.disk, "{profile}");
            if profile == "local" {
                assert_eq!(parsed.server.host, "127.0.0.1");
            }
            if profile == "proxy" {
                assert_eq!(parsed.logging.format, "json");
            }
        }
        assert!(render_init_config("bogus").is_err());
    }

    #[test]
    fn managed_tool_config_update_preserves_comments() {
        let dir = std::env::temp_dir().join(format!("whimslink-ops-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# keep this comment\n[audio]\nffmpeg_path = \"ffmpeg\"\nytdlp_path = \"yt-dlp\"\n").unwrap();
        write_tool_paths(&path, Some(Path::new("tools/ffmpeg")), Some(Path::new("tools/yt-dlp"))).unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# keep this comment"));
        assert!(updated.contains("tools/ffmpeg"));
        assert!(updated.contains("tools/yt-dlp"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
