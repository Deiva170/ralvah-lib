use ort::environment::Environment;
#[cfg(any(feature = "cuda", feature = "openvino"))]
use ort::ep;
#[cfg(any(feature = "cuda", feature = "openvino"))]
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use std::path::Path;

pub(crate) fn detect_best_gpu() -> (Option<String>, u64) {
    // Lightweight, zero-dependency NVIDIA detection via procfs/devfs.
    if let Ok(entries) = std::fs::read_dir("/proc/driver/nvidia/gpus") {
        for entry in entries.flatten() {
            let info_path = entry.path().join("information");
            if let Ok(text) = std::fs::read_to_string(info_path) {
                for line in text.lines() {
                    if let Some(rest) = line.strip_prefix("Model:") {
                        let model = rest.trim();
                        if !model.is_empty() {
                            return (Some(model.to_string()), 4096);
                        }
                    }
                }
            }
        }
    }
    if Path::new("/dev/nvidia0").exists() {
        return (Some("NVIDIA GPU".to_string()), 4096);
    }
    (None, 0)
}

pub(crate) fn compiled_gpu_backend() -> Option<&'static str> {
    if cfg!(feature = "cuda") {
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
    #[cfg(not(any(feature = "cuda", feature = "openvino")))]
    let _ = (env, model_path);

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
