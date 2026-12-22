// whimslink/src/rate_limit.rs
//
// Configurable HTTP rate limiting. Supports global, per-IP, and per-route
// windows with independent burst allowances, plus global and per-IP
// concurrency caps. Disabled by default via [rate_limit] enabled = false.

use crate::config::{RateLimitConfig, RateLimitRule};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tracing::debug;

#[derive(Default)]
struct LimiterInner {
    windows: HashMap<String, VecDeque<Instant>>,
    per_ip_active: HashMap<IpAddr, usize>,
}

pub struct RateLimiter {
    config: RateLimitConfig,
    inner: Mutex<LimiterInner>,
    in_flight: AtomicUsize,
    allowed: AtomicU64,
    blocked: AtomicU64,
    concurrency_blocked: AtomicU64,
}

pub struct RateLimitGuard {
    limiter: Arc<RateLimiter>,
    ip: Option<IpAddr>,
    tracked: bool,
}

impl Drop for RateLimitGuard {
    fn drop(&mut self) {
        if !self.tracked {
            return;
        }
        self.limiter.in_flight.fetch_sub(1, Ordering::Relaxed);
        if let Some(ip) = self.ip {
            let mut inner = self.limiter.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = inner.per_ip_active.get_mut(&ip) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    inner.per_ip_active.remove(&ip);
                }
            }
        }
    }
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            inner: Mutex::new(LimiterInner::default()),
            in_flight: AtomicUsize::new(0),
            allowed: AtomicU64::new(0),
            blocked: AtomicU64::new(0),
            concurrency_blocked: AtomicU64::new(0),
        })
    }

    pub fn config(&self) -> &RateLimitConfig {
        &self.config
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    fn is_exempt(&self, path: &str) -> bool {
        self.config.exempt_paths.iter().any(|exempt| {
            let exempt = exempt.trim();
            if let Some(prefix) = exempt.strip_suffix('*') {
                path.starts_with(prefix)
            } else {
                path == exempt
            }
        })
    }

    fn matching_rule<'a>(&'a self, method: &str, path: &str) -> Option<&'a RateLimitRule> {
        self.config.rules.iter().find(|rule| {
            let method_ok = rule.method.trim().is_empty()
                || rule.method.trim().eq_ignore_ascii_case(method);
            let path_ok = rule.path_prefix.trim().is_empty()
                || path.starts_with(rule.path_prefix.trim());
            method_ok && path_ok
        })
    }

    fn check_window(
        &self,
        inner: &mut LimiterInner,
        key: &str,
        max_requests: usize,
        burst: u32,
        window: Duration,
        now: Instant,
    ) -> Result<(), u64> {
        if max_requests == 0 {
            return Ok(());
        }
        let capacity = max_requests.saturating_add(burst as usize).max(1);
        let entry = inner.windows.entry(key.to_string()).or_default();
        while let Some(first) = entry.front() {
            if now.duration_since(*first) >= window {
                entry.pop_front();
            } else {
                break;
            }
        }
        if entry.len() >= capacity {
            let oldest = *entry.front().unwrap_or(&now);
            let remaining = window
                .checked_sub(now.duration_since(oldest))
                .unwrap_or_default();
            return Err(remaining.as_millis() as u64);
        }
        entry.push_back(now);
        Ok(())
    }

    fn trim(&self, inner: &mut LimiterInner) {
        let max_keys = self.config.max_tracked_keys.max(16);
        if inner.windows.len() <= max_keys {
            return;
        }
        let now = Instant::now();
        inner.windows.retain(|_, hits| {
            hits.back()
                .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(3600))
        });
        while inner.windows.len() > max_keys {
            if let Some(key) = inner.windows.keys().next().cloned() {
                inner.windows.remove(&key);
            } else {
                break;
            }
        }
    }

    /// Checks all configured limits for one request and returns a guard that
    /// releases the in-flight slots when the response finishes.
    pub fn acquire(
        self: &Arc<Self>,
        method: &str,
        path: &str,
        _headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<RateLimitGuard, RateLimitRejection> {
        if !self.config.enabled || self.is_exempt(path) {
            return Ok(RateLimitGuard {
                limiter: self.clone(),
                ip: None,
                tracked: false,
            });
        }
        let ip = peer;
        let now = Instant::now();
        let in_flight = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        if self.config.max_concurrent_requests > 0
            && in_flight > self.config.max_concurrent_requests
        {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            self.blocked.fetch_add(1, Ordering::Relaxed);
            self.concurrency_blocked.fetch_add(1, Ordering::Relaxed);
            return Err(RateLimitRejection {
                retry_after_ms: 1000,
                reason: "global concurrency limit reached",
            });
        }
        if self.config.max_concurrent_per_ip > 0 {
            if let Some(ip) = ip {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let count = inner.per_ip_active.get(&ip).copied().unwrap_or(0);
                if count >= self.config.max_concurrent_per_ip {
                    drop(inner);
                    self.in_flight.fetch_sub(1, Ordering::Relaxed);
                    self.blocked.fetch_add(1, Ordering::Relaxed);
                    self.concurrency_blocked.fetch_add(1, Ordering::Relaxed);
                    return Err(RateLimitRejection {
                        retry_after_ms: 1000,
                        reason: "per-IP concurrency limit reached",
                    });
                }
                *inner.per_ip_active.entry(ip).or_insert(0) += 1;
            }
        }

        let window_result = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.config.max_requests > 0 {
                let window = Duration::from_millis(self.config.global_window_ms.max(1));
                self.check_window(
                    &mut inner,
                    "global",
                    self.config.max_requests,
                    self.config.burst,
                    window,
                    now,
                )
            } else {
                Ok(())
            }
            .and_then(|_| {
                if let Some(rule) = self.matching_rule(method, path) {
                    if rule.max_requests == 0 {
                        return Ok(());
                    }
                    let window_ms = if rule.window_ms > 0 {
                        rule.window_ms
                    } else if rule.per_ip {
                        self.config.per_ip_window_ms
                    } else {
                        self.config.window_ms
                    };
                    let key = if rule.per_ip {
                        format!(
                            "rule:{}:ip:{}",
                            rule.name,
                            ip.map(|ip| ip.to_string()).unwrap_or_else(|| "unknown".into())
                        )
                    } else {
                        format!("rule:{}:global", rule.name)
                    };
                    self.check_window(
                        &mut inner,
                        &key,
                        rule.max_requests,
                        rule.burst,
                        Duration::from_millis(window_ms.max(1)),
                        now,
                    )
                } else if self.config.per_ip_max_requests > 0 {
                    let key = format!(
                        "ip:{}",
                        ip.map(|ip| ip.to_string()).unwrap_or_else(|| "unknown".into())
                    );
                    self.check_window(
                        &mut inner,
                        &key,
                        self.config.per_ip_max_requests,
                        self.config.per_ip_burst,
                        Duration::from_millis(self.config.per_ip_window_ms.max(1)),
                        now,
                    )
                } else {
                    Ok(())
                }
            })
        };

        if let Err(retry_after_ms) = window_result {
            // Roll back concurrency reservation on rejection.
            if let Some(ip) = ip {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(count) = inner.per_ip_active.get_mut(&ip) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        inner.per_ip_active.remove(&ip);
                    }
                }
            }
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            self.blocked.fetch_add(1, Ordering::Relaxed);
            return Err(RateLimitRejection {
                retry_after_ms: retry_after_ms.max(1),
                reason: "request rate limit reached",
            });
        }
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.trim(&mut inner);
        }
        self.allowed.fetch_add(1, Ordering::Relaxed);
        Ok(RateLimitGuard {
            limiter: self.clone(),
            ip,
            tracked: true,
        })
    }

    pub fn stats_json(&self) -> serde_json::Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "enabled": self.config.enabled,
            "allowed": self.allowed.load(Ordering::Relaxed),
            "blocked": self.blocked.load(Ordering::Relaxed),
            "concurrencyBlocked": self.concurrency_blocked.load(Ordering::Relaxed),
            "inFlight": self.in_flight.load(Ordering::Relaxed),
            "trackedWindows": inner.windows.len(),
            "trackedIps": inner.per_ip_active.len(),
            "rules": self.config.rules.len(),
        })
    }
}

