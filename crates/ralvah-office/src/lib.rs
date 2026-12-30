//! # ralvah-office
//!
//! 100% pure-Rust document engine for reading, writing, and converting
//! **DOCX, XLSX, PPTX, ODT, ODP, RTF, HTML, Markdown, and TXT** files, plus
//! **PDF → Office** conversion (via `ralvah-pdf`) and **Office/HTML → PDF &
//! PDF/A-2b** rendering (via `krilla`, `fontdb`, and `ttf-parser`) — with zero
//! external office suite required.
//!
//! ## Custom Fonts
//! By default, system TrueType/OpenType fonts are discovered automatically. In
//! minimal containers without system fonts, call [`add_font_dir`] or set the
//! `RALVAH_FONTS_DIR` environment variable.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_office::{convert_pdf_for_edit, office_to_pdf};
//!
//! let docx = convert_pdf_for_edit("report.pdf", "docx", Some("report.docx"))?;
//! let pdf = office_to_pdf(&docx, Some("roundtrip.pdf"))?;
//! println!("Created: {docx} -> {pdf}");
//! # Ok::<(), String>(())
//! ```

pub mod office;
mod pdf_render;

pub use office::*;
pub use pdf_render::add_font_dir;
pub use ralvah_pdf::layout::PageLayoutMeta;
