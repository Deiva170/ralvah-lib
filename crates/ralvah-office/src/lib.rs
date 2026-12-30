//! # ralvah-office
//!
//! 100% pure-Rust document engine for reading, writing, and converting
//! **DOCX, XLSX, PPTX, ODT, ODP, RTF, HTML, Markdown, and TXT** files, plus
//! **PDF → Office** conversion (via `ralvah-pdf`) and **Office/HTML → PDF &
//! PDF/A-2b** rendering (via `krilla`, `fontdb`, and `ttf-parser`) — with zero
//! external office suite required.
//!
//! ## Cargo Features
//! - `pdf-import` *(default)*: **PDF → Office** reconstruction (`convert_pdf_for_edit`, `extract_pdf_visual_html`) and existing **PDF → PDF/A-2b** conversion (via `ralvah-pdf`).
//! - `pdf-export` *(default)*: **Office/HTML → PDF & PDF/A-2b** rendering (`office_to_pdf`, `html_to_pdf`, `pdf_to_pdfa`, `add_font_dir`) via `krilla`, `fontdb`, and `ttf-parser`.
//!
//! Use `--no-default-features` for a minimal pure-Rust Office read/write crate with zero PDF dependencies.
//!
//! ## Custom Fonts
//! When `pdf-export` is enabled, system TrueType/OpenType fonts are discovered automatically. In
//! minimal containers without system fonts, call `add_font_dir` or set the
//! `RALVAH_FONTS_DIR` environment variable.
//!
//! ## Quick Start
//! ```no_run
//! use std::path::Path;
//! use ralvah_office::{load_editable_document, save_editable_document, OfficeResult};
//!
//! fn main() -> OfficeResult<()> {
//!     let doc = load_editable_document("report.docx")?;
//!     save_editable_document("copy.docx", &doc)?;
//!     #[cfg(all(feature = "pdf-import", feature = "pdf-export"))]
//!     {
//!         let docx = ralvah_office::convert_pdf_for_edit(
//!             "report.pdf",
//!             ralvah_office::PdfExportTarget::Docx,
//!             Some(Path::new("report.docx")),
//!         )?;
//!         let pdf = ralvah_office::office_to_pdf(&docx, Some(Path::new("roundtrip.pdf")))?;
//!         println!("Created: {} -> {}", docx.display(), pdf.display());
//!     }
//!     Ok(())
//! }
//! ```

pub mod error;
pub mod office;
#[cfg(feature = "pdf-export")]
mod pdf_render;

pub use error::{OfficeError, OfficeResult};
pub use office::*;
#[cfg(feature = "pdf-export")]
pub use pdf_render::add_font_dir;
