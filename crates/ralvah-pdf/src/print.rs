//! Phase 2 PDF printing & imposition utilities built on `lopdf` and `image`,
//! reusing the shared vector Form XObject importer in [`crate::tools`].

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use image::{DynamicImage, Rgb, RgbImage};
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use serde::{Deserialize, Serialize};

use crate::error::{PdfError, PdfResult};
use crate::ops::{
    build_document_from_pages, encode_jpeg, ensure_standard_font, get_inherited_box, load_doc,
    load_doc_mem, save_doc_atomic, save_doc_to_bytes, to_win_ansi_bytes, write_bytes_atomic,
};
use crate::tools::{
    add_page_to_doc, color_space_components, concat_cm, create_empty_document, draw_form_cmd,
    import_pages_as_forms, placement_cm, rect_to_pdf_array, PageSize, ResizeMode,
};

// ---------------------------------------------------------------------------
// Public configuration & result types
// ---------------------------------------------------------------------------

/// Grid layout options for [`nup_pdf`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NupOptions {
    pub cols: u32,
    pub rows: u32,
    pub sheet_size: PageSize,
    pub landscape: bool,
    pub margin_pt: f32,
    pub gutter_pt: f32,
    pub draw_border: bool,
    pub column_major: bool,
}

impl Default for NupOptions {
    fn default() -> Self {
        Self::two_up(PageSize::A4)
    }
}

impl NupOptions {
    pub fn two_up(sheet_size: PageSize) -> Self {
        Self {
            cols: 2,
            rows: 1,
            sheet_size,
            landscape: true,
            margin_pt: 18.0,
            gutter_pt: 12.0,
            draw_border: false,
            column_major: false,
        }
    }

    pub fn four_up(sheet_size: PageSize) -> Self {
        Self {
            cols: 2,
            rows: 2,
            sheet_size,
            landscape: false,
            margin_pt: 18.0,
            gutter_pt: 10.0,
            draw_border: false,
            column_major: false,
        }
    }

    pub fn six_up(sheet_size: PageSize) -> Self {
        Self {
            cols: 3,
            rows: 2,
            sheet_size,
            landscape: true,
            margin_pt: 16.0,
            gutter_pt: 10.0,
            draw_border: false,
            column_major: false,
        }
    }

    pub fn nine_up(sheet_size: PageSize) -> Self {
        Self {
            cols: 3,
            rows: 3,
            sheet_size,
            landscape: false,
            margin_pt: 14.0,
            gutter_pt: 8.0,
            draw_border: false,
            column_major: false,
        }
    }

    pub fn sixteen_up(sheet_size: PageSize) -> Self {
        Self {
            cols: 4,
            rows: 4,
            sheet_size,
            landscape: false,
            margin_pt: 12.0,
            gutter_pt: 6.0,
            draw_border: false,
            column_major: false,
        }
    }
}

/// Saddle-stitch imposition options for [`booklet_pdf`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BookletOptions {
    pub sheet_size: PageSize,
    pub margin_pt: f32,
    pub gutter_pt: f32,
    pub right_to_left: bool,
    /// When `true` (default), back sides stay upright (duplex flip on short edge).
    /// When `false`, back sides are rotated 180° (duplex flip on long edge).
    pub short_edge_flip: bool,
    pub draw_fold_line: bool,
}

impl Default for BookletOptions {
    fn default() -> Self {
        Self {
            sheet_size: PageSize::A4,
            margin_pt: 12.0,
            gutter_pt: 12.0,
            right_to_left: false,
            short_edge_flip: true,
            draw_fold_line: true,
        }
    }
}

/// Options for [`prepare_manual_duplex`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ManualDuplexOptions {
    pub reverse_even: bool,
    pub pad_even_with_blank: bool,
}

impl Default for ManualDuplexOptions {
    fn default() -> Self {
        Self {
            reverse_even: true,
            pad_even_with_blank: true,
        }
    }
}

/// File output paths produced by [`prepare_manual_duplex`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualDuplexResult {
    pub odd_path: PathBuf,
    pub even_path: PathBuf,
    pub odd_pages: u32,
    pub even_pages: u32,
    pub padded_blank: bool,
}

/// In-memory buffers produced by [`prepare_manual_duplex_bytes`].
#[derive(Debug, Clone)]
pub struct ManualDuplexBytes {
    pub odd_pdf: Vec<u8>,
    pub even_pdf: Vec<u8>,
    pub odd_pages: u32,
    pub even_pages: u32,
    pub padded_blank: bool,
}

/// Tiling options for [`tile_pdf_for_poster`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PosterOptions {
    pub cols: u32,
    pub rows: u32,
    pub sheet_size: PageSize,
    pub landscape: bool,
    pub overlap_pt: f32,
    pub margin_pt: f32,
    pub draw_cut_marks: bool,
}

impl Default for PosterOptions {
    fn default() -> Self {
        Self {
            cols: 2,
            rows: 2,
            sheet_size: PageSize::A4,
            landscape: false,
            overlap_pt: 14.0,
            margin_pt: 18.0,
            draw_cut_marks: true,
        }
    }
}

/// Pre-press options for [`add_print_marks`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PrintMarksOptions {
    pub bleed_pt: f32,
    pub mark_margin_pt: f32,
    pub crop_marks: bool,
    pub registration_marks: bool,
    pub page_info_label: bool,
}

impl Default for PrintMarksOptions {
    fn default() -> Self {
        Self {
            bleed_pt: 8.5, // ~3 mm
            mark_margin_pt: 36.0,
            crop_marks: true,
            registration_marks: true,
            page_info_label: true,
        }
    }
}

