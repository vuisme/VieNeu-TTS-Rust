//! Lightweight cross-platform hardware telemetry (RAM, App RSS, CPU%, and GPU VRAM)
//! for the VieNeu TTS Rust desktop topbar sparkline monitor.

use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Serialize;
use vieneu_tts::{cpu_threads, detect_system_memory_mb};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_HISTORY: usize = 28;
const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(1200);

#[derive(Clone, Serialize)]
pub struct TelemetryPoint {
    pub ram_pct: f64,
    pub vram_pct: Option<f64>,
    pub app_mb: u64,
    pub cpu_pct: Option<f64>,
}

#[derive(Clone, Serialize)]
pub struct HardwareTelemetrySnapshot {
    pub device_mode: String,
    pub backend_label: String,
    pub model_loaded: bool,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub ram_percent: f64,
    pub app_ram_mb: u64,
    pub app_base_ram_mb: u64,
    pub model_ram_mb: u64,
    pub os_cache_ram_mb: u64,
    pub app_share_used_pct: f64,
    pub app_share_total_pct: f64,
    pub model_share_total_pct: f64,
    pub cpu_percent: Option<f64>,
    pub cpu_cores: usize,
    pub gpu_available: bool,
    pub gpu_unified: bool,
    pub gpu_name: Option<String>,
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub vram_percent: Option<f64>,
    pub gpu_util_percent: Option<f64>,
    pub history: Vec<TelemetryPoint>,
}

#[derive(Clone, Default)]
struct GpuSample {
    available: bool,
    unified: bool,
    name: Option<String>,
    vram_used_mb: Option<u64>,
    vram_total_mb: Option<u64>,
    vram_percent: Option<f64>,
    gpu_util_percent: Option<f64>,
}

#[derive(Default)]
struct CpuTimesState {
    prev_total: u64,
    prev_idle: u64,
    initialized: bool,
}

struct MonitorInner {
    last_sample_at: Option<Instant>,
    last_snapshot: Option<HardwareTelemetrySnapshot>,
    history: VecDeque<TelemetryPoint>,
    cpu_state: CpuTimesState,
    nvidia_smi_path: Option<Option<String>>,
    idle_baseline_mb: Option<u64>,
}

pub struct HardwareMonitor {
    inner: Mutex<MonitorInner>,
}

