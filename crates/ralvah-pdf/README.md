# ralvah-pdf

Native Rust PDF manipulation toolkit (20+ operations) and 4-stage geometric PDF layout reconstructor extracted from **RAlvah**.

## Features
- Merge, split, organize/reorder, rotate, crop
- Watermark, image signature, page numbers, metadata editing
- Protect / unlock (encryption), compress, redact, flatten, repair, compare
- PDF ↔ Images conversion
- 4-stage PDFium geometric layout reconstructor (`CropBox` normalization, priority table detection with `colspan`/`rowspan`, callout boxes, 2-column prose, vector rasterization)

## Runtime Setup
Bind dynamically to **PDFium** (`chromium/7881`+ ABI) via `RALVAH_PDFIUM_PATH` or `ralvah_pdf::set_pdfium_path`.

- **Windows:** place `pdfium.dll` next to your binary, in `resources/`, or set `RALVAH_PDFIUM_PATH`.
- **Linux:** install `libpdfium.so` (or `libpdfium.so.1` / `.0`) in `/usr/local/lib`, `/usr/lib/x86_64-linux-gnu`, `/usr/lib/aarch64-linux-gnu`, `/usr/lib64`, `/usr/lib`, add its directory to `LD_LIBRARY_PATH`, or set `RALVAH_PDFIUM_PATH`.
- **macOS:** place `libpdfium.dylib` in `/opt/homebrew/lib`, `/usr/local/lib`, `DYLD_LIBRARY_PATH`, or set `RALVAH_PDFIUM_PATH`.
- **Async servers (Tokio):** PDFium calls are blocking and serialized internally; wrap PDFium-backed operations in `tokio::task::spawn_blocking`.

## Example
```rust
use ralvah_pdf::{merge_pdfs, pdf_info};

fn main() -> Result<(), String> {
    let info = pdf_info("input.pdf")?;
    println!("Pages: {}", info.page_count);
    merge_pdfs(&["a.pdf".into(), "b.pdf".into()], "merged.pdf")?;
    Ok(())
}
```