/// Color conversion mode for [`convert_pdf_color`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ColorConversionMode {
    Grayscale,
    BlackAndWhite { threshold: u8 },
    Invert,
    TonerSave { lightness: f32 },
}

/// Parameters for [`auto_crop_pdf`] (requires `pdfium` or `render-pure`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AutoCropOptions {
    pub white_threshold: u8,
    pub padding_pt: f32,
    pub dpi: u32,
}

impl Default for AutoCropOptions {
    fn default() -> Self {
        Self {
            white_threshold: 248,
            padding_pt: 6.0,
            dpi: 100,
        }
    }
}

// ---------------------------------------------------------------------------
// 1. N-up imposition
// ---------------------------------------------------------------------------

fn nup_doc(doc: &Document, opts: &NupOptions) -> PdfResult<Document> {
    let cols = opts.cols.max(1);
    let rows = opts.rows.max(1);
    let per_sheet = (cols * rows) as usize;
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    if page_nums.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    let (sw, sh) = opts.sheet_size.oriented(opts.landscape);
    let margin = opts.margin_pt.max(0.0);
    let gutter = opts.gutter_pt.max(0.0);
    let cell_w = ((sw - 2.0 * margin - gutter * (cols.saturating_sub(1)) as f32) / cols as f32).max(1.0);
    let cell_h = ((sh - 2.0 * margin - gutter * (rows.saturating_sub(1)) as f32) / rows as f32).max(1.0);

    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;

    for chunk in page_nums.chunks(per_sheet) {
        let mut content = Vec::new();
        let mut xobjs = Vec::with_capacity(chunk.len());
        for (idx, &pnum) in chunk.iter().enumerate() {
            let (col, row) = if opts.column_major {
                ((idx as u32) / rows, (idx as u32) % rows)
            } else {
                ((idx as u32) % cols, (idx as u32) / cols)
            };
            let tx = margin + col as f32 * (cell_w + gutter);
            let ty = sh - margin - (row + 1) as f32 * cell_h - row as f32 * gutter;
            let form = &forms[&pnum];
            let name = format!("P{idx}");
            let cm = placement_cm(form.bbox, form.rot_deg, [tx, ty, cell_w, cell_h], ResizeMode::Fit);
            content.extend(draw_form_cmd(&name, cm, Some([tx, ty, cell_w, cell_h]), None));
            if opts.draw_border {
                content.extend(
                    format!("q 0.5 w 0.65 G {tx:.3} {ty:.3} {cell_w:.3} {cell_h:.3} re S Q\n")
                        .into_bytes(),
                );
            }
            xobjs.push((name, form.xobj_id));
        }
        add_page_to_doc(&mut out, pages_id, sw, sh, content, xobjs, vec![])?;
    }
    out.compress();
    Ok(out)
}

pub fn nup_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &NupOptions,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = nup_doc(&doc, opts)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn nup_pdf_bytes(bytes: &[u8], opts: &NupOptions) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = nup_doc(&doc, opts)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 2. Booklet / Saddle-stitch imposition
// ---------------------------------------------------------------------------

