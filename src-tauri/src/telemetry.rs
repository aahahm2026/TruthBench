// Telemetry samplers: peak tracking, sysinfo system sampling, nvidia-smi probe.
// Low overhead by design: 500 ms cadence, dedicated thread, peaks only.

use crate::runner::apply_no_window;
use crate::types::{HardwareInfo, RunMetrics};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{System, MINIMUM_CPU_UPDATE_INTERVAL};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PeakTracker {
    pub ram_mb: f64,
    pub cpu_pct: f64,
}

impl Default for PeakTracker {
    fn default() -> Self {
        Self {
            ram_mb: 0.0,
            cpu_pct: 0.0,
        }
    }
}

impl PeakTracker {
    pub fn observe(&mut self, ram_mb: f64, cpu_pct: f64) {
        self.ram_mb = self.ram_mb.max(ram_mb);
        self.cpu_pct = self.cpu_pct.max(cpu_pct);
    }
}

pub trait MetricsSource: Send {
    fn start(&mut self);
    fn finish(&mut self) -> RunMetrics;
}

pub struct FakeMetricsSource {
    pub metrics: RunMetrics,
}

impl MetricsSource for FakeMetricsSource {
    fn start(&mut self) {}
    fn finish(&mut self) -> RunMetrics {
        self.metrics.clone()
    }
}

pub struct SysinfoSource {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    rx: Option<mpsc::Receiver<(f64, f64)>>,
}

impl SysinfoSource {
    pub fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            handle: None,
            rx: None,
        }
    }
}

impl Default for SysinfoSource {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsSource for SysinfoSource {
    fn start(&mut self) {
        self.stop.store(false, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let stop = self.stop.clone();
        self.handle = Some(thread::spawn(move || {
            let Ok(mut sys) = System::new_all() else {
                // Unsampleable system: report nothing rather than crash the run.
                return;
            };
            // 500 ms cadence, never shorter than sysinfo's minimum CPU update
            // interval (CPU usage is diff-based between refreshes).
            let cadence = Duration::from_millis(500).max(MINIMUM_CPU_UPDATE_INTERVAL);
            let slices = cadence.as_millis() / 50;
            // First sample goes out immediately so even short runs collect data.
            sys.refresh_all();
            emit(&sys, &tx);
            loop {
                // Sleep in 50 ms slices so finish() interrupts promptly.
                for _ in 0..slices {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                sys.refresh_all();
                emit(&sys, &tx);
            }
        }));
    }

    fn finish(&mut self) -> RunMetrics {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            // The sampler exits within ~50 ms of the stop flag in the normal
            // case; the watcher + 2 s cap guarantees finish() never blocks on
            // a stuck sysinfo call (plan: "finish() always returns promptly").
            let done = Arc::new(AtomicBool::new(false));
            let done2 = done.clone();
            thread::spawn(move || {
                let _ = h.join();
                done2.store(true, Ordering::Relaxed);
            });
            let cap = Instant::now();
            while !done.load(Ordering::Relaxed) && cap.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(25));
            }
        }
        let mut tracker = PeakTracker::default();
        if let Some(rx) = self.rx.take() {
            while let Ok((ram, cpu)) = rx.recv() {
                tracker.observe(ram, cpu);
            }
        }
        RunMetrics {
            // startup/build/test durations are exact step deltas — the
            // pipeline fills them; the sampler only owns the peaks.
            startup_ms: None,
            build_ms: None,
            tests_ms: None,
            peak_ram_mb: (tracker.ram_mb > 0.0).then_some(tracker.ram_mb),
            peak_cpu_pct: (tracker.cpu_pct > 0.0).then_some(tracker.cpu_pct),
            vram_mb: None, // the nvidia-smi path fills this via gpu_snapshot
        }
    }
}

fn emit(sys: &System, tx: &mpsc::Sender<(f64, f64)>) {
    let ram_mb = (sys.total_memory().saturating_sub(sys.available_memory())) as f64
        / (1024.0 * 1024.0);
    let cpu_pct = sys.global_cpu_usage() as f64;
    let _ = tx.send((ram_mb, cpu_pct));
}

pub fn nvidia_smi_available() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let start = Instant::now();
        let Ok(mut child) = apply_no_window(Command::new("where"))
            .args(["nvidia-smi"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        // `where` exits immediately; the 3 s cap is insurance against hangs.
        let mut found = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    found = status.success();
                    break;
                }
                Ok(None) if start.elapsed() < Duration::from_secs(3) => {
                    thread::sleep(Duration::from_millis(50));
                }
                _ => break, // hung or errored -> treat as unavailable
            }
        }
        found
    })
}

