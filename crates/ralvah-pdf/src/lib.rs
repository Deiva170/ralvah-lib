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
//! - system library paths (`LD_LIBRARY_PATH` / FHS dirs on Linux).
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

pub mod error;
pub mod layout;
pub mod ops;
mod platform;

pub use error::{PdfError, PdfResult};
pub use layout::{
    extract_pdf_slides_for_pptx, extract_pdf_slides_for_pptx_bytes, extract_pdf_tables_for_xlsx,
    extract_pdf_tables_for_xlsx_bytes, extract_pdf_visual_document,
    extract_pdf_visual_document_bytes, ExtractedCell, ExtractedPageModel, ExtractedTable,
    PageLayoutMeta, PdfVisualDocument, PptxElement, PptxPageSlide, TableBorderStyle,
    XlsxPageTables,
};
pub use ops::{
    add_page_numbers, add_signature, add_watermark, bind_pdfium,
    build_searchable_pdf_from_page_texts, build_searchable_pdf_from_page_texts_bytes,
    compare_pdfs, compress_pdf, compress_pdf_bytes, crop_pdf, find_pdfium_library, flatten_pdf,
    images_to_pdf, images_to_pdf_bytes, merge_pdfs, merge_pdfs_bytes, organize_pdf, pdf_info,
    pdf_info_bytes, pdf_to_images, protect_pdf, redact_pdf, repair_pdf, rotate_pdf,
    rotate_pdf_bytes, set_metadata, set_pdfium_path, split_pdf, split_pdf_bytes, unlock_pdf,
    CompareResult, CompressResult, CropUnit, ImageOutputFormat, MetadataInput, PageNumberPosition,
    PdfInfo, RedactResult, SplitMode,
};
