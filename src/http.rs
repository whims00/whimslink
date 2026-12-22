// whimslink/src/http.rs
//
// Shared HTTP clients and per-source proxy pools.
//
// Every source used to build its own reqwest Client. Reqwest clients are cheap
// to clone and own a connection pool, so sharing one client per (timeout,
// HTTP/1.1) family keeps keep-alive connections warm across requests. Proxies
// get one client each so requests can be routed to the next healthy proxy when
// an upstream rejects an IP.

use reqwest::{Client, Proxy};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tracing::warn;

/// Builds a tuned client builder, shared by pooled and direct clients.
pub fn builder(timeout: Duration, http1_only: bool) -> reqwest::ClientBuilder {
    let builder = Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .http2_adaptive_window(true);
    if http1_only {
        builder.http1_only()
    } else {
        builder
    }
}

/// Shared direct client for a timeout/HTTP-version/User-Agent family.
pub fn client_with_agent(timeout: Duration, http1_only: bool, user_agent: &str) -> Client {
    static CLIENTS: OnceLock<Mutex<HashMap<(u64, bool, String), Client>>> = OnceLock::new();
    let key = (timeout.as_secs().max(1), http1_only, user_agent.to_string());
    let cache = CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(client) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return client.clone();
    }
    let mut built_builder = builder(timeout, http1_only);
    if !user_agent.is_empty() {
        built_builder = built_builder.user_agent(user_agent);
    }
    let built = built_builder
        .build()
        .unwrap_or_else(|_| Client::new());
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, built.clone());
    built
}

/// Shared direct client for a timeout/HTTP-version family.
pub fn client(timeout: Duration, http1_only: bool) -> Client {
    client_with_agent(timeout, http1_only, "")
}