impl HardwareMonitor {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(MonitorInner {
                last_sample_at: None,
                last_snapshot: None,
                history: VecDeque::with_capacity(MAX_HISTORY),
                cpu_state: CpuTimesState::default(),
                nvidia_smi_path: None,
                idle_baseline_mb: None,
            }),
        }
    }

    pub fn sample(
        &self,
        want_cuda: bool,
        backend_label: &str,
        model_loaded: bool,
        force: bool,
    ) -> HardwareTelemetrySnapshot {
        let now = Instant::now();
        let cached_smi = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !force
                && let Some(prev_t) = inner.last_sample_at
                && now.duration_since(prev_t) < MIN_SAMPLE_INTERVAL
                && let Some(mut snap) = inner.last_snapshot.clone()
                && snap.model_loaded == model_loaded
            {
                snap.device_mode = if want_cuda { "GPU" } else { "CPU" }.to_string();
                snap.backend_label = backend_label.to_string();
                return snap;
            }
            inner.nvidia_smi_path.clone()
        };

        // Run potentially blocking OS probes outside the mutex lock
        let (ram_total_mb, ram_used_mb, ram_percent) = match detect_system_memory_mb() {
            Some((total, avail)) if total > 0 => {
                let used = total.saturating_sub(avail);
                let pct = ((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                (total, used, (pct * 10.0).round() / 10.0)
            }
            _ => (0, 0, 0.0),
        };

        let app_ram_mb = read_process_rss_mb().unwrap_or(0);
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or_else(|_| cpu_threads());

        let (resolved_smi, gpu) = match cached_smi {
            Some(existing) => {
                let g = probe_gpu(existing.as_deref(), ram_used_mb, ram_total_mb, ram_percent);
                (existing, g)
            }
            None => {
                let found = locate_nvidia_smi();
                let g = probe_gpu(found.as_deref(), ram_used_mb, ram_total_mb, ram_percent);
                (found, g)
            }
        };

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.nvidia_smi_path = Some(resolved_smi);

        if !model_loaded && app_ram_mb > 0 {
            inner.idle_baseline_mb = Some(match inner.idle_baseline_mb {
                Some(prev) => prev.min(app_ram_mb),
                None => app_ram_mb,
            });
        }
        let (app_base_ram_mb, model_ram_mb, os_cache_ram_mb) =
            split_app_and_model_ram(app_ram_mb, inner.idle_baseline_mb, model_loaded);
        let app_share_used_pct = if ram_used_mb > 0 {
            (((app_ram_mb as f64 / ram_used_mb as f64) * 100.0).clamp(0.0, 100.0) * 10.0).round()
                / 10.0
        } else {
            0.0
        };
        let app_share_total_pct = if ram_total_mb > 0 {
            (((app_ram_mb as f64 / ram_total_mb as f64) * 100.0).clamp(0.0, 100.0) * 10.0).round()
                / 10.0
        } else {
            0.0
        };
        let model_share_total_pct = if ram_total_mb > 0 {
            (((model_ram_mb as f64 / ram_total_mb as f64) * 100.0).clamp(0.0, 100.0) * 10.0)
                .round()
                / 10.0
        } else {
            0.0
        };

        let cpu_percent = sample_cpu_percent(&mut inner.cpu_state, cpu_cores);
        let pt = TelemetryPoint {
            ram_pct: ram_percent,
            vram_pct: gpu.vram_percent,
            app_mb: app_ram_mb,
            cpu_pct: cpu_percent,
        };
        if inner.history.len() >= MAX_HISTORY {
            inner.history.pop_front();
        }
        inner.history.push_back(pt);

        let snap = HardwareTelemetrySnapshot {
            device_mode: if want_cuda { "GPU" } else { "CPU" }.to_string(),
            backend_label: backend_label.to_string(),
            model_loaded,
            ram_used_mb,
            ram_total_mb,
            ram_percent,
            app_ram_mb,
            app_base_ram_mb,
            model_ram_mb,
            os_cache_ram_mb,
            app_share_used_pct,
            app_share_total_pct,
            model_share_total_pct,
            cpu_percent,
            cpu_cores,
            gpu_available: gpu.available,
            gpu_unified: gpu.unified,
            gpu_name: gpu.name,
            vram_used_mb: gpu.vram_used_mb,
            vram_total_mb: gpu.vram_total_mb,
            vram_percent: gpu.vram_percent,
            gpu_util_percent: gpu.gpu_util_percent,
            history: inner.history.iter().cloned().collect(),
        };
        inner.last_sample_at = Some(now);
        inner.last_snapshot = Some(snap.clone());
        snap
    }
}

fn split_app_and_model_ram(
    app_ram_mb: u64,
    idle_baseline_mb: Option<u64>,
    model_loaded: bool,
) -> (u64, u64, u64) {
    if model_loaded {
        let base = idle_baseline_mb.unwrap_or_else(|| app_ram_mb.min(96));
        let model = app_ram_mb.saturating_sub(base);
        return (app_ram_mb.saturating_sub(model), model, 0);
    }
    if let Some(base) = idle_baseline_mb
        && app_ram_mb > base.saturating_add(48)
    {
        // Unloaded, but OS/runtime heap cache still holds residual pages above startup baseline.
        return (base, 0, app_ram_mb.saturating_sub(base));
    }
    (app_ram_mb, 0, 0)
}

fn read_process_rss_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb = parse_linux_private_rss_kb(&raw)?;
        return Some(kb / 1024);
    }
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct ProcessMemoryCountersEx {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
            private_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                process: *mut std::ffi::c_void,
                ppsmem_counters: *mut ProcessMemoryCountersEx,
                cb: u32,
            ) -> i32;
        }
        let mut pmc = ProcessMemoryCountersEx {
            cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
            private_usage: 0,
        };
        // SAFETY: `pmc.cb` matches the exact Win32 PROCESS_MEMORY_COUNTERS_EX struct size and
        // `GetCurrentProcess` returns a valid pseudo-handle.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
        if ok != 0 {
            // Resident private memory (matches Windows Task Manager's Memory column and excludes
            // shared read-only DLL images like cublasLt64_12.dll / system DLLs).
            let bytes = if pmc.private_usage > 0 && pmc.working_set_size > 0 {
                pmc.working_set_size.min(pmc.private_usage)
            } else if pmc.private_usage > 0 {
                pmc.private_usage
            } else {
                pmc.working_set_size
            };
            return Some((bytes as u64) / (1024 * 1024));
        }
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let kb = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()?;
        return Some(kb / 1024);
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

