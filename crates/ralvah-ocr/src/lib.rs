//! # ralvah-ocr
//!
//! Native Rust multilingual **PP-OCRv5 / PP-OCRv6** OCR engine extracted from **RAlvah**:
//! - PP-OCRv5 language packs (`latin`, `multi`, `cyrillic`, `korean`, `arabic`, `devanagari`, `auto`)
//! - Optional unified multilingual **PP-OCRv6** (`small`, `tiny`, `medium`) single-pass recognition
//! - Optional neural document layout (**PP-DocLayoutV3/V4/V2/plus-L**) and table structure (**SLANet_plus**) with automatic XY-Cut fallback
//! - Optional **DirectML GPU** acceleration with automatic CPU fallback
//! - Pure-Rust preprocessing (shadow removal, auto-deskew, oriented text crops)
//! - Multi-image PDF page separation + recursive 2D XY-Cut reading order
//! - Smart post-processing (de-hyphenation & multilingual punctuation cleanup)
//! - Searchable PDF generation (invisible WinAnsi / Unicode ActualText layer)
//!
//! ## Cargo Features
//! - `pdf` *(default)*: PDF input rendering, multi-image page separation, and searchable PDF output (via `ralvah-pdf`, `pdfium-render`, and `lopdf`)
//! - `pdf-pure`: pure-Rust PDF rendering (via `ralvah-pdf/render-pure` / `hayro`) and searchable PDF output (via `lopdf`) with zero C/C++ PDFium binaries
//! - `directml`: optional **DirectML GPU** acceleration on Windows (opt-in so Linux/macOS build out of the box)
//! - `cuda`: optional **CUDA GPU** acceleration (`ort/cuda`)
//! - `openvino`: optional **OpenVINO** acceleration (`ort/openvino`)
//! - `coreml`: optional **CoreML** acceleration on macOS (`ort/coreml`)
//! - `load-dynamic`: load ONNX Runtime dynamically at runtime (`ort/load-dynamic`) for air-gapped Linux/Docker builds
//!
//! > **Note:** This crate pins `ort = "2.0.0-rc.15"` until `ort 2.0.0` reaches GA.
//!
//! Use `--no-default-features` for a CPU + image-only build with zero PDF dependencies.
//!
//! ## Runtime Note
//! Download the Apache 2.0 PP-OCRv5 ONNX weights using `scripts/download_models.*`
//! and point [`set_models_dir`] or `RALVAH_MODELS_DIR` to the folder.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_ocr::{
//!     run_ocr_with_lang, set_models_dir, GpuMode, OcrError, OcrLangProfile, OcrMode,
//! };
//!
//! set_models_dir("./resources/models");
//! let res = run_ocr_with_lang(
//!     "scan.png",
//!     OcrMode::Precise,
//!     GpuMode::Auto,
//!     OcrLangProfile::Latin,
//! )?;
//! println!("[{} | {}] {}", res.profile, res.backend, res.text);
//! # Ok::<(), OcrError>(())
//! ```

pub mod engine;
pub mod error;
pub mod hardware;
pub mod layout_neural;
mod platform;

pub use engine::*;
pub use error::OcrError;
pub use hardware::{detect_hardware, GpuMode, HardwareInfo};
pub use layout_neural::{
    OcrLayoutMode, OcrLayoutRegion, OcrRegionKind, OcrTable, OcrTableCell,
};
