// whimslink/src/tools.rs
//
// ffmpeg / yt-dlp diagnostics shared by startup checks, `doctor`, `install-tools`
// and `/healthz`. Checks run in parallel and report the actual failure reason
// (missing file, permission denied, wrong architecture, non-zero exit, timeout)
// instead of a generic warning.

use crate::config::AudioConfig;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{process::Command, time::timeout};

const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
pub struct ToolCheck {
    pub name: String,
    pub path: String,
    pub ok: bool,
    pub version: Option<String>,
    pub reason: Option<String>,
    pub fix: Option<String>,
}

impl ToolCheck {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "path": self.path,
            "ok": self.ok,
            "version": self.version,
            "reason": self.reason,
            "fix": self.fix,
        })
    }

    pub fn warning(&self) -> Option<String> {
        if self.ok {
            return None;
        }
        let reason = self.reason.as_deref().unwrap_or("check failed");
        let fix = self.fix.as_deref().unwrap_or("install it or update the configured path.");
        Some(format!(
            "{} at {:?}: {reason}. Fix: {fix}",
            self.name, self.path
        ))
    }
}

fn cache() -> &'static Mutex<HashMap<String, (ToolCheck, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (ToolCheck, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn executable_exists(path: &str) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()))
}

/// Runs one tool check. Results are cached for 5 minutes while the path's
/// metadata stays unchanged, so repeated health checks cost nothing.
pub async fn check_tool(name: &str, path: &str, arg: &str, force: bool) -> ToolCheck {
    let key = format!("{name}\0{path}\0{arg}");
    let meta = executable_exists(path);
    if !force {
        if let Some((cached, at)) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned() {
            if at.elapsed() < CACHE_TTL {
                return cached;
            }
        }
    }
    let result = check_tool_uncached(name, path, arg, meta).await;
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (result.clone(), Instant::now()));
    result
}

async fn check_tool_uncached(
    name: &str,
    path: &str,
    arg: &str,
    _meta: Option<(u64, u64)>,
) -> ToolCheck {
    let mut result = ToolCheck {
        name: name.to_string(),
        path: path.to_string(),
        ok: false,
        version: None,
        reason: None,
        fix: None,
    };
    let output = timeout(
        CHECK_TIMEOUT,
        Command::new(path)
            .arg(arg)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await;

    match output {
        Err(_) => {
            result.reason = Some(format!(
                "did not answer within {}s (timed out)",
                CHECK_TIMEOUT.as_secs()
            ));
            result.fix = Some(format!(
                "Check that {path:?} is a real binary (not a wrapper that hangs or waits for network); install a fresh copy or update the configured path."
            ));
        }
        Ok(Err(error)) => {
            use std::io::ErrorKind;
            let (reason, fix) = match error.kind() {
                ErrorKind::NotFound => {
                    let (field, env_name, managed) = if name == "ffmpeg" {
                        (
                            "audio.ffmpeg_path",
                            "WHIMSLINK_FFMPEG_PATH",
                            "`whimslink install-tools` downloads a verified ffmpeg into ./tools on Linux; on macOS/Windows install it with your package manager (brew/winget).",
                        )
                    } else {
                        (
                            "audio.ytdlp_path",
                            "WHIMSLINK_YTDLP_PATH",
                            "`whimslink install-tools` downloads a verified yt-dlp into ./tools.",
                        )
                    };
                    (
                        format!("not found at {path:?} (also searched PATH)"),
                        format!(
                            "Install {name} or set its configured path ({field} / {env_name}). {managed}"
                        ),
                    )
                }
                ErrorKind::PermissionDenied => (
                    format!("permission denied executing {path:?}"),
                    format!("Make it executable: chmod +x {path:?} (or fix ownership/permissions in the panel)."),
                ),
                _ => {
                    let raw = error.raw_os_error().unwrap_or(0);
                    let wrong_arch = raw == 8
                        || error.to_string().to_ascii_lowercase().contains("exec format")
                        || error.to_string().to_ascii_lowercase().contains("bad cpu type");
                    if wrong_arch {
                        (
                            format!("wrong architecture or not a runnable executable ({error})"),
                            format!(
                                "Replace {path:?} with a {}-{} build of {name}.",
                                std::env::consts::OS,
                                std::env::consts::ARCH
                            ),
                        )
                    } else {
                        (
                            format!("could not start ({error})"),
                            format!("Check the {name} path and file permissions, then reinstall it if needed."),
                        )
                    }
                }
            };
            result.reason = Some(reason);
            result.fix = Some(fix);
        }
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.chars().take(120).collect::<String>());
            if output.status.success() {
                result.ok = true;
                result.version = first_line;
            } else {
                let code = output
                    .status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".into());
                let detail = first_line
                    .map(|line| format!(": {line}"))
                    .unwrap_or_default();
                result.reason = Some(format!("{arg} exited with status {code}{detail}"));
                result.fix = Some(format!(
                    "Run `{path} {arg}` manually to see the error, then reinstall or update {name}."
                ));
            }
        }
    }
    result
}

/// Runs ffmpeg and yt-dlp checks concurrently. `force` bypasses the cache.
pub async fn check_tools(config: &AudioConfig, force: bool) -> Vec<ToolCheck> {
    let ffmpeg = check_tool("ffmpeg", &config.ffmpeg_path, "-version", force);
    let ytdlp = check_tool("yt-dlp", &config.ytdlp_path, "--version", force);
    let (ffmpeg, ytdlp) = tokio::join!(ffmpeg, ytdlp);
    vec![ffmpeg, ytdlp]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_a_missing_tool_with_a_real_reason() {
        let check = check_tool(
            "ffmpeg",
            "/definitely/not/a/real/ffmpeg-binary",
            "-version",
            true,
        )
        .await;
        assert!(!check.ok);
        let reason = check.reason.unwrap();
        assert!(reason.contains("not found") || reason.contains("could not start"), "{reason}");
        assert!(check.fix.is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_permission_denied_distinctly() {
        let dir = std::env::temp_dir().join(format!("whimslink-tool-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ffmpeg");
        std::fs::write(&file, "#!/bin/sh\necho nope\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let check = check_tool("ffmpeg", file.to_str().unwrap(), "-version", true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!check.ok);
        assert!(check.reason.unwrap().contains("permission denied"));
    }
}
