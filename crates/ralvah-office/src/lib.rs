//! # ralvah-office
//!
//! Native Rust document engine for reading, writing, and converting
//! **DOCX, XLSX, PPTX, ODT, HTML, Markdown, and TXT** files, plus high-fidelity
//! **PDF → Office** conversion powered by `ralvah-pdf`.
//!
//! ## Optional LibreOffice
//! Conversion from Office formats to PDF (`office_to_pdf`, `pdf_to_pdfa`) invokes
//! an external LibreOffice `soffice` binary if present. Configure it via
//! [`set_libreoffice_path`] or `RALVAH_LIBREOFFICE_PATH`.
//!
//! ## Quick Start
//! ```no_run
//! use ralvah_office::convert_pdf_for_edit;
//!
//! let docx = convert_pdf_for_edit("report.pdf", "docx", Some("report.docx"))?;
//! println!("Created: {docx}");
//! # Ok::<(), String>(())
//! ```

pub mod office;

pub use office::*;
pub use ralvah_pdf::layout::PageLayoutMeta;
