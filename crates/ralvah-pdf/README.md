# ralvah-pdf

Native Rust PDF manipulation toolkit (40+ operations & print imposition utilities) and optional 4-stage geometric PDF layout reconstructor extracted from **RAlvah**.

## Features
- **Pure Rust (`--no-default-features`):** zero C/C++ binaries required for:
  - *Core ops:* `merge`, `split`, `organize`/`reorder`, `rotate`, `crop`, `watermark`, image `signature`, `page_numbers`, `metadata`, `protect`/`unlock`, `compress`, `flatten`, structural `repair`, `images_to_pdf`, and Unicode `searchable_pdf`.
  - *Phase 1 tools (`tools`):* `resize_pdf`, `split_pdf_by_size`, `split_pdf_by_bookmarks`, `split_double_pages`, `interleave_pdfs`, `reverse_pdf`, `insert_blank_pages`, `overlay_pdf`, `add_image_watermark`, `extract_images_from_pdf`, `remove_images_from_pdf`, `remove_blank_pages`, `sanitize_pdf`, `extract_bookmarks`/`set_bookmarks`, and `list`/`extract`/`embed_attachment`.
  - *Print & imposition (`print`):* `nup_pdf` (`2/4/6/9/16-up`), `booklet_pdf` (saddle-stitch LTR/RTL), `prepare_manual_duplex`, `tile_pdf_for_poster`, `add_print_marks` (`TrimBox`/`BleedBox`/crop/registration marks), and `convert_pdf_color` (`Grayscale`, `BlackAndWhite`, `Invert`, `TonerSave`).
- **`pdfium` *(default)*:** PDFium-backed rendering, `redact_pdf`, `compare_pdfs`, `auto_crop_pdf`, PDF salvage in `repair_pdf`, and 4-stage geometric layout reconstruction.
- **`auto-pdfium`:** implies `pdfium` and automatically downloads/caches `bblanchon/pdfium-binaries` (`chromium/7881`) into the user cache directory when no local PDFium binary is present.
- **`render-pure`:** pure-Rust CPU PDF rasterization via `hayro` (no C/C++ binaries) enabling `pdf_to_images`, `pdf_to_images_bytes`, `render_pdf_*_to_rgb`, `auto_crop_pdf`, visual blank-page detection, and raster salvage fallback in `repair_pdf`.

## Runtime Setup

```toml
# 1) Pure Rust structural ops (zero C/C++ binaries)
ralvah-pdf = { version = "0.3", default-features = false }

# 2) Pure Rust + pure-Rust rasterization via hayro (zero C/C++ binaries)
ralvah-pdf = { version = "0.3", default-features = false, features = ["render-pure"] }

# 3) Default (PDFium dynamic library)
ralvah-pdf = "0.3"

# 4) Zero-setup PDFium (auto-downloads chromium/7881 on first use)
ralvah-pdf = { version = "0.3", features = ["auto-pdfium"] }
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
