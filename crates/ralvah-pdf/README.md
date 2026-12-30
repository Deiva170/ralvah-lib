# ralvah-pdf

Native Rust PDF manipulation toolkit (20+ operations) and 4-stage geometric PDF layout reconstructor extracted from **RAlvah**.

## Features
- Merge, split, organize/reorder, rotate, crop
- Watermark, image signature, page numbers, metadata editing
- Protect / unlock (encryption), compress, redact, flatten, repair, compare
- PDF ↔ Images conversion
- 4-stage PDFium geometric layout reconstructor (`CropBox` normalization, priority table detection with `colspan`/`rowspan`, callout boxes, 2-column prose, vector rasterization)

## Runtime Setup
Bind dynamically to PDFium via `RALVAH_PDFIUM_PATH` or `ralvah_pdf::set_pdfium_path`.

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
