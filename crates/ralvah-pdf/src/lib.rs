//! # ralvah-pdf
//!
//! Native Rust PDF manipulation toolkit (20+ operations) and 4-stage geometric
//! PDF layout reconstructor extracted from **RAlvah**.
//!
//! ## Runtime Note
//! Rendering and geometric layout extraction bind dynamically to **PDFium**
//! (`pdfium.dll` / `libpdfium.so` / `libpdfium.dylib`). Configure the path via:
//! - [`set_pdfium_path`] at runtime, or
//! - the `RALVAH_PDFIUM_PATH` environment variable, or
//! - system library paths.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_pdf::{pdf_info, merge_pdfs};
//!
//! let info = pdf_info("input.pdf")?;
//! println!("Pages: {}", info.page_count);
//! merge_pdfs(&["a.pdf".into(), "b.pdf".into()], "merged.pdf")?;
//! # Ok::<(), String>(())
//! ```

pub mod layout;
pub mod ops;
mod platform;

pub use layout::{
    extract_pdf_slides_for_pptx, extract_pdf_tables_for_xlsx, extract_pdf_visual_document,
    PageLayoutMeta, PdfVisualDocument, PptxElement, PptxPageSlide, TableBorderStyle,
};
pub use ops::*;
