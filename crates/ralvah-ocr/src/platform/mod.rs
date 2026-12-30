use ort::environment::Environment;
use ort::session::Session;
use serde::Serialize;
use std::path::Path;
use std::sync::OnceLock;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as imp;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod other;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
use other as imp;

#[derive(Debug, Clone, Serialize)]
pub struct HardwareInfo {
    pub cpu_name: String,
    pub cpu_cores: usize,
    pub ram_total_mb: u64,
    pub gpu_name: Option<String>,
    pub gpu_vram_mb: u64,
    pub gpu_eligible: bool,
    pub active_backend: String,
}

struct StaticHardwareProbe {
    cpu_name: String,
    cpu_cores: usize,
    ram_total_mb: u64,
    gpu_name: Option<String>,
    gpu_vram_mb: u64,
}

static HARDWARE_PROBE: OnceLock<StaticHardwareProbe> = OnceLock::new();

fn static_probe() -> &'static StaticHardwareProbe {
    HARDWARE_PROBE.get_or_init(|| {
        let refresh = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::everything())
            .with_memory(MemoryRefreshKind::everything());

        let (cpu_name, cpu_cores, ram_total_mb) = match System::new_with_specifics(refresh) {
            Ok(sys) => {
                let name = sys
                    .cpus()
                    .first()
                    .map(|c| c.brand().trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Unknown CPU".to_string());
                let logical = sys.cpus().len();
                let cores = if logical >= 1 {
                    logical
                } else {
                    System::physical_core_count().unwrap_or_else(|_| {
                        std::thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(1)
                    })
                };
                let ram_mb = sys.total_memory() / (1024 * 1024);
                (name, cores, ram_mb)
            }
            Err(_) => {
                let cores = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1);
                ("Unknown CPU".to_string(), cores, 0)
            }
        };

        let (gpu_name, gpu_vram_mb) = imp::detect_best_gpu();
        StaticHardwareProbe {
            cpu_name,
            cpu_cores,
            ram_total_mb,
            gpu_name,
            gpu_vram_mb,
        }
    })
}

pub(crate) fn compiled_gpu_backend() -> Option<&'static str> {
    imp::compiled_gpu_backend()
}

pub(crate) fn try_build_gpu_session(
    env: &Environment,
    model_path: &Path,
) -> Option<(Session, &'static str)> {
    imp::try_build_gpu_session(env, model_path)
}

/// Detects host CPU, RAM, and platform GPU capabilities (cached once per process)
/// and resolves the active inference backend for the requested `gpu_mode`
/// (`"auto"`, `"gpu"`, or `"cpu"`).
///
/// Only reports a GPU backend when a matching execution provider feature
/// (`directml`, `cuda`, `openvino`, or `coreml`) is compiled in for the current OS.
pub fn detect_hardware(gpu_mode: &str) -> HardwareInfo {
    let probe = static_probe();
    let compiled_gpu = compiled_gpu_backend();
    let hw_gpu_ok = probe.gpu_name.is_some() && probe.gpu_vram_mb >= 1024;
    let gpu_eligible = hw_gpu_ok && compiled_gpu.is_some();

    let active_backend = match (gpu_mode.trim().to_ascii_lowercase().as_str(), compiled_gpu) {
        ("cpu", _) | (_, None) => "cpu",
        ("gpu", Some(ep)) => {
            if probe.gpu_name.is_some() {
                ep
            } else {
                "cpu"
            }
        }
        (_, Some(ep)) => {
            if hw_gpu_ok {
                ep
            } else {
                "cpu"
            }
        }
    }
    .to_string();

    HardwareInfo {
        cpu_name: probe.cpu_name.clone(),
        cpu_cores: probe.cpu_cores,
        ram_total_mb: probe.ram_total_mb,
        gpu_name: probe.gpu_name.clone(),
        gpu_vram_mb: probe.gpu_vram_mb,
        gpu_eligible,
        active_backend,
    }
}
