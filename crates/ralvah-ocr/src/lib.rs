//! # ralvah-ocr
//!
//! Native Rust multilingual **PP-OCRv5** OCR engine extracted from **RAlvah**:
//! - 4 language profiles (`latin`, `multi`, `cyrillic`, `auto` with fallback)
//! - Optional **DirectML GPU** acceleration with automatic CPU fallback
//! - Pure-Rust preprocessing (shadow removal, auto-deskew, oriented text crops)
//! - Multi-image PDF page separation + recursive 2D XY-Cut reading order
//! - Smart post-processing (de-hyphenation & multilingual punctuation cleanup)
//! - Searchable PDF generation (invisible WinAnsi text layer)
//!
//! ## Runtime Note
//! Download the Apache 2.0 PP-OCRv5 ONNX weights using `scripts/download_models.*`
//! and point [`set_models_dir`] or `RALVAH_MODELS_DIR` to the folder.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_ocr::{run_ocr_with_lang, set_models_dir};
//!
//! set_models_dir("./resources/models");
//! let res = run_ocr_with_lang("scan.pdf", "precise", "auto", "latin")?;
//! println!("[{} | {}] {}", res.profile, res.backend, res.text);
//! # Ok::<(), String>(())
//! ```

pub mod engine;
pub mod hardware;

pub use engine::*;
pub use hardware::{detect_hardware, HardwareInfo};
