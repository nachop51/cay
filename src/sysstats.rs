use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

/// Snapshot of current system load. Values are 0.0–1.0; `gpu` is `None`
/// when no AMD `gpu_busy_percent` sysfs file was discovered at startup.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub cpu: f32,
    pub ram: f32,
    pub gpu: Option<f32>,
}

/// CPU and GPU need state across reads (CPU diffs `/proc/stat` snapshots;
/// GPU caches the resolved sysfs path so we don't re-glob every tick).
pub struct StatsReader {
    last_cpu: Cell<Option<CpuSample>>,
    gpu_path: Option<PathBuf>,
}

#[derive(Clone, Copy)]
struct CpuSample {
    idle: u64,
    total: u64,
}

impl StatsReader {
    pub fn new() -> Self {
        Self {
            last_cpu: Cell::new(None),
            gpu_path: discover_gpu_sysfs(),
        }
    }

    /// Whether a usable GPU sysfs entry was discovered at startup.
    pub fn has_gpu(&self) -> bool {
        self.gpu_path.is_some()
    }

    /// Sample current stats. Cheap (few small file reads). The first CPU
    /// read returns 0% busy since we have no prior sample to diff against;
    /// the second call onward returns real values.
    pub fn sample(&self) -> Stats {
        Stats {
            cpu: self.read_cpu(),
            ram: read_ram(),
            gpu: self.read_gpu(),
        }
    }

    fn read_cpu(&self) -> f32 {
        let Some(current) = read_cpu_sample() else {
            return 0.0;
        };
        let prev = self.last_cpu.get();
        self.last_cpu.set(Some(current));
        let Some(prev) = prev else {
            return 0.0;
        };
        let total_d = current.total.saturating_sub(prev.total);
        let idle_d = current.idle.saturating_sub(prev.idle);
        if total_d == 0 {
            return 0.0;
        }
        let busy = (total_d - idle_d.min(total_d)) as f32 / total_d as f32;
        busy.clamp(0.0, 1.0)
    }

    fn read_gpu(&self) -> Option<f32> {
        let path = self.gpu_path.as_ref()?;
        let raw = fs::read_to_string(path).ok()?;
        let pct: f32 = raw.trim().parse().ok()?;
        Some((pct / 100.0).clamp(0.0, 1.0))
    }
}

fn read_cpu_sample() -> Option<CpuSample> {
    let raw = fs::read_to_string("/proc/stat").ok()?;
    let line = raw.lines().next()?;
    // Format: "cpu  user nice system idle iowait irq softirq steal guest guest_nice"
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let fields: Vec<u64> = parts.filter_map(|s| s.parse().ok()).collect();
    if fields.len() < 4 {
        return None;
    }
    let idle = fields[3] + fields.get(4).copied().unwrap_or(0); // idle + iowait
    let total: u64 = fields.iter().sum();
    Some(CpuSample { idle, total })
}

fn read_ram() -> f32 {
    let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
        return 0.0;
    };
    let mut total: Option<u64> = None;
    let mut avail: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = parse_kb(rest);
        }
        if total.is_some() && avail.is_some() {
            break;
        }
    }
    let (Some(total), Some(avail)) = (total, avail) else {
        return 0.0;
    };
    if total == 0 {
        return 0.0;
    }
    let used = total.saturating_sub(avail);
    (used as f32 / total as f32).clamp(0.0, 1.0)
}

fn parse_kb(s: &str) -> Option<u64> {
    s.trim()
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
}

/// Walk `/sys/class/drm/card*/device/gpu_busy_percent` and return the
/// first readable path. AMD's amdgpu driver exposes this file once per
/// card; Intel/NVIDIA generally do not, so users without it just lose
/// the GPU bar.
fn discover_gpu_sysfs() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("card") {
            continue;
        }
        // Skip render-only nodes ("card0-DP-1" etc.) — we want the card
        // root, which has the device/ subdir.
        if name.contains('-') {
            continue;
        }
        let candidate = entry.path().join("device").join("gpu_busy_percent");
        if candidate.exists() && fs::read_to_string(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}
