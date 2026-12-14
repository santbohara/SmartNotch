//! CPU, memory, GPU, network and battery numbers from `/proc` and `/sys`. Sampled only while the
//! System tab is on screen.

use super::{busiest_adapter, cpu_percent, Stats};
use crate::power::Power;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

fn text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

#[derive(Default)]
struct Battery {
    pct: Option<u8>,
    charging: bool,
    on_ac: bool,
    secs_left: Option<u32>,
}

fn read_battery() -> Battery {
    read_supplies(Path::new("/sys/class/power_supply"))
}

fn read_supplies(root: &Path) -> Battery {
    let mut out = Battery::default();
    let (mut mains, mut other): (Option<bool>, Option<bool>) = (None, None);
    let mut batteries: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let dir = entry.path();
        // Mice and headsets report their own batteries with scope "Device".
        if text(&dir.join("scope")).as_deref() == Some("Device") {
            continue;
        }
        match text(&dir.join("type")).as_deref() {
            Some("Battery") => batteries.push(dir),
            Some(kind) => {
                if let Some(online) = text(&dir.join("online")) {
                    let online = online != "0";
                    let slot = if kind == "Mains" { &mut mains } else { &mut other };
                    *slot = Some(slot.unwrap_or(false) || online);
                }
            }
            None => {}
        }
    }
    batteries.sort();
    if let Some(dir) = batteries.first() {
        let number = |name: &str| text(&dir.join(name))?.parse::<u64>().ok();
        out.pct = number("capacity").map(|v| v.min(100) as u8);
        let status = text(&dir.join("status")).unwrap_or_default();
        out.charging = status == "Charging";
        if status == "Discharging" {
            // Energy in µWh and power in µW, or charge in µAh and current in µA.
            let left = number("energy_now").zip(number("power_now")).or_else(|| number("charge_now").zip(number("current_now")));
            out.secs_left = left.filter(|l| l.1 > 0).map(|(have, rate)| (have * 3600 / rate).min(u32::MAX as u64) as u32);
        }
        // A port or two may claim to be offline while the adapter is there.
        out.on_ac = mains.or(other).unwrap_or(status != "Discharging");
    } else {
        out.on_ac = true;
    }
    out
}

/// One cheap read of the power state (used by the battery / charger alerts).
pub fn power_now() -> Power {
    let b = read_battery();
    Power { pct: b.pct, on_ac: b.on_ac, charging: b.charging }
}

/// (idle, total) from the first line of `/proc/stat`.
fn cpu_ticks(stat: &str) -> Option<(u64, u64)> {
    let fields: Vec<u64> =
        stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().take(8).filter_map(|v| v.parse().ok()).collect();
    if fields.len() < 5 {
        return None;
    }
    Some((fields[3] + fields[4], fields.iter().sum()))
}

/// (total, used) kilobytes.
fn memory(info: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| info.lines().find_map(|l| l.strip_prefix(key))?.split_whitespace().next()?.parse::<u64>().ok();
    let total = kb("MemTotal:")?;
    Some((total, total.saturating_sub(kb("MemAvailable:")?)))
}

/// Bytes (received, sent) per interface.
fn net_counters(dev: &str) -> HashMap<String, (u64, u64)> {
    dev.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let v: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
            (name.trim() != "lo" && v.len() >= 9).then(|| (name.trim().to_string(), (v[0], v[8])))
        })
        .collect()
}

enum Gpu {
    /// AMD (and some others): a percentage in sysfs.
    Sysfs(Vec<PathBuf>),
    /// NVIDIA's driver only answers through `nvidia-smi`, which is slow: asked from a thread.
    Nvidia(Arc<AtomicU32>),
    None,
}

fn find_gpu() -> Gpu {
    let cards: Vec<PathBuf> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("device/gpu_busy_percent"))
        .filter(|p| p.is_file())
        .collect();
    if !cards.is_empty() {
        Gpu::Sysfs(cards)
    } else if Path::new("/proc/driver/nvidia").exists() && crate::win::in_path("nvidia-smi").is_some() {
        Gpu::Nvidia(Arc::new(AtomicU32::new(u32::MAX)))
    } else {
        Gpu::None
    }
}