fn booklet_doc(doc: &Document, opts: &BookletOptions) -> PdfResult<Document> {
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    let n = page_nums.len();
    if n == 0 {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let total = ((n + 3) / 4) * 4;
    let sheets = total / 4;
    let (sw, sh) = opts.sheet_size.oriented(true);
    let margin = opts.margin_pt.max(0.0);
    let gutter = opts.gutter_pt.max(0.0);
    let slot_w = ((sw - 2.0 * margin - gutter) * 0.5).max(1.0);
    let slot_h = (sh - 2.0 * margin).max(1.0);

    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;

    let emit_spread = |dst: &mut Document,
                       left_p: usize,
                       right_p: usize,
                       rotate_180: bool|
     -> PdfResult<()> {
        let (lp, rp) = if opts.right_to_left {
            (right_p, left_p)
        } else {
            (left_p, right_p)
        };
        let mut content = Vec::new();
        let mut xobjs = Vec::new();
        let slots = [(margin, lp, "L"), (margin + slot_w + gutter, rp, "R")];
        for (tx, p_idx, name) in slots {
            if p_idx >= 1 && p_idx <= n {
                let pnum = page_nums[p_idx - 1];
                let form = &forms[&pnum];
                let cm = placement_cm(
                    form.bbox,
                    form.rot_deg,
                    [tx, margin, slot_w, slot_h],
                    ResizeMode::Fit,
                );
                content.extend(draw_form_cmd(
                    name,
                    cm,
                    Some([tx, margin, slot_w, slot_h]),
                    None,
                ));
                xobjs.push((name.to_string(), form.xobj_id));
            }
        }
        if opts.draw_fold_line {
            let fx = sw * 0.5;
            content.extend(
                format!("q 0.4 w 0.6 G [4 4] 0 d {fx:.3} 0 m {fx:.3} {sh:.3} l S Q\n").into_bytes(),
            );
        }
        if rotate_180 {
            let mut rotated = Vec::with_capacity(content.len() + 64);
            rotated.extend_from_slice(format!("q -1 0 0 -1 {sw:.3} {sh:.3} cm\n").as_bytes());
            rotated.extend_from_slice(&content);
            rotated.extend_from_slice(b"Q\n");
            content = rotated;
        }
        add_page_to_doc(dst, pages_id, sw, sh, content, xobjs, vec![])?;
        Ok(())
    };

    for s in 0..sheets {
        let front_l = total - 2 * s;
        let front_r = 2 * s + 1;
        let back_l = 2 * s + 2;
        let back_r = total - 2 * s - 1;
        emit_spread(&mut out, front_l, front_r, false)?;
        emit_spread(&mut out, back_l, back_r, !opts.short_edge_flip)?;
    }

    out.compress();
    Ok(out)
}

pub fn booklet_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &BookletOptions,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = booklet_doc(&doc, opts)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn booklet_pdf_bytes(bytes: &[u8], opts: &BookletOptions) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = booklet_doc(&doc, opts)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 3. Manual duplex helper
// ---------------------------------------------------------------------------

pub fn prepare_manual_duplex_bytes(
    bytes: &[u8],
    opts: &ManualDuplexOptions,
) -> PdfResult<ManualDuplexBytes> {
    let doc = load_doc_mem(bytes)?;
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    if pages.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    let odd_nums: Vec<u32> = pages.iter().copied().filter(|p| p % 2 == 1).collect();
    let mut even_nums: Vec<u32> = pages.iter().copied().filter(|p| p % 2 == 0).collect();
    let odd_pages = odd_nums.len() as u32;
    let padded_blank = opts.pad_even_with_blank && (odd_nums.len() > even_nums.len());

    let mut odd_doc = build_document_from_pages(&[(&doc, odd_nums, vec![None; odd_pages as usize])])?;
    odd_doc.compress();
    let odd_pdf = save_doc_to_bytes(&mut odd_doc)?;

    if opts.reverse_even {
        even_nums.reverse();
    }
    let (even_pdf, even_pages) = if even_nums.is_empty() && !padded_blank {
        let (mut empty, pid) = create_empty_document();
        add_page_to_doc(&mut empty, pid, 595.28, 841.89, Vec::new(), vec![], vec![])?;
        (save_doc_to_bytes(&mut empty)?, 1)
    } else if padded_blank {
        // When reversed, blank pad goes first (representing the missing back of the last odd sheet).
        let (mut edoc, epages_id) = create_empty_document();
        let ref_pid = doc.get_pages()[&pages[0]];
        let ref_box = get_inherited_box(&doc, ref_pid, b"MediaBox").unwrap_or([0.0, 0.0, 595.28, 841.89]);
        let (bw, bh) = ((ref_box[2] - ref_box[0]).abs().max(1.0), (ref_box[3] - ref_box[1]).abs().max(1.0));
        let forms = if even_nums.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            import_pages_as_forms(&mut edoc, &doc, &even_nums)?
        };
        if opts.reverse_even {
            add_page_to_doc(&mut edoc, epages_id, bw, bh, Vec::new(), vec![], vec![])?;
        }
        for pnum in &even_nums {
            let f = &forms[pnum];
            let (ew, eh) = f.effective_dims();
            let cm = placement_cm(f.bbox, f.rot_deg, [0.0, 0.0, ew, eh], ResizeMode::Stretch);
            add_page_to_doc(
                &mut edoc,
                epages_id,
                ew,
                eh,
                draw_form_cmd("P0", cm, None, None),
                vec![("P0".into(), f.xobj_id)],
                vec![],
            )?;
        }
        if !opts.reverse_even {
            add_page_to_doc(&mut edoc, epages_id, bw, bh, Vec::new(), vec![], vec![])?;
        }
        edoc.compress();
        (save_doc_to_bytes(&mut edoc)?, (even_nums.len() + 1) as u32)
    } else {
        let len = even_nums.len();
        let mut edoc = build_document_from_pages(&[(&doc, even_nums, vec![None; len])])?;
        edoc.compress();
        (save_doc_to_bytes(&mut edoc)?, len as u32)
    };

    Ok(ManualDuplexBytes {
        odd_pdf,
        even_pdf,
        odd_pages,
        even_pages,
        padded_blank,
    })
}

pub fn prepare_manual_duplex(
    path: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    opts: &ManualDuplexOptions,
) -> PdfResult<ManualDuplexResult> {
    let raw = fs::read(path.as_ref())
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.as_ref().display())))?;
    let stem = path
        .as_ref()
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("duplex");
    let res = prepare_manual_duplex_bytes(&raw, opts)?;
    let dir = output_dir.as_ref();
    fs::create_dir_all(dir)
        .map_err(|e| PdfError::Io(format!("Failed to create dir '{}': {e}", dir.display())))?;
    let odd_path = write_bytes_atomic(&dir.join(format!("{stem}_odd.pdf")), &res.odd_pdf)?;
    let even_path = write_bytes_atomic(&dir.join(format!("{stem}_even.pdf")), &res.even_pdf)?;
    Ok(ManualDuplexResult {
        odd_path,
        even_path,
        odd_pages: res.odd_pages,
        even_pages: res.even_pages,
        padded_blank: res.padded_blank,
    })
}

// ---------------------------------------------------------------------------
// 4. Poster / Tiling
// ---------------------------------------------------------------------------

