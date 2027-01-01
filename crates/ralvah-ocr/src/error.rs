use std::fmt;

/// Typed error returned by `ralvah-ocr` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OcrError {
    /// Filesystem or I/O failure.
    Io(String),
    /// Required ONNX model or dictionary file could not be located.
    ModelNotFound(String),
    /// ONNX Runtime initialization, tensor, or inference failure.
    Inference(String),
    /// Image decoding, encoding, or dimension failure.
    Image(String),
    /// Invalid option, mode, or enum value.
    InvalidArgument(String),
    /// Requested operation requires a Cargo feature that is not enabled.
    FeatureDisabled(&'static str),
    /// PDF loading, rendering, or writing failure.
    Pdf(String),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg)
            | Self::ModelNotFound(msg)
            | Self::Inference(msg)
            | Self::Image(msg)
            | Self::InvalidArgument(msg)
            | Self::Pdf(msg) => f.write_str(msg),
            Self::FeatureDisabled(feature) => {
                write!(f, "This operation requires the `{feature}` Cargo feature")
            }
        }
    }
}

impl std::error::Error for OcrError {}

impl From<std::io::Error> for OcrError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
impl From<ralvah_pdf::PdfError> for OcrError {
    fn from(err: ralvah_pdf::PdfError) -> Self {
        Self::Pdf(err.to_string())
    }
}
