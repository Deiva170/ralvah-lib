# Changelog

All notable changes to `ralvah-lib` (`ralvah-pdf`, `ralvah-ocr`, and `ralvah-office`) are documented in this file.

## [0.3.1] - 2027-01-02

### Fixed
- **CI (`.github/workflows/ci.yml`):** removed the two redundant default-feature commands (`cargo test -p ralvah-pdf --lib tools::tests` and `print::tests`) from the asset-free `check` job (`ubuntu-latest` / `windows-latest`), which does not install `libpdfium`. In `v0.3.0`, that caused `print::tests::test_auto_crop_reduces_white_margins` to fail with `PdfiumBind` even though the exact same tests already run via `hayro` (`--no-default-features --features render-pure`) in the same job and via `libpdfium.so` in `ubuntu-pdfium`.
- Workspace and internal crate versions bumped to `0.3.1` with no runtime behavior or API changes from `0.3.0`.

## [0.3.0] - 2027-01-02

### Added
- **`ralvah-pdf` — Phase 1 (`tools.rs`, 11+ pure-Rust PDF tools, 0 new dependencies, path + `*_bytes` APIs):**
  - Shared vector Form XObject importer (`import_pages_as_forms`) with rotation-aware `placement_cm` (`Fit` / `Fill` / `Stretch`).
  - `resize_pdf` / `resize_pdf_bytes` (`A4`, `A3`, `A5`, `Letter`, `Legal`, `Custom`, auto-orientation).
  - `split_pdf_by_size`, `split_pdf_by_bookmarks`, and `split_double_pages` (`Vertical`/`Horizontal`, LTR/RTL, landscape-only option).
  - `interleave_pdfs` (with `reverse_second`), `reverse_pdf`, and `insert_blank_pages`.
  - `overlay_pdf` (`Foreground`/`Background`, `FirstPageOnly`/`RepeatAll`/`MatchPages`) and `add_image_watermark` (PNG/JPEG alpha, opacity, rotation, tiling).
  - `extract_images_from_pdf` (lossless JPEG passthrough + PNG for RGB/Gray/CMYK) and `remove_images_from_pdf` (including nested Form XObjects).
  - `remove_blank_pages` (structural stream heuristic + optional visual whiteness check under `pdfium`/`render-pure`).
  - `sanitize_pdf` (removes `/Info`, XMP `/Metadata`, `/OpenAction`, `/AA`, JavaScript, optional annotations/attachments).
  - `extract_bookmarks` / `set_bookmarks` and `list_attachments` / `extract_attachments` / `embed_attachment`.
- **`ralvah-pdf` — Phase 2 (`print.rs`, 7 print & imposition tools, 0 new dependencies, path + `*_bytes` APIs):**
  - `nup_pdf` (`2-up`, `4-up`, `6-up`, `9-up`, `16-up` vector grids with margins, gutter, borders, row/column order).
  - `booklet_pdf` (saddle-stitch imposition padded to multiple of 4, LTR/RTL, short/long-edge flip, optional fold line).
  - `prepare_manual_duplex` (emits odd/even PDFs with blank padding and optional even reversal).
  - `tile_pdf_for_poster` (`cols × rows` sheet tiling with overlap and cut guides).
  - `add_print_marks` (expands `MediaBox`, sets `TrimBox`/`BleedBox`, draws crop marks, registration targets, and page info label).
  - `convert_pdf_color` (`Grayscale`, `BlackAndWhite`, `Invert`, `TonerSave`) across content streams, Form XObjects, and embedded images.
  - `auto_crop_pdf` (under `pdfium` or `render-pure`): detects non-white content bounds and writes a clamped `CropBox`.
- **`ralvah-ocr` and `ralvah-office`:**
  - No code changes from `0.2.1`; versions bumped in lockstep with the workspace.

### Compatibility
- 100% backward-compatible with `0.2.x` and `0.1.x` APIs (`ralvah-pdf/src/ops.rs` public signatures unchanged).

## [0.2.1] - 2027-01-01

### Fixed
- **`ralvah-ocr`:**
  - **Script-aware hybrid `PP-OCRv6 → PP-OCRv5` per-crop rescue:** requires the rescued text to match the target pack's Unicode script (`Cyrillic`, `Korean`, `Arabic`, `Devanagari`) and beat the original `v6` score by `> 5%`, preventing `eslav` from overwriting Latin text.
  - **Empty-crop fallback short-circuit & no duplicate `PP-DocLayoutV3` load:** skips fallback when detection produces zero crops (`Diseño sin título.png`: `10828 ms → 4842 ms`, `-55.3%`), runs full-page `v5` candidates in `Geometric` mode, and re-finalizes the winner through the cached `v6` layout session (`02_ru_uk_cyrillic_pae`: `15386 ms → 12950 ms`, `-15.8%`, table preserved).
  - **Sparse-page neural layout skip:** skips `PP-DocLayoutV3` when zero boxes are found (and when `< 4` boxes in `OcrLayoutMode::Auto`), cutting `UCV.jpg` (`2043 ms → 178 ms`, `-91.3%`) and `firma_escaneada.png` (`1655 ms → 97 ms`, `-94.1%`). Explicit `OcrLayoutMode::Neural` still runs when text exists.
  - **`SLANet_plus` cell assignment:** `nearest_cell_index` now uses box-to-rectangle distance with a `4×` row penalty, preventing wrapped text from leaking upward into narrower cells in previous rows (`+2,935 cc` now lands cleanly in the `SUMMARY` row).
  - **Numbered-list spacing & status-bar CJK guard:** `clean_inline_punctuation_and_spaces` inserts a space after leading `1.La` / `10.Enfermería` markers without touching decimals/URLs; `strip_isolated_statusbar_cjk` removes isolated `1–4` Han icon artifacts beside `HH:MM` clocks (same box or adjacent same-line box) strictly on Latin/Cyrillic pages (`>= 40` alpha chars, `<= 4` Han chars total).
- **`ralvah-pdf` and `ralvah-office`:**
  - No code changes from `0.2.0`; version bumped in lockstep with the workspace.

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
