# ralvah-ocr

Native Rust multilingual **PP-OCRv5** OCR engine extracted from **RAlvah** (no Python runtime required).

## Features
- 4 language profiles: `latin` (32 languages incl. Spanish `ñ`, `¿`, `¡`, accents), `multi` (CJK + Japanese + Latin), `cyrillic`, and `auto` (Latin → CJK fallback)
- Optional **DirectML GPU** acceleration (`directml` feature enabled by default; `--no-default-features` for CPU-only)
- Pure-Rust preprocessing: adaptive shadow/illumination normalization, auto-deskew (`±12°`), oriented text-line crops via 2D central moments
- Multi-image PDF page separation (`--- Imagen N ---`) + recursive 2D XY-Cut reading order
- Smart post-processing: de-hyphenation, URL/decimal protection, Spanish/multilingual punctuation spacing
- Searchable PDF export (invisible WinAnsi text layer)

## Quick Start
Download the Apache 2.0 PP-OCRv5 weights with `scripts/download_models.*` and set `RALVAH_MODELS_DIR` (or call `ralvah_ocr::set_models_dir`).

```rust
use ralvah_ocr::{run_ocr_with_lang, set_models_dir};

fn main() -> Result<(), String> {
    set_models_dir("./resources/models");
    let res = run_ocr_with_lang("scan.pdf", "precise", "auto", "latin")?;
    println!("[{} | {}] {}", res.profile, res.backend, res.text);
    Ok(())
}
```
