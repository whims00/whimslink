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
    let client = Client::builder()
        .timeout(PROBE_TIMEOUT)
        .http1_only()
        .build()
        .map_err(|error| format!("could not create probe client: {error}"))?;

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
