use std::path::PathBuf;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as imp;

#[cfg(not(target_os = "windows"))]
mod unix;
#[cfg(not(target_os = "windows"))]
use unix as imp;

pub(crate) fn lib_names() -> &'static [&'static str] {
    imp::lib_names()
}

pub(crate) fn system_search_dirs() -> Vec<PathBuf> {
    imp::system_search_dirs()
}

pub(crate) fn push_library_candidates(candidates: &mut Vec<PathBuf>, p: PathBuf) {
    if p.is_file() {
        candidates.push(p);
    } else if p.is_dir() || p.extension().is_none() {
        for name in lib_names() {
            candidates.push(p.join(name));
        }
    } else {
        candidates.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_library_candidates_dir_and_file() {
        let mut out = Vec::new();
        push_library_candidates(&mut out, PathBuf::from("nonexistent_pdfium_dir"));
        assert_eq!(out.len(), lib_names().len());
        assert!(out[0].ends_with(lib_names()[0]));

        let mut file_out = Vec::new();
        #[cfg(target_os = "windows")]
        let sample = PathBuf::from("custom_pdfium.dll");
        #[cfg(not(target_os = "windows"))]
        let sample = PathBuf::from("custom_libpdfium.so");
        push_library_candidates(&mut file_out, sample.clone());
        assert_eq!(file_out, vec![sample]);
    }
}
