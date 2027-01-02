# Changelog

All notable changes to `ralvah-lib` (`ralvah-pdf`, `ralvah-ocr`, and `ralvah-office`) are documented in this file.

## [0.2.0] - 2027-01-01

### Added
- **`ralvah-ocr`:**
  - Unified multilingual **PP-OCRv6** support (`small`, `medium`, `tiny`) via `OcrModelVersion::{Auto, V5, V6}` and `OcrOptions::with_model_version(...)`.
  - Optional neural document layout (**PP-DocLayoutV3 / V4 / V2 / plus-L**) and table structure extraction (**SLANet_plus** → HTML/Markdown with `colspan`/`rowspan` and geometric fallback) via `OcrLayoutMode::{Auto, Geometric, Neural}` and `OcrOptions::with_layout_mode(...)`.
  - Structured output APIs: `ocr_file_structured`, `OcrEngine::ocr_image_structured`, `OcrEngine::{model_version, profile_id, has_neural_layout, has_table_structure}`, `OcrLayoutRegion`, `OcrRegionKind`, `OcrTable`, `OcrTableCell`, and additive `#[serde(default)]` `regions`/`tables` fields on `OcrPage`.
  - Hybrid **`PP-OCRv6 → PP-OCRv5` script rescue** in `Auto + Auto` mode (page-level fallback and per-weak-box rescue for installed extra `PP-OCRv5` packs such as `cyrillic`, `korean`, `arabic`, `devanagari` while preserving `PP-DocLayout` regions).
  - Pure-Rust PaddleX YAML dictionary/label parser, optional orientation classifier (`cls`), automatic logit→softmax handling in `decode_ctc_sequence`, and `REC_MAX_WIDTH` raised from `1280` to `2048` for improved long-line diacritics accuracy.
  - Opt-in flags in `scripts/download_models.ps1` (`-IncludeV6`, `-V6Only`, `-V6Tier`, `-IncludeLayout`) and `scripts/download_models.sh` (`--v6`, `--v6-only`, `--v6-tier=...`, `--layout`).
  - Updated `THIRD_PARTY_NOTICES.md` with Apache 2.0 notices for `PP-OCRv6` / `PP-DocLayoutV3` / `SLANet_plus` and MIT/Apache 2.0 notice for `hayro`.
- **`ralvah-office`:**
  - **PPTX** inheritance cascade across `theme` (`majorFont`/`minorFont`, `+mj-*`/`+mn-*`, `clrMap`), `slideMaster`, `slideLayout`, and `slide` placeholders (`txStyles` and `showMasterSp="0"`).
  - **DOCX** layout enhancements: `<w:keepNext/>`, `<w:keepLines/>`, widow/orphan control, floating tables (`<w:tblpPr>`, `<w:tblW>`, `<w:jc>`), anchored image wrapping (`<wp:anchor>`), and multi-column sections (`<w:sectPr><w:cols>`).
  - **XLSX** rendering support for `<mergeCells>` (horizontal and vertical spans without interior borders), `<cols>` widths, and `range.start()` cell origins.
- **`ralvah-pdf`:**
  - No code changes from `0.1.3`; version bumped in lockstep with the workspace.

### Compatibility with `0.1.x`
- **`ralvah-pdf` and `ralvah-office`:** 100% drop-in compatible with `0.1.x`.
- **`ralvah-ocr`:**
  - All `0.1.x` functions, `OcrLangProfile` strings (`latin`, `multi`, `cyrillic`, `auto`), and `PP-OCRv5`-only model directories continue to work without changes.
  - Existing serialized `OcrPage` JSON payloads without `regions` or `tables` deserialize cleanly via `#[serde(default)]`.
  - Struct literals for `OcrOptions` or `OcrPage` written exhaustively without `..Default::default()` must add `..Default::default()` (or use `.with_model_version(...)` / `.with_layout_mode(...)` builders).

### Known Limitations (Observed in `v0.1.3` vs `0.2.0` Release Benchmarks)
- `PP-OCRv6` may drop word spaces in certain bold headings/numbered lists on compressed mobile photos and can emit CJK glyphs on noisy UI status icons.
- Hybrid fallback currently wastes latency when `PP-OCRv6` detection yields zero crops on noisy images; `PP-DocLayoutV3` also adds ~1.5 s overhead on very sparse images.
- `eslav` (`cyrillic`) does not cover Serbian-specific Cyrillic glyphs (`Ђ`, `Љ`, `Њ`, `ћ`, `џ`); Korean/Arabic/Devanagari hybrid rescue requires downloading those optional `PP-OCRv5` packs.
- GPU EPs (`directml`/`cuda`) have not yet been benchmarked on `PP-OCRv6`, `PP-DocLayoutV3`, or `SLANet_plus`.

## [0.1.3] - 2026-12-31
- Eliminated mandatory `libpdfium` deployment friction across 3 layers: optional `pdfium` feature in `ralvah-pdf`, `auto-pdfium` downloader pinned to `chromium/7881` (`ureq 3` with `NativeTls`), and pure-Rust `render-pure` / `pdf-pure` rasterizer powered by `hayro 0.10.0`.

## [0.1.2] - 2026-12-30
- Multilingual OCR and Office rendering improvements, digit recognition fix, and expanded fidelity benchmark coverage.

## [0.1.1] - 2026-12-30
- Real-world PDF ↔ Office fidelity improvements, spacing/table fixes, and reusable `fidelity_bench` example.

## [0.1.0] - 2026-12-30
- Initial open-source extraction of `ralvah-pdf`, `ralvah-ocr`, and `ralvah-office` from RAlvah with decoupled feature flags and Linux/headless support.