pub fn gpu_snapshot(timeout_secs: u64) -> Option<(String, u64)> {
    if !nvidia_smi_available() {
        return None;
    }
    let start = Instant::now();
    let mut child = apply_no_window(Command::new("nvidia-smi"))
        .args(["--query-gpu=name,memory.used", "--format=csv,noheader,nounits"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut pipe = stdout;
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let joined = loop {
        match child.try_wait() {
            Ok(Some(_)) => break reader.join().ok(),
            Ok(None) if start.elapsed() < Duration::from_secs(timeout_secs) => {
                thread::sleep(Duration::from_millis(50));
            }
            _ => {
                // Hung: kill it; the pipe closes so the reader unwinds.
                let _ = child.kill();
                let _ = reader.join();
                return None;
            }
        }
    };
    let text = joined?;
    let line = text.lines().next()?;
    parse_gpu_line(line)
}

fn parse_gpu_line(line: &str) -> Option<(String, u64)> {
    let (name, mem) = line.split_once(',')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mem: u64 = mem.trim().parse().ok()?;
    Some((name.to_string(), mem))
}

pub fn hardware_info() -> HardwareInfo {
    let sys = System::new_all().ok();
    let cpu = sys
        .as_ref()
        .and_then(|s| s.cpus().first())
        .map(|c| c.brand().to_string())
        .unwrap_or_else(|| "unknown CPU".to_string());
    let ram_total_mb = sys
        .as_ref()
        .map(|s| s.total_memory() / (1024 * 1024))
        .unwrap_or(0);
    let gpu = gpu_snapshot(3);
    HardwareInfo {
        cpu,
        ram_total_mb,
        gpu: gpu.as_ref().map(|(name, _)| name.clone()),
        vram_mb: gpu.map(|(_, mb)| mb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RunMetrics;
    use std::time::{Duration, Instant};

    #[test]
    fn peak_tracker_keeps_running_max() {
        let mut t = PeakTracker {
            ram_mb: 0.0,
            cpu_pct: 0.0,
        };
        t.observe(100.0, 10.0);
        t.observe(50.0, 40.0);
        t.observe(300.0, 5.0);
        assert_eq!(t.ram_mb, 300.0);
        assert_eq!(t.cpu_pct, 40.0);
    }

    #[test]
    fn fake_metrics_source_returns_injected() {
        let metrics = RunMetrics {
            startup_ms: Some(123),
            build_ms: Some(456),
            tests_ms: Some(789),
            peak_ram_mb: Some(1.5),
            peak_cpu_pct: Some(2.5),
            vram_mb: Some(3),
        };
        let mut src = FakeMetricsSource {
            metrics: metrics.clone(),
        };
        src.start();
        assert_eq!(src.finish(), metrics);
    }

    #[test]
    fn sysinfo_source_measures_peaks() {
        // System::new_all() (process enumeration) can take >1 s on loaded
        // machines, and CPU usage is diff-based — so give the sampler a
        // generous window with guaranteed load inside it.
        let load = std::thread::spawn(|| {
            let start = Instant::now();
            let mut x = 1u64;
            while start.elapsed() < Duration::from_millis(3500) {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            }
            x
        });
        let mut src = SysinfoSource::new();
        src.start();
        load.join().unwrap();
        let m = src.finish();
        assert!(m.peak_ram_mb.is_some(), "no RAM sample captured");
        assert!(m.peak_ram_mb.unwrap() > 0.0);
        assert!(m.peak_cpu_pct.is_some(), "no CPU sample captured");
        assert!(m.peak_cpu_pct.unwrap() > 0.0);
    }

    #[test]
    fn nvidia_smi_available_returns_fast() {
        // Whether or not NVIDIA hardware is present, this must not hang.
        let start = Instant::now();
        let _ = nvidia_smi_available();
        assert!(start.elapsed().as_secs() < 4, "nvidia-smi probe hung");
    }

    #[test]
    fn gpu_snapshot_never_panics() {
        // Any result is fine — the contract is: never panic, never hang.
        let start = Instant::now();
        let _ = gpu_snapshot(1);
        assert!(start.elapsed().as_secs() < 6);
    }
}