fn parse_linux_private_rss_kb(status_text: &str) -> Option<u64> {
    let mut vm_rss: Option<u64> = None;
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:")
            && let Ok(val) = rest.split_whitespace().next().unwrap_or("").parse::<u64>()
        {
            return Some(val);
        }
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Ok(val) = rest.split_whitespace().next().unwrap_or("").parse::<u64>()
        {
            vm_rss = Some(val);
        }
    }
    vm_rss
}

fn sample_cpu_percent(state: &mut CpuTimesState, _cores: usize) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string("/proc/stat").ok()?;
        let line = raw.lines().next()?;
        let nums: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if nums.len() < 4 {
            return None;
        }
        let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
        let total: u64 = nums.iter().copied().sum();
        if !state.initialized {
            state.prev_total = total;
            state.prev_idle = idle;
            state.initialized = true;
            return Some(0.0);
        }
        let d_total = total.saturating_sub(state.prev_total);
        let d_idle = idle.saturating_sub(state.prev_idle);
        state.prev_total = total;
        state.prev_idle = idle;
        if d_total == 0 {
            return Some(0.0);
        }
        let busy = d_total.saturating_sub(d_idle) as f64;
        let pct = ((busy / d_total as f64) * 100.0).clamp(0.0, 100.0);
        return Some((pct * 10.0).round() / 10.0);
    }
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        impl FileTime {
            fn as_u64(&self) -> u64 {
                ((self.high as u64) << 32) | (self.low as u64)
            }
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemTimes(
                idle_time: *mut FileTime,
                kernel_time: *mut FileTime,
                user_time: *mut FileTime,
            ) -> i32;
        }
        let mut idle = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        // SAFETY: All three output pointers are valid mutable stack structs.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        let idle_u = idle.as_u64();
        let total_u = kernel.as_u64().saturating_add(user.as_u64());
        if !state.initialized {
            state.prev_total = total_u;
            state.prev_idle = idle_u;
            state.initialized = true;
            return Some(0.0);
        }
        let d_total = total_u.saturating_sub(state.prev_total);
        let d_idle = idle_u.saturating_sub(state.prev_idle);
        state.prev_total = total_u;
        state.prev_idle = idle_u;
        if d_total == 0 {
            return Some(0.0);
        }
        let busy = d_total.saturating_sub(d_idle) as f64;
        let pct = ((busy / d_total as f64) * 100.0).clamp(0.0, 100.0);
        return Some((pct * 10.0).round() / 10.0);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = state;
        let out = std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let txt = String::from_utf8_lossy(&out.stdout);
        let first = txt
            .trim()
            .trim_matches(|c| c == '{' || c == '}')
            .split_whitespace()
            .next()?
            .parse::<f64>()
            .ok()?;
        let pct = ((first / _cores.max(1) as f64) * 100.0).clamp(0.0, 100.0);
        return Some((pct * 10.0).round() / 10.0);
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = state;
        None
    }
}

fn locate_nvidia_smi() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            std::env::var("SystemRoot")
                .map(|r| format!(r"{r}\System32\nvidia-smi.exe"))
                .unwrap_or_else(|_| r"C:\Windows\System32\nvidia-smi.exe".to_string()),
            r"C:\Program Files\NVIDIA Corporation\NVSMI\nvidia-smi.exe".to_string(),
        ];
        for c in candidates {
            if std::path::Path::new(&c).is_file() {
                return Some(c);
            }
        }
        if let Ok(out) = std::process::Command::new("nvidia-smi.exe")
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            && out.status.success()
        {
            return Some("nvidia-smi.exe".to_string());
        }
        return None;
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for c in ["/usr/bin/nvidia-smi", "/usr/local/bin/nvidia-smi"] {
            if std::path::Path::new(c).is_file() {
                return Some(c.to_string());
            }
        }
        if let Ok(out) = std::process::Command::new("nvidia-smi")
            .arg("--version")
            .output()
            && out.status.success()
        {
            return Some("nvidia-smi".to_string());
        }
        None
    }
}

