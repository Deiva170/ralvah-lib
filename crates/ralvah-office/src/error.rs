//! Typed error definitions for `ralvah-office`.

use std::fmt;

/// Error type returned by fallible `ralvah-office` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OfficeError {
    /// Filesystem or I/O error.
    Io(String),
    /// Document parsing error (malformed ZIP/XML/RTF/CSV/spreadsheet/HTML).
    Parse(String),
    /// Document serialization error.
    Serialize(String),
    /// Format is unrecognized or incompatible with the document kind / operation.
    UnsupportedFormat(String),
    /// Legacy binary format (`.doc`, `.ppt`) that cannot be read or written natively.
    LegacyFormat(String),
    /// No usable TrueType/OpenType fonts could be found for PDF rendering.
    NoFonts(String),
    /// Error during native PDF or PDF/A-2b rendering.
    Render(String),
    /// Operation requires a Cargo feature that is not enabled.
    FeatureDisabled(&'static str),
    /// Error originating from `ralvah-pdf` / PDFium.
    Pdf(String),
}

impl fmt::Display for OfficeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg)
            | Self::Parse(msg)
            | Self::Serialize(msg)
            | Self::UnsupportedFormat(msg)
            | Self::LegacyFormat(msg)
            | Self::NoFonts(msg)
            | Self::Render(msg)
            | Self::Pdf(msg) => f.write_str(msg),
            Self::FeatureDisabled(feat) => {
                write!(f, "Required feature `{feat}` is disabled in `ralvah-office`")
            }
        }
    }
}

impl std::error::Error for OfficeError {}

impl From<std::io::Error> for OfficeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[cfg(feature = "pdf-import")]
impl From<ralvah_pdf::PdfError> for OfficeError {
    fn from(err: ralvah_pdf::PdfError) -> Self {
        Self::Pdf(err.to_string())
    }
}

/// Convenience result alias for `ralvah-office`.
pub type OfficeResult<T> = Result<T, OfficeError>;
