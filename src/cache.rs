// whimslink/src/cache.rs
//
// Bounded, sharded TTL + LRU caches and the concurrency helpers that keep
// resolution cheap. Every structure here is deliberately dependency free and
// lock scopes are tiny: no lock is ever held across an `.await`.

use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    hash::{Hash, Hasher},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::OnceCell;
use tracing::debug;

/// Sharding keeps contention low without an async lock in the hot path.
const SHARDS: usize = 16;

struct Entry<V> {
    value: V,
    expires_at: Instant,
    seq: u64,
    saved_at_ms: u64,
}

struct Shard<V> {
    entries: HashMap<Arc<str>, Entry<V>>,
    /// Recency order, used to evict the least recently used entry first.
    order: BTreeMap<u64, Arc<str>>,
}

impl<V> Default for Shard<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }
}

/// Hit/miss counters exposed through `/v4/stats`.
#[derive(Debug, Clone, Copy, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub evictions: u64,
}

impl CacheStats {
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

/// A bounded cache with per-entry expiry and LRU eviction.
pub struct TtlCache<V> {
    shards: Vec<Mutex<Shard<V>>>,
    ttl: Duration,
    capacity_per_shard: usize,
    enabled: bool,
    clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(enabled: bool, ttl: Duration, capacity: usize) -> Self {
        let capacity_per_shard = capacity.div_ceil(SHARDS).max(1);
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            ttl,
            capacity_per_shard,
            enabled: enabled && capacity > 0 && ttl > Duration::ZERO,
            clock: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    fn shard(&self, key: &str) -> &Mutex<Shard<V>> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        &self.shards[(hasher.finish() as usize) % SHARDS]
    }