fn probe_gpu(
    nvidia_smi_path: Option<&str>,
    ram_used_mb: u64,
    ram_total_mb: u64,
    ram_percent: f64,
) -> GpuSample {
    if let Some(smi) = nvidia_smi_path {
        let mut cmd = std::process::Command::new(smi);
        cmd.args([
            "--query-gpu=name,memory.used,memory.total,utilization.gpu",
            "--format=csv,noheader,nounits",
        ]);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output()
            && out.status.success()
            && let Some(parsed) = parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout))
        {
            return parsed;
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        if ram_total_mb > 0 {
            return GpuSample {
                available: true,
                unified: true,
                name: Some("Apple Silicon (Metal Unified)".to_string()),
                vram_used_mb: Some(ram_used_mb),
                vram_total_mb: Some(ram_total_mb),
                vram_percent: Some(ram_percent),
                gpu_util_percent: None,
            };
        }
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let _ = (ram_used_mb, ram_total_mb, ram_percent);
    }

    GpuSample::default()
}

fn parse_nvidia_smi_csv(raw: &str) -> Option<GpuSample> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
    if parts.len() < 3 {
        return None;
    }
    let name = parts[0].trim();
    let used = parts[1].parse::<f64>().ok().map(|v| v.max(0.0).round() as u64);
    let total = parts[2].parse::<f64>().ok().map(|v| v.max(0.0).round() as u64);
    let util = parts
        .get(3)
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| (v.clamp(0.0, 100.0) * 10.0).round() / 10.0);
    let vram_pct = match (used, total) {
        (Some(u), Some(t)) if t > 0 => {
            let p = ((u as f64 / t as f64) * 100.0).clamp(0.0, 100.0);
            Some((p * 10.0).round() / 10.0)
        }
        _ => None,
    };
    Some(GpuSample {
        available: true,
        unified: false,
        name: (!name.is_empty()).then(|| name.to_string()),
        vram_used_mb: used,
        vram_total_mb: total,
        vram_percent: vram_pct,
        gpu_util_percent: util,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_nvidia_smi_csv_basic_and_na() {
        let g = parse_nvidia_smi_csv("NVIDIA GeForce RTX 4060, 1638, 8188, 24\n").unwrap();
        assert!(g.available);
        assert!(!g.unified);
        assert_eq!(g.name.as_deref(), Some("NVIDIA GeForce RTX 4060"));
        assert_eq!(g.vram_used_mb, Some(1638));
        assert_eq!(g.vram_total_mb, Some(8188));
        assert_eq!(g.vram_percent, Some(20.0));
        assert_eq!(g.gpu_util_percent, Some(24.0));

        let na = parse_nvidia_smi_csv("NVIDIA RTX 3060, 512, 12288, [N/A]").unwrap();
        assert_eq!(na.vram_used_mb, Some(512));
        assert_eq!(na.gpu_util_percent, None);
    }

    #[test]
    fn test_parse_linux_private_rss_kb() {
        let with_anon =
            "Name:\tvieneu-studio\nVmSize:\t1048576 kB\nVmRSS:\t  600000 kB\nRssAnon:\t  42000 kB\nThreads:\t8\n";
        assert_eq!(parse_linux_private_rss_kb(with_anon), Some(42_000));

        let fallback = "Name:\tvieneu-studio\nVmSize:\t1048576 kB\nVmRSS:\t  245760 kB\nThreads:\t8\n";
        assert_eq!(parse_linux_private_rss_kb(fallback), Some(245_760));
    }

    #[test]
    fn test_split_app_and_model_ram_handles_unload_cache() {
        // Loaded: baseline 38 MB -> 38 MB app + 800 MB model
        assert_eq!(split_app_and_model_ram(838, Some(38), true), (38, 800, 0));
        // Unloaded cleanly: small variance stays under app base, 0 OS cache
        assert_eq!(split_app_and_model_ram(42, Some(38), false), (42, 0, 0));
        // Unloaded with residual OS/runtime standby pages: never inflate app base RAM
        assert_eq!(split_app_and_model_ram(218, Some(38), false), (38, 0, 180));
    }

    #[test]
    fn test_hardware_monitor_bounds_history() {
        let mon = HardwareMonitor::new();
        for _ in 0..(MAX_HISTORY + 6) {
            let snap = mon.sample(false, "CPU", false, true);
            assert!(snap.history.len() <= MAX_HISTORY);
        }
        let final_snap = mon.sample(true, "GPU (CUDA)", true, false);
        assert_eq!(final_snap.history.len(), MAX_HISTORY);
        assert_eq!(final_snap.device_mode, "GPU");
        assert!(final_snap.model_loaded);
    }
}
