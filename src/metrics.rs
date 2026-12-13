use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::{get_current_pid, ProcessRefreshKind, System};

// 50 ms so the dashboard's fastest refresh interval gets a fresh sample (and
// fresh memory values) on every tick instead of stale 250 ms / 1 s cached ones.
const METRICS_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
const MEMORY_REFRESH_INTERVAL: Duration = Duration::from_millis(50);

pub struct SystemMetrics {
    state: Mutex<MetricsState>,
    pid: sysinfo::Pid,
}

struct MetricsState {
    system: System,
    snapshot: Snapshot,
    last_memory_refresh: Instant,
}

#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub sampled_at_ms: u128,
    pub system_memory_total: u64,
    pub system_memory_used: u64,
    pub system_memory_available: u64,
    pub process_resident_memory: u64,
    pub process_virtual_memory: u64,
    pub cpu_cores: usize,
    pub system_cpu_usage: f32,
    pub process_cpu_usage: f32,
}

impl SystemMetrics {
    pub fn new() -> Result<Arc<Self>, String> {
        let pid = get_current_pid().map_err(|error| {
            format!("Could not determine process ID for system metrics: {error}")
        })?;
        let mut system = System::new();
        system.refresh_memory();
        system.refresh_cpu();
        system.refresh_process_specifics(pid, ProcessRefreshKind::new().with_memory().with_cpu());
        let snapshot = read_snapshot(&system, pid);
        Ok(Arc::new(Self {
            state: Mutex::new(MetricsState {
                system,
                snapshot,
                last_memory_refresh: Instant::now(),
            }),
            pid,
        }))
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .snapshot
    }

    fn refresh(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.last_memory_refresh.elapsed() >= MEMORY_REFRESH_INTERVAL {
            state.system.refresh_memory();
            state.last_memory_refresh = Instant::now();
        }
        state.system.refresh_cpu();
        state.system.refresh_process_specifics(
            self.pid,
            ProcessRefreshKind::new().with_memory().with_cpu(),
        );
        state.snapshot = read_snapshot(&state.system, self.pid);
    }
}

fn read_snapshot(system: &System, pid: sysinfo::Pid) -> Snapshot {
    let process = system.process(pid);
    Snapshot {
        sampled_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or_default(),
        system_memory_total: system.total_memory(),
        system_memory_used: system.used_memory(),
        system_memory_available: system.available_memory(),
        process_resident_memory: process.map(|process| process.memory()).unwrap_or_default(),
        process_virtual_memory: process
            .map(|process| process.virtual_memory())
            .unwrap_or_default(),
        cpu_cores: system.cpus().len(),
        system_cpu_usage: system.global_cpu_info().cpu_usage(),
        process_cpu_usage: process
            .map(|process| process.cpu_usage())
            .unwrap_or_default(),
    }
}

pub async fn monitor(metrics: Arc<SystemMetrics>) {
    let mut ticker = tokio::time::interval(METRICS_REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        metrics.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_host_and_current_process_resources() {
        let metrics = SystemMetrics::new().unwrap();
        metrics.refresh();
        let snapshot = metrics.snapshot();
        assert!(snapshot.cpu_cores > 0);
        assert!(snapshot.system_memory_total > 0);
        assert!(snapshot.process_resident_memory > 0);
    }
}
