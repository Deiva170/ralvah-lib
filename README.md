# ralvah-lib

Native Rust PDF, multilingual OCR (**PP-OCRv5** + DirectML), and Office document engines extracted from **RAlvah** as three independent MIT-licensed crates.

| Crate | Purpose |
|---|---|
| [`ralvah-pdf`](crates/ralvah-pdf) | 20+ PDF operations (merge, split, organize, rotate, crop, watermark, sign, page numbers, protect/unlock, compress, redact, flatten, repair, compare, images ↔ PDF) + 4-stage geometric layout reconstructor |
| [`ralvah-ocr`](crates/ralvah-ocr) | Multilingual **PP-OCRv5** engine (`latin`, `multi`, `cyrillic`, `auto`), optional DirectML GPU acceleration, shadow removal, auto-deskew, oriented text crops, multi-image PDF separation, 2D XY-Cut reading order, smart post-processing, and searchable PDF output |
| [`ralvah-office`](crates/ralvah-office) | Read/write/convert **DOCX, XLSX, PPTX, ODT, HTML, Markdown, and TXT** with exact page size/orientation, styles, tables, images, and high-fidelity PDF → Office reconstruction |

## License & Third-Party Assets

All Rust source code in this repository is licensed under the **MIT License** (`LICENSE`).
External runtime libraries and optional ONNX models keep their own open-source licenses — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

## Runtime Setup

1. **PDFium** (required for rendering, layout reconstruction, and PDF OCR):
   Set `RALVAH_PDFIUM_PATH` (or call `ralvah_pdf::set_pdfium_path(...)`).
2. **PP-OCRv5 ONNX models** (required for `ralvah-ocr`):
   ```powershell
   .\scripts\download_models.ps1
   $env:RALVAH_MODELS_DIR = (Resolve-Path .\resources\models).Path
   ```
   ```bash
   ./scripts/download_models.sh
   export RALVAH_MODELS_DIR="$(pwd)/resources/models"
   ```
3. **LibreOffice** (optional, only for `office_to_pdf` / `pdf_to_pdfa`):
   Set `RALVAH_LIBREOFFICE_PATH` (or call `ralvah_office::set_libreoffice_path(...)`) or install LibreOffice on `PATH`.

## Running Tests

```bash
cargo check --workspace --examples
cargo doc --workspace --no-deps
cargo test --workspace
```

## Publishing Order (crates.io)

1. `cargo publish -p ralvah-pdf`
2. `cargo publish -p ralvah-ocr`
3. `cargo publish -p ralvah-office`
