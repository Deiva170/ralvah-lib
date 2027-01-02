# ralvah-ocr

Native Rust multilingual **PP-OCRv5 / PP-OCRv6** OCR engine extracted from **RAlvah** (no Python runtime required).

## Features
- **PP-OCRv5** language packs: `latin`, `multi`, `cyrillic`, `korean`, `arabic`, `devanagari`, and `auto` (Latin → fallback)
- **PP-OCRv6** unified multilingual single-pass models (`small`, `tiny`, `medium`) via `OcrModelVersion::V6` or `Auto` (strongest for Latin + CJK; use PP-OCRv5 packs for Cyrillic, Korean, Arabic, or Devanagari)
- Optional neural document layout (**PP-DocLayoutV3/V4/V2/plus-L**) and table structure recognition (**SLANet_plus** → HTML/Markdown) with automatic fallback to fast 2D XY-Cut (`OcrLayoutMode::Auto | Geometric | Neural`)
- Optional **DirectML GPU** acceleration (`directml` opt-in feature; default builds are CPU-safe on all OSes)
- Pure-Rust preprocessing: adaptive shadow/illumination normalization, auto-deskew (`±12°`), oriented text-line crops via 2D central moments
- Multi-image PDF page separation (`--- Imagen N ---`) + recursive 2D XY-Cut reading order
- Smart post-processing: de-hyphenation, URL/decimal protection, Spanish/multilingual punctuation spacing
- Searchable PDF export (invisible WinAnsi / Unicode ActualText layer)

## Cargo Features
- `pdf` *(default)*: PDF input rendering, multi-image PDF page separation, and searchable PDF output (`ralvah-pdf`, `pdfium-render`, `lopdf`)
- `pdf-pure`: pure-Rust PDF rendering via `hayro` (`ralvah-pdf/render-pure`, `lopdf`) — zero `libpdfium` dependency
- `directml`: optional DirectML GPU acceleration on Windows (opt-in so Linux/macOS compile with default features)
- `cuda` / `openvino` / `coreml`: optional execution providers forwarded to `ort`
- `load-dynamic`: load `libonnxruntime` dynamically at runtime (useful in air-gapped Linux/Docker containers)

> **Prerelease note:** depends on `ort = "2.0.0-rc.15"` until `ort 2.0.0` reaches stable.

For autonomous image-only OCR (CPU, zero PDF deps):
```toml
ralvah-ocr = { version = "0.2", default-features = false }
```
For Windows with DirectML GPU + PDF support:
```toml
ralvah-ocr = { version = "0.2", features = ["directml"] }
```
For Linux servers with CUDA + dynamic ONNX Runtime:
```toml
ralvah-ocr = { version = "0.2", features = ["cuda", "load-dynamic"] }
```

> **0.1.x compatibility:** `0.1.x` `PP-OCRv5`-only model directories, functions, language strings, and serialized `OcrPage` JSON (without `regions`/`tables`) continue to work unchanged. When constructing `OcrOptions` as a struct literal, include `..Default::default()` (or use `.with_model_version(...)` / `.with_layout_mode(...)`).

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
