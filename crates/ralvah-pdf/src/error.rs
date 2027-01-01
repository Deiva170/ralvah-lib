use std::fmt;

/// Typed error returned by `ralvah-pdf` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PdfError {
    /// Filesystem or I/O failure.
    Io(String),
    /// Malformed or unreadable PDF structure.
    PdfParse(String),
    /// Document is encrypted and requires a password.
    Encrypted(String),
    /// Provided password failed to decrypt the document.
    InvalidPassword(String),
    /// Invalid page range specification.
    InvalidRange(String),
    /// Requested 1-based page number is outside `1..=total`.
    PageOutOfBounds { page: u32, total: u32 },
    /// Invalid parameter or enum value.
    InvalidArgument(String),
    /// Failed to locate or load the PDFium dynamic library.
    PdfiumBind(String),
    /// Runtime error reported by PDFium.
    Pdfium(String),
    /// Runtime error reported by the pure-Rust PDF renderer.
    Render(String),
    /// Image decoding or encoding failure.
    Image(String),
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg)
            | Self::PdfParse(msg)
            | Self::Encrypted(msg)
            | Self::InvalidPassword(msg)
            | Self::InvalidRange(msg)
            | Self::InvalidArgument(msg)
            | Self::PdfiumBind(msg)
            | Self::Pdfium(msg)
            | Self::Render(msg)
            | Self::Image(msg) => f.write_str(msg),
            Self::PageOutOfBounds { page, total } => {
                write!(f, "Page {page} is out of bounds (1..={total})")
            }
        }
    }
}

impl std::error::Error for PdfError {}

impl From<std::io::Error> for PdfError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Convenience result alias for `ralvah-pdf`.
pub type PdfResult<T> = Result<T, PdfError>;