fn ask_nvidia(out: Arc<AtomicU32>) {
    let _ = std::thread::Builder::new().name("nvidia-smi".into()).stack_size(128 * 1024).spawn(move || {
        let answer = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
            .output()
            .ok();
        let pct = answer.and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next()?.trim().parse::<u32>().ok());
        out.store(pct.unwrap_or(u32::MAX), Ordering::Relaxed);
    });
}

pub struct Sampler {
    prev: Option<(u64, u64)>,
    gpu: Gpu,
    /// `Some` while network speed is on: the last counters and when they were read.
    net: Option<Option<(Instant, HashMap<String, (u64, u64)>)>>,
    pub stats: Stats,
}

impl Sampler {
    pub fn new() -> Self {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let mut s = Self { prev: None, gpu: find_gpu(), net: None, stats: Stats { threads, ..Stats::default() } };
        s.sample();
        s
    }

    pub fn set_net(&mut self, on: bool) {
        if on == self.net.is_some() {
            return;
        }
        self.net = on.then_some(None);
        self.stats.net_ok = false;
        self.stats.net_down_bps = 0.0;
        self.stats.net_up_bps = 0.0;
    }

    pub fn sample(&mut self) {
        if let Some(now) = std::fs::read_to_string("/proc/stat").ok().and_then(|s| cpu_ticks(&s)) {
            if let Some(prev) = self.prev {
                self.stats.cpu = cpu_percent(prev, now);
            }
            self.prev = Some(now);
        }
        if let Some((total, used)) = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| memory(&s)) {
            const KB_PER_GB: f32 = 1024.0 * 1024.0;
            self.stats.ram_total_gb = total as f32 / KB_PER_GB;
            self.stats.ram_used_gb = used as f32 / KB_PER_GB;
            self.stats.ram_pct = 100.0 * used as f32 / total.max(1) as f32;
        }
        let b = read_battery();
        self.stats.battery = b.pct;
        self.stats.charging = b.charging;
        self.stats.on_ac = b.on_ac;
        self.stats.secs_left = b.secs_left;

        self.stats.gpu_pct = match &self.gpu {
            Gpu::Sysfs(cards) => cards.iter().filter_map(|c| text(c)?.parse::<f32>().ok()).reduce(f32::max),
            Gpu::Nvidia(last) => {
                ask_nvidia(last.clone());
                Some(last.load(Ordering::Relaxed)).filter(|v| *v <= 100).map(|v| v as f32)
            }
            Gpu::None => None,
        };

        if let Some(last) = &mut self.net {
            let now = (Instant::now(), net_counters(&std::fs::read_to_string("/proc/net/dev").unwrap_or_default()));
            if let Some((then, before)) = last {
                let secs = now.0.duration_since(*then).as_secs_f64();
                if secs > 0.05 {
                    let rates = |pick: fn((u64, u64)) -> u64| -> Vec<(String, f64)> {
                        now.1
                            .iter()
                            .filter_map(|(name, v)| {
                                let old = before.get(name)?;
                                Some((name.clone(), pick(*v).saturating_sub(pick(*old)) as f64 / secs))
                            })
                            .collect()
                    };
                    self.stats.net_down_bps = busiest_adapter(&rates(|v| v.0));
                    self.stats.net_up_bps = busiest_adapter(&rates(|v| v.1));
                    self.stats.net_ok = true;
                    *last = Some(now);
                }
            } else {
                *last = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_parsing() {
        assert_eq!(cpu_ticks("cpu  10 0 5 80 5 0 0 0 0 0\ncpu0 1 2 3 4 5\n"), Some((85, 100)));
        assert_eq!(memory("MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:  250 kB\n"), Some((1000, 750)));
        let dev = "Inter-|   Receive\n face |bytes\n    lo: 9 0 0 0 0 0 0 0 9 0\n  wlan0: 100 1 0 0 0 0 0 0 50 1 0 0\n";
        assert_eq!(net_counters(dev), HashMap::from([("wlan0".to_string(), (100, 50))]));
    }
}