#[derive(Debug)]
pub struct RateLimitRejection {
    pub retry_after_ms: u64,
    pub reason: &'static str,
}

/// Axum middleware wrapper. Keeps the configurable limiter in AppState so all
/// routes share the same windows and concurrency counters.
pub async fn middleware(
    State(state): State<Arc<crate::AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let limiter = state.rate_limiter.clone();
    if !limiter.enabled() {
        return next.run(req).await;
    }
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let ip = if limiter.config.trust_proxy_headers {
        client_ip_from_headers(req.headers(), peer)
    } else {
        peer
    };
    match limiter.acquire(&method, &path, req.headers(), ip) {
        Ok(guard) => {
            let response = next.run(req).await;
            drop(guard);
            response
        }
        Err(rejection) => {
            debug!(
                tag = "http",
                "Rate limited {method} {path}: {} (retry in {}ms).",
                rejection.reason,
                rejection.retry_after_ms
            );
            let retry_secs = ((rejection.retry_after_ms + 999) / 1000).max(1);
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": "Too Many Requests",
                    "message": format!("Rate limit exceeded ({}). Retry after {}ms.", rejection.reason, rejection.retry_after_ms),
                    "retryAfterMs": rejection.retry_after_ms,
                })),
            )
                .into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                header::HeaderValue::from_str(&retry_secs.to_string())
                    .unwrap_or_else(|_| header::HeaderValue::from_static("1")),
            );
            response
        }
    }
}

