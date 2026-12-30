use ort::environment::Environment;
#[cfg(any(feature = "directml", feature = "cuda", feature = "openvino"))]
use ort::ep;
#[cfg(any(feature = "directml", feature = "cuda", feature = "openvino"))]
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use std::path::Path;

pub(crate) fn detect_best_gpu() -> (Option<String>, u64) {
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

pub(crate) fn compiled_gpu_backend() -> Option<&'static str> {
    if cfg!(feature = "directml") {
        Some("directml")
    } else if cfg!(feature = "cuda") {
        Some("cuda")
    } else if cfg!(feature = "openvino") {
        Some("openvino")
    } else {
        None
    }
}

pub(crate) fn try_build_gpu_session(
    env: &Environment,
    model_path: &Path,
) -> Option<(Session, &'static str)> {
    #[cfg(not(any(feature = "directml", feature = "cuda", feature = "openvino")))]
    let _ = (env, model_path);

    #[cfg(feature = "directml")]
    {
        let attempt = (|| -> ort::Result<Session> {
            let mut builder = Session::builder(env)?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_memory_pattern(false)?
                .with_parallel_execution(false)?
                .with_execution_providers([ep::DirectML::default().build().error_on_failure()])?;
            builder.commit_from_file(model_path)
        })();
        if let Ok(session) = attempt {
            return Some((session, "directml"));
        }
    }

    #[cfg(feature = "cuda")]
    {
        let attempt = (|| -> ort::Result<Session> {
            let mut builder = Session::builder(env)?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_execution_providers([ep::CUDA::default().build().error_on_failure()])?;
            builder.commit_from_file(model_path)
        })();
        if let Ok(session) = attempt {
            return Some((session, "cuda"));
        }
    }

    #[cfg(feature = "openvino")]
    {
        let attempt = (|| -> ort::Result<Session> {
            let mut builder = Session::builder(env)?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_execution_providers([ep::OpenVINO::default().build().error_on_failure()])?;
            builder.commit_from_file(model_path)
        })();
        if let Ok(session) = attempt {
            return Some((session, "openvino"));
        }
    }

    None
}