    fn next_seq(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns a clone of the cached value, refreshing its recency and
    /// dropping it when it has expired.
    pub fn get(&self, key: &str) -> Option<V> {
        if !self.enabled {
            return None;
        }
        let seq = self.next_seq();
        let mut shard = self.shard(key).lock().unwrap_or_else(|e| e.into_inner());
        let expired = shard
            .entries
            .get(key)
            .is_none_or(|entry| entry.expires_at <= Instant::now());
        if expired {
            if let Some(entry) = shard.entries.remove(key) {
                shard.order.remove(&entry.seq);
            }
            drop(shard);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        let (value, old_seq) = match shard.entries.get_mut(key) {
            Some(entry) => (entry.value.clone(), std::mem::replace(&mut entry.seq, seq)),
            None => {
                drop(shard);
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        shard.order.remove(&old_seq);
        shard.order.insert(seq, Arc::from(key));
        drop(shard);
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(value)
    }

    pub fn insert(&self, key: Arc<str>, value: V) {
        self.insert_with_time(key, value, now_millis());
    }

    /// Inserts a value together with the wall-clock time it was produced, so a
    /// cache restored from disk keeps the original age of its entries.
    pub fn insert_with_time(&self, key: Arc<str>, value: V, saved_at_ms: u64) {
        if !self.enabled {
            return;
        }
        let age = Duration::from_millis(now_millis().saturating_sub(saved_at_ms));
        if age >= self.ttl {
            return;
        }
        let expires_at = Instant::now() + (self.ttl - age);
        let seq = self.next_seq();

        let mut shard = self.shard(&key).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = shard.entries.remove(&key) {
            shard.order.remove(&old.seq);
        }
        shard.entries.insert(
            key.clone(),
            Entry {
                value,
                expires_at,
                seq,
                saved_at_ms,
            },
        );
        shard.order.insert(seq, key);

        let mut evicted = 0usize;
        while shard.entries.len() > self.capacity_per_shard {
            let Some((_, oldest)) = shard.order.pop_first() else {
                break;
            };
            if shard.entries.remove(&oldest).is_some() {
                evicted += 1;
            }
        }
        drop(shard);
        if evicted > 0 {
            self.evictions.fetch_add(evicted as u64, Ordering::Relaxed);
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn stats(&self) -> CacheStats {
        let mut entries = 0usize;
        for shard in &self.shards {
            entries += shard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .len();
        }
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries,
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    /// Returns live entries with their creation timestamp for persistence.
    pub fn snapshot(&self) -> Vec<(Arc<str>, V, u64)> {
        if !self.enabled {
            return Vec::new();
        }
        let now = Instant::now();
        let mut out = Vec::new();
        for shard in &self.shards {
            let shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            for (key, entry) in &shard.entries {
                if entry.expires_at > now {
                    out.push((key.clone(), entry.value.clone(), entry.saved_at_ms));
                }
            }
        }
        out
    }

    /// Drops expired entries; called by the periodic maintenance task.
    pub fn prune(&self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        for shard in &self.shards {
            let mut shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            let expired: Vec<Arc<str>> = shard
                .entries
                .iter()
                .filter(|(_, entry)| entry.expires_at <= now)
                .map(|(key, _)| key.clone())
                .collect();
            for key in expired {
                if let Some(entry) = shard.entries.remove(&key) {
                    shard.order.remove(&entry.seq);
                }
            }
        }
    }
}

/// Coalesces concurrent misses for the same key into a single in-flight job,
/// so a burst of identical requests only hits the network once.
pub struct SingleFlight<V> {
    cells: Mutex<HashMap<Arc<str>, Arc<OnceCell<V>>>>,
}

impl<V> Default for SingleFlight<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> SingleFlight<V> {
    pub fn new() -> Self {
        Self {
            cells: Mutex::new(HashMap::new()),
        }
    }
}

impl<V: Clone> SingleFlight<V> {
    pub async fn run<F, Fut>(&self, key: Arc<str>, make: F) -> Result<V, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, String>>,
    {
        let cell = {
            let mut cells = self.cells.lock().unwrap_or_else(|e| e.into_inner());
            cells
                .entry(key.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };

        let outcome = cell.get_or_try_init(make).await.cloned();

        // Only the job that still owns the map slot removes it. Waiters keep
        // their Arc and receive the value once the initializer completes.
        {
            let mut cells = self.cells.lock().unwrap_or_else(|e| e.into_inner());
            if cells
                .get(&key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &cell))
            {
                cells.remove(&key);
            }
        }

        outcome
    }
}

/// Minimal circuit breaker used to stop hammering an unavailable upstream.
pub struct CircuitBreaker {
    state: Mutex<BreakerState>,
    threshold: u32,
    cooldown: Duration,
}

#[derive(Default)]
struct BreakerState {
    failures: u32,
    opened_at: Option<Instant>,
    probing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerPermit {
    Allowed,
    /// Allowed as the single half-open probe.
    Probe,
    Open,
}

impl CircuitBreaker {
    pub fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            state: Mutex::new(BreakerState::default()),
            threshold: threshold.max(1),
            cooldown,
        }
    }

    pub fn permit(&self) -> BreakerPermit {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.opened_at {
            None => BreakerPermit::Allowed,
            Some(opened) if opened.elapsed() >= self.cooldown => {
                if state.probing {
                    BreakerPermit::Open
                } else {
                    state.probing = true;
                    BreakerPermit::Probe
                }
            }
            Some(_) => BreakerPermit::Open,
        }
    }

    pub fn record_success(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.failures = 0;
        state.opened_at = None;
        state.probing = false;
    }

    pub fn record_failure(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.probing {
            state.probing = false;
            state.opened_at = Some(Instant::now());
            return;
        }
        state.failures = state.failures.saturating_add(1);
        if state.failures >= self.threshold {
            state.failures = 0;
            state.opened_at = Some(Instant::now());
            debug!(tag = "resolve", "Circuit breaker opened.");
        }
    }

    /// Side-effect-free peek for stats reporting. Must never call `permit()`:
    /// that would claim the single half-open probe and, if the caller never
    /// sends a request, leave `probing` set forever with every other
    /// caller locked out (breaker_open() in /stats did exactly this).
    pub fn is_open(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.opened_at {
            None => false,
            Some(opened) => opened.elapsed() < self.cooldown || state.probing,
        }
    }
}

/// Exponential backoff with jitter, capped at `max_ms`.
pub fn backoff(attempt: usize, base_ms: u64, max_ms: u64) -> Duration {
    let exp = base_ms.saturating_mul(1u64 << attempt.min(6));
    // xorshift keeps the jitter cheap and dependency free.
    let mut x = JITTER.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    JITTER.store(x, Ordering::Relaxed);
    let spread = (exp / 2).max(1);
    let jitter = x % spread;
    Duration::from_millis((exp + jitter).min(max_ms))
}

static JITTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct DiskEntry<T> {
    pub saved_at: u64,
    pub value: T,
}

#[derive(Serialize, serde::Deserialize)]
#[serde(bound(deserialize = "T: serde::Deserialize<'de>"))]
pub struct DiskFile<T> {
    #[serde(default = "disk_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: HashMap<String, DiskEntry<T>>,
}

fn disk_version() -> u32 {
    1
}

/// Loads a JSON disk cache. Corrupt or missing files are simply ignored.
pub fn load_disk<T: DeserializeOwned>(path: &str) -> Option<DiskFile<T>> {
    let data = std::fs::read(path).ok()?;
    match serde_json::from_slice(&data) {
        Ok(file) => Some(file),
        Err(error) => {
            debug!(tag = "cache", "Ignoring unreadable cache {path}: {error}");
            None
        }
    }
}

/// Writes a JSON disk cache atomically (temp file + rename).
pub fn save_disk<T: Serialize + Clone>(
    path: &str,
    entries: &HashMap<String, DiskEntry<T>>,
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let parent = Path::new(path).parent();
    if let Some(parent) = parent.filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create cache directory: {error}"))?;
    }
    let file = DiskFile {
        version: 1,
        entries: entries.clone(),
    };
    let encoded = serde_json::to_vec(&file)
        .map_err(|error| format!("could not serialize the cache: {error}"))?;
    let temp = format!("{path}.tmp");
    std::fs::write(&temp, encoded).map_err(|error| format!("could not write {temp}: {error}"))?;
    std::fs::rename(&temp, path).map_err(|error| format!("could not replace {path}: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn stores_and_expires_entries() {
        let cache: TtlCache<u32> = TtlCache::new(true, Duration::from_millis(30), 8);
        cache.insert(Arc::from("a"), 1);
        assert_eq!(cache.get("a"), Some(1));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(cache.get("a"), None);
        assert!(cache.stats().misses >= 1);
    }

    #[test]
    fn disabled_cache_never_stores() {
        let cache: TtlCache<u32> = TtlCache::new(false, Duration::from_secs(60), 8);
        cache.insert(Arc::from("a"), 1);
        assert_eq!(cache.get("a"), None);
        assert!(cache.snapshot().is_empty());
    }

    #[test]
    fn evicts_least_recently_used_entries() {
        let cache: TtlCache<u32> = TtlCache::new(true, Duration::from_secs(60), 4);
        // One value per shard is guaranteed to fit; second value in a shard evicts.
        for index in 0..512u32 {
            cache.insert(Arc::from(format!("key-{index}")), index);
        }
        let kept = (0..512u32)
            .filter(|index| cache.get(&format!("key-{index}")).is_some())
            .count();
        assert!(kept >= 4, "cache kept {kept} entries");
        assert!(kept <= 512);
        assert!(cache.stats().evictions > 0);
    }

    #[test]
    fn lru_keeps_recently_used_keys() {
        let cache: TtlCache<u32> = TtlCache::new(true, Duration::from_secs(60), 8);
        // All keys land in a single shard only if they hash there; use the
        // cache's own shard calculation via repeated inserts of a known group.
        let mut same_shard = Vec::new();
        let mut target = None;
        for index in 0..4096u32 {
            let key = format!("lru-{index}");
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            key.hash(&mut hasher);
            let shard = (hasher.finish() as usize) % SHARDS;
            match target {
                None => {
                    target = Some(shard);
                    same_shard.push(key);
                }
                Some(expected) if expected == shard && same_shard.len() < 3 => same_shard.push(key),
                _ => {}
            }
            if same_shard.len() == 3 {
                break;
            }
        }
        assert_eq!(same_shard.len(), 3);
        // Capacity per shard is 1 (8 / 16 rounded up), so only the last key stays.
        for (index, key) in same_shard.iter().enumerate() {
            cache.insert(Arc::from(key.as_str()), index as u32);
        }
        assert!(cache.get(&same_shard[2]).is_some());
        assert!(cache.get(&same_shard[0]).is_none());
    }

    #[tokio::test]
    async fn single_flight_runs_once_for_concurrent_callers() {
        let flight: Arc<SingleFlight<u32>> = Arc::new(SingleFlight::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let flight = flight.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                flight
                    .run(Arc::from("same"), || async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Ok(7)
                    })
                    .await
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap(), Ok(7));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_flight_recovers_after_a_cancelled_initializer() {
        let flight: SingleFlight<u32> = SingleFlight::new();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(20),
            flight.run(Arc::from("cancelled"), || async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(1)
            }),
        )
        .await;
        assert!(cancelled.is_err());

        // A later caller must be able to start a fresh initialization.
        let value = flight
            .run(Arc::from("cancelled"), || async { Ok(7) })
            .await
            .unwrap();
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn single_flight_allows_retry_after_failure() {
        let flight: SingleFlight<u32> = SingleFlight::new();
        let first = flight
            .run(Arc::from("k"), || async { Err("boom".to_string()) })
            .await;
        assert!(first.is_err());
        let second = flight.run(Arc::from("k"), || async { Ok(3) }).await;
        assert_eq!(second, Ok(3));
    }

    #[test]
    fn breaker_opens_and_recovers_after_cooldown() {
        let breaker = CircuitBreaker::new(2, Duration::from_millis(40));
        breaker.record_failure();
        assert_eq!(breaker.permit(), BreakerPermit::Allowed);
        breaker.record_failure();
        assert_eq!(breaker.permit(), BreakerPermit::Open);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(breaker.permit(), BreakerPermit::Probe);
        assert_eq!(breaker.permit(), BreakerPermit::Open);
        breaker.record_success();
        assert_eq!(breaker.permit(), BreakerPermit::Allowed);
    }

    #[test]
    fn breaker_is_open_peek_does_not_consume_the_probe() {
        // /stats polls is_open() every few seconds; if that claimed the
        // half-open probe, the breaker would stay locked forever.
        let breaker = CircuitBreaker::new(1, Duration::from_millis(40));
        breaker.record_failure();
        assert!(breaker.is_open());
        std::thread::sleep(Duration::from_millis(60));
        for _ in 0..5 {
            assert!(!breaker.is_open());
        }
        assert_eq!(breaker.permit(), BreakerPermit::Probe);
        breaker.record_failure();
        assert!(breaker.is_open());
    }

    #[test]
    fn disk_round_trip_restores_entries_with_their_age() {
        let path =
            std::env::temp_dir().join(format!("whimslink-cache-test-{}.json", std::process::id()));
        let path = path.to_string_lossy().to_string();
        let mut entries = HashMap::new();
        entries.insert(
            "isrc:ABC".to_string(),
            DiskEntry {
                saved_at: now_millis(),
                value: 42u32,
            },
        );
        save_disk(&path, &entries).unwrap();
        let restored: DiskFile<u32> = load_disk(&path).unwrap();
        assert_eq!(restored.entries["isrc:ABC"].value, 42);

        let cache: TtlCache<u32> = TtlCache::new(true, Duration::from_secs(60), 8);
        for (key, entry) in restored.entries {
            cache.insert_with_time(Arc::from(key.as_str()), entry.value, entry.saved_at);
        }
        assert_eq!(cache.get("isrc:ABC"), Some(42));
        let _ = std::fs::remove_file(&path);
    }
}