/// Shared HTTP/1.1 client for players/CDNs that behave better without HTTP/2.
pub fn http1() -> Client {
    client(Duration::from_secs(60), true)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ProxyHealth {
    pub label: String,
    pub failures: u32,
    pub successes: u64,
    pub total_failures: u64,
    pub cooldown_ms: u64,
    pub last_error: Option<String>,
}

struct ProxyEntry {
    label: String,
    client: Client,
    health: Mutex<ProxyState>,
}

struct ProxyState {
    failures: u32,
    successes: u64,
    total_failures: u64,
    cooldown_until: Option<Instant>,
    last_error: Option<String>,
}

struct PoolInner {
    entries: Vec<ProxyEntry>,
    cursor: AtomicUsize,
    proxied: bool,
}

/// A small round-robin pool of reqwest clients, optionally routed through
/// proxies. Failed proxies cool down exponentially and requests rotate to the
/// next one on LOGIN_REQUIRED/403/network errors.
#[derive(Clone)]
pub struct ProxyPool {
    inner: Arc<PoolInner>,
}

impl ProxyPool {
    pub fn new(proxies: &[String], timeout: Duration, http1_only: bool) -> Self {
        let configured: Vec<String> = proxies
            .iter()
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            .collect();
        let mut entries = Vec::new();
        if configured.is_empty() {
            entries.push(ProxyEntry {
                label: "direct".into(),
                client: client(timeout, http1_only),
                health: Mutex::new(ProxyState {
                    failures: 0,
                    successes: 0,
                    total_failures: 0,
                    cooldown_until: None,
                    last_error: None,
                }),
            });
        } else {
            for (index, url) in configured.iter().enumerate() {
                match Proxy::all(url) {
                    Ok(proxy) => match builder(timeout, http1_only).proxy(proxy).build() {
                        Ok(client) => entries.push(ProxyEntry {
                            label: format!("proxy#{} {}", index + 1, sanitize_proxy(url)),
                            client,
                            health: Mutex::new(ProxyState {
                                failures: 0,
                                successes: 0,
                                total_failures: 0,
                                cooldown_until: None,
                                last_error: None,
                            }),
                        }),
                        Err(error) => warn!(
                            tag = "proxy",
                            "Could not build a client for proxy #{}: {error}.",
                            index + 1
                        ),
                    },
                    Err(error) => warn!(
                        tag = "proxy",
                        "Ignoring invalid proxy #{}: {error}.",
                        index + 1
                    ),
                }
            }
            if entries.is_empty() {
                warn!(
                    tag = "proxy",
                    "No valid proxy URLs configured; falling back to a direct connection."
                );
                entries.push(ProxyEntry {
                    label: "direct".into(),
                    client: client(timeout, http1_only),
                    health: Mutex::new(ProxyState {
                        failures: 0,
                        successes: 0,
                        total_failures: 0,
                        cooldown_until: None,
                        last_error: None,
                    }),
                });
            }
        }
        let proxied = !configured.is_empty() && entries.iter().any(|entry| !entry.label.starts_with("direct"));
        Self {
            inner: Arc::new(PoolInner {
                entries,
                cursor: AtomicUsize::new(0),
                proxied,
            }),
        }
    }

    pub fn has_proxies(&self) -> bool {
        self.inner.proxied
    }

    pub fn len(&self) -> usize {
        self.inner.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.entries.is_empty()
    }

    pub fn client(&self, index: usize) -> Client {
        let index = index % self.inner.entries.len().max(1);
        self.inner
            .entries
            .get(index)
            .map(|entry| entry.client.clone())
            .unwrap_or_else(|| client(Duration::from_secs(60), false))
    }

    /// Order in which to try entries: start at the rotating cursor, prefer
    /// entries that are not cooling down, then any healthy fallback.
    pub fn order(&self) -> Vec<usize> {
        let count = self.inner.entries.len();
        if count <= 1 {
            return (0..count).collect();
        }
        let start = self.inner.cursor.load(Ordering::Relaxed) % count;
        let now = Instant::now();
        let mut ready = Vec::new();
        let mut cooling = Vec::new();
        for offset in 0..count {
            let index = (start + offset) % count;
            let state = self.inner.entries[index]
                .health
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.cooldown_until.is_some_and(|until| until > now) {
                cooling.push(index);
            } else {
                ready.push(index);
            }
        }
        ready.extend(cooling);
        ready
    }

    pub fn mark_success(&self, index: usize) {
        let Some(entry) = self.inner.entries.get(index) else { return };
        let mut state = entry.health.lock().unwrap_or_else(|e| e.into_inner());
        state.failures = 0;
        state.successes += 1;
        state.cooldown_until = None;
    }

    pub fn mark_failure(&self, index: usize, reason: &str) {
        let count = self.inner.entries.len();
        let Some(entry) = self.inner.entries.get(index) else { return };
        let mut state = entry.health.lock().unwrap_or_else(|e| e.into_inner());
        state.failures = state.failures.saturating_add(1);
        state.total_failures = state.total_failures.saturating_add(1);
        state.last_error = Some(reason.chars().take(200).collect());
        let seconds = 5u64.saturating_mul(1u64 << (state.failures.min(5) - 1).min(5)).min(120);
        state.cooldown_until = Some(Instant::now() + Duration::from_secs(seconds));
        drop(state);
        if count > 1 {
            self.inner
                .cursor
                .store((index + 1) % count, Ordering::Relaxed);
            warn!(
                tag = "proxy",
                "{} failed ({reason}); rotating to the next proxy.",
                entry.label
            );
        } else if self.inner.proxied {
            warn!(tag = "proxy", "{} failed ({reason}).", entry.label);
        }
    }

    pub fn snapshot(&self) -> Vec<ProxyHealth> {
        let now = Instant::now();
        self.inner
            .entries
            .iter()
            .map(|entry| {
                let state = entry.health.lock().unwrap_or_else(|e| e.into_inner());
                ProxyHealth {
                    label: entry.label.clone(),
                    failures: state.failures,
                    successes: state.successes,
                    total_failures: state.total_failures,
                    cooldown_ms: state
                        .cooldown_until
                        .and_then(|until| until.checked_duration_since(now))
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or(0),
                    last_error: state.last_error.clone(),
                }
            })
            .collect()
    }

    /// One-line summary for startup logs or doctor.
    pub fn describe(&self) -> String {
        if self.inner.proxied {
            format!("{} proxy(ies) configured", self.inner.entries.len())
        } else {
            "direct".into()
        }
    }
}

/// Removes username/password from a proxy URL before logging or exposing it.
pub fn sanitize_proxy(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "<invalid proxy url>".into();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string().trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_proxies_fall_back_to_direct_and_sanitize_credentials() {
        let pool = ProxyPool::new(&["not a proxy".into()], Duration::from_secs(5), false);
        assert!(!pool.has_proxies());
        assert_eq!(pool.len(), 1);
        let health = pool.snapshot();
        assert_eq!(health[0].label, "direct");
        assert_eq!(sanitize_proxy("http://user:pass@example.com:8080/"), "http://example.com:8080");
    }

    #[test]
    fn proxies_rotate_after_failures_and_track_health() {
        let pool = ProxyPool::new(
            &["http://127.0.0.1:18080".into(), "http://127.0.0.1:18081".into()],
            Duration::from_secs(5),
            false,
        );
        assert!(pool.has_proxies());
        assert_eq!(pool.len(), 2);
        let order = pool.order();
        pool.mark_failure(order[0], "HTTP 403");
        let snapshot = pool.snapshot();
        assert_eq!(snapshot[order[0]].failures, 1);
        assert_eq!(snapshot[order[0]].total_failures, 1);
        assert!(snapshot[order[0]].cooldown_ms > 0);
        assert_eq!(pool.order()[0], order[1], "cursor should rotate to the next proxy");
        pool.mark_success(order[1]);
        assert_eq!(pool.snapshot()[order[1]].successes, 1);
    }
}
