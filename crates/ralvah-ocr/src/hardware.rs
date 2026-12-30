use serde::Serialize;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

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

#[cfg(target_os = "windows")]
fn detect_best_gpu() -> (Option<String>, u64) {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    };

    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(_) => return (None, 0),
    };

    let mut best_name: Option<String> = None;
    let mut best_vram_bytes: usize = 0;

    let mut index: u32 = 0;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(_) => break,
        };
        index += 1;

        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(d) => d,
            Err(_) => continue,
        };

        // Skip software adapters (e.g., WARP / Microsoft Basic Render Driver)
        if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
            continue;
        }

        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end])
            .trim()
            .to_string();

        if name.is_empty() || name.eq_ignore_ascii_case("Microsoft Basic Render Driver") {
            continue;
        }

        let vram_bytes = desc.DedicatedVideoMemory;
        if best_name.is_none() || vram_bytes > best_vram_bytes {
            best_name = Some(name);
            best_vram_bytes = vram_bytes;
        }
    }

    let vram_mb = (best_vram_bytes as u64) / (1024 * 1024);
    (best_name, vram_mb)
}

#[cfg(not(target_os = "windows"))]
fn detect_best_gpu() -> (Option<String>, u64) {
    (None, 0)
}

/// Detects host CPU, RAM, and DXGI GPU capabilities and resolves the active
/// inference backend (`"directml"` or `"cpu"`) for the requested `gpu_mode`
/// (`"auto"`, `"gpu"`, or `"cpu"`).
pub fn detect_hardware(gpu_mode: &str) -> HardwareInfo {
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

    let (gpu_name, gpu_vram_mb) = detect_best_gpu();
    let gpu_eligible = gpu_name.is_some() && gpu_vram_mb >= 1024;

    let active_backend = match gpu_mode.trim().to_ascii_lowercase().as_str() {
        "cpu" => "cpu",
        "gpu" => {
            if gpu_name.is_some() {
                "directml"
            } else {
                "cpu"
            }
        }
        _ => {
            if gpu_eligible {
                "directml"
            } else {
                "cpu"
            }
        }
    }
    .to_string();

    HardwareInfo {
        cpu_name,
        cpu_cores,
        ram_total_mb,
        gpu_name,
        gpu_vram_mb,
        gpu_eligible,
        active_backend,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_hardware() {
        let auto_info = detect_hardware("auto");
        println!("HardwareInfo (auto): {auto_info:#?}");

        assert!(!auto_info.cpu_name.is_empty(), "CPU name must be non-empty");
        assert!(auto_info.cpu_cores >= 1, "CPU cores must be >= 1");
        assert!(auto_info.ram_total_mb > 0, "RAM total MB must be > 0");
        assert!(
            auto_info.active_backend == "directml" || auto_info.active_backend == "cpu",
            "Unexpected active_backend: {}",
            auto_info.active_backend
        );

        let cpu_info = detect_hardware("cpu");
        assert_eq!(cpu_info.active_backend, "cpu");
    }
}