fn poster_doc(doc: &Document, opts: &PosterOptions) -> PdfResult<Document> {
    let cols = opts.cols.max(1);
    let rows = opts.rows.max(1);
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    if page_nums.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    let (sw, sh) = opts.sheet_size.oriented(opts.landscape);
    let margin = opts.margin_pt.max(0.0);
    let print_w = (sw - 2.0 * margin).max(20.0);
    let print_h = (sh - 2.0 * margin).max(20.0);
    let overlap = opts.overlap_pt.max(0.0).min(print_w * 0.25).min(print_h * 0.25);

    let total_w = cols as f32 * print_w - (cols - 1) as f32 * overlap;
    let total_h = rows as f32 * print_h - (rows - 1) as f32 * overlap;
    let step_x = (print_w - overlap).max(1.0);
    let step_y = (print_h - overlap).max(1.0);

    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;

    for pnum in page_nums {
        let form = &forms[&pnum];
        let base_cm = placement_cm(
            form.bbox,
            form.rot_deg,
            [0.0, 0.0, total_w, total_h],
            ResizeMode::Fit,
        );
        for row in 0..rows {
            for col in 0..cols {
                let tile_x = col as f32 * step_x;
                let tile_y = (rows - 1 - row) as f32 * step_y;
                let shift = [1.0, 0.0, 0.0, 1.0, margin - tile_x, margin - tile_y];
                let cm = concat_cm(shift, base_cm);
                let mut content = draw_form_cmd("P0", cm, Some([margin, margin, print_w, print_h]), None);
                if opts.draw_cut_marks {
                    content.extend(
                        format!(
                            "q 0.4 w 0.45 G [3 3] 0 d {margin:.3} {margin:.3} {print_w:.3} {print_h:.3} re S Q\n"
                        )
                        .into_bytes(),
                    );
                }
                add_page_to_doc(
                    &mut out,
                    pages_id,
                    sw,
                    sh,
                    content,
                    vec![("P0".into(), form.xobj_id)],
                    vec![],
                )?;
            }
        }
    }
    out.compress();
    Ok(out)
}

