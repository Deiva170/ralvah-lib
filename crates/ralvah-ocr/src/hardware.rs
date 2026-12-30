pub use crate::platform::{detect_hardware, GpuMode, HardwareInfo};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_hardware() {
        let auto_info = detect_hardware(GpuMode::Auto);
        println!("HardwareInfo (auto): {auto_info:#?}");

        assert!(!auto_info.cpu_name.is_empty(), "CPU name must be non-empty");
        assert!(auto_info.cpu_cores >= 1, "CPU cores must be >= 1");
        assert!(auto_info.ram_total_mb > 0, "RAM total MB must be > 0");
        assert!(
            matches!(
                auto_info.active_backend.as_str(),
                "directml" | "cuda" | "openvino" | "coreml" | "cpu"
            ),
            "Unexpected active_backend: {}",
            auto_info.active_backend
        );

        let cpu_info = detect_hardware(GpuMode::Cpu);
        assert_eq!(cpu_info.active_backend, "cpu");

        #[cfg(not(any(
            feature = "directml",
            feature = "cuda",
            feature = "openvino",
            feature = "coreml"
        )))]
        {
            assert_eq!(
                auto_info.active_backend, "cpu",
                "CPU-only builds must not report a GPU backend"
            );
            assert!(!auto_info.gpu_eligible);
            assert_eq!(detect_hardware(GpuMode::Gpu).active_backend, "cpu");
        }
    }
}