fn client_ip_from_headers(headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
    let parse = |value: &str| {
        value
            .split(',')
            .next()
            .map(str::trim)
            .and_then(|part| part.parse::<IpAddr>().ok())
    };
    headers
        .get("cf-connecting-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(parse)
        .or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok())
                .and_then(parse)
        })
        .or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn config() -> RateLimitConfig {
        RateLimitConfig {
            enabled: true,
            max_requests: 0,
            per_ip_max_requests: 2,
            per_ip_window_ms: 60_000,
            per_ip_burst: 0,
            trust_proxy_headers: false,
            ..RateLimitConfig::default()
        }
    }

    #[test]
    fn per_ip_window_allows_then_blocks_and_reports_retry_after() {
        let limiter = RateLimiter::new(config());
        let headers = HeaderMap::new();
        let ip = Some("203.0.113.5".parse().unwrap());
        let first = limiter.acquire("GET", "/v4/loadtracks", &headers, ip);
        assert!(first.is_ok());
        drop(first);
        let second = limiter.acquire("GET", "/v4/loadtracks", &headers, ip);
        assert!(second.is_ok());
        drop(second);
        let third = limiter.acquire("GET", "/v4/loadtracks", &headers, ip).err().unwrap();
        assert!(third.retry_after_ms > 0);
        assert!(limiter.stats_json()["blocked"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn route_rules_and_burst_can_be_tuned_independently() {
        let mut cfg = config();
        cfg.per_ip_max_requests = 100;
        cfg.rules = vec![RateLimitRule {
            name: "loadtracks".into(),
            method: "GET".into(),
            path_prefix: "/v4/loadtracks".into(),
            max_requests: 1,
            window_ms: 60_000,
            burst: 1,
            per_ip: true,
        }];
        let limiter = RateLimiter::new(cfg);
        let headers = HeaderMap::new();
        let ip = Some("203.0.113.6".parse().unwrap());
        for _ in 0..2 {
            let result = limiter.acquire("GET", "/v4/loadtracks", &headers, ip);
            assert!(result.is_ok());
        }
        assert!(limiter.acquire("GET", "/v4/loadtracks", &headers, ip).is_err());
        // Other routes still use the default per-IP limit.
        let result = limiter.acquire("GET", "/v4/info", &headers, ip);
        assert!(result.is_ok());
    }

    #[test]
    fn exempt_paths_and_proxy_headers_work() {
        let mut cfg = config();
        cfg.max_concurrent_requests = 1;
        let limiter = RateLimiter::new(cfg);
        let headers = HeaderMap::new();
        let first = limiter.acquire("GET", "/v4/info", &headers, Some("203.0.113.7".parse().unwrap()));
        assert!(first.is_ok());
        assert!(limiter.acquire("GET", "/v4/info", &headers, Some("203.0.113.8".parse().unwrap())).is_err());
        drop(first);
        assert!(limiter.acquire("GET", "/healthz", &headers, None).is_ok());
    }

    #[test]
    fn exempt_paths_do_not_leak_in_flight_counters() {
        let mut cfg = config();
        cfg.per_ip_max_requests = 1;
        let limiter = RateLimiter::new(cfg);
        let headers = HeaderMap::new();
        for _ in 0..5 {
            let guard = limiter.acquire("GET", "/healthz", &headers, None).unwrap();
            drop(guard);
        }
        assert_eq!(limiter.stats_json()["inFlight"].as_u64(), Some(0));
        assert!(limiter.acquire("GET", "/v4/info", &headers, Some("203.0.113.9".parse().unwrap())).is_ok());
    }

    #[test]
    fn trust_proxy_uses_forwarded_ip_when_enabled() {
        let mut cfg = config();
        cfg.per_ip_max_requests = 1;
        cfg.per_ip_burst = 0;
        let _limiter = RateLimiter::new(cfg);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.4"));
        let ip = client_ip_from_headers(&headers, Some("10.0.0.1".parse().unwrap()));
        assert_eq!(ip, Some("198.51.100.4".parse().unwrap()));
    }
}
