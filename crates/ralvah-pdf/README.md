# ralvah-pdf

Native Rust PDF manipulation toolkit (20+ operations) and optional 4-stage geometric PDF layout reconstructor extracted from **RAlvah**.

## Features
- **Pure Rust (`--no-default-features`):** zero C/C++ binaries required for `merge`, `split`, `organize`/`reorder`, `rotate`, `crop`, `watermark`, image `signature`, `page_numbers`, `metadata`, `protect`/`unlock`, `compress`, `flatten`, structural `repair`, `images_to_pdf`, and Unicode `searchable_pdf`.
- **`pdfium` *(default)*:** PDFium-backed rendering, `redact_pdf`, `compare_pdfs`, PDF salvage in `repair_pdf`, and 4-stage geometric layout reconstruction (`CropBox` normalization, priority table detection with `colspan`/`rowspan`, callout boxes, 2-column prose, vector rasterization).
- **`auto-pdfium`:** implies `pdfium` and automatically downloads/caches `bblanchon/pdfium-binaries` (`chromium/7881`) into the user cache directory when no local PDFium binary is present.
- **`render-pure`:** pure-Rust CPU PDF rasterization via `hayro` (no C/C++ binaries) enabling `pdf_to_images`, `pdf_to_images_bytes`, `render_pdf_*_to_rgb`, and raster salvage fallback in `repair_pdf`.

## Runtime Setup

```toml
# 1) Pure Rust structural ops (zero C/C++ binaries)
ralvah-pdf = { version = "0.2", default-features = false }

# 2) Pure Rust + pure-Rust rasterization via hayro (zero C/C++ binaries)
ralvah-pdf = { version = "0.2", default-features = false, features = ["render-pure"] }

# 3) Default (PDFium dynamic library)
ralvah-pdf = "0.2"

# 4) Zero-setup PDFium (auto-downloads chromium/7881 on first use)
ralvah-pdf = { version = "0.2", features = ["auto-pdfium"] }
```

When using `pdfium` without `auto-pdfium`, bind dynamically to **PDFium** (`chromium/7881`+ ABI) via `RALVAH_PDFIUM_PATH` or `ralvah_pdf::set_pdfium_path`:

- **Windows:** place `pdfium.dll` next to your binary, in `resources/`, or set `RALVAH_PDFIUM_PATH`.
- **Linux:** install `libpdfium.so` (or `libpdfium.so.1` / `.0`) in `/usr/local/lib`, `/usr/lib/x86_64-linux-gnu`, `/usr/lib/aarch64-linux-gnu`, `/usr/lib64`, `/usr/lib`, add its directory to `LD_LIBRARY_PATH`, or set `RALVAH_PDFIUM_PATH`.
- **macOS:** place `libpdfium.dylib` in `/opt/homebrew/lib`, `/usr/local/lib`, `DYLD_LIBRARY_PATH`, or set `RALVAH_PDFIUM_PATH`.
- **Offline `auto-pdfium`:** set `RALVAH_PDFIUM_OFFLINE=1` to forbid network downloads, or `RALVAH_PDFIUM_CACHE_DIR` to relocate the cache.
- **Async servers (Tokio):** PDFium calls are blocking and serialized internally; wrap PDFium-backed operations in `tokio::task::spawn_blocking`.

## Example
```rust
use ralvah_pdf::{merge_pdfs, pdf_info, PdfResult};

fn main() -> PdfResult<()> {
    let info = pdf_info("input.pdf")?;
    println!("Pages: {}", info.page_count);
    merge_pdfs(&["a.pdf", "b.pdf"], "merged.pdf")?;
    Ok(())
}
```
