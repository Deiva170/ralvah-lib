//! Opt-in automatic download and local caching of PDFium binaries (`chromium/7881`).

use crate::error::{PdfError, PdfResult};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Pinned `bblanchon/pdfium-binaries` Chromium build matching `pdfium-render`'s `pdfium_7881` ABI.
pub const PDFIUM_AUTO_BUILD: &str = "7881";

pub(crate) fn pdfium_archive_spec_for(os: &str, arch: &str) -> PdfResult<(&'static str, &'static str)> {
    match (os, arch) {
        ("windows", "x86_64") => Ok(("pdfium-win-x64.tgz", "bin/pdfium.dll")),
        ("windows", "aarch64") => Ok(("pdfium-win-arm64.tgz", "bin/pdfium.dll")),
        ("windows", "x86") => Ok(("pdfium-win-x86.tgz", "bin/pdfium.dll")),
        ("linux", "x86_64") => Ok(("pdfium-linux-x64.tgz", "lib/libpdfium.so")),
        ("linux", "aarch64") => Ok(("pdfium-linux-arm64.tgz", "lib/libpdfium.so")),
        ("macos", "aarch64") => Ok(("pdfium-mac-arm64.tgz", "lib/libpdfium.dylib")),
        ("macos", "x86_64") => Ok(("pdfium-mac-x64.tgz", "lib/libpdfium.dylib")),
        _ => Err(PdfError::PdfiumBind(format!(
            "Unsupported platform for auto-pdfium download: {os}/{arch} (set RALVAH_PDFIUM_PATH manually)"
        ))),
    }
}

pub(crate) fn pdfium_archive_spec() -> PdfResult<(&'static str, &'static str)> {
    pdfium_archive_spec_for(std::env::consts::OS, std::env::consts::ARCH)
}

pub(crate) fn pdfium_download_url(archive: &str) -> String {
    format!(
        "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F{PDFIUM_AUTO_BUILD}/{archive}"
    )
}

fn resolve_cache_dir_from(
    override_dir: Option<&str>,
    local_app_data: Option<&str>,
    xdg_cache_home: Option<&str>,
    home: Option<&str>,
    os: &str,
) -> PathBuf {
    if let Some(dir) = override_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    match os {
        "windows" => {
            if let Some(base) = local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(base).join("ralvah").join("pdfium").join(PDFIUM_AUTO_BUILD);
            }
            std::env::temp_dir().join(format!("ralvah-pdfium-{PDFIUM_AUTO_BUILD}"))
        }
        "macos" => {
            if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(h)
                    .join("Library")
                    .join("Caches")
                    .join("ralvah")
                    .join("pdfium")
                    .join(PDFIUM_AUTO_BUILD);
            }
            std::env::temp_dir().join(format!("ralvah-pdfium-{PDFIUM_AUTO_BUILD}"))
        }
        _ => {
            if let Some(xdg) = xdg_cache_home.map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(xdg).join("ralvah").join("pdfium").join(PDFIUM_AUTO_BUILD);
            }
            if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(h)
                    .join(".cache")
                    .join("ralvah")
                    .join("pdfium")
                    .join(PDFIUM_AUTO_BUILD);
            }
            std::env::temp_dir().join(format!("ralvah-pdfium-{PDFIUM_AUTO_BUILD}"))
        }
    }
}

pub(crate) fn pdfium_cache_dir() -> PathBuf {
    let override_dir = std::env::var("RALVAH_PDFIUM_CACHE_DIR").ok();
    let local_app_data = std::env::var("LOCALAPPDATA").ok();
    let xdg_cache_home = std::env::var("XDG_CACHE_HOME").ok();
    let home = std::env::var("HOME").ok();
    resolve_cache_dir_from(
        override_dir.as_deref(),
        local_app_data.as_deref(),
        xdg_cache_home.as_deref(),
        home.as_deref(),
        std::env::consts::OS,
    )
}

fn target_library_path_in(cache_dir: &Path, lib_rel_path: &str) -> PdfResult<PathBuf> {
    let file_name = Path::new(lib_rel_path)
        .file_name()
        .ok_or_else(|| PdfError::PdfiumBind(format!("Invalid PDFium relative path: {lib_rel_path}")))?;
    Ok(cache_dir.join(file_name))
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

/// Returns the cached PDFium dynamic library path if already downloaded, without touching the network.
pub fn cached_pdfium_path() -> Option<PathBuf> {
    let (_, lib_rel_path) = pdfium_archive_spec().ok()?;
    let target = target_library_path_in(&pdfium_cache_dir(), lib_rel_path).ok()?;
    is_non_empty_file(&target).then_some(target)
}

fn is_offline_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true")
    )
}

fn normalize_tar_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    raw.trim_start_matches("./").to_string()
}

