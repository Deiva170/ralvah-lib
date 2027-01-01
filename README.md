# ralvah-lib

Native Rust PDF, multilingual OCR (**PP-OCRv5** + DirectML), and 100% pure-Rust Office document engines extracted from **RAlvah** as three independent MIT-licensed crates.

| Crate | Purpose |
|---|---|
| [`ralvah-pdf`](crates/ralvah-pdf) | 20+ PDF operations (merge, split, organize, rotate, crop, watermark, sign, page numbers, protect/unlock, compress, redact, flatten, repair, compare, images ↔ PDF) + 4-stage geometric layout reconstructor |
| [`ralvah-ocr`](crates/ralvah-ocr) | Multilingual **PP-OCRv5** engine (`latin`, `multi`, `cyrillic`, `auto`), optional DirectML GPU acceleration, shadow removal, auto-deskew, oriented text crops, multi-image PDF separation, 2D XY-Cut reading order, smart post-processing, and searchable PDF output |
| [`ralvah-office`](crates/ralvah-office) | 100% pure-Rust **DOCX, XLSX, PPTX, ODT, ODP, RTF, HTML, Markdown, and TXT** engine with optional **PDF → Office** reconstruction (`pdf-import`) and **Office/HTML → PDF & PDF/A-2b** rendering (`pdf-export`) (no external office suite required) |

## Feature Flags (Standalone Crates)

`ralvah-ocr` and `ralvah-office` can be used autonomously without depending on `ralvah-pdf`:

| Crate | Default features | Optional features | Minimal standalone usage |
|---|---|---|---|
| `ralvah-pdf` | `pdfium` | `auto-pdfium` (downloads `chromium/7881`), `render-pure` (pure-Rust `hayro`) | `default-features = false` → pure-Rust `lopdf` ops (zero C/C++ binaries) |
| `ralvah-ocr` | `pdf` *(CPU-safe on Linux/macOS)* | `pdf-pure` (`hayro`), `directml` (Windows), `cuda`, `openvino`, `coreml` (macOS), `load-dynamic` | `default-features = false` → CPU + image-only OCR (no `ralvah-pdf`, `pdfium-render`, or `lopdf`) |
| `ralvah-office` | `pdf-import`, `pdf-export` | — | `default-features = false` → Office read/write only (no `ralvah-pdf`, `krilla`, `fontdb`, or `ttf-parser`) |

You can also mix individual features, e.g. `ralvah-pdf` with `["auto-pdfium"]` (zero-setup PDFium download/cache), `ralvah-pdf` with `default-features = false, features = ["render-pure"]` (pure-Rust rasterization via `hayro`), `ralvah-ocr` with `["pdf-pure"]` (PDF OCR without PDFium), `ralvah-ocr` with `["directml"]` (Windows GPU), `ralvah-ocr` with `["cuda", "load-dynamic"]` (Linux server), or `ralvah-office` with `["pdf-export"]` (Office/HTML → PDF without PDFium).

## Linux / Headless Server Setup

- **PDFium (`ralvah-pdf` / `ralvah-ocr --features pdf` / `ralvah-office --features pdf-import`):** install `libpdfium.so` (`chromium/7881`+ ABI) in `/usr/local/lib` or `/usr/lib/x86_64-linux-gnu`, add its dir to `LD_LIBRARY_PATH`, or set `RALVAH_PDFIUM_PATH`.
- **ONNX Runtime (`ralvah-ocr`):** default builds use CPU and work out of the box on Linux/macOS; enable `cuda`/`openvino` for GPU or `load-dynamic` in air-gapped Docker builds. Point `RALVAH_MODELS_DIR` to the downloaded PP-OCRv5 directory (requires `det` + `cls` + at least one language pack).
- **Fonts (`ralvah-office --features pdf-export`):** install `fonts-liberation`, `fonts-dejavu-core`, `fonts-crosextra-carlito`, `fonts-crosextra-caladea`, or pass `RALVAH_FONTS_DIR="/app/fonts:/extra/fonts"` (OS PATH separator `:` / `;` and commas are supported).
- **In-memory APIs (`Ralvah-Headless`):** all three crates expose byte-slice APIs (`*_bytes`), typed errors (`PdfError` / `OcrError` / `OfficeError`), and an owned `ralvah_ocr::OcrEngine` for concurrent server worker pools.

## License & Third-Party Assets

All Rust source code in this repository is licensed under the **MIT License** (`LICENSE`).
External runtime libraries and optional ONNX models keep their own open-source licenses — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

## Runtime Setup

1. **PDFium** (required for `pdfium`-backed rendering, layout reconstruction, `redact_pdf`, `compare_pdfs`, and PDF → PDF/A-2b):
   Set `RALVAH_PDFIUM_PATH` (or call `ralvah_pdf::set_pdfium_path(...)`), enable `auto-pdfium` to automatically download and cache `chromium/7881`, or use `default-features = false, features = ["render-pure"]` (`hayro`) for pure-Rust PDF rendering without C/C++ binaries.
2. **PP-OCRv5 ONNX models** (required for `ralvah-ocr`):
   ```powershell
   .\scripts\download_models.ps1
   $env:RALVAH_MODELS_DIR = (Resolve-Path .\resources\models).Path
   ```
   ```bash
   ./scripts/download_models.sh
   export RALVAH_MODELS_DIR="$(pwd)/resources/models"
   ```
3. **Custom Fonts** (optional for `ralvah-office` Office → PDF in minimal containers):
   System TrueType/OpenType fonts are loaded automatically; optionally set `RALVAH_FONTS_DIR` or call `ralvah_office::add_font_dir(...)`.

## Running Tests

```bash
cargo check --workspace --examples
cargo doc --workspace --no-deps
cargo test --workspace
```

To run the reusable real-world fidelity benchmark against any folder of PDF/Office documents (produces `report.md`, `report.json`, and PNG previews):

```powershell
cargo run --release -p ralvah-office --example fidelity_bench -- <docs_dir> [out_dir]
.\scripts\run_fidelity_bench.ps1 -DocsDir <docs_dir> [-OutDir <out_dir>] [-PdfiumPath <dll>] [-ModelsDir <dir>] [-RunOcr]
```

## Publishing Order (crates.io)

1. `cargo publish -p ralvah-pdf`
2. `cargo publish -p ralvah-ocr`
3. `cargo publish -p ralvah-office`
