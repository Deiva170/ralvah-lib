# ralvah-lib

Native Rust PDF, multilingual OCR (**PP-OCRv5 / PP-OCRv6** + optional **PP-DocLayout / SLANet_plus** + GPU), and 100% pure-Rust Office document engines extracted from **RAlvah** as three independent MIT-licensed crates.

| Crate | Purpose |
|---|---|
| [`ralvah-pdf`](crates/ralvah-pdf) | 40+ PDF & print imposition operations (merge, split by range/size/bookmarks/spreads, resize, overlay, image watermark, bookmarks, attachments, image extract/remove, blank removal, sanitize, N-up, booklet, manual duplex, poster tiling, print marks, color conversion, auto-crop, protect/unlock, compress, redact, flatten, repair, compare, images ↔ PDF) + 4-stage geometric layout reconstructor |
| [`ralvah-ocr`](crates/ralvah-ocr) | Multilingual **PP-OCRv5 / PP-OCRv6** engine, optional **PP-DocLayout** neural layout & **SLANet_plus** table extraction (with XY-Cut fallback), DirectML/CUDA GPU acceleration, preprocessing, multi-image PDF separation, and searchable PDF output |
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
- **ONNX Runtime (`ralvah-ocr`):** default builds use CPU and work out of the box on Linux/macOS; enable `cuda`/`openvino` for GPU or `load-dynamic` in air-gapped Docker builds. Point `RALVAH_MODELS_DIR` to the downloaded PP-OCRv5 / PP-OCRv6 directory (requires `det` + `cls` + at least one language pack, or a PP-OCRv6 pack).
- **Fonts (`ralvah-office --features pdf-export`):** install `fonts-liberation`, `fonts-dejavu-core`, `fonts-crosextra-carlito`, `fonts-crosextra-caladea`, or pass `RALVAH_FONTS_DIR="/app/fonts:/extra/fonts"` (OS PATH separator `:` / `;` and commas are supported).
- **In-memory APIs (`Ralvah-Headless`):** all three crates expose byte-slice APIs (`*_bytes`), typed errors (`PdfError` / `OcrError` / `OfficeError`), and an owned `ralvah_ocr::OcrEngine` for concurrent server worker pools.

## License & Third-Party Assets

All Rust source code in this repository is licensed under the **MIT License** (`LICENSE`).
External runtime libraries and optional ONNX models keep their own open-source licenses — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

## Runtime Setup

1. **PDFium** (required for `pdfium`-backed rendering, layout reconstruction, `redact_pdf`, `compare_pdfs`, and PDF → PDF/A-2b):
   Set `RALVAH_PDFIUM_PATH` (or call `ralvah_pdf::set_pdfium_path(...)`), enable `auto-pdfium` to automatically download and cache `chromium/7881`, or use `default-features = false, features = ["render-pure"]` (`hayro`) for pure-Rust PDF rendering without C/C++ binaries.
2. **PP-OCRv5 / PP-OCRv6 ONNX models** (required for `ralvah-ocr`; `0.1.x` `PP-OCRv5`-only directories remain fully supported out of the box):
   ```powershell
   .\scripts\download_models.ps1                # PP-OCRv5 (0.1.x compatible)
   .\scripts\download_models.ps1 -IncludeV6 -IncludeLayout   # optional PP-OCRv6 + PP-DocLayout + SLANet_plus
   $env:RALVAH_MODELS_DIR = (Resolve-Path .\resources\models).Path
   ```
   ```bash
   ./scripts/download_models.sh                 # PP-OCRv5 (0.1.x compatible)
   ./scripts/download_models.sh --v6 --layout   # optional PP-OCRv6 + PP-DocLayout + SLANet_plus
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

## Upgrading from 0.1.x / 0.2.x to 0.3.0

- **From `0.2.x` to `0.3.0`:** 100% drop-in compatible across all three crates. `ralvah-pdf` only adds new pure-Rust modules/functions (`tools` and `print`); `ralvah-ocr` and `ralvah-office` have no API or runtime changes from `0.2.1`.
- **From `0.1.x` to `0.3.0`:**
  - **`ralvah-pdf`** and **`ralvah-office`**: 100% drop-in compatible with `0.1.x` (no breaking API or feature changes).
  - **`ralvah-ocr`**: all `0.1.x` functions (`run_ocr*`, `ocr_pdf_bytes`, `ocr_image_bytes`, `searchable_pdf_bytes`), language strings (`latin`, `multi`, `cyrillic`, `auto`), `PP-OCRv5`-only model directories, and `OcrPage` JSON payloads (new `regions`/`tables` fields use `#[serde(default)]`) remain compatible. Only exhaustive struct literals for `OcrOptions` or `OcrPage` written without `..Default::default()` need to add `..Default::default()` (or use `.with_model_version(...)` / `.with_layout_mode(...)` builders).

See [`CHANGELOG.md`](CHANGELOG.md) for full release notes.

## Publishing Order (crates.io)

1. `cargo publish -p ralvah-pdf`
2. `cargo publish -p ralvah-ocr`
3. `cargo publish -p ralvah-office`