fn ensure_pdfium_library_in(cache_dir: &Path, offline: bool) -> PdfResult<PathBuf> {
    let (archive, lib_rel_path) = pdfium_archive_spec()?;
    let target = target_library_path_in(cache_dir, lib_rel_path)?;
    if is_non_empty_file(&target) {
        return Ok(target);
    }
    if offline {
        return Err(PdfError::PdfiumBind(
            "RALVAH_PDFIUM_OFFLINE is set and PDFium is not cached".to_string(),
        ));
    }

    fs::create_dir_all(cache_dir).map_err(|e| {
        PdfError::Io(format!(
            "Failed to create PDFium cache dir '{}': {e}",
            cache_dir.display()
        ))
    })?;

    let url = pdfium_download_url(archive);
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build();
    let agent = ureq::Agent::new_with_config(ureq::Agent::config_builder().tls_config(tls).build());
    let response = agent.get(&url).call().map_err(|e| {
        PdfError::PdfiumBind(format!("Failed to download PDFium from {url}: {e}"))
    })?;
    let reader = response.into_body().into_reader();
    let gz = flate2::read::GzDecoder::new(reader);
    let mut tar_archive = tar::Archive::new(gz);

    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let suffix = format!("/{file_name}");
    let tmp_path = cache_dir.join(format!("{file_name}.tmp.{}", Uuid::new_v4()));

    let mut extracted = false;
    let entries = tar_archive.entries().map_err(|e| {
        PdfError::PdfiumBind(format!("Failed to read PDFium archive {archive}: {e}"))
    })?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| {
            PdfError::PdfiumBind(format!("Failed to read entry in PDFium archive {archive}: {e}"))
        })?;
        let entry_path = entry.path().map_err(|e| {
            PdfError::PdfiumBind(format!("Invalid entry path in PDFium archive {archive}: {e}"))
        })?;
        let normalized = normalize_tar_path(&entry_path);
        if normalized == lib_rel_path || normalized.ends_with(&suffix) {
            let mut out = fs::File::create(&tmp_path).map_err(|e| {
                PdfError::Io(format!("Failed to create temp PDFium file '{}': {e}", tmp_path.display()))
            })?;
            if let Err(e) = io::copy(&mut entry, &mut out) {
                let _ = fs::remove_file(&tmp_path);
                return Err(PdfError::PdfiumBind(format!(
                    "Failed to extract PDFium library from {archive}: {e}"
                )));
            }
            extracted = true;
            break;
        }
    }

    if !extracted {
        let _ = fs::remove_file(&tmp_path);
        return Err(PdfError::PdfiumBind(format!(
            "Could not find '{lib_rel_path}' inside downloaded archive {archive}"
        )));
    }

    if let Err(e) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        // Another process may have finished extracting the same target concurrently.
        if is_non_empty_file(&target) {
            return Ok(target);
        }
        return Err(PdfError::Io(format!(
            "Failed to move extracted PDFium library to '{}': {e}",
            target.display()
        )));
    }

    Ok(target)
}

/// Ensures the pinned PDFium dynamic library (`chromium/7881`) is present in the local cache,
/// downloading and atomically extracting it from `bblanchon/pdfium-binaries` if absent.
pub fn ensure_pdfium_library() -> PdfResult<PathBuf> {
    if let Some(cached) = cached_pdfium_path() {
        return Ok(cached);
    }
    let offline = is_offline_flag(std::env::var("RALVAH_PDFIUM_OFFLINE").ok().as_deref());
    ensure_pdfium_library_in(&pdfium_cache_dir(), offline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_pdfium_spec_url_and_cache_dir() {
        let (archive, rel) = pdfium_archive_spec().expect("current platform should be supported");
        assert!(archive.ends_with(".tgz"));
        assert!(rel.contains("pdfium"));

        let url = pdfium_download_url(archive);
        assert!(url.contains("chromium%2F7881"), "unexpected url: {url}");
        assert!(url.ends_with(archive));

        let custom = resolve_cache_dir_from(
            Some("C:\\custom\\pdfium-cache"),
            Some("C:\\Users\\x\\AppData\\Local"),
            Some("/xdg"),
            Some("/home/x"),
            "windows",
        );
        assert_eq!(custom, PathBuf::from("C:\\custom\\pdfium-cache"));

        let win_default = resolve_cache_dir_from(
            None,
            Some("C:\\LocalApp"),
            None,
            None,
            "windows",
        );
        assert_eq!(win_default, PathBuf::from("C:\\LocalApp\\ralvah\\pdfium\\7881"));

        let linux_default = resolve_cache_dir_from(None, None, Some("/tmp/xdg"), Some("/home/u"), "linux");
        assert_eq!(linux_default, PathBuf::from("/tmp/xdg/ralvah/pdfium/7881"));

        let mac_default = resolve_cache_dir_from(None, None, None, Some("/Users/u"), "macos");
        assert_eq!(mac_default, PathBuf::from("/Users/u/Library/Caches/ralvah/pdfium/7881"));

        assert!(is_offline_flag(Some("1")));
        assert!(is_offline_flag(Some("TRUE")));
        assert!(!is_offline_flag(Some("0")));
        assert!(!is_offline_flag(None));

        let empty_dir = std::env::temp_dir().join(format!("ralvah_auto_offline_{}", Uuid::new_v4()));
        let err = ensure_pdfium_library_in(&empty_dir, true).unwrap_err();
        assert!(err.to_string().contains("RALVAH_PDFIUM_OFFLINE"));
    }

    #[test]
    #[ignore = "downloads PDFium chromium/7881 from GitHub"]
    fn test_auto_pdfium_live_download_and_bind() {
        let path = ensure_pdfium_library().expect("download pdfium");
        assert!(is_non_empty_file(&path), "expected non-empty library at {}", path.display());
        let pdfium = crate::bind_pdfium().expect("bind downloaded pdfium");
        assert!(pdfium.create_new_pdf().is_ok());
    }
}
