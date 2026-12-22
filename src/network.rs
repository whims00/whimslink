use reqwest::Client;
use std::{
    collections::VecDeque,
    net::{IpAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use sysinfo::Networks;
use tracing::{info, warn};

const PROBE_URL: &str = "https://speed.cloudflare.com/__down?bytes=1048576";
const UPLOAD_URL: &str = "https://speed.cloudflare.com/__up";
const UPLOAD_BYTES: usize = 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SPEED_TEST_INTERVAL: Duration = Duration::from_secs(15 * 60);
const NETWORK_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const NETWORK_HISTORY_LIMIT: usize = 60;

#[derive(Clone, Debug)]
pub struct NetworkLogEntry {
    pub timestamp_ms: u128,
    pub download_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub latency_ms: Option<f64>,
    pub rating: &'static str,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct NetworkMetrics {
    entries: Mutex<VecDeque<NetworkLogEntry>>,
}

impl NetworkMetrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn record_success(&self, download_mbps: f64, upload_mbps: f64, latency_ms: f64) {
        self.record(NetworkLogEntry {
            timestamp_ms: unix_timestamp_ms(),
            download_mbps: Some(download_mbps),
            upload_mbps: Some(upload_mbps),
            latency_ms: Some(latency_ms),
            rating: rating(download_mbps),
            error: None,
        });
    }

    pub fn record_error(&self, error: impl Into<String>) {
        self.record(NetworkLogEntry {
            timestamp_ms: unix_timestamp_ms(),
            download_mbps: None,
            upload_mbps: None,
            latency_ms: None,
            rating: "unavailable",
            error: Some(error.into()),
        });
    }

    fn record(&self, entry: NetworkLogEntry) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.push_back(entry);
        while entries.len() > NETWORK_HISTORY_LIMIT {
            entries.pop_front();
        }
    }

    pub fn snapshot(&self) -> Vec<NetworkLogEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct NetworkTrafficEntry {
    pub timestamp_ms: u128,
    pub download_mbps: f64,
    pub upload_mbps: f64,
}

#[derive(Default)]
pub struct NetworkTrafficMetrics {
    entries: Mutex<VecDeque<NetworkTrafficEntry>>,
}

impl NetworkTrafficMetrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn record(&self, download_mbps: f64, upload_mbps: f64) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.push_back(NetworkTrafficEntry {
            timestamp_ms: unix_timestamp_ms(),
            download_mbps,
            upload_mbps,
        });
        while entries.len() > NETWORK_HISTORY_LIMIT {
            entries.pop_front();
        }
    }

    pub fn snapshot(&self) -> Vec<NetworkTrafficEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

fn unix_timestamp_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// True for an address a remote client could actually dial: not loopback,
/// private (RFC1918/CGNAT/ULA), link-local, multicast or unspecified.
/// (`IpAddr::is_global` is still unstable, hence the manual range checks.)
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !v4.is_unspecified()
                && !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && a != 0
                // 100.64.0.0/10: shared/CGNAT space, not reachable from outside.
                && !(a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            !v6.is_unspecified()
                && !v6.is_loopback()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
                && !v6.is_multicast()
        }
    }
}

fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    }
}

/// Normalises a user-supplied public host (config/env) for display in a URL:
/// drops any scheme, path and port (the configured server port is appended
/// by the caller) and brackets bare IPv6 literals.
pub fn format_url_host(raw: &str) -> String {
    let mut host = raw.trim();
    if let Some(rest) = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
    {
        host = rest;
    }
    host = host.split('/').next().unwrap_or(host).trim();
    if host.starts_with('[') {
        // Bracketed IPv6, possibly with a :port suffix.
        let end = host.find(']').map(|i| i + 1).unwrap_or(host.len());
        return host[..end].to_string();
    }
    if host.parse::<IpAddr>().is_ok() {
        return match host.parse::<IpAddr>().unwrap() {
            IpAddr::V6(v6) => format!("[{}]", v6),
            IpAddr::V4(v4) => v4.to_string(),
        };
    }
    // Hostname (or IPv4) with an optional :port suffix.
    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            name.to_string()
        }
        _ => host.to_string(),
    }
}

