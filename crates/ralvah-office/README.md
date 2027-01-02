# ralvah-office

100% pure-Rust **DOCX, XLSX, PPTX, ODT, ODP, RTF, HTML, Markdown, and TXT** document engine with bidirectional **PDF ↔ Office** conversion and **PDF/A-2b** export — zero external office suite required.

## Features
- **Full-fidelity DOCX reader/writer:** styles, colors, shading, fonts, tables with `gridSpan`/`vMerge`, floating tables (`<w:tblpPr>`), anchored images, multi-column sections (`<w:cols>`), `keepNext`/`keepLines` & widow/orphan control, callout boxes, embedded images, page size/orientation (`w:orient`), exact page-break placement
- **Native ODT, ODP & RTF support:** pure-Rust ODT read/write, ODP slide parsing, and RTF parsing (Spanish escapes, Unicode, colors, styles, page breaks)
- **Spreadsheets & Presentations:** reading (`calamine`) with `<mergeCells>` and `<cols>` widths, styled XLSX writing (`rust_xlsxwriter`), CSV, and visual PPTX read/write with `theme` / `slideMaster` / `slideLayout` inheritance
- **Pure-Rust Office/HTML → PDF & PDF/A-2b:** rendered with `krilla`, `fontdb`, and `ttf-parser` using system fonts (or custom directories via `add_font_dir` / `RALVAH_FONTS_DIR`), exact font metrics, per-glyph fallback, wrapped tables with repeating headers, callout boxes, inline images, spreadsheets, visual slides, and archival PDF/A-2b compliance

## Cargo Features
- `pdf-import` *(default)*: **PDF → Office** reconstruction (`convert_pdf_for_edit`, `extract_pdf_visual_html`) and existing **PDF → PDF/A-2b** conversion via `ralvah-pdf`
- `pdf-export` *(default)*: **Office/HTML → PDF & PDF/A-2b** rendering (`office_to_pdf`, `html_to_pdf`, `pdf_to_pdfa`, `add_font_dir`) via `krilla`, `fontdb`, and `ttf-parser`

For Office read/write only (zero PDF dependencies):
```toml
ralvah-office = { version = "0.3", default-features = false }
```
For Office read/write + pure-Rust Office/HTML → PDF without PDFium/`ralvah-pdf`:
```toml
ralvah-office = { version = "0.3", default-features = false, features = ["pdf-export"] }
```

## Headless Linux Fonts
For accurate metrics on minimal Debian/Ubuntu/Alpine containers when `pdf-export` is enabled, install metric-compatible fonts (e.g. `fonts-liberation`, `fonts-dejavu-core`, `fonts-crosextra-carlito`, `fonts-crosextra-caladea`) or point `RALVAH_FONTS_DIR="/path/a:/path/b"` (or `ralvah_office::add_font_dir(...)`) to your TTF/OTF directory.

## Quick Start
```rust
use std::path::Path;
use ralvah_office::{
    convert_pdf_for_edit, office_to_pdf, pdf_to_pdfa, OfficeResult, PdfExportTarget,
};

fn main() -> OfficeResult<()> {
    let docx = convert_pdf_for_edit(
        "report.pdf",
        PdfExportTarget::Docx,
        Some(Path::new("report.docx")),
    )?;
    let pdf = office_to_pdf(&docx, Some(Path::new("report_roundtrip.pdf")))?;
    let pdfa = pdf_to_pdfa(&pdf, "report_archive.pdf")?;
    println!("Saved: {} -> {} -> {}", docx.display(), pdf.display(), pdfa.display());
    Ok(())
}
```
