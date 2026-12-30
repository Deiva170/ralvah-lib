# ralvah-office

Native Rust **DOCX, XLSX, PPTX, ODT, HTML, Markdown, and TXT** document engine with high-fidelity **PDF → Office** conversion powered by `ralvah-pdf`.

## Features
- Full-fidelity DOCX reader/writer (styles, colors, shading, fonts, tables with `gridSpan`/`vMerge`, callout boxes, embedded images, page size/orientation `w:orient`, exact page-break placement)
- Spreadsheet reading (`calamine`) & styled XLSX writing (`rust_xlsxwriter`) + CSV
- PPTX reading/writing with visual slide reconstruction from PDF
- TXT / Markdown / HTML roundtrips with page-break support
- Optional external LibreOffice bridge (`office_to_pdf`, `html_to_pdf`, `pdf_to_pdfa`) via `RALVAH_LIBREOFFICE_PATH` or `set_libreoffice_path`

## Quick Start
```rust
use ralvah_office::convert_pdf_for_edit;

fn main() -> Result<(), String> {
    let out = convert_pdf_for_edit("report.pdf", "docx", Some("report.docx"))?;
    println!("Saved: {out}");
    Ok(())
}
```