pub fn tile_pdf_for_poster(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &PosterOptions,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = poster_doc(&doc, opts)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn tile_pdf_for_poster_bytes(bytes: &[u8], opts: &PosterOptions) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = poster_doc(&doc, opts)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 5. Pre-press print marks (TrimBox, BleedBox, crop & registration marks)
// ---------------------------------------------------------------------------

fn print_marks_doc(doc: &Document, opts: &PrintMarksOptions) -> PdfResult<Document> {
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    if page_nums.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let mark_m = opts.mark_margin_pt.max(12.0);
    let bleed = opts.bleed_pt.max(0.0).min(mark_m - 2.0);

    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;

    for pnum in page_nums {
        let form = &forms[&pnum];
        let (pw, ph) = form.effective_dims();
        let sw = pw + 2.0 * mark_m;
        let sh = ph + 2.0 * mark_m;
        let tx0 = mark_m;
        let ty0 = mark_m;
        let tx1 = mark_m + pw;
        let ty1 = mark_m + ph;

        let cm = placement_cm(form.bbox, form.rot_deg, [tx0, ty0, pw, ph], ResizeMode::Stretch);
        let mut content = draw_form_cmd("P0", cm, None, None);

        let mut marks = String::from("q 0.35 w 0 0 0 RG\n");
        let gap = (bleed + 3.0).max(4.0);
        let len = (mark_m - gap - 4.0).clamp(6.0, 22.0);

        if opts.crop_marks {
            // 4 corners (8 strokes)
            for &(x, dx) in &[(tx0, -1.0_f32), (tx1, 1.0_f32)] {
                for &(y, dy) in &[(ty0, -1.0_f32), (ty1, 1.0_f32)] {
                    marks.push_str(&format!(
                        "{:.3} {y:.3} m {:.3} {y:.3} l S\n",
                        x + dx * gap,
                        x + dx * (gap + len)
                    ));
                    marks.push_str(&format!(
                        "{x:.3} {:.3} m {x:.3} {:.3} l S\n",
                        y + dy * gap,
                        y + dy * (gap + len)
                    ));
                }
            }
        }

        if opts.registration_marks {
            let r = 4.0_f32;
            let pts = [
                (sw * 0.5, ty0 - mark_m * 0.5),
                (sw * 0.5, ty1 + mark_m * 0.5),
                (tx0 - mark_m * 0.5, sh * 0.5),
                (tx1 + mark_m * 0.5, sh * 0.5),
            ];
            for (cx, cy) in pts {
                marks.push_str(&format!(
                    "{:.3} {cy:.3} m {:.3} {cy:.3} l S\n{cx:.3} {:.3} m {cx:.3} {:.3} l S\n",
                    cx - r * 1.5,
                    cx + r * 1.5,
                    cy - r * 1.5,
                    cy + r * 1.5
                ));
                // Approximate circle via small octagon path for zero dependency simplicity.
                marks.push_str(&format!(
                    "{:.3} {cy:.3} m {:.3} {:.3} l {cx:.3} {:.3} l {:.3} {:.3} l {:.3} {cy:.3} l {:.3} {:.3} l {cx:.3} {:.3} l {:.3} {:.3} l s\n",
                    cx + r,
                    cx + r * 0.707, cy + r * 0.707,
                    cy + r,
                    cx - r * 0.707, cy + r * 0.707,
                    cx - r,
                    cx - r * 0.707, cy - r * 0.707,
                    cy - r,
                    cx + r * 0.707, cy - r * 0.707
                ));
            }
        }

        if opts.page_info_label {
            let label = format!("Page {pnum} | Trim {pw:.0}x{ph:.0} pt | Bleed {bleed:.1} pt");
            let esc = to_win_ansi_bytes(&label)
                .into_iter()
                .map(|b| match b {
                    b'\\' => "\\\\".to_string(),
                    b'(' => "\\(".to_string(),
                    b')' => "\\)".to_string(),
                    c => (c as char).to_string(),
                })
                .collect::<String>();
            marks.push_str(&format!(
                "BT /RalvahPMF 6.5 Tf 0 0 0 rg {:.3} {:.3} Td ({esc}) Tj ET\n",
                tx0,
                ty1 + gap + 3.0
            ));
        }

        marks.push_str("Q\n");
        content.extend(marks.into_bytes());

        let page_id = add_page_to_doc(
            &mut out,
            pages_id,
            sw,
            sh,
            content,
            vec![("P0".into(), form.xobj_id)],
            vec![],
        )?;
        if opts.page_info_label {
            ensure_standard_font(&mut out, page_id, b"RalvahPMF", b"Helvetica")?;
        }
        if let Ok(pd) = out.get_dictionary_mut(page_id) {
            pd.set(b"TrimBox", rect_to_pdf_array([tx0, ty0, tx1, ty1]));
            pd.set(
                b"BleedBox",
                rect_to_pdf_array([tx0 - bleed, ty0 - bleed, tx1 + bleed, ty1 + bleed]),
            );
        }
    }

    out.compress();
    Ok(out)
}

pub fn add_print_marks(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &PrintMarksOptions,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = print_marks_doc(&doc, opts)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn add_print_marks_bytes(bytes: &[u8], opts: &PrintMarksOptions) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = print_marks_doc(&doc, opts)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 6. Color conversion (Grayscale, B&W, Invert, TonerSave)
// ---------------------------------------------------------------------------

fn obj_as_f32(o: &Object) -> Option<f32> {
    match o {
        Object::Real(r) => Some(*r as f32),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    }
}

fn transform_rgb(r: f32, g: f32, b: f32, mode: ColorConversionMode) -> (f32, f32, f32) {
    let (r, g, b) = (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
    match mode {
        ColorConversionMode::Grayscale => {
            let l = (0.299 * r + 0.587 * g + 0.114 * b).clamp(0.0, 1.0);
            (l, l, l)
        }
        ColorConversionMode::BlackAndWhite { threshold } => {
            let l = 0.299 * r + 0.587 * g + 0.114 * b;
            let v = if l >= threshold as f32 / 255.0 { 1.0 } else { 0.0 };
            (v, v, v)
        }
        ColorConversionMode::Invert => (1.0 - r, 1.0 - g, 1.0 - b),
        ColorConversionMode::TonerSave { lightness } => {
            let f = lightness.clamp(0.0, 0.85);
            (r + (1.0 - r) * f, g + (1.0 - g) * f, b + (1.0 - b) * f)
        }
    }
}

fn rewrite_color_stream(bytes: &[u8], mode: ColorConversionMode) -> Option<Vec<u8>> {
    let content = Content::decode(bytes).ok()?;
    let mut ops = Vec::with_capacity(content.operations.len());
    for op in content.operations {
        match op.operator.as_str() {
            "rg" | "RG" if op.operands.len() >= 3 => {
                if let (Some(r), Some(g), Some(b)) = (
                    obj_as_f32(&op.operands[0]),
                    obj_as_f32(&op.operands[1]),
                    obj_as_f32(&op.operands[2]),
                ) {
                    let (nr, ng, nb) = transform_rgb(r, g, b, mode);
                    let stroke = op.operator == "RG";
                    match mode {
                        ColorConversionMode::Grayscale | ColorConversionMode::BlackAndWhite { .. } => {
                            ops.push(Operation::new(
                                if stroke { "G" } else { "g" },
                                vec![Object::Real(nr as f64)],
                            ));
                        }
                        _ => {
                            ops.push(Operation::new(
                                &op.operator,
                                vec![
                                    Object::Real(nr as f64),
                                    Object::Real(ng as f64),
                                    Object::Real(nb as f64),
                                ],
                            ));
                        }
                    }
                    continue;
                }
            }
            "k" | "K" if op.operands.len() >= 4 => {
                if let (Some(c), Some(m), Some(y), Some(k)) = (
                    obj_as_f32(&op.operands[0]),
                    obj_as_f32(&op.operands[1]),
                    obj_as_f32(&op.operands[2]),
                    obj_as_f32(&op.operands[3]),
                ) {
                    let r = (1.0 - c) * (1.0 - k);
                    let g = (1.0 - m) * (1.0 - k);
                    let b = (1.0 - y) * (1.0 - k);
                    let (nr, ng, nb) = transform_rgb(r, g, b, mode);
                    let stroke = op.operator == "K";
                    ops.push(Operation::new(
                        if stroke { "RG" } else { "rg" },
                        vec![
                            Object::Real(nr as f64),
                            Object::Real(ng as f64),
                            Object::Real(nb as f64),
                        ],
                    ));
                    continue;
                }
            }
            "sc" | "scn" | "SC" | "SCN" if op.operands.len() == 3 => {
                if let (Some(r), Some(g), Some(b)) = (
                    obj_as_f32(&op.operands[0]),
                    obj_as_f32(&op.operands[1]),
                    obj_as_f32(&op.operands[2]),
                ) {
                    let (nr, ng, nb) = transform_rgb(r, g, b, mode);
                    ops.push(Operation::new(
                        &op.operator,
                        vec![
                            Object::Real(nr as f64),
                            Object::Real(ng as f64),
                            Object::Real(nb as f64),
                        ],
                    ));
                    continue;
                }
            }
            "g" | "G" if !op.operands.is_empty() => {
                if let Some(gv) = obj_as_f32(&op.operands[0]) {
                    let (ng, _, _) = transform_rgb(gv, gv, gv, mode);
                    ops.push(Operation::new(&op.operator, vec![Object::Real(ng as f64)]));
                    continue;
                }
            }
            _ => {}
        }
        ops.push(op);
    }
    Content { operations: ops }.encode().ok()
}

fn transform_embedded_image(stream: &mut Stream, comps: usize, mode: ColorConversionMode) {
    let is_img = stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image");
    if !is_img {
        return;
    }
    let filter_is_jpeg = stream.dict.get(b"Filter").and_then(Object::as_name).ok() == Some(b"DCTDecode");
    let width = stream.dict.get(b"Width").and_then(Object::as_i64).unwrap_or(0) as u32;
    let height = stream.dict.get(b"Height").and_then(Object::as_i64).unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return;
    }

    let img_opt: Option<RgbImage> = if filter_is_jpeg {
        image::load_from_memory(&stream.content)
            .ok()
            .map(|d| d.to_rgb8())
    } else {
        let raw = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        let px = (width as usize).saturating_mul(height as usize);
        match comps {
            1 if raw.len() >= px => {
                let mut rgb = Vec::with_capacity(px * 3);
                for &g in &raw[..px] {
                    rgb.extend_from_slice(&[g, g, g]);
                }
                RgbImage::from_raw(width, height, rgb)
            }
            3 if raw.len() >= px * 3 => RgbImage::from_raw(width, height, raw[..px * 3].to_vec()),
            4 if raw.len() >= px * 4 => {
                let mut rgb = Vec::with_capacity(px * 3);
                for cmyk in raw[..px * 4].chunks_exact(4) {
                    let (c, m, y, k) = (
                        cmyk[0] as f32 / 255.0,
                        cmyk[1] as f32 / 255.0,
                        cmyk[2] as f32 / 255.0,
                        cmyk[3] as f32 / 255.0,
                    );
                    rgb.push(((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8);
                    rgb.push(((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8);
                    rgb.push(((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8);
                }
                RgbImage::from_raw(width, height, rgb)
            }
            _ => None,
        }
    };

    let Some(mut rgb) = img_opt else {
        return;
    };
    for p in rgb.pixels_mut() {
        let (nr, ng, nb) = transform_rgb(
            p[0] as f32 / 255.0,
            p[1] as f32 / 255.0,
            p[2] as f32 / 255.0,
            mode,
        );
        *p = Rgb([
            (nr * 255.0).round().clamp(0.0, 255.0) as u8,
            (ng * 255.0).round().clamp(0.0, 255.0) as u8,
            (nb * 255.0).round().clamp(0.0, 255.0) as u8,
        ]);
    }
    if let Ok(jpeg) = encode_jpeg(&rgb, 85) {
        stream.dict.set(b"ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        stream.dict.set(b"BitsPerComponent", Object::Integer(8));
        stream.dict.set(b"Filter", Object::Name(b"DCTDecode".to_vec()));
        stream.dict.set(b"Length", Object::Integer(jpeg.len() as i64));
        stream.content = jpeg;
    }
}

fn convert_pdf_color_doc(doc: &mut Document, mode: ColorConversionMode) -> PdfResult<()> {
    let page_ids: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    if page_ids.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    for pid in &page_ids {
        let raw = doc.get_page_content(*pid);
        let rewritten = rewrite_color_stream(&raw, mode).unwrap_or(raw);
        let final_content = if matches!(mode, ColorConversionMode::Invert) {
            let bbox = get_inherited_box(doc, *pid, b"MediaBox").unwrap_or([0.0, 0.0, 612.0, 792.0]);
            let [x0, y0, x1, y1] = bbox;
            let mut prefix = format!(
                "q 0 0 0 rg {:.3} {:.3} {:.3} {:.3} re f Q\n",
                x0,
                y0,
                (x1 - x0).abs(),
                (y1 - y0).abs()
            )
            .into_bytes();
            prefix.extend_from_slice(&rewritten);
            prefix
        } else {
            rewritten
        };
        let mut st = Stream::new(Dictionary::new(), final_content);
        let _ = st.compress();
        let sid = doc.add_object(st);
        if let Ok(pd) = doc.get_dictionary_mut(*pid) {
            pd.set(b"Contents", Object::Reference(sid));
        }
    }

    // Rewrite Form XObjects and embedded images once per ObjectId.
    let mut visited = HashSet::new();
    let all_ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    for oid in all_ids {
        if !visited.insert(oid) {
            continue;
        }
        let subtype = doc
            .get_object(oid)
            .and_then(Object::as_stream)
            .ok()
            .and_then(|s| s.dict.get(b"Subtype").and_then(Object::as_name).ok())
            .map(|n| n.to_vec());
        match subtype.as_deref() {
            Some(b"Form") => {
                if let Ok(Object::Stream(ref mut s)) = doc.get_object_mut(oid) {
                    if let Ok(raw) = s.decompressed_content() {
                        if let Some(new_c) = rewrite_color_stream(&raw, mode) {
                            s.set_plain_content(new_c);
                            let _ = s.compress();
                        }
                    }
                }
            }
            Some(b"Image") => {
                let comps = doc
                    .get_object(oid)
                    .and_then(Object::as_stream)
                    .map(|s| color_space_components(doc, s.dict.get(b"ColorSpace").ok()))
                    .unwrap_or(3);
                if let Ok(Object::Stream(ref mut s)) = doc.get_object_mut(oid) {
                    transform_embedded_image(s, comps, mode);
                }
            }
            _ => {}
        }
    }

    doc.compress();
    Ok(())
}

pub fn convert_pdf_color(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    mode: ColorConversionMode,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    convert_pdf_color_doc(&mut doc, mode)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn convert_pdf_color_bytes(bytes: &[u8], mode: ColorConversionMode) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    convert_pdf_color_doc(&mut doc, mode)?;
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// 7. Auto-crop white margins (requires pdfium or render-pure)
// ---------------------------------------------------------------------------

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
fn detect_content_bbox_px(img: &RgbImage, white_thresh: u8) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = img.dimensions();
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;

    for (x, y, p) in img.enumerate_pixels() {
        if p[0] < white_thresh || p[1] < white_thresh || p[2] < white_thresh {
            found = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    found.then_some((min_x, min_y, max_x + 1, max_y + 1))
}

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn auto_crop_pdf_bytes(bytes: &[u8], opts: &AutoCropOptions) -> PdfResult<Vec<u8>> {
    let dpi = opts.dpi.clamp(36, 300);
    let imgs = crate::ops::render_pdf_bytes_to_rgb(bytes, dpi)?;
    let mut doc = load_doc_mem(bytes)?;
    let pages = doc.get_pages();

    for (pnum, pid) in pages {
        let Some((img, _, _)) = imgs.get((pnum - 1) as usize) else {
            continue;
        };
        let Some((px0, py0, px1, py1)) = detect_content_bbox_px(img, opts.white_threshold) else {
            continue; // leave all-white pages untouched
        };
        let [mx0, my0, mx1, my1] =
            get_inherited_box(&doc, pid, b"MediaBox").unwrap_or([0.0, 0.0, 612.0, 792.0]);
        let mw = (mx1 - mx0).abs().max(1.0);
        let mh = (my1 - my0).abs().max(1.0);
        let iw = img.width().max(1) as f32;
        let ih = img.height().max(1) as f32;
        let pad = opts.padding_pt.max(0.0);

        // Map top-down image pixels to bottom-up PDF coordinates inside MediaBox.
        let cx0 = (mx0 + (px0 as f32 / iw) * mw - pad).clamp(mx0, mx1 - 1.0);
        let cx1 = (mx0 + (px1 as f32 / iw) * mw + pad).clamp(cx0 + 1.0, mx1);
        let cy0 = (my0 + ((ih - py1 as f32) / ih) * mh - pad).clamp(my0, my1 - 1.0);
        let cy1 = (my0 + ((ih - py0 as f32) / ih) * mh + pad).clamp(cy0 + 1.0, my1);

        if let Ok(pd) = doc.get_dictionary_mut(pid) {
            pd.set(b"CropBox", rect_to_pdf_array([cx0, cy0, cx1, cy1]));
        }
    }
    doc.compress();
    save_doc_to_bytes(&mut doc)
}

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn auto_crop_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &AutoCropOptions,
) -> PdfResult<PathBuf> {
    let raw = fs::read(path.as_ref())
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.as_ref().display())))?;
    let out = auto_crop_pdf_bytes(&raw, opts)?;
    write_bytes_atomic(output_path.as_ref(), &out)
}

// Keep unused imports clean across feature combinations.
#[allow(dead_code)]
fn _unused_check(_: DynamicImage, _: &Path) -> PdfResult<()> {
    let _ = fs::metadata(Path::new("."));
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{create_sample_pdf, pdf_info_bytes};
    use uuid::Uuid;

    fn sample_bytes(texts: &[&str]) -> Vec<u8> {
        let tmp = std::env::temp_dir().join(format!("ralvah_print_{}.pdf", Uuid::new_v4()));
        create_sample_pdf(&tmp, texts);
        let bytes = fs::read(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        bytes
    }

    fn page1_dims(bytes: &[u8]) -> (f32, f32) {
        let doc = load_doc_mem(bytes).unwrap();
        let pid = doc.get_pages()[&1];
        let b = get_inherited_box(&doc, pid, b"MediaBox").unwrap_or([0.0, 0.0, 612.0, 792.0]);
        ((b[2] - b[0]).abs(), (b[3] - b[1]).abs())
    }

    #[test]
    fn test_nup_2up_and_4up() {
        let src = sample_bytes(&["P1", "P2", "P3", "P4", "P5"]);
        let two = nup_pdf_bytes(&src, &NupOptions::two_up(PageSize::A4)).unwrap();
        let i2 = pdf_info_bytes(&two).unwrap();
        assert_eq!(i2.page_count, 3);
        let (w2, h2) = page1_dims(&two);
        assert!(w2 > h2, "2-up A4 should be landscape");

        let four = nup_pdf_bytes(&src, &NupOptions::four_up(PageSize::Letter)).unwrap();
        assert_eq!(pdf_info_bytes(&four).unwrap().page_count, 2);
    }

    #[test]
    fn test_booklet_page_counts_and_modes() {
        for (in_pages, expected_spreads) in [(3, 2), (4, 2), (8, 4)] {
            let labels: Vec<String> = (1..=in_pages).map(|i| format!("Page {i}")).collect();
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let src = sample_bytes(&refs);
            let out = booklet_pdf_bytes(
                &src,
                &BookletOptions {
                    short_edge_flip: false,
                    right_to_left: in_pages == 3,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(pdf_info_bytes(&out).unwrap().page_count, expected_spreads);
        }
    }

    #[test]
    fn test_manual_duplex_five_pages() {
        let src = sample_bytes(&["1", "2", "3", "4", "5"]);
        let res = prepare_manual_duplex_bytes(&src, &ManualDuplexOptions::default()).unwrap();
        assert_eq!(res.odd_pages, 3);
        assert_eq!(res.even_pages, 3);
        assert!(res.padded_blank);
        assert_eq!(pdf_info_bytes(&res.odd_pdf).unwrap().page_count, 3);
        assert_eq!(pdf_info_bytes(&res.even_pdf).unwrap().page_count, 3);
    }

    #[test]
    fn test_poster_tiling_2x2() {
        let src = sample_bytes(&["Poster"]);
        let tiled = tile_pdf_for_poster_bytes(
            &src,
            &PosterOptions {
                cols: 2,
                rows: 2,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(pdf_info_bytes(&tiled).unwrap().page_count, 4);
    }

    #[test]
    fn test_print_marks_boxes_and_dimensions() {
        let src = sample_bytes(&["Card"]);
        let (ow, oh) = page1_dims(&src);
        let marked = add_print_marks_bytes(&src, &PrintMarksOptions::default()).unwrap();
        let (mw, mh) = page1_dims(&marked);
        assert!((mw - (ow + 72.0)).abs() < 1.0);
        assert!((mh - (oh + 72.0)).abs() < 1.0);

        let doc = load_doc_mem(&marked).unwrap();
        let pid = doc.get_pages()[&1];
        let pd = doc.get_dictionary(pid).unwrap();
        assert!(pd.has(b"TrimBox"));
        assert!(pd.has(b"BleedBox"));
    }

    #[test]
    fn test_color_conversion_handles_iccbased_image_and_scn_ops() {
        let rewritten = rewrite_color_stream(b"0.9 0.1 0.1 scn\n", ColorConversionMode::Grayscale)
            .expect("rewrite scn");
        let decoded = Content::decode(&rewritten).unwrap();
        assert_eq!(decoded.operations.len(), 1);
        assert_eq!(decoded.operations[0].operator, "scn");
        let vals: Vec<f32> = decoded.operations[0]
            .operands
            .iter()
            .filter_map(obj_as_f32)
            .collect();
        assert_eq!(vals.len(), 3);
        assert!((vals[0] - vals[1]).abs() < 1e-4 && (vals[1] - vals[2]).abs() < 1e-4);

        let src = sample_bytes(&["ICC Test"]);
        let mut doc = load_doc_mem(&src).unwrap();
        let mut icc_dict = Dictionary::new();
        icc_dict.set(b"N", Object::Integer(3));
        let icc_id = doc.add_object(Stream::new(icc_dict, Vec::new()));
        let mut img_dict = Dictionary::new();
        img_dict.set(b"Type", Object::Name(b"XObject".to_vec()));
        img_dict.set(b"Subtype", Object::Name(b"Image".to_vec()));
        img_dict.set(b"Width", Object::Integer(2));
        img_dict.set(b"Height", Object::Integer(2));
        img_dict.set(b"BitsPerComponent", Object::Integer(8));
        img_dict.set(
            b"ColorSpace",
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec()),
                Object::Reference(icc_id),
            ]),
        );
        // Pure red pixels
        let mut raw_px = vec![255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0];
        let mut img_stream = Stream::new(img_dict, std::mem::take(&mut raw_px));
        let _ = img_stream.compress();
        let img_id = doc.add_object(img_stream);
        let pid = doc.get_pages()[&1];
        crate::tools::register_page_xobject(&mut doc, pid, "IccIm", img_id).unwrap();

        let gray = convert_pdf_color_bytes(
            &save_doc_to_bytes(&mut doc).unwrap(),
            ColorConversionMode::Grayscale,
        )
        .unwrap();
        let gdoc = load_doc_mem(&gray).unwrap();
        let gs = gdoc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .find(|s| s.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image"))
            .expect("image stream");
        let decoded_img = image::load_from_memory(&gs.content).unwrap().to_rgb8();
        for p in decoded_img.pixels() {
            assert!((p[0] as i32 - p[1] as i32).abs() <= 2);
            assert!((p[1] as i32 - p[2] as i32).abs() <= 2);
        }
    }

    #[test]
    fn test_color_conversions_all_modes() {
        let src = sample_bytes(&["Color Test"]);
        for mode in [
            ColorConversionMode::Grayscale,
            ColorConversionMode::BlackAndWhite { threshold: 128 },
            ColorConversionMode::Invert,
            ColorConversionMode::TonerSave { lightness: 0.45 },
        ] {
            let out = convert_pdf_color_bytes(&src, mode).unwrap();
            assert_eq!(pdf_info_bytes(&out).unwrap().page_count, 1);
            assert!(out.starts_with(b"%PDF-"));
        }
    }

    #[cfg(any(feature = "pdfium", feature = "render-pure"))]
    #[test]
    fn test_auto_crop_reduces_white_margins() {
        let src = sample_bytes(&["Small Centered Content"]);
        let (ow, oh) = page1_dims(&src);
        let cropped = auto_crop_pdf_bytes(&src, &AutoCropOptions::default()).unwrap();
        let doc = load_doc_mem(&cropped).unwrap();
        let pid = doc.get_pages()[&1];
        let cbox = get_inherited_box(&doc, pid, b"CropBox").expect("CropBox should be written");
        let cw = cbox[2] - cbox[0];
        let ch = cbox[3] - cbox[1];
        assert!(
            cw < ow || ch < oh,
            "expected tighter CropBox than MediaBox ({}x{} vs {}x{})",
            cw,
            ch,
            ow,
            oh
        );
    }
}
