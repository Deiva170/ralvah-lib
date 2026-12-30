# ralvah-ocr

Native Rust multilingual **PP-OCRv5** OCR engine extracted from **RAlvah** (no Python runtime required).

## Features
- 4 language profiles: `latin` (32 languages incl. Spanish `ñ`, `¿`, `¡`, accents), `multi` (CJK + Japanese + Latin), `cyrillic`, and `auto` (Latin → CJK fallback)
- Optional **DirectML GPU** acceleration (`directml` feature enabled by default; `--no-default-features` for CPU-only)
- Pure-Rust preprocessing: adaptive shadow/illumination normalization, auto-deskew (`±12°`), oriented text-line crops via 2D central moments
- Multi-image PDF page separation (`--- Imagen N ---`) + recursive 2D XY-Cut reading order
- Smart post-processing: de-hyphenation, URL/decimal protection, Spanish/multilingual punctuation spacing
- Searchable PDF export (invisible WinAnsi text layer)

## Cargo Features
- `pdf` *(default)*: PDF input rendering, multi-image PDF page separation, and searchable PDF output (`ralvah-pdf`, `pdfium-render`, `lopdf`)
- `directml`: optional DirectML GPU acceleration on Windows (opt-in so Linux/macOS compile with default features)
- `cuda` / `openvino` / `coreml`: optional execution providers forwarded to `ort`
- `load-dynamic`: load `libonnxruntime` dynamically at runtime (useful in air-gapped Linux/Docker containers)

> **Prerelease note:** depends on `ort = "2.0.0-rc.15"` until `ort 2.0.0` reaches stable.

For autonomous image-only OCR (CPU, zero PDF deps):
```toml
ralvah-ocr = { version = "0.1.0", default-features = false }
```
For Windows with DirectML GPU + PDF support:
```toml
ralvah-ocr = { version = "0.1.0", features = ["directml"] }
```
For Linux servers with CUDA + dynamic ONNX Runtime:
```toml
ralvah-ocr = { version = "0.1.0", features = ["cuda", "load-dynamic"] }
```

## Quick Start
Download the Apache 2.0 PP-OCRv5 weights with `scripts/download_models.*` and set `RALVAH_MODELS_DIR` (or call `ralvah_ocr::set_models_dir`).

```rust
use ralvah_ocr::{
    run_ocr_with_lang, set_models_dir, GpuMode, OcrError, OcrLangProfile, OcrMode,
};

fn main() -> Result<(), OcrError> {
    set_models_dir("./resources/models");
    let res = run_ocr_with_lang(
        "scan.pdf",
        OcrMode::Precise,
        GpuMode::Auto,
        OcrLangProfile::Latin,
    )?;
    println!("[{} | {}] {}", res.profile, res.backend, res.text);
    Ok(())
}
```
