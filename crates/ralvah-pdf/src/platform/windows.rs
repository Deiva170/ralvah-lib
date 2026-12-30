use std::path::PathBuf;

pub(crate) fn lib_names() -> &'static [&'static str] {
    &["pdfium.dll"]
}

pub(crate) fn system_search_dirs() -> Vec<PathBuf> {
    Vec::new()
}
