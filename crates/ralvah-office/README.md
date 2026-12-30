# ralvah-office

100% pure-Rust **DOCX, XLSX, PPTX, ODT, ODP, RTF, HTML, Markdown, and TXT** document engine with bidirectional **PDF ↔ Office** conversion and **PDF/A-2b** export — zero external office suite required.

## Features
- **Full-fidelity DOCX reader/writer:** styles, colors, shading, fonts, tables with `gridSpan`/`vMerge`, callout boxes, embedded images, page size/orientation (`w:orient`), exact page-break placement
- **Native ODT, ODP & RTF support:** pure-Rust ODT read/write, ODP slide parsing, and RTF parsing (Spanish escapes, Unicode, colors, styles, page breaks)
- **Spreadsheets & Presentations:** reading (`calamine`), styled XLSX writing (`rust_xlsxwriter`), CSV, and visual PPTX read/write
- **Pure-Rust Office/HTML → PDF & PDF/A-2b:** rendered with `krilla`, `fontdb`, and `ttf-parser` using system fonts (or custom directories via `add_font_dir` / `RALVAH_FONTS_DIR`), exact font metrics, per-glyph fallback, wrapped tables with repeating headers, callout boxes, inline images, spreadsheets, visual slides, and archival PDF/A-2b compliance

## Quick Start
```rust
use ralvah_office::{convert_pdf_for_edit, office_to_pdf, pdf_to_pdfa};

fn main() -> Result<(), String> {
    let docx = convert_pdf_for_edit("report.pdf", "docx", Some("report.docx"))?;
    let pdf = office_to_pdf(&docx, Some("report_roundtrip.pdf"))?;
    let pdfa = pdf_to_pdfa(&pdf, "report_archive.pdf")?;
    println!("Saved: {docx} -> {pdf} -> {pdfa}");
    Ok(())
}
```