/// The (kind, url-host) pairs printed at startup.
///
/// On a wildcard bind the point of the log lines is a link someone *else* can
/// use, so a public address always wins and loopback/LAN are only fallbacks
/// when no public address can be determined (e.g. a laptop on a home LAN).
/// An explicit `public_override` beats everything: on Pterodactyl/NAT hosts
/// the VPS address often isn't visible from inside the container at all.
pub fn advertised_hosts(
    bind_host: &str,
    public_override: &str,
    detected_public: Option<IpAddr>,
) -> Vec<(&'static str, String)> {
    let public_override = public_override.trim();
    if !public_override.is_empty() {
        return vec![("public", format_url_host(public_override))];
    }
    match bind_host {
        "0.0.0.0" | "::" => {
            let ipv6 = bind_host == "::";
            let local = outbound_local_ip(ipv6).filter(|ip| !ip.is_loopback());
            let public = detected_public
                .filter(|ip| is_public_ip(*ip) && ip.is_ipv6() == ipv6)
                .or_else(|| local.filter(|ip| is_public_ip(*ip)));
            if let Some(ip) = public {
                return vec![("public", url_host(ip))];
            }
            let mut hosts = vec![("local", url_host(if ipv6 {
                IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            } else {
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            }))];
            if let Some(ip) = local {
                hosts.push(("LAN", url_host(ip)));
            }
            hosts
        }
        host => vec![("configured", format_url_host(host))],
    }
}

/// Best-effort public (egress) IP lookup, used only for the startup log
/// lines when no override/global interface address is available — the
/// common case behind NAT/Pterodactyl, where the container's own address
/// is private and useless to anyone connecting from outside. Never blocks
/// startup for long and never fails startup: `None` just means "unknown".
pub async fn public_ip() -> Option<IpAddr> {
    public_ip_cached(false).await
}

/// Same as `public_ip`, optionally bypassing the cache (used by `doctor`).
pub async fn public_ip_cached(refresh: bool) -> Option<IpAddr> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(Option<IpAddr>, Instant)>>> =
        std::sync::OnceLock::new();
    let ttl = std::env::var("WHIMSLINK_PUBLIC_IP_TTL_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(3600);
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if !refresh {
        if let Some((ip, at)) = *cache.lock().unwrap_or_else(|e| e.into_inner()) {
            if at.elapsed() < Duration::from_secs(ttl.max(1)) {
                return ip;
            }
        }
    }
    let client = crate::http::client(Duration::from_secs(2), false);
    let mut found = None;
    // Cloudflare's trace endpoint replies with `ip=<addr>` among other lines.
    if let Ok(resp) = client.get("https://www.cloudflare.com/cdn-cgi/trace").send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.text().await {
                found = parse_cloudflare_trace_ip(&body);
            }
        }
    }
    if found.is_none() {
        // Fallback echo service (IPv4 only, plain-text reply).
        if let Ok(resp) = client.get("https://api.ipify.org").send().await {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    found = body.trim().parse::<IpAddr>().ok().filter(|ip| is_public_ip(*ip));
                }
            }
        }
    }
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((found, Instant::now()));
    found
}

fn parse_cloudflare_trace_ip(body: &str) -> Option<IpAddr> {
    body.lines()
        .find_map(|line| line.strip_prefix("ip="))
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
        .filter(|ip| is_public_ip(*ip))
}

