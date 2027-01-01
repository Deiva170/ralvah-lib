//! # ralvah-pdf
//!
//! Native Rust PDF manipulation toolkit (20+ operations) and optional geometric
//! PDF layout reconstructor extracted from **RAlvah**.
//!
//! ## Cargo Features
//! - **Pure Rust (`--no-default-features`):** zero C/C++ binaries — `merge`, `split`,
//!   `rotate`, `organize`, `crop`, `watermark`, `signature`, `page_numbers`,
//!   `metadata`, `protect`/`unlock`, `compress`, `flatten`, `repair` (structural),
//!   `images_to_pdf`, and Unicode `searchable_pdf` all run on pure-Rust `lopdf`.
//! - `pdfium` *(default)*: binds dynamically to **PDFium** (`chromium/7881`+ ABI) for
//!   high-fidelity rendering, `redact_pdf`, `compare_pdfs`, and 4-stage geometric
//!   layout reconstruction (`layout`). Configure via [`set_pdfium_path`],
//!   `RALVAH_PDFIUM_PATH`, or system library paths (`LD_LIBRARY_PATH` / FHS dirs).
//! - `auto-pdfium`: implies `pdfium` and adds opt-in automatic download/caching of
//!   `bblanchon/pdfium-binaries` (`chromium/7881`) into the user cache dir when no
//!   local PDFium library is found.
//! - `render-pure`: pure-Rust PDF rasterization powered by `hayro` (no C/C++ binaries)
//!   for `pdf_to_images`, `pdf_to_images_bytes`, `render_pdf_*_to_rgb`, and fallback
//!   page salvage in `repair_pdf`.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_pdf::{merge_pdfs, pdf_info, PdfResult};
//!
//! let info = pdf_info("input.pdf")?;
//! println!("Pages: {}", info.page_count);
//! merge_pdfs(&["a.pdf", "b.pdf"], "merged.pdf")?;
//! # Ok::<(), ralvah_pdf::PdfError>(())
//! ```

#[cfg(feature = "auto-pdfium")]
mod auto_pdfium;
pub mod error;
#[cfg(feature = "pdfium")]
pub mod layout;
pub mod ops;
#[cfg(feature = "pdfium")]
mod platform;
#[cfg(feature = "render-pure")]
mod pure_render;

#[cfg(feature = "auto-pdfium")]
pub use auto_pdfium::{cached_pdfium_path, ensure_pdfium_library, PDFIUM_AUTO_BUILD};
pub use error::{PdfError, PdfResult};
#[cfg(feature = "pdfium")]
pub use layout::{
    extract_pdf_slides_for_pptx, extract_pdf_slides_for_pptx_bytes, extract_pdf_tables_for_xlsx,
    extract_pdf_tables_for_xlsx_bytes, extract_pdf_visual_document,
    extract_pdf_visual_document_bytes, ExtractedCell, ExtractedPageModel, ExtractedTable,
    PageLayoutMeta, PdfVisualDocument, PptxElement, PptxPageSlide, TableBorderStyle,
    XlsxPageTables,
};
pub use ops::{
    add_page_numbers, add_signature, add_watermark, build_searchable_pdf_from_page_texts,
    build_searchable_pdf_from_page_texts_bytes, compress_pdf, compress_pdf_bytes, crop_pdf,
    flatten_pdf, images_to_pdf, images_to_pdf_bytes, merge_pdfs, merge_pdfs_bytes, organize_pdf,
    pdf_info, pdf_info_bytes, protect_pdf, repair_pdf, rotate_pdf, rotate_pdf_bytes, set_metadata,
    split_pdf, split_pdf_bytes, unlock_pdf, CompressResult, CropUnit, ImageOutputFormat,
    MetadataInput, PageNumberPosition, PdfInfo, SplitMode,
};
#[cfg(feature = "pdfium")]
pub use ops::{
    bind_pdfium, compare_pdfs, find_pdfium_library, redact_pdf, set_pdfium_path, CompareResult,
    RedactResult,
};
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub use ops::{
    pdf_to_images, pdf_to_images_bytes, render_pdf_bytes_to_rgb, render_pdf_pages_to_rgb,
};
#[cfg(feature = "render-pure")]
pub use pure_render::{render_pdf_bytes_to_rgb_pure, render_pdf_pages_to_rgb_pure};
