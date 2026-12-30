use std::path::PathBuf;

pub(crate) fn lib_names() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &["libpdfium.dylib", "pdfium.dylib"]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &["libpdfium.so", "libpdfium.so.1", "libpdfium.so.0", "pdfium.so"]
    }
}

pub(crate) fn system_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(target_os = "macos")]
    let env_var = "DYLD_LIBRARY_PATH";
    #[cfg(not(target_os = "macos"))]
    let env_var = "LD_LIBRARY_PATH";

    if let Ok(val) = std::env::var(env_var) {
        for p in std::env::split_paths(&val) {
            if !p.as_os_str().is_empty() {
                dirs.push(p);
            }
        }
    }

    #[cfg(target_os = "macos")]
    let fhs: &[&str] = &["/opt/homebrew/lib", "/usr/local/lib"];
    #[cfg(not(target_os = "macos"))]
    let fhs: &[&str] = &[
        "/usr/local/lib",
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/usr/lib64",
        "/usr/lib",
    ];

    for d in fhs {
        dirs.push(PathBuf::from(d));
    }
    dirs
}
