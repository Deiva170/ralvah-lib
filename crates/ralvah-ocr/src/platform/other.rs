use ort::environment::Environment;
#[cfg(all(target_os = "macos", feature = "coreml"))]
use ort::ep;
#[cfg(all(target_os = "macos", feature = "coreml"))]
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use std::path::Path;

pub(crate) fn detect_best_gpu() -> (Option<String>, u64) {
    if cfg!(all(target_os = "macos", feature = "coreml")) {
        (Some("Apple Silicon / CoreML".to_string()), 4096)
    } else {
        (None, 0)
    }
}

pub(crate) fn compiled_gpu_backend() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", feature = "coreml")) {
        Some("coreml")
    } else {
        None
    }
}

pub(crate) fn try_build_gpu_session(
    env: &Environment,
    model_path: &Path,
) -> Option<(Session, &'static str)> {
    #[cfg(all(target_os = "macos", feature = "coreml"))]
    {
        let attempt = (|| -> ort::Result<Session> {
            let mut builder = Session::builder(env)?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_execution_providers([ep::CoreML::default().build().error_on_failure()])?;
            builder.commit_from_file(model_path)
        })();
        if let Ok(session) = attempt {
            return Some((session, "coreml"));
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "coreml")))]
    let _ = (env, model_path);

    None
}