pub fn outbound_local_ip(ipv6: bool) -> Option<IpAddr> {
    let (bind_address, target_address) = if ipv6 {
        ("[::]:0", "[2606:4700:4700::1111]:53")
    } else {
        ("0.0.0.0:0", "1.1.1.1:53")
    };
    let socket = UdpSocket::bind(bind_address).ok()?;
    socket.connect(target_address).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

#[allow(dead_code)]
pub async fn monitor_speed() {
    monitor_speed_with_metrics(NetworkMetrics::new()).await
}

pub async fn monitor_speed_with_metrics(metrics: Arc<NetworkMetrics>) {
    loop {
        match probe_cloudflare().await {
            Ok((download_mbps, upload_mbps, latency_ms)) => {
                metrics.record_success(download_mbps, upload_mbps, latency_ms);
                info!(
                    tag = "network",
                    download_mbps,
                    upload_mbps,
                    latency_ms,
                    rating = rating(download_mbps),
                    ""
                );
            }
            Err(error) => {
                metrics.record_error(&error);
                warn!(
                    tag = "network",
                    "Internet speed probe unavailable: {error}."
                );
            }
        }

        tokio::time::sleep(SPEED_TEST_INTERVAL).await;
    }
}

pub async fn monitor_traffic(metrics: Arc<NetworkTrafficMetrics>) {
    let mut networks = Networks::new_with_refreshed_list();
    let mut ticker = tokio::time::interval(NETWORK_REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut previous_sample = Instant::now();
    loop {
        ticker.tick().await;
        networks.refresh();
        let elapsed_seconds = previous_sample.elapsed().as_secs_f64().max(0.001);
        previous_sample = Instant::now();

        let (received, transmitted) = networks
            .iter()
            .filter(|(name, _)| name.as_str() != "lo" && name.as_str() != "lo0")
            .fold((0u64, 0u64), |(received, transmitted), (_, network)| {
                (
                    received.saturating_add(network.received()),
                    transmitted.saturating_add(network.transmitted()),
                )
            });
        let to_mbps = |bytes: u64| bytes as f64 * 8.0 / elapsed_seconds / 1_000_000.0;
        metrics.record(to_mbps(received), to_mbps(transmitted));
    }
}

async fn probe_cloudflare() -> Result<(f64, f64, f64), String> {
    let client = crate::http::client(PROBE_TIMEOUT, true);

    let mut last_error = String::new();
    for attempt in 0..2 {
        match probe_cloudflare_once(&client).await {
            Ok(result) => return Ok(result),
            Err(error) => last_error = error,
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    Err(format!(
        "both Cloudflare probe attempts failed; last error: {last_error}"
    ))
}

async fn probe_cloudflare_once(client: &Client) -> Result<(f64, f64, f64), String> {
    let started = Instant::now();
    let response = client
        .get(PROBE_URL)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|error| format!("Cloudflare request failed: {error}"))?;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    if !response.status().is_success() {
        return Err(format!("Cloudflare returned HTTP {}", response.status()));
    }

    let download_started = Instant::now();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("could not read Cloudflare response: {error}"))?;
    if bytes.is_empty() {
        return Err("Cloudflare returned an empty response".into());
    }

    let seconds = download_started.elapsed().as_secs_f64().max(0.001);
    let download_mbps = bytes.len() as f64 * 8.0 / seconds / 1_000_000.0;

    let upload_started = Instant::now();
    let upload_payload = vec![0u8; UPLOAD_BYTES];
    let upload_response = client
        .post(UPLOAD_URL)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(upload_payload)
        .send()
        .await
        .map_err(|error| format!("Cloudflare upload failed: {error}"))?;
    let upload_seconds = upload_started.elapsed().as_secs_f64().max(0.001);
    if !upload_response.status().is_success() {
        return Err(format!(
            "Cloudflare upload returned HTTP {}",
            upload_response.status()
        ));
    }
    let upload_mbps = UPLOAD_BYTES as f64 * 8.0 / upload_seconds / 1_000_000.0;

    Ok((download_mbps, upload_mbps, latency_ms))
}

fn rating(download_mbps: f64) -> &'static str {
    match download_mbps {
        speed if speed >= 1000.0 => "godlike",
        speed if speed >= 500.0 => "legendary",
        speed if speed >= 300.0 => "elite",
        speed if speed >= 250.0 => "exceptional",
        speed if speed >= 100.0 => "excellent",
        speed if speed >= 25.0 => "great",
        speed if speed >= 5.0 => "good",
        speed if speed >= 1.0 => "fair",
        _ => "degraded",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_public_and_private_addresses() {
        let public = |s: &str| is_public_ip(s.parse().unwrap());
        assert!(public("203.0.113.10"));
        assert!(public("2606:4700:4700::1111"));
        assert!(!public("127.0.0.1"));
        assert!(!public("192.168.1.5"));
        assert!(!public("10.0.0.5"));
        assert!(!public("172.17.0.2")); // typical container/Docker address
        assert!(!public("100.64.1.1")); // CGNAT
        assert!(!public("169.254.1.1"));
        assert!(!public("::1"));
        assert!(!public("fd00::1"));
        assert!(!public("fe80::1"));
    }

    #[test]
    fn formats_user_supplied_public_hosts_for_urls() {
        assert_eq!(format_url_host("203.0.113.10"), "203.0.113.10");
        assert_eq!(format_url_host("node.example.com"), "node.example.com");
        assert_eq!(format_url_host("http://node.example.com:2333/"), "node.example.com");
        assert_eq!(format_url_host("node.example.com:2333"), "node.example.com");
        assert_eq!(format_url_host("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(format_url_host("[2001:db8::1]:2333"), "[2001:db8::1]");
    }

    #[test]
    fn parses_cloudflare_trace_ip() {
        let body = "fl=123\nh=www.cloudflare.com\nip=203.0.113.10\nloc=AU\n";
        assert_eq!(
            parse_cloudflare_trace_ip(body),
            Some("203.0.113.10".parse().unwrap())
        );
        assert_eq!(parse_cloudflare_trace_ip("ip=192.168.1.5\n"), None);
        assert_eq!(parse_cloudflare_trace_ip("no ip here"), None);
    }

    #[test]
    fn advertised_hosts_prefer_an_explicit_public_host() {
        assert_eq!(
            advertised_hosts("0.0.0.0", "vps.example.com", None),
            vec![("public", "vps.example.com".to_string())]
        );
        // A specific bind host is shown as configured, unbracketed IPv6 aside.
        assert_eq!(
            advertised_hosts("2001:db8::5", "", None),
            vec![("configured", "[2001:db8::5]".to_string())]
        );
    }

    #[test]
    fn rates_download_speed_at_each_threshold() {
        assert_eq!(rating(0.99), "degraded");
        assert_eq!(rating(1.0), "fair");
        assert_eq!(rating(5.0), "good");
        assert_eq!(rating(25.0), "great");
        assert_eq!(rating(99.99), "great");
        assert_eq!(rating(100.0), "excellent");
        assert_eq!(rating(249.99), "excellent");
        assert_eq!(rating(250.0), "exceptional");
        assert_eq!(rating(299.99), "exceptional");
        assert_eq!(rating(300.0), "elite");
        assert_eq!(rating(499.99), "elite");
        assert_eq!(rating(500.0), "legendary");
        assert_eq!(rating(999.99), "legendary");
        assert_eq!(rating(1000.0), "godlike");
    }

    #[test]
    fn keeps_successful_and_failed_network_probe_logs() {
        let metrics = NetworkMetrics::new();
        metrics.record_success(42.5, 12.3, 18.0);
        metrics.record_error("probe timed out");

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].download_mbps, Some(42.5));
        assert_eq!(snapshot[0].upload_mbps, Some(12.3));
        assert_eq!(snapshot[0].rating, "great");
        assert_eq!(snapshot[1].rating, "unavailable");
        assert_eq!(snapshot[1].error.as_deref(), Some("probe timed out"));
    }

    #[test]
    fn keeps_only_the_most_recent_live_traffic_samples() {
        let metrics = NetworkTrafficMetrics::new();
        for sample in 0..NETWORK_HISTORY_LIMIT + 1 {
            metrics.record(sample as f64, (sample * 2) as f64);
        }

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.len(), NETWORK_HISTORY_LIMIT);
        assert_eq!(snapshot[0].download_mbps, 1.0);
        assert_eq!(snapshot[0].upload_mbps, 2.0);
        assert_eq!(
            snapshot.last().unwrap().download_mbps,
            NETWORK_HISTORY_LIMIT as f64
        );
    }
}
