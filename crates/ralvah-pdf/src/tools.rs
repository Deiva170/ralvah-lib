//! Phase 1 pure-Rust PDF manipulation tools (11+ operations) built on `lopdf` and `image`,
//! plus a shared vector Form XObject importer reused by [`crate::print`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use image::{ColorType, GrayImage, ImageEncoder, ImageFormat};
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
use image::RgbImage;
#[cfg(test)]
use image::DynamicImage;
use lopdf::content::{Content, Operation};
use lopdf::{decode_text_string, Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use serde::{Deserialize, Serialize};

use crate::error::{PdfError, PdfResult};
use crate::ops::{
    append_isolated_overlay, build_document_from_pages, collect_reachable_objects,
    encode_utf16be_with_bom, ensure_parent_dir, get_inherited_box, get_inherited_int,
    get_inherited_resources_dict, load_doc, load_doc_mem, make_rgba_xobject, offset_object_refs,
    parse_page_list, save_doc_atomic, save_doc_to_bytes, write_bytes_atomic,
};

// ---------------------------------------------------------------------------
// Public configuration & result types
// ---------------------------------------------------------------------------

/// Standard and custom PDF page sizes (in PDF points, 1 inch = 72 pt).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PageSize {
    A4,
    A3,
    A5,
    Letter,
    Legal,
    Custom { width_pt: f32, height_pt: f32 },
}

impl PageSize {
    /// Returns portrait `(width_pt, height_pt)` dimensions in PDF points.
    pub fn dimensions_pt(self) -> (f32, f32) {
        match self {
            Self::A4 => (595.28, 841.89),
            Self::A3 => (841.89, 1190.55),
            Self::A5 => (419.53, 595.28),
            Self::Letter => (612.0, 792.0),
            Self::Legal => (612.0, 1008.0),
            Self::Custom {
                width_pt,
                height_pt,
            } => (width_pt.max(1.0), height_pt.max(1.0)),
        }
    }

    /// Returns dimensions oriented as landscape (`w >= h`) or portrait (`h >= w`).
    pub fn oriented(self, landscape: bool) -> (f32, f32) {
        let (w, h) = self.dimensions_pt();
        if landscape {
            (w.max(h), w.min(h))
        } else {
            (w.min(h), w.max(h))
        }
    }
}

impl FromStr for PageSize {
    type Err = PdfError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "a4" => Ok(Self::A4),
            "a3" => Ok(Self::A3),
            "a5" => Ok(Self::A5),
            "letter" | "us-letter" | "carta" => Ok(Self::Letter),
            "legal" | "us-legal" | "oficio" => Ok(Self::Legal),
            other => Err(PdfError::InvalidArgument(format!(
                "Invalid page size '{other}' (expected A4, A3, A5, Letter, or Legal)"
            ))),
        }
    }
}

/// Scaling strategy when fitting a source page into a target box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResizeMode {
    /// Preserve aspect ratio and fit completely inside the target box (centered).
    Fit,
    /// Preserve aspect ratio and fill the target box completely (centered, clipped).
    Fill,
    /// Stretch independently along X and Y to match the target box exactly.
    Stretch,
}

impl FromStr for ResizeMode {
    type Err = PdfError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fit" | "contain" => Ok(Self::Fit),
            "fill" | "cover" => Ok(Self::Fill),
            "stretch" => Ok(Self::Stretch),
            other => Err(PdfError::InvalidArgument(format!(
                "Invalid resize mode '{other}' (expected 'fit', 'fill', or 'stretch')"
            ))),
        }
    }
}

/// Axis along which [`split_double_pages`] divides each page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitAxis {
    /// Left and right halves (typical 2-page book spread).
    Vertical,
    /// Top and bottom halves.
    Horizontal,
}

/// Layer ordering for [`overlay_pdf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayPosition {
    /// Draw the overlay PDF on top of the base page.
    Foreground,
    /// Draw the overlay PDF behind the base page.
    Background,
}

/// Page repetition strategy for [`overlay_pdf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayRepeat {
    /// Apply overlay page 1 only onto base page 1.
    FirstPageOnly,
    /// Apply overlay page 1 onto every base page.
    RepeatAll,
    /// Apply overlay page `i` onto base page `i` (stops at the shorter PDF if no more overlay pages).
    MatchPages,
}

/// Placement options for [`add_image_watermark`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageWatermarkOptions {
    pub opacity: f32,
    /// Fraction of page width occupied by the watermark (used for single placement and tile width).
    pub scale: f32,
    pub rotation_deg: f32,
    pub tile: bool,
    /// Horizontal center anchor as percentage (`0.0..=100.0`) when `tile == false`.
    pub x_pct: f32,
    /// Vertical center anchor as percentage (`0.0..=100.0`) from bottom when `tile == false`.
    pub y_pct: f32,
    pub pages_spec: Option<String>,
}

impl Default for ImageWatermarkOptions {
    fn default() -> Self {
        Self {
            opacity: 0.25,
            scale: 0.35,
            rotation_deg: 0.0,
            tile: false,
            x_pct: 50.0,
            y_pct: 50.0,
            pages_spec: None,
        }
    }
}

/// Image extracted from a PDF by [`extract_images_from_pdf`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedPdfImage {
    pub page_number: u32,
    pub index: usize,
    pub width: u32,
    pub height: u32,
    pub extension: String,
    pub bytes: Vec<u8>,
}

/// Detection thresholds for [`remove_blank_pages`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BlankPageOptions {
    /// Minimum non-whitespace character count inside text operators to consider a page non-blank.
    pub min_text_chars: usize,
    /// Optional visual whiteness ratio (`0.0..=1.0`, e.g. `0.995`) checked via renderer when enabled.
    pub visual_white_ratio: Option<f32>,
}

impl Default for BlankPageOptions {
    fn default() -> Self {
        Self {
            min_text_chars: 1,
            visual_white_ratio: None,
        }
    }
}

/// Privacy sanitization flags for [`sanitize_pdf`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SanitizeOptions {
    pub strip_metadata: bool,
    pub strip_javascript: bool,
    pub strip_actions: bool,
    pub strip_annotations: bool,
    pub strip_attachments: bool,
}

impl Default for SanitizeOptions {
    fn default() -> Self {
        Self {
            strip_metadata: true,
            strip_javascript: true,
            strip_actions: true,
            strip_annotations: false,
            strip_attachments: true,
        }
    }
}

/// Hierarchical bookmark / outline entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub title: String,
    /// 1-based destination page number.
    pub page: u32,
    #[serde(default)]
    pub children: Vec<BookmarkEntry>,
}

/// Embedded file attachment inside a PDF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfAttachment {
    pub name: String,
    pub mime_type: Option<String>,
    pub bytes: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Shared pure-Rust helpers & vector Form XObject importer
// ---------------------------------------------------------------------------

pub(crate) fn rect_to_pdf_array(r: [f32; 4]) -> Object {
    Object::Array(r.iter().map(|&v| Object::Real(v as f64)).collect())
}

pub(crate) fn encode_pdf_text_object(s: &str) -> Object {
    if s.is_ascii() {
        Object::String(s.as_bytes().to_vec(), StringFormat::Literal)
    } else {
        Object::String(encode_utf16be_with_bom(s), StringFormat::Hexadecimal)
    }
}

pub(crate) fn get_page_box(doc: &Document, page_id: ObjectId) -> [f32; 4] {
    get_inherited_box(doc, page_id, b"CropBox")
        .or_else(|| get_inherited_box(doc, page_id, b"MediaBox"))
        .unwrap_or([0.0, 0.0, 612.0, 792.0])
}

pub(crate) fn effective_dims(bbox: [f32; 4], rot_deg: i64) -> (f32, f32) {
    let bw = (bbox[2] - bbox[0]).abs().max(1.0);
    let bh = (bbox[3] - bbox[1]).abs().max(1.0);
    let r = rot_deg.rem_euclid(360);
    if r == 90 || r == 270 {
        (bh, bw)
    } else {
        (bw, bh)
    }
}

/// Computes an affine transform `[a, b, c, d, e, f]` mapping `form_bbox` (with its PDF `/Rotate`
/// applied) into `target = [tx, ty, tw, th]` according to `mode`.
pub(crate) fn placement_cm(
    form_bbox: [f32; 4],
    rot_deg: i64,
    target: [f32; 4],
    mode: ResizeMode,
) -> [f32; 6] {
    let [bx0, by0, bx1, by1] = form_bbox;
    let bw = (bx1 - bx0).abs().max(1.0);
    let bh = (by1 - by0).abs().max(1.0);
    let [tx, ty, tw, th] = target;

    // Normalize source bbox + clockwise PDF /Rotate into [0, ew] x [0, eh].
    let (a0, b0, c0, d0, e0, f0, ew, eh) = match rot_deg.rem_euclid(360) {
        90 => (0.0_f32, -1.0_f32, 1.0_f32, 0.0_f32, -by0, bx1, bh, bw),
        180 => (-1.0, 0.0, 0.0, -1.0, bx1, by1, bw, bh),
        270 => (0.0, 1.0, -1.0, 0.0, by1, -bx0, bh, bw),
        _ => (1.0, 0.0, 0.0, 1.0, -bx0, -by0, bw, bh),
    };

    let (sx, sy, ox, oy) = match mode {
        ResizeMode::Fit => {
            let s = (tw / ew).min(th / eh);
            (s, s, tx + (tw - ew * s) * 0.5, ty + (th - eh * s) * 0.5)
        }
        ResizeMode::Fill => {
            let s = (tw / ew).max(th / eh);
            (s, s, tx + (tw - ew * s) * 0.5, ty + (th - eh * s) * 0.5)
        }
        ResizeMode::Stretch => (tw / ew, th / eh, tx, ty),
    };

    [
        sx * a0,
        sy * b0,
        sx * c0,
        sy * d0,
        sx * e0 + ox,
        sy * f0 + oy,
    ]
}

/// Composes two 2D affine matrices `m2 * m1` in PDF `[a, b, c, d, e, f]` order.
pub(crate) fn concat_cm(m2: [f32; 6], m1: [f32; 6]) -> [f32; 6] {
    [
        m2[0] * m1[0] + m2[2] * m1[1],
        m2[1] * m1[0] + m2[3] * m1[1],
        m2[0] * m1[2] + m2[2] * m1[3],
        m2[1] * m1[2] + m2[3] * m1[3],
        m2[0] * m1[4] + m2[2] * m1[5] + m2[4],
        m2[1] * m1[4] + m2[3] * m1[5] + m2[5],
    ]
}

pub(crate) fn create_empty_document() -> (Document, ObjectId) {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut pages_dict = Dictionary::new();
    pages_dict.set(b"Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set(b"Count", Object::Integer(0));
    pages_dict.set(b"Kids", Object::Array(Vec::new()));
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set(b"Type", Object::Name(b"Catalog".to_vec()));
    catalog.set(b"Pages", Object::Reference(pages_id));
    let catalog_id = doc.add_object(Object::Dictionary(catalog));
    doc.trailer.set(b"Root", Object::Reference(catalog_id));
    (doc, pages_id)
}

pub(crate) fn add_page_to_doc(
    doc: &mut Document,
    pages_id: ObjectId,
    width_pt: f32,
    height_pt: f32,
    content_bytes: Vec<u8>,
    xobjects: Vec<(String, ObjectId)>,
    ext_gstates: Vec<(String, ObjectId)>,
) -> PdfResult<ObjectId> {
    let mut stream = Stream::new(Dictionary::new(), content_bytes);
    let _ = stream.compress();
    let content_id = doc.add_object(stream);

    let mut resources = Dictionary::new();
    if !xobjects.is_empty() {
        let mut xdict = Dictionary::new();
        for (name, id) in xobjects {
            xdict.set(name.into_bytes(), Object::Reference(id));
        }
        resources.set(b"XObject", Object::Dictionary(xdict));
    }
    if !ext_gstates.is_empty() {
        let mut gdict = Dictionary::new();
        for (name, id) in ext_gstates {
            gdict.set(name.into_bytes(), Object::Reference(id));
        }
        resources.set(b"ExtGState", Object::Dictionary(gdict));
    }

    let mut page = Dictionary::new();
    page.set(b"Type", Object::Name(b"Page".to_vec()));
    page.set(b"Parent", Object::Reference(pages_id));
    page.set(
        b"MediaBox",
        rect_to_pdf_array([0.0, 0.0, width_pt.max(1.0), height_pt.max(1.0)]),
    );
    page.set(b"Resources", Object::Dictionary(resources));
    page.set(b"Contents", Object::Reference(content_id));
    let page_id = doc.add_object(Object::Dictionary(page));

    let pages_dict = doc
        .get_dictionary_mut(pages_id)
        .map_err(|e| PdfError::PdfParse(format!("Pages dict error: {e}")))?;
    let mut kids = pages_dict
        .get(b"Kids")
        .and_then(Object::as_array)
        .cloned()
        .unwrap_or_default();
    kids.push(Object::Reference(page_id));
    let count = kids.len() as i64;
    pages_dict.set(b"Kids", Object::Array(kids));
    pages_dict.set(b"Count", Object::Integer(count));
    Ok(page_id)
}

pub(crate) fn register_page_xobject(
    doc: &mut Document,
    page_id: ObjectId,
    name: &str,
    xobj_id: ObjectId,
) -> PdfResult<()> {
    register_page_subdict_entry(doc, page_id, b"XObject", name.as_bytes(), Object::Reference(xobj_id))
}

pub(crate) fn register_page_extgstate(
    doc: &mut Document,
    page_id: ObjectId,
    name: &str,
    gs_id: ObjectId,
) -> PdfResult<()> {
    register_page_subdict_entry(
        doc,
        page_id,
        b"ExtGState",
        name.as_bytes(),
        Object::Reference(gs_id),
    )
}

fn register_page_subdict_entry(
    doc: &mut Document,
    page_id: ObjectId,
    subdict_key: &[u8],
    entry_key: &[u8],
    val: Object,
) -> PdfResult<()> {
    let sub_ref = {
        let res_obj = doc
            .get_or_create_resources(page_id)
            .map_err(|e| PdfError::PdfParse(format!("Failed to get page resources: {e}")))?;
        let res_dict = res_obj
            .as_dict_mut()
            .map_err(|e| PdfError::PdfParse(format!("Resources is not a dict: {e}")))?;
        if !res_dict.has(subdict_key) {
            res_dict.set(subdict_key.to_vec(), Object::Dictionary(Dictionary::new()));
        }
        res_dict.get(subdict_key).and_then(Object::as_reference).ok()
    };

    if let Some(mut sid) = sub_ref {
        while let Ok(Object::Reference(next)) = doc.get_object(sid) {
            sid = *next;
        }
        let sdict = doc
            .get_dictionary_mut(sid)
            .map_err(|e| PdfError::PdfParse(format!("Resource subdict error: {e}")))?;
        sdict.set(entry_key.to_vec(), val);
    } else {
        let res_obj = doc
            .get_or_create_resources(page_id)
            .map_err(|e| PdfError::PdfParse(format!("Failed to get page resources: {e}")))?;
        let res_dict = res_obj
            .as_dict_mut()
            .map_err(|e| PdfError::PdfParse(format!("Resources is not a dict: {e}")))?;
        let sdict = res_dict
            .get_mut(subdict_key)
            .and_then(Object::as_dict_mut)
            .map_err(|e| PdfError::PdfParse(format!("Resource subdict type error: {e}")))?;
        sdict.set(entry_key.to_vec(), val);
    }
    Ok(())
}

pub(crate) fn add_opacity_gstate(doc: &mut Document, opacity: f32) -> ObjectId {
    let a = opacity.clamp(0.0, 1.0) as f64;
    let mut gs = Dictionary::new();
    gs.set(b"Type", Object::Name(b"ExtGState".to_vec()));
    gs.set(b"ca", Object::Real(a));
    gs.set(b"CA", Object::Real(a));
    doc.add_object(Object::Dictionary(gs))
}

#[derive(Debug, Clone)]
pub(crate) struct ImportedFormPage {
    pub xobj_id: ObjectId,
    pub bbox: [f32; 4],
    pub rot_deg: i64,
}

impl ImportedFormPage {
    pub(crate) fn effective_dims(&self) -> (f32, f32) {
        effective_dims(self.bbox, self.rot_deg)
    }
}

/// Imports reachable objects from a source PDF into `dst` once and exposes requested
/// pages as reusable vector Form XObjects.
pub(crate) fn import_pages_as_forms(
    dst: &mut Document,
    src: &Document,
    page_nums: &[u32],
) -> PdfResult<BTreeMap<u32, ImportedFormPage>> {
    let src_pages = src.get_pages();
    let total = src_pages.len() as u32;
    let mut unique_pages = Vec::new();
    let mut seen = HashSet::new();
    let mut seed_ids = Vec::new();
    let mut extra_res = Vec::new();

    for &pnum in page_nums {
        if !seen.insert(pnum) {
            continue;
        }
        let &pid = src_pages
            .get(&pnum)
            .ok_or(PdfError::PageOutOfBounds { page: pnum, total })?;
        unique_pages.push((pnum, pid));
        if let Some(res) = get_inherited_resources_dict(src, pid) {
            extra_res.push(res);
            seed_ids.push(pid);
        }
    }

    // Collect only objects referenced from page Resources (not sibling pages via /Parent).
    let mut res_only_seeds = Vec::new();
    for obj in &extra_res {
        if let Object::Reference(id) = obj {
            res_only_seeds.push(*id);
        }
    }
    let _ = seed_ids;
    let reachable = collect_reachable_objects(src, &res_only_seeds, &extra_res);
    let offset = dst.max_id;
    let mut max_id = offset;
    for id in reachable {
        if let Some(obj) = src.objects.get(&id) {
            let mut cloned = obj.clone();
            offset_object_refs(&mut cloned, offset);
            let new_id = (id.0 + offset, id.1);
            if new_id.0 > max_id {
                max_id = new_id.0;
            }
            dst.objects.insert(new_id, cloned);
        }
    }
    dst.max_id = max_id;

    let mut out = BTreeMap::new();
    for (pnum, orig_pid) in unique_pages {
        let bbox = get_page_box(src, orig_pid);
        let rot_deg = get_inherited_int(src, orig_pid, b"Rotate").rem_euclid(360);
        let mut resources = get_inherited_resources_dict(src, orig_pid)
            .unwrap_or_else(|| Object::Dictionary(Dictionary::new()));
        offset_object_refs(&mut resources, offset);
        let content_bytes = src.get_page_content(orig_pid);

        let mut fdict = Dictionary::new();
        fdict.set(b"Type", Object::Name(b"XObject".to_vec()));
        fdict.set(b"Subtype", Object::Name(b"Form".to_vec()));
        fdict.set(b"FormType", Object::Integer(1));
        fdict.set(b"BBox", rect_to_pdf_array(bbox));
        fdict.set(b"Resources", resources);
        let mut stream = Stream::new(fdict, content_bytes);
        let _ = stream.compress();
        let xobj_id = dst.add_object(stream);
        out.insert(pnum, ImportedFormPage { xobj_id, bbox, rot_deg });
    }
    Ok(out)
}

pub(crate) fn draw_form_cmd(
    name: &str,
    cm: [f32; 6],
    clip_rect: Option<[f32; 4]>,
    opacity_gs: Option<&str>,
) -> Vec<u8> {
    let mut s = String::from("q\n");
    if let Some(gs) = opacity_gs {
        s.push_str(&format!("/{gs} gs\n"));
    }
    if let Some([cx, cy, cw, ch]) = clip_rect {
        s.push_str(&format!("{cx:.3} {cy:.3} {cw:.3} {ch:.3} re W n\n"));
    }
    s.push_str(&format!(
        "{:.5} {:.5} {:.5} {:.5} {:.3} {:.3} cm\n/{name} Do\nQ\n",
        cm[0], cm[1], cm[2], cm[3], cm[4], cm[5]
    ));
    s.into_bytes()
}

// ---------------------------------------------------------------------------
// 1. Resize / scale pages
// ---------------------------------------------------------------------------

fn resize_doc(doc: &Document, size: PageSize, mode: ResizeMode, auto_orient: bool) -> PdfResult<Document> {
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    if page_nums.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;
    for pnum in page_nums {
        let form = &forms[&pnum];
        let (ew, eh) = form.effective_dims();
        let (tw, th) = if auto_orient {
            size.oriented(ew > eh)
        } else {
            size.dimensions_pt()
        };
        let cm = placement_cm(form.bbox, form.rot_deg, [0.0, 0.0, tw, th], mode);
        let clip = matches!(mode, ResizeMode::Fill).then_some([0.0, 0.0, tw, th]);
        let content = draw_form_cmd("P0", cm, clip, None);
        add_page_to_doc(&mut out, pages_id, tw, th, content, vec![("P0".into(), form.xobj_id)], vec![])?;
    }
    out.compress();
    Ok(out)
}

pub fn resize_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    size: PageSize,
    mode: ResizeMode,
    auto_orient: bool,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = resize_doc(&doc, size, mode, auto_orient)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn resize_pdf_bytes(
    bytes: &[u8],
    size: PageSize,
    mode: ResizeMode,
    auto_orient: bool,
) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = resize_doc(&doc, size, mode, auto_orient)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 2. Split by max size (bytes)
// ---------------------------------------------------------------------------

pub fn split_pdf_by_size_bytes(bytes: &[u8], max_bytes: usize) -> PdfResult<Vec<Vec<u8>>> {
    if max_bytes == 0 {
        return Err(PdfError::InvalidArgument(
            "max_bytes must be greater than zero".to_string(),
        ));
    }
    let doc = load_doc_mem(bytes)?;
    let all_pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    if all_pages.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut current_pages: Vec<u32> = Vec::new();
    let mut last_good: Option<Vec<u8>> = None;

    for pnum in all_pages {
        current_pages.push(pnum);
        let rots = vec![None; current_pages.len()];
        let mut candidate = build_document_from_pages(&[(&doc, current_pages.clone(), rots)])?;
        candidate.compress();
        let serialized = save_doc_to_bytes(&mut candidate)?;

        if serialized.len() > max_bytes && current_pages.len() > 1 {
            // Flush previous chunk and start a new chunk with `pnum`.
            if let Some(prev) = last_good.take() {
                chunks.push(prev);
            }
            current_pages = vec![pnum];
            let mut single = build_document_from_pages(&[(&doc, vec![pnum], vec![None])])?;
            single.compress();
            let single_bytes = save_doc_to_bytes(&mut single)?;
            last_good = Some(single_bytes);
        } else {
            last_good = Some(serialized);
        }
    }
    if let Some(rem) = last_good {
        chunks.push(rem);
    }
    Ok(chunks)
}

pub fn split_pdf_by_size(
    path: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    max_bytes: usize,
) -> PdfResult<Vec<PathBuf>> {
    let raw = fs::read(path.as_ref())
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.as_ref().display())))?;
    let stem = path
        .as_ref()
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("split");
    let parts = split_pdf_by_size_bytes(&raw, max_bytes)?;
    let out_dir = output_dir.as_ref();
    fs::create_dir_all(out_dir)
        .map_err(|e| PdfError::Io(format!("Failed to create dir '{}': {e}", out_dir.display())))?;
    let mut paths = Vec::with_capacity(parts.len());
    for (i, part) in parts.into_iter().enumerate() {
        let target = out_dir.join(format!("{stem}_part{:03}.pdf", i + 1));
        paths.push(write_bytes_atomic(&target, &part)?);
    }
    Ok(paths)
}

// ---------------------------------------------------------------------------
// 3. Bookmarks (extract, set, split by bookmarks)
// ---------------------------------------------------------------------------

fn build_page_id_to_number_map(doc: &Document) -> HashMap<ObjectId, u32> {
    doc.get_pages()
        .into_iter()
        .map(|(num, id)| (id, num))
        .collect()
}

fn resolve_dest_page(
    doc: &Document,
    dest_obj: &Object,
    page_map: &HashMap<ObjectId, u32>,
) -> Option<u32> {
    let resolved = match dest_obj {
        Object::Reference(id) => doc.get_object(*id).ok()?,
        other => other,
    };
    match resolved {
        Object::Array(arr) => {
            let pid = arr.first()?.as_reference().ok()?;
            page_map.get(&pid).copied()
        }
        Object::Dictionary(d) => {
            if let Ok(inner) = d.get(b"D") {
                resolve_dest_page(doc, inner, page_map)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn read_outline_siblings(
    doc: &Document,
    first_id: ObjectId,
    page_map: &HashMap<ObjectId, u32>,
    visited: &mut HashSet<ObjectId>,
) -> Vec<BookmarkEntry> {
    let mut out = Vec::new();
    let mut cur = Some(first_id);
    while let Some(oid) = cur {
        if !visited.insert(oid) {
            break;
        }
        let Ok(dict) = doc.get_dictionary(oid) else {
            break;
        };
        let title = dict
            .get(b"Title")
            .ok()
            .and_then(|o| match o {
                Object::Reference(r) => doc.get_object(*r).ok(),
                other => Some(other),
            })
            .and_then(|o| decode_text_string(o).ok())
            .unwrap_or_default();

        let page = dict
            .get(b"Dest")
            .ok()
            .and_then(|d| resolve_dest_page(doc, d, page_map))
            .or_else(|| {
                dict.get(b"A")
                    .ok()
                    .and_then(|a| match a {
                        Object::Reference(r) => doc.get_dictionary(*r).ok(),
                        Object::Dictionary(d) => Some(d),
                        _ => None,
                    })
                    .and_then(|ad| ad.get(b"D").ok())
                    .and_then(|d| resolve_dest_page(doc, d, page_map))
            })
            .unwrap_or(1);

        let children = dict
            .get(b"First")
            .and_then(Object::as_reference)
            .ok()
            .map(|cid| read_outline_siblings(doc, cid, page_map, visited))
            .unwrap_or_default();

        if !title.is_empty() || !children.is_empty() {
            out.push(BookmarkEntry {
                title,
                page,
                children,
            });
        }
        cur = dict.get(b"Next").and_then(Object::as_reference).ok();
    }
    out
}

fn extract_bookmarks_doc(doc: &Document) -> Vec<BookmarkEntry> {
    let Ok(catalog) = doc.catalog() else {
        return Vec::new();
    };
    let Ok(outlines_id) = catalog.get(b"Outlines").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let Ok(outlines_dict) = doc.get_dictionary(outlines_id) else {
        return Vec::new();
    };
    let Ok(first_id) = outlines_dict.get(b"First").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let page_map = build_page_id_to_number_map(doc);
    let mut visited = HashSet::new();
    read_outline_siblings(doc, first_id, &page_map, &mut visited)
}

pub fn extract_bookmarks(path: impl AsRef<Path>) -> PdfResult<Vec<BookmarkEntry>> {
    let doc = load_doc(path.as_ref())?;
    Ok(extract_bookmarks_doc(&doc))
}

pub fn extract_bookmarks_bytes(bytes: &[u8]) -> PdfResult<Vec<BookmarkEntry>> {
    let doc = load_doc_mem(bytes)?;
    Ok(extract_bookmarks_doc(&doc))
}

fn write_outline_nodes(
    doc: &mut Document,
    parent_id: ObjectId,
    entries: &[BookmarkEntry],
    pages: &BTreeMap<u32, ObjectId>,
    total_pages: u32,
) -> PdfResult<Option<(ObjectId, ObjectId, i64)>> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::with_capacity(entries.len());
    for _ in entries {
        ids.push(doc.new_object_id());
    }
    let mut total_count = 0i64;
    for (i, entry) in entries.iter().enumerate() {
        let oid = ids[i];
        let &page_id = pages
            .get(&entry.page)
            .ok_or(PdfError::PageOutOfBounds {
                page: entry.page,
                total: total_pages,
            })?;
        let mut d = Dictionary::new();
        d.set(b"Title", encode_pdf_text_object(&entry.title));
        d.set(b"Parent", Object::Reference(parent_id));
        d.set(
            b"Dest",
            Object::Array(vec![
                Object::Reference(page_id),
                Object::Name(b"Fit".to_vec()),
            ]),
        );
        if i > 0 {
            d.set(b"Prev", Object::Reference(ids[i - 1]));
        }
        if i + 1 < ids.len() {
            d.set(b"Next", Object::Reference(ids[i + 1]));
        }
        if let Some((first_c, last_c, c_count)) =
            write_outline_nodes(doc, oid, &entry.children, pages, total_pages)?
        {
            d.set(b"First", Object::Reference(first_c));
            d.set(b"Last", Object::Reference(last_c));
            d.set(b"Count", Object::Integer(c_count));
            total_count += c_count;
        }
        doc.objects.insert(oid, Object::Dictionary(d));
        total_count += 1;
    }
    Ok(Some((ids[0], *ids.last().unwrap(), total_count)))
}

fn set_bookmarks_doc(doc: &mut Document, bookmarks: &[BookmarkEntry]) -> PdfResult<()> {
    let pages = doc.get_pages();
    let total_pages = pages.len() as u32;
    let catalog_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|e| PdfError::PdfParse(format!("Missing catalog root: {e}")))?;

    if bookmarks.is_empty() {
        if let Ok(cat) = doc.get_dictionary_mut(catalog_id) {
            cat.remove(b"Outlines");
        }
        return Ok(());
    }

    let outlines_id = doc.new_object_id();
    let mut outlines = Dictionary::new();
    outlines.set(b"Type", Object::Name(b"Outlines".to_vec()));
    if let Some((first, last, count)) =
        write_outline_nodes(doc, outlines_id, bookmarks, &pages, total_pages)?
    {
        outlines.set(b"First", Object::Reference(first));
        outlines.set(b"Last", Object::Reference(last));
        outlines.set(b"Count", Object::Integer(count));
    }
    doc.objects.insert(outlines_id, Object::Dictionary(outlines));

    let cat = doc
        .get_dictionary_mut(catalog_id)
        .map_err(|e| PdfError::PdfParse(format!("Catalog error: {e}")))?;
    cat.set(b"Outlines", Object::Reference(outlines_id));
    cat.set(b"PageMode", Object::Name(b"UseOutlines".to_vec()));
    Ok(())
}

pub fn set_bookmarks(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    bookmarks: &[BookmarkEntry],
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    set_bookmarks_doc(&mut doc, bookmarks)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn set_bookmarks_bytes(bytes: &[u8], bookmarks: &[BookmarkEntry]) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    set_bookmarks_doc(&mut doc, bookmarks)?;
    save_doc_to_bytes(&mut doc)
}

fn flatten_bookmarks(
    entries: &[BookmarkEntry],
    level: usize,
    max_level: usize,
    out: &mut Vec<(String, u32)>,
) {
    if level > max_level {
        return;
    }
    for e in entries {
        out.push((e.title.clone(), e.page));
        if level < max_level {
            flatten_bookmarks(&e.children, level + 1, max_level, out);
        }
    }
}

pub fn split_pdf_by_bookmarks_bytes(
    bytes: &[u8],
    max_level: usize,
) -> PdfResult<Vec<(String, Vec<u8>)>> {
    let doc = load_doc_mem(bytes)?;
    let total_pages = doc.get_pages().len() as u32;
    if total_pages == 0 {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let tree = extract_bookmarks_doc(&doc);
    let mut flat = Vec::new();
    flatten_bookmarks(&tree, 1, max_level.max(1), &mut flat);
    flat.retain(|(_, p)| *p >= 1 && *p <= total_pages);
    if flat.is_empty() {
        return Err(PdfError::InvalidArgument(
            "PDF contains no bookmarks to split on".to_string(),
        ));
    }
    flat.sort_by_key(|(_, p)| *p);
    // Deduplicate identical start pages keeping the first label.
    let mut starts: Vec<(String, u32)> = Vec::new();
    for (title, page) in flat {
        if starts.last().map(|(_, lp)| *lp != page).unwrap_or(true) {
            starts.push((title, page));
        }
    }

    let mut results = Vec::with_capacity(starts.len());
    for (i, (title, start)) in starts.iter().enumerate() {
        let end = starts
            .get(i + 1)
            .map(|(_, next_p)| next_p.saturating_sub(1))
            .unwrap_or(total_pages);
        if end < *start {
            continue;
        }
        let range: Vec<u32> = (*start..=end).collect();
        let rots = vec![None; range.len()];
        let mut chunk = build_document_from_pages(&[(&doc, range, rots)])?;
        chunk.compress();
        results.push((title.clone(), save_doc_to_bytes(&mut chunk)?));
    }
    Ok(results)
}

fn sanitize_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    out = out.trim().trim_matches('.').to_string();
    if out.len() > 60 {
        out.truncate(60);
    }
    if out.is_empty() {
        "section".to_string()
    } else {
        out
    }
}

pub fn split_pdf_by_bookmarks(
    path: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    max_level: usize,
) -> PdfResult<Vec<PathBuf>> {
    let raw = fs::read(path.as_ref())
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.as_ref().display())))?;
    let parts = split_pdf_by_bookmarks_bytes(&raw, max_level)?;
    let out_dir = output_dir.as_ref();
    fs::create_dir_all(out_dir)
        .map_err(|e| PdfError::Io(format!("Failed to create dir '{}': {e}", out_dir.display())))?;
    let mut paths = Vec::with_capacity(parts.len());
    for (i, (title, data)) in parts.into_iter().enumerate() {
        let fname = format!("{:03}_{}.pdf", i + 1, sanitize_filename(&title));
        paths.push(write_bytes_atomic(&out_dir.join(fname), &data)?);
    }
    Ok(paths)
}

// ---------------------------------------------------------------------------
// 4. Split double pages (2-in-1 spreads)
// ---------------------------------------------------------------------------

fn split_double_pages_doc(
    doc: &Document,
    axis: SplitAxis,
    right_to_left: bool,
    only_landscape: bool,
) -> PdfResult<Document> {
    let page_nums: Vec<u32> = doc.get_pages().keys().copied().collect();
    if page_nums.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let (mut out, pages_id) = create_empty_document();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;

    for pnum in page_nums {
        let form = &forms[&pnum];
        let (ew, eh) = form.effective_dims();
        if only_landscape && ew <= eh {
            let cm = placement_cm(form.bbox, form.rot_deg, [0.0, 0.0, ew, eh], ResizeMode::Stretch);
            let content = draw_form_cmd("P0", cm, None, None);
            add_page_to_doc(&mut out, pages_id, ew, eh, content, vec![("P0".into(), form.xobj_id)], vec![])?;
            continue;
        }

        let halves: Vec<([f32; 4], f32, f32)> = match axis {
            SplitAxis::Vertical => {
                let hw = ew * 0.5;
                let left = ([0.0, 0.0, ew, eh], hw, eh);
                let right = ([-hw, 0.0, ew, eh], hw, eh);
                if right_to_left {
                    vec![right, left]
                } else {
                    vec![left, right]
                }
            }
            SplitAxis::Horizontal => {
                let hh = eh * 0.5;
                let top = ([0.0, -hh, ew, eh], ew, hh);
                let bottom = ([0.0, 0.0, ew, eh], ew, hh);
                vec![top, bottom]
            }
        };

        for (target, out_w, out_h) in halves {
            let cm = placement_cm(form.bbox, form.rot_deg, target, ResizeMode::Stretch);
            let content = draw_form_cmd("P0", cm, Some([0.0, 0.0, out_w, out_h]), None);
            add_page_to_doc(
                &mut out,
                pages_id,
                out_w,
                out_h,
                content,
                vec![("P0".into(), form.xobj_id)],
                vec![],
            )?;
        }
    }
    out.compress();
    Ok(out)
}

pub fn split_double_pages(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    axis: SplitAxis,
    right_to_left: bool,
    only_landscape: bool,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = split_double_pages_doc(&doc, axis, right_to_left, only_landscape)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn split_double_pages_bytes(
    bytes: &[u8],
    axis: SplitAxis,
    right_to_left: bool,
    only_landscape: bool,
) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = split_double_pages_doc(&doc, axis, right_to_left, only_landscape)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 5. Interleave, Reverse, and Insert Blank Pages
// ---------------------------------------------------------------------------

fn interleave_docs(a: &Document, b: &Document, reverse_second: bool) -> PdfResult<Document> {
    let pa: Vec<u32> = a.get_pages().keys().copied().collect();
    let mut pb: Vec<u32> = b.get_pages().keys().copied().collect();
    if reverse_second {
        pb.reverse();
    }
    let max_len = pa.len().max(pb.len());
    if max_len == 0 {
        return Err(PdfError::InvalidArgument("Both PDFs are empty".to_string()));
    }
    // Import both docs cleanly through a combined source list using alternating page entries.
    let mut sources: Vec<(&Document, Vec<u32>, Vec<Option<i64>>)> = Vec::with_capacity(pa.len() + pb.len());
    for i in 0..max_len {
        if let Some(&p) = pa.get(i) {
            sources.push((a, vec![p], vec![None]));
        }
        if let Some(&p) = pb.get(i) {
            sources.push((b, vec![p], vec![None]));
        }
    }
    let mut out = build_document_from_pages(&sources)?;
    out.compress();
    Ok(out)
}

pub fn interleave_pdfs(
    path_a: impl AsRef<Path>,
    path_b: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    reverse_second: bool,
) -> PdfResult<PathBuf> {
    let a = load_doc(path_a.as_ref())?;
    let b = load_doc(path_b.as_ref())?;
    let mut out = interleave_docs(&a, &b, reverse_second)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn interleave_pdfs_bytes(
    bytes_a: &[u8],
    bytes_b: &[u8],
    reverse_second: bool,
) -> PdfResult<Vec<u8>> {
    let a = load_doc_mem(bytes_a)?;
    let b = load_doc_mem(bytes_b)?;
    let mut out = interleave_docs(&a, &b, reverse_second)?;
    save_doc_to_bytes(&mut out)
}

pub fn reverse_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    pages.reverse();
    let rots = vec![None; pages.len()];
    let mut out = build_document_from_pages(&[(&doc, pages, rots)])?;
    out.compress();
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn reverse_pdf_bytes(bytes: &[u8]) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    pages.reverse();
    let rots = vec![None; pages.len()];
    let mut out = build_document_from_pages(&[(&doc, pages, rots)])?;
    save_doc_to_bytes(&mut out)
}

fn insert_blank_pages_doc(
    doc: &Document,
    after_pages: &[u32],
    page_size: Option<PageSize>,
) -> PdfResult<Document> {
    let orig_pages = doc.get_pages();
    let total = orig_pages.len() as u32;
    if total == 0 {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }
    let after_counts: HashMap<u32, usize> = after_pages.iter().fold(HashMap::new(), |mut acc, &p| {
        *acc.entry(p).or_insert(0) += 1;
        acc
    });
    for &p in after_counts.keys() {
        if p > total {
            return Err(PdfError::PageOutOfBounds { page: p, total });
        }
    }

    let first_pid = orig_pages[&1];
    let first_dims = effective_dims(get_page_box(doc, first_pid), get_inherited_int(doc, first_pid, b"Rotate"));
    let (mut out, pages_id) = create_empty_document();

    // Insert blanks before page 1 (`after == 0`).
    if let Some(&cnt) = after_counts.get(&0) {
        let (bw, bh) = page_size.map(|s| s.dimensions_pt()).unwrap_or(first_dims);
        for _ in 0..cnt {
            add_page_to_doc(&mut out, pages_id, bw, bh, Vec::new(), vec![], vec![])?;
        }
    }

    let page_nums: Vec<u32> = orig_pages.keys().copied().collect();
    let forms = import_pages_as_forms(&mut out, doc, &page_nums)?;
    for pnum in page_nums {
        let form = &forms[&pnum];
        let (ew, eh) = form.effective_dims();
        let cm = placement_cm(form.bbox, form.rot_deg, [0.0, 0.0, ew, eh], ResizeMode::Stretch);
        let content = draw_form_cmd("P0", cm, None, None);
        add_page_to_doc(&mut out, pages_id, ew, eh, content, vec![("P0".into(), form.xobj_id)], vec![])?;
        if let Some(&cnt) = after_counts.get(&pnum) {
            let (bw, bh) = page_size.map(|s| s.dimensions_pt()).unwrap_or((ew, eh));
            for _ in 0..cnt {
                add_page_to_doc(&mut out, pages_id, bw, bh, Vec::new(), vec![], vec![])?;
            }
        }
    }
    out.compress();
    Ok(out)
}

pub fn insert_blank_pages(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    after_pages: &[u32],
    page_size: Option<PageSize>,
) -> PdfResult<PathBuf> {
    let doc = load_doc(path.as_ref())?;
    let mut out = insert_blank_pages_doc(&doc, after_pages, page_size)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn insert_blank_pages_bytes(
    bytes: &[u8],
    after_pages: &[u32],
    page_size: Option<PageSize>,
) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(bytes)?;
    let mut out = insert_blank_pages_doc(&doc, after_pages, page_size)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 6. Vector PDF overlay
// ---------------------------------------------------------------------------

fn overlay_docs(
    base: &Document,
    overlay: &Document,
    position: OverlayPosition,
    repeat: OverlayRepeat,
) -> PdfResult<Document> {
    let base_pages: Vec<u32> = base.get_pages().keys().copied().collect();
    let ov_pages: Vec<u32> = overlay.get_pages().keys().copied().collect();
    if base_pages.is_empty() || ov_pages.is_empty() {
        return Err(PdfError::InvalidArgument(
            "Both base and overlay PDFs must have at least one page".to_string(),
        ));
    }

    let (mut out, pages_id) = create_empty_document();
    let base_forms = import_pages_as_forms(&mut out, base, &base_pages)?;
    let ov_needed: Vec<u32> = match repeat {
        OverlayRepeat::FirstPageOnly | OverlayRepeat::RepeatAll => vec![ov_pages[0]],
        OverlayRepeat::MatchPages => ov_pages.iter().copied().take(base_pages.len()).collect(),
    };
    let ov_forms = import_pages_as_forms(&mut out, overlay, &ov_needed)?;

    for (idx, pnum) in base_pages.iter().enumerate() {
        let bf = &base_forms[pnum];
        let (bw, bh) = bf.effective_dims();
        let b_cm = placement_cm(bf.bbox, bf.rot_deg, [0.0, 0.0, bw, bh], ResizeMode::Stretch);
        let b_cmd = draw_form_cmd("B0", b_cm, None, None);

        let ov_choice = match repeat {
            OverlayRepeat::FirstPageOnly if idx == 0 => ov_forms.get(&ov_pages[0]),
            OverlayRepeat::RepeatAll => ov_forms.get(&ov_pages[0]),
            OverlayRepeat::MatchPages => ov_pages.get(idx).and_then(|op| ov_forms.get(op)),
            _ => None,
        };

        let mut xobjs = vec![("B0".into(), bf.xobj_id)];
        let mut content = Vec::new();
        if let Some(ovf) = ov_choice {
            let ov_cm = placement_cm(ovf.bbox, ovf.rot_deg, [0.0, 0.0, bw, bh], ResizeMode::Fit);
            let ov_cmd = draw_form_cmd("O0", ov_cm, None, None);
            xobjs.push(("O0".into(), ovf.xobj_id));
            match position {
                OverlayPosition::Foreground => {
                    content.extend(b_cmd);
                    content.extend(ov_cmd);
                }
                OverlayPosition::Background => {
                    content.extend(ov_cmd);
                    content.extend(b_cmd);
                }
            }
        } else {
            content.extend(b_cmd);
        }
        add_page_to_doc(&mut out, pages_id, bw, bh, content, xobjs, vec![])?;
    }
    out.compress();
    Ok(out)
}

pub fn overlay_pdf(
    base_path: impl AsRef<Path>,
    overlay_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    position: OverlayPosition,
    repeat: OverlayRepeat,
) -> PdfResult<PathBuf> {
    let base = load_doc(base_path.as_ref())?;
    let ov = load_doc(overlay_path.as_ref())?;
    let mut out = overlay_docs(&base, &ov, position, repeat)?;
    save_doc_atomic(&mut out, output_path.as_ref())
}

pub fn overlay_pdf_bytes(
    base_bytes: &[u8],
    overlay_bytes: &[u8],
    position: OverlayPosition,
    repeat: OverlayRepeat,
) -> PdfResult<Vec<u8>> {
    let base = load_doc_mem(base_bytes)?;
    let ov = load_doc_mem(overlay_bytes)?;
    let mut out = overlay_docs(&base, &ov, position, repeat)?;
    save_doc_to_bytes(&mut out)
}

// ---------------------------------------------------------------------------
// 7. Image watermark (PNG/JPEG with alpha, opacity, rotation, tiling)
// ---------------------------------------------------------------------------

fn apply_image_watermark_doc(
    doc: &mut Document,
    image_bytes: &[u8],
    opts: &ImageWatermarkOptions,
) -> PdfResult<()> {
    let img = image::load_from_memory(image_bytes)
        .map_err(|e| PdfError::Image(format!("Failed to decode watermark image: {e}")))?;
    let (iw, ih) = (img.width().max(1) as f32, img.height().max(1) as f32);
    let pages = doc.get_pages();
    let total = pages.len() as u32;
    let target_pages = match opts.pages_spec.as_deref() {
        Some(s) if !s.trim().is_empty() => parse_page_list(s, total)?,
        _ => pages.keys().copied().collect(),
    };
    let xobj_id = make_rgba_xobject(doc, &img);
    let gs_id = add_opacity_gstate(doc, opts.opacity);
    let rad = opts.rotation_deg.to_radians();
    let (cos_r, sin_r) = (rad.cos(), rad.sin());
    let scale = opts.scale.clamp(0.02, 2.0);

    for pnum in target_pages {
        let Some(&pid) = pages.get(&pnum) else {
            continue;
        };
        let bbox = get_page_box(doc, pid);
        let [bx0, by0, bx1, by1] = bbox;
        let pw = (bx1 - bx0).abs().max(1.0);
        let ph = (by1 - by0).abs().max(1.0);
        let draw_w = pw * scale;
        let draw_h = draw_w * (ih / iw);

        register_page_xobject(doc, pid, "RalvahWM", xobj_id)?;
        register_page_extgstate(doc, pid, "RalvahWMGS", gs_id)?;

        let mut cmd = String::from("/RalvahWMGS gs\n");
        let anchors: Vec<(f32, f32)> = if opts.tile {
            let step_x = (draw_w * 1.45).max(40.0);
            let step_y = (draw_h * 1.75).max(40.0);
            let mut list = Vec::new();
            let mut y = by0 + step_y * 0.4;
            while y < by1 + draw_h {
                let mut x = bx0 + step_x * 0.4;
                while x < bx1 + draw_w {
                    list.push((x, y));
                    x += step_x;
                }
                y += step_y;
            }
            list
        } else {
            vec![(
                bx0 + pw * (opts.x_pct.clamp(0.0, 100.0) / 100.0),
                by0 + ph * (opts.y_pct.clamp(0.0, 100.0) / 100.0),
            )]
        };

        for (cx, cy) in anchors {
            cmd.push_str(&format!(
                "q\n{cos_r:.5} {sin_r:.5} {:.5} {cos_r:.5} {cx:.3} {cy:.3} cm\n{draw_w:.3} 0 0 {draw_h:.3} {:.3} {:.3} cm\n/RalvahWM Do\nQ\n",
                -sin_r,
                -draw_w * 0.5,
                -draw_h * 0.5
            ));
        }
        append_isolated_overlay(doc, pid, cmd.into_bytes())?;
    }
    Ok(())
}

pub fn add_image_watermark(
    path: impl AsRef<Path>,
    image_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &ImageWatermarkOptions,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let img_bytes = fs::read(image_path.as_ref()).map_err(|e| {
        PdfError::Io(format!(
            "Failed to read watermark '{}': {e}",
            image_path.as_ref().display()
        ))
    })?;
    apply_image_watermark_doc(&mut doc, &img_bytes, opts)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn add_image_watermark_bytes(
    pdf_bytes: &[u8],
    image_bytes: &[u8],
    opts: &ImageWatermarkOptions,
) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(pdf_bytes)?;
    apply_image_watermark_doc(&mut doc, image_bytes, opts)?;
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// 8. Extract & Remove embedded images
// ---------------------------------------------------------------------------

fn filter_contains(stream: &Stream, name: &[u8]) -> bool {
    match stream.dict.get(b"Filter") {
        Ok(Object::Name(n)) => n.as_slice() == name,
        Ok(Object::Array(arr)) => arr.iter().any(|o| matches!(o, Object::Name(n) if n.as_slice() == name)),
        _ => false,
    }
}

pub(crate) fn color_space_components(doc: &Document, obj: Option<&Object>) -> usize {
    let Some(o) = obj else {
        return 3;
    };
    let resolved = match o {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(o),
        other => other,
    };
    match resolved {
        Object::Name(n) if n == b"DeviceGray" || n == b"CalGray" => 1,
        Object::Name(n) if n == b"DeviceCMYK" => 4,
        Object::Array(arr) => match arr.first() {
            Some(Object::Name(n)) if n == b"CalGray" => 1,
            Some(Object::Name(n)) if n == b"ICCBased" => arr
                .get(1)
                .and_then(|r| r.as_reference().ok())
                .and_then(|id| doc.get_object(id).ok())
                .and_then(|o| o.as_stream().ok())
                .and_then(|s| s.dict.get(b"N").ok())
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(3) as usize,
            _ => 3,
        },
        _ => 3,
    }
}

fn encode_png_bytes(w: u32, h: u32, raw: &[u8], color: ColorType) -> PdfResult<Vec<u8>> {
    let mut buf = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(Cursor::new(&mut buf));
    enc.write_image(raw, w, h, color.into())
        .map_err(|e| PdfError::Image(format!("PNG encode failed: {e}")))?;
    Ok(buf)
}

fn decode_image_xobject(
    doc: &Document,
    page_number: u32,
    index: usize,
    stream: &Stream,
) -> Option<ExtractedPdfImage> {
    if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image") {
        return None;
    }
    let width = stream.dict.get(b"Width").and_then(Object::as_i64).ok()? as u32;
    let height = stream.dict.get(b"Height").and_then(Object::as_i64).ok()? as u32;
    if width == 0 || height == 0 {
        return None;
    }

    // Preserve raw JPEG bytes directly without re-encoding.
    if filter_contains(stream, b"DCTDecode")
        && stream
            .dict
            .get(b"Filter")
            .and_then(Object::as_name)
            .ok()
            == Some(b"DCTDecode")
    {
        return Some(ExtractedPdfImage {
            page_number,
            index,
            width,
            height,
            extension: "jpg".to_string(),
            bytes: stream.content.clone(),
        });
    }

    let raw = stream
        .decompressed_content()
        .unwrap_or_else(|_| stream.content.clone());
    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8);
    if bpc != 8 {
        return None;
    }
    let comps = color_space_components(doc, stream.dict.get(b"ColorSpace").ok());
    let px = (width as usize).checked_mul(height as usize)?;
    let (ext, bytes) = match comps {
        1 if raw.len() >= px => (
            "png",
            encode_png_bytes(width, height, &raw[..px], ColorType::L8).ok()?,
        ),
        3 if raw.len() >= px * 3 => (
            "png",
            encode_png_bytes(width, height, &raw[..px * 3], ColorType::Rgb8).ok()?,
        ),
        4 if raw.len() >= px * 4 => {
            let mut rgb = Vec::with_capacity(px * 3);
            for chunk in raw[..px * 4].chunks_exact(4) {
                let (c, m, y, k) = (
                    chunk[0] as f32 / 255.0,
                    chunk[1] as f32 / 255.0,
                    chunk[2] as f32 / 255.0,
                    chunk[3] as f32 / 255.0,
                );
                let r = ((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let g = ((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let b = ((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                rgb.extend_from_slice(&[r, g, b]);
            }
            (
                "png",
                encode_png_bytes(width, height, &rgb, ColorType::Rgb8).ok()?,
            )
        }
        _ => return None,
    };

    Some(ExtractedPdfImage {
        page_number,
        index,
        width,
        height,
        extension: ext.to_string(),
        bytes,
    })
}

fn collect_images_from_xobjects(
    doc: &Document,
    res_obj: &Object,
    page_number: u32,
    seen_objs: &mut HashSet<ObjectId>,
    seen_forms: &mut HashSet<ObjectId>,
    out: &mut Vec<ExtractedPdfImage>,
) {
    let res_dict = match res_obj {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    };
    let Some(res_dict) = res_dict else {
        return;
    };
    let xobjs = match res_dict.get(b"XObject") {
        Ok(Object::Reference(id)) => doc.get_dictionary(*id).ok(),
        Ok(Object::Dictionary(d)) => Some(d),
        _ => None,
    };
    let Some(xobjs) = xobjs else {
        return;
    };
    for (_, val) in xobjs.iter() {
        let Ok(oid) = val.as_reference() else {
            continue;
        };
        let Ok(stream) = doc.get_object(oid).and_then(Object::as_stream) else {
            continue;
        };
        match stream.dict.get(b"Subtype").and_then(Object::as_name).ok() {
            Some(b"Image") => {
                if seen_objs.insert(oid) {
                    if let Some(img) = decode_image_xobject(doc, page_number, out.len(), stream) {
                        out.push(img);
                    }
                }
            }
            Some(b"Form") => {
                if seen_forms.insert(oid) {
                    if let Ok(sub_res) = stream.dict.get(b"Resources") {
                        collect_images_from_xobjects(
                            doc,
                            sub_res,
                            page_number,
                            seen_objs,
                            seen_forms,
                            out,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_images_doc(doc: &Document) -> Vec<ExtractedPdfImage> {
    let mut out = Vec::new();
    let mut seen_imgs = HashSet::new();
    let mut seen_forms = HashSet::new();
    for (pnum, pid) in doc.get_pages() {
        if let Some(res) = get_inherited_resources_dict(doc, pid) {
            collect_images_from_xobjects(doc, &res, pnum, &mut seen_imgs, &mut seen_forms, &mut out);
        }
    }
    out
}

pub fn extract_images_from_pdf(path: impl AsRef<Path>) -> PdfResult<Vec<ExtractedPdfImage>> {
    let doc = load_doc(path.as_ref())?;
    Ok(extract_images_doc(&doc))
}

pub fn extract_images_from_pdf_bytes(bytes: &[u8]) -> PdfResult<Vec<ExtractedPdfImage>> {
    let doc = load_doc_mem(bytes)?;
    Ok(extract_images_doc(&doc))
}

fn collect_image_xobject_names(doc: &Document, res_obj: &Object) -> HashSet<Vec<u8>> {
    let mut names = HashSet::new();
    let res_dict = match res_obj {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    };
    let Some(res_dict) = res_dict else {
        return names;
    };
    let xobjs = match res_dict.get(b"XObject") {
        Ok(Object::Reference(id)) => doc.get_dictionary(*id).ok(),
        Ok(Object::Dictionary(d)) => Some(d),
        _ => None,
    };
    let Some(xobjs) = xobjs else {
        return names;
    };
    for (name, val) in xobjs.iter() {
        if let Ok(oid) = val.as_reference() {
            if let Ok(stream) = doc.get_object(oid).and_then(Object::as_stream) {
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image") {
                    names.insert(name.clone());
                }
            }
        }
    }
    names
}

fn strip_image_do_ops(bytes: &[u8], image_names: &HashSet<Vec<u8>>) -> Option<Vec<u8>> {
    let content = Content::decode(bytes).ok()?;
    let mut changed = false;
    let ops: Vec<Operation> = content
        .operations
        .into_iter()
        .filter(|op| {
            if op.operator == "Do" {
                if let Some(Object::Name(n)) = op.operands.first() {
                    if image_names.contains(n) {
                        changed = true;
                        return false;
                    }
                }
            }
            true
        })
        .collect();
    if !changed {
        return None;
    }
    Content { operations: ops }.encode().ok()
}

fn remove_images_doc(doc: &mut Document) -> PdfResult<()> {
    let page_ids: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    let mut img_xobj_dict_ids = Vec::new();
    let mut form_ids_to_clean = HashSet::new();

    for pid in &page_ids {
        let Some(res) = get_inherited_resources_dict(doc, *pid) else {
            continue;
        };
        let img_names = collect_image_xobject_names(doc, &res);
        if !img_names.is_empty() {
            let raw = doc.get_page_content(*pid);
            if let Some(cleaned) = strip_image_do_ops(&raw, &img_names) {
                let mut st = Stream::new(Dictionary::new(), cleaned);
                let _ = st.compress();
                let sid = doc.add_object(st);
                if let Ok(pd) = doc.get_dictionary_mut(*pid) {
                    pd.set(b"Contents", Object::Reference(sid));
                }
            }
        }
        // Track Form XObjects so nested images are also stripped.
        let rdict = match &res {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(d) => Some(d),
            _ => None,
        };
        if let Some(rd) = rdict {
            match rd.get(b"XObject") {
                Ok(Object::Reference(id)) => {
                    img_xobj_dict_ids.push(*id);
                    if let Ok(xd) = doc.get_dictionary(*id) {
                        for (_, v) in xd.iter() {
                            if let Ok(fid) = v.as_reference() {
                                if let Ok(s) = doc.get_object(fid).and_then(Object::as_stream) {
                                    if s.dict.get(b"Subtype").and_then(Object::as_name).ok()
                                        == Some(b"Form")
                                    {
                                        form_ids_to_clean.insert(fid);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(Object::Dictionary(xd)) => {
                    for (_, v) in xd.iter() {
                        if let Ok(fid) = v.as_reference() {
                            if let Ok(s) = doc.get_object(fid).and_then(Object::as_stream) {
                                if s.dict.get(b"Subtype").and_then(Object::as_name).ok()
                                    == Some(b"Form")
                                {
                                    form_ids_to_clean.insert(fid);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Strip image Do operators inside Form XObjects and remove /Image entries from XObject dicts.
    let mut visited_forms = HashSet::new();
    let mut stack: Vec<ObjectId> = form_ids_to_clean.into_iter().collect();
    while let Some(fid) = stack.pop() {
        if !visited_forms.insert(fid) {
            continue;
        }
        let (img_names, raw_opt, nested_forms) = {
            let Ok(stream) = doc.get_object(fid).and_then(Object::as_stream) else {
                continue;
            };
            let Some(res) = stream.dict.get(b"Resources").ok() else {
                continue;
            };
            let names = collect_image_xobject_names(doc, res);
            let mut nested = Vec::new();
            let rd = match res {
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                Object::Dictionary(d) => Some(d),
                _ => None,
            };
            if let Some(rd) = rd {
                let xd = match rd.get(b"XObject") {
                    Ok(Object::Reference(id)) => {
                        img_xobj_dict_ids.push(*id);
                        doc.get_dictionary(*id).ok()
                    }
                    Ok(Object::Dictionary(d)) => Some(d),
                    _ => None,
                };
                if let Some(xd) = xd {
                    for (_, v) in xd.iter() {
                        if let Ok(nfid) = v.as_reference() {
                            if let Ok(s) = doc.get_object(nfid).and_then(Object::as_stream) {
                                if s.dict.get(b"Subtype").and_then(Object::as_name).ok()
                                    == Some(b"Form")
                                {
                                    nested.push(nfid);
                                }
                            }
                        }
                    }
                }
            }
            (names, stream.decompressed_content().ok(), nested)
        };
        stack.extend(nested_forms);
        if !img_names.is_empty() {
            if let Some(raw) = raw_opt {
                if let Some(cleaned) = strip_image_do_ops(&raw, &img_names) {
                    if let Ok(Object::Stream(ref mut s)) = doc.get_object_mut(fid) {
                        s.set_plain_content(cleaned);
                        let _ = s.compress();
                    }
                }
            }
        }
    }

    // Drop /Subtype /Image keys from inline page & form XObject dictionaries.
    let img_ids: HashSet<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| match obj {
            Object::Stream(s)
                if s.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image") =>
            {
                Some(*id)
            }
            _ => None,
        })
        .collect();

    // Also collect indirect /XObject dict references from every /Resources dict in the document
    // (covers inherited /Pages resources and indirect /Resources dictionaries).
    let mut xobj_dict_set: HashSet<ObjectId> = img_xobj_dict_ids.into_iter().collect();
    for obj in doc.objects.values() {
        let dict = match obj {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        if let Ok(Object::Reference(rid)) = dict.get(b"XObject") {
            xobj_dict_set.insert(*rid);
        }
        if let Ok(res_obj) = dict.get(b"Resources") {
            let rd = match res_obj {
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                Object::Dictionary(d) => Some(d),
                _ => None,
            };
            if let Some(rd) = rd {
                if let Ok(Object::Reference(xid)) = rd.get(b"XObject") {
                    xobj_dict_set.insert(*xid);
                }
            }
        }
    }

    let strip_img_refs_from_dict = |xd: &mut Dictionary| {
        let rm_keys: Vec<Vec<u8>> = xd
            .iter()
            .filter_map(|(k, v)| {
                v.as_reference()
                    .ok()
                    .filter(|id| img_ids.contains(id))
                    .map(|_| k.clone())
            })
            .collect();
        for k in rm_keys {
            xd.remove(&k);
        }
    };

    for xid in xobj_dict_set {
        if let Ok(xd) = doc.get_dictionary_mut(xid) {
            strip_img_refs_from_dict(xd);
        }
    }
    for obj in doc.objects.values_mut() {
        let dict = match obj {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &mut s.dict,
            _ => continue,
        };
        if let Ok(Object::Dictionary(ref mut xd)) = dict.get_mut(b"XObject") {
            strip_img_refs_from_dict(xd);
        }
        if let Ok(Object::Dictionary(ref mut rd)) = dict.get_mut(b"Resources") {
            if let Ok(Object::Dictionary(ref mut xd)) = rd.get_mut(b"XObject") {
                strip_img_refs_from_dict(xd);
            }
        }
    }
    let _ = page_ids;
    Ok(())
}

pub fn remove_images_from_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    remove_images_doc(&mut doc)?;
    doc.compress();
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn remove_images_from_pdf_bytes(bytes: &[u8]) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    remove_images_doc(&mut doc)?;
    doc.compress();
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// 9. Remove blank pages
// ---------------------------------------------------------------------------

fn count_visible_ops_in_stream(bytes: &[u8]) -> Option<(usize, bool)> {
    if bytes.trim_ascii().is_empty() {
        return Some((0, false));
    }
    let content = Content::decode(bytes).ok()?;
    let mut text_chars = 0usize;
    let mut has_draw_or_xobj = false;
    for op in &content.operations {
        match op.operator.as_str() {
            "Tj" | "'" | "\"" => {
                for operand in &op.operands {
                    if let Object::String(s, _) = operand {
                        text_chars += s.iter().filter(|b| !b.is_ascii_whitespace()).count();
                    }
                }
            }
            "TJ" => {
                for operand in &op.operands {
                    if let Object::Array(arr) = operand {
                        for item in arr {
                            if let Object::String(s, _) = item {
                                text_chars += s.iter().filter(|b| !b.is_ascii_whitespace()).count();
                            }
                        }
                    }
                }
            }
            "Do" | "BI" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "sh" => {
                has_draw_or_xobj = true;
            }
            _ => {}
        }
    }
    Some((text_chars, has_draw_or_xobj))
}

fn is_page_structurally_blank(doc: &Document, page_id: ObjectId, min_text_chars: usize) -> bool {
    let raw = doc.get_page_content(page_id);
    let Some((text_chars, has_draw_or_xobj)) = count_visible_ops_in_stream(&raw) else {
        return false;
    };
    !has_draw_or_xobj && text_chars < min_text_chars
}

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
fn page_white_ratio(img: &RgbImage) -> f32 {
    let total = (img.width() as u64) * (img.height() as u64);
    if total == 0 {
        return 1.0;
    }
    let white = img
        .pixels()
        .filter(|p| p[0] >= 250 && p[1] >= 250 && p[2] >= 250)
        .count() as u64;
    white as f32 / total as f32
}

fn remove_blank_pages_impl(
    pdf_bytes: &[u8],
    opts: &BlankPageOptions,
) -> PdfResult<Vec<u8>> {
    let doc = load_doc_mem(pdf_bytes)?;
    let pages = doc.get_pages();
    if pages.is_empty() {
        return Err(PdfError::InvalidArgument("PDF has no pages".to_string()));
    }

    let mut keep = Vec::new();
    #[cfg(any(feature = "pdfium", feature = "render-pure"))]
    let visual_imgs: Option<Vec<RgbImage>> = opts.visual_white_ratio.and_then(|_| {
        crate::ops::render_pdf_bytes_to_rgb(pdf_bytes, 60)
            .ok()
            .map(|v| v.into_iter().map(|(img, _, _)| img).collect())
    });
    #[cfg(not(any(feature = "pdfium", feature = "render-pure")))]
    let _ = opts.visual_white_ratio;

    for (&pnum, &pid) in &pages {
        #[cfg_attr(not(any(feature = "pdfium", feature = "render-pure")), allow(unused_mut))]
        let mut is_blank = is_page_structurally_blank(&doc, pid, opts.min_text_chars);
        #[cfg(any(feature = "pdfium", feature = "render-pure"))]
        if !is_blank {
            if let (Some(thresh), Some(ref imgs)) = (opts.visual_white_ratio, &visual_imgs) {
                if let Some(img) = imgs.get((pnum - 1) as usize) {
                    if page_white_ratio(img) >= thresh.clamp(0.5, 1.0) {
                        is_blank = true;
                    }
                }
            }
        }
        if !is_blank {
            keep.push(pnum);
        }
    }

    if keep.is_empty() {
        return Err(PdfError::InvalidArgument(
            "All pages were classified as blank; refusing to produce an empty PDF".to_string(),
        ));
    }
    let rots = vec![None; keep.len()];
    let mut out = build_document_from_pages(&[(&doc, keep, rots)])?;
    out.compress();
    save_doc_to_bytes(&mut out)
}

pub fn remove_blank_pages(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &BlankPageOptions,
) -> PdfResult<PathBuf> {
    let raw = fs::read(path.as_ref())
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.as_ref().display())))?;
    let out = remove_blank_pages_impl(&raw, opts)?;
    write_bytes_atomic(output_path.as_ref(), &out)
}

pub fn remove_blank_pages_bytes(bytes: &[u8], opts: &BlankPageOptions) -> PdfResult<Vec<u8>> {
    remove_blank_pages_impl(bytes, opts)
}

// ---------------------------------------------------------------------------
// 10. Sanitize PDF (privacy cleanup)
// ---------------------------------------------------------------------------

fn sanitize_doc(doc: &mut Document, opts: &SanitizeOptions) -> PdfResult<()> {
    if opts.strip_metadata {
        doc.trailer.remove(b"Info");
    }
    let catalog_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    let names_id = catalog_id
        .and_then(|cid| doc.get_dictionary(cid).ok())
        .and_then(|cat| cat.get(b"Names").and_then(Object::as_reference).ok());

    if let Some(cid) = catalog_id {
        if let Ok(cat) = doc.get_dictionary_mut(cid) {
            if opts.strip_metadata {
                cat.remove(b"Metadata");
                cat.remove(b"PieceInfo");
            }
            if opts.strip_actions || opts.strip_javascript {
                cat.remove(b"OpenAction");
                cat.remove(b"AA");
            }
            if let Ok(Object::Dictionary(ref mut nd)) = cat.get_mut(b"Names") {
                if opts.strip_javascript {
                    nd.remove(b"JavaScript");
                }
                if opts.strip_attachments {
                    nd.remove(b"EmbeddedFiles");
                }
            }
        }
    }
    if let Some(nid) = names_id {
        if let Ok(nd) = doc.get_dictionary_mut(nid) {
            if opts.strip_javascript {
                nd.remove(b"JavaScript");
            }
            if opts.strip_attachments {
                nd.remove(b"EmbeddedFiles");
            }
        }
    }

    let page_ids: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    for pid in page_ids {
        if let Ok(pd) = doc.get_dictionary_mut(pid) {
            if opts.strip_actions {
                pd.remove(b"AA");
            }
            if opts.strip_annotations {
                pd.remove(b"Annots");
            }
        }
    }

    if opts.strip_javascript {
        let js_ids: Vec<ObjectId> = doc
            .objects
            .iter()
            .filter_map(|(id, obj)| match obj {
                Object::Dictionary(d) => {
                    let is_js = d.get(b"S").and_then(Object::as_name).ok() == Some(b"JavaScript")
                        || d.has(b"JS");
                    is_js.then_some(*id)
                }
                _ => None,
            })
            .collect();
        for id in js_ids {
            if let Ok(d) = doc.get_dictionary_mut(id) {
                d.remove(b"JS");
                d.remove(b"S");
            }
        }
    }

    doc.compress();
    Ok(())
}

pub fn sanitize_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    opts: &SanitizeOptions,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    sanitize_doc(&mut doc, opts)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn sanitize_pdf_bytes(bytes: &[u8], opts: &SanitizeOptions) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    sanitize_doc(&mut doc, opts)?;
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// 11. Attachments (list, extract, embed)
// ---------------------------------------------------------------------------

fn collect_name_tree_entries(doc: &Document, obj: &Object, out: &mut Vec<(String, Object)>) {
    let dict = match obj {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    };
    let Some(dict) = dict else {
        return;
    };
    if let Ok(names) = dict.get(b"Names").and_then(Object::as_array) {
        for pair in names.chunks_exact(2) {
            let key = decode_text_string(&pair[0]).unwrap_or_default();
            out.push((key, pair[1].clone()));
        }
    }
    if let Ok(kids) = dict.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            collect_name_tree_entries(doc, kid, out);
        }
    }
}

fn read_filespec_attachment(doc: &Document, fallback_name: &str, obj: &Object) -> Option<PdfAttachment> {
    let fs_dict = match obj {
        Object::Reference(id) => doc.get_dictionary(*id).ok()?,
        Object::Dictionary(d) => d,
        _ => return None,
    };
    let name = fs_dict
        .get(b"UF")
        .or_else(|_| fs_dict.get(b"F"))
        .ok()
        .and_then(|o| decode_text_string(o).ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());

    let ef = match fs_dict.get(b"EF").ok()? {
        Object::Reference(id) => doc.get_dictionary(*id).ok()?,
        Object::Dictionary(d) => d,
        _ => return None,
    };
    let stream_ref = ef.get(b"UF").or_else(|_| ef.get(b"F")).ok()?;
    let stream = match stream_ref {
        Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok()?,
        Object::Stream(s) => s,
        _ => return None,
    };
    let mime_type = stream
        .dict
        .get(b"Subtype")
        .and_then(Object::as_name)
        .ok()
        .map(|n| String::from_utf8_lossy(n).replace("#2F", "/"));
    let bytes = stream
        .decompressed_content()
        .unwrap_or_else(|_| stream.content.clone());
    Some(PdfAttachment {
        name,
        mime_type,
        bytes,
    })
}

fn extract_attachments_doc(doc: &Document) -> Vec<PdfAttachment> {
    let Ok(catalog) = doc.catalog() else {
        return Vec::new();
    };
    let names_dict = match catalog.get(b"Names") {
        Ok(Object::Reference(id)) => doc.get_dictionary(*id).ok(),
        Ok(Object::Dictionary(d)) => Some(d),
        _ => None,
    };
    let Some(nd) = names_dict else {
        return Vec::new();
    };
    let Ok(ef_obj) = nd.get(b"EmbeddedFiles") else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    collect_name_tree_entries(doc, ef_obj, &mut entries);
    entries
        .into_iter()
        .filter_map(|(k, v)| read_filespec_attachment(doc, &k, &v))
        .collect()
}

pub fn list_attachments(path: impl AsRef<Path>) -> PdfResult<Vec<String>> {
    Ok(extract_attachments(path)?
        .into_iter()
        .map(|a| a.name)
        .collect())
}

pub fn list_attachments_bytes(bytes: &[u8]) -> PdfResult<Vec<String>> {
    Ok(extract_attachments_bytes(bytes)?
        .into_iter()
        .map(|a| a.name)
        .collect())
}

pub fn extract_attachments(path: impl AsRef<Path>) -> PdfResult<Vec<PdfAttachment>> {
    let doc = load_doc(path.as_ref())?;
    Ok(extract_attachments_doc(&doc))
}

pub fn extract_attachments_bytes(bytes: &[u8]) -> PdfResult<Vec<PdfAttachment>> {
    let doc = load_doc_mem(bytes)?;
    Ok(extract_attachments_doc(&doc))
}

fn embed_attachment_doc(
    doc: &mut Document,
    name: &str,
    data: &[u8],
    mime_type: Option<&str>,
) -> PdfResult<()> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err(PdfError::InvalidArgument(
            "Attachment name cannot be empty".to_string(),
        ));
    }

    let mut params = Dictionary::new();
    params.set(b"Size", Object::Integer(data.len() as i64));

    let mut ef_dict = Dictionary::new();
    ef_dict.set(b"Type", Object::Name(b"EmbeddedFile".to_vec()));
    if let Some(mt) = mime_type.map(str::trim).filter(|s| !s.is_empty()) {
        ef_dict.set(b"Subtype", Object::Name(mt.replace('/', "#2F").into_bytes()));
    }
    ef_dict.set(b"Params", Object::Dictionary(params));
    let mut ef_stream = Stream::new(ef_dict, data.to_vec());
    let _ = ef_stream.compress();
    let ef_id = doc.add_object(ef_stream);

    let mut fs_ef = Dictionary::new();
    fs_ef.set(b"F", Object::Reference(ef_id));
    fs_ef.set(b"UF", Object::Reference(ef_id));

    let mut filespec = Dictionary::new();
    filespec.set(b"Type", Object::Name(b"Filespec".to_vec()));
    filespec.set(b"F", encode_pdf_text_object(clean_name));
    filespec.set(b"UF", encode_pdf_text_object(clean_name));
    filespec.set(b"EF", Object::Dictionary(fs_ef));
    let filespec_id = doc.add_object(Object::Dictionary(filespec));

    // Preserve any existing attachments cleanly in a flat sorted Name tree.
    let existing_pairs: Vec<(String, Object)> = {
        let mut pairs = Vec::new();
        if let Ok(catalog) = doc.catalog() {
            let nd = match catalog.get(b"Names") {
                Ok(Object::Reference(id)) => doc.get_dictionary(*id).ok(),
                Ok(Object::Dictionary(d)) => Some(d),
                _ => None,
            };
            if let Some(nd) = nd {
                if let Ok(ef_obj) = nd.get(b"EmbeddedFiles") {
                    collect_name_tree_entries(doc, ef_obj, &mut pairs);
                }
            }
        }
        pairs
    };

    let mut all_pairs: BTreeMap<String, Object> = existing_pairs.into_iter().collect();
    all_pairs.insert(clean_name.to_string(), Object::Reference(filespec_id));

    let mut names_arr = Vec::with_capacity(all_pairs.len() * 2);
    for (k, v) in all_pairs {
        names_arr.push(encode_pdf_text_object(&k));
        names_arr.push(v);
    }
    let mut tree_dict = Dictionary::new();
    tree_dict.set(b"Names", Object::Array(names_arr));
    let tree_id = doc.add_object(Object::Dictionary(tree_dict));

    let catalog_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|e| PdfError::PdfParse(format!("Missing catalog root: {e}")))?;

    let names_ref = doc
        .get_dictionary(catalog_id)
        .ok()
        .and_then(|c| c.get(b"Names").and_then(Object::as_reference).ok());
    if let Some(nid) = names_ref {
        if let Ok(nd) = doc.get_dictionary_mut(nid) {
            nd.set(b"EmbeddedFiles", Object::Reference(tree_id));
        }
    } else if let Ok(cat) = doc.get_dictionary_mut(catalog_id) {
        if let Ok(Object::Dictionary(ref mut nd)) = cat.get_mut(b"Names") {
            nd.set(b"EmbeddedFiles", Object::Reference(tree_id));
        } else {
            let mut nd = Dictionary::new();
            nd.set(b"EmbeddedFiles", Object::Reference(tree_id));
            cat.set(b"Names", Object::Dictionary(nd));
        }
    }
    Ok(())
}

pub fn embed_attachment(
    path: impl AsRef<Path>,
    attachment_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    mime_type: Option<&str>,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let att_bytes = fs::read(attachment_path.as_ref()).map_err(|e| {
        PdfError::Io(format!(
            "Failed to read attachment '{}': {e}",
            attachment_path.as_ref().display()
        ))
    })?;
    let name = attachment_path
        .as_ref()
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin");
    embed_attachment_doc(&mut doc, name, &att_bytes, mime_type)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn embed_attachment_bytes(
    pdf_bytes: &[u8],
    name: &str,
    attachment_bytes: &[u8],
    mime_type: Option<&str>,
) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(pdf_bytes)?;
    embed_attachment_doc(&mut doc, name, attachment_bytes, mime_type)?;
    save_doc_to_bytes(&mut doc)
}

#[allow(dead_code)]
fn _unused_image_helpers_check(_: GrayImage, _: ImageFormat) -> Result<(), PdfError> {
    ensure_parent_dir(Path::new("."))
}

// ---------------------------------------------------------------------------
// Unit tests (100% pure Rust, zero external assets)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{create_sample_pdf, pdf_info_bytes};
    use uuid::Uuid;

    fn sample_bytes(texts: &[&str]) -> Vec<u8> {
        let tmp = std::env::temp_dir().join(format!("ralvah_tools_{}.pdf", Uuid::new_v4()));
        create_sample_pdf(&tmp, texts);
        let bytes = fs::read(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        bytes
    }

    fn tiny_png_bytes(r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(16, 12, image::Rgba([r, g, b, a]));
        let mut buf = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    fn page1_dims(bytes: &[u8]) -> (f32, f32) {
        let doc = load_doc_mem(bytes).unwrap();
        let pid = doc.get_pages()[&1];
        let b = get_page_box(&doc, pid);
        ((b[2] - b[0]).abs(), (b[3] - b[1]).abs())
    }

    #[test]
    fn test_resize_reverse_interleave_insert_blanks() {
        let a = sample_bytes(&["A1", "A2"]);
        let b = sample_bytes(&["B1", "B2", "B3"]);

        let resized = resize_pdf_bytes(&a, PageSize::A4, ResizeMode::Fit, false).unwrap();
        let info = pdf_info_bytes(&resized).unwrap();
        assert_eq!(info.page_count, 2);
        let (rw, rh) = page1_dims(&resized);
        assert!((rw - 595.28).abs() < 1.0);
        assert!((rh - 841.89).abs() < 1.0);

        let rev = reverse_pdf_bytes(&a).unwrap();
        assert_eq!(pdf_info_bytes(&rev).unwrap().page_count, 2);

        let inter = interleave_pdfs_bytes(&a, &b, true).unwrap();
        assert_eq!(pdf_info_bytes(&inter).unwrap().page_count, 5);

        let with_blanks = insert_blank_pages_bytes(&a, &[0, 2], Some(PageSize::Letter)).unwrap();
        assert_eq!(pdf_info_bytes(&with_blanks).unwrap().page_count, 4);
    }

    #[test]
    fn test_split_by_size_and_double_pages() {
        let src = sample_bytes(&["P1", "P2", "P3", "P4"]);
        let parts = split_pdf_by_size_bytes(&src, 1).unwrap();
        assert_eq!(parts.len(), 4, "tiny max_bytes should emit 1 page per chunk");

        let landscape = resize_pdf_bytes(
            &sample_bytes(&["Spread"]),
            PageSize::Custom {
                width_pt: 800.0,
                height_pt: 400.0,
            },
            ResizeMode::Stretch,
            false,
        )
        .unwrap();
        let split_v = split_double_pages_bytes(&landscape, SplitAxis::Vertical, true, true).unwrap();
        let info_v = pdf_info_bytes(&split_v).unwrap();
        assert_eq!(info_v.page_count, 2);
        assert!((page1_dims(&split_v).0 - 400.0).abs() < 1.0);

        let split_h = split_double_pages_bytes(&landscape, SplitAxis::Horizontal, false, false).unwrap();
        let info_h = pdf_info_bytes(&split_h).unwrap();
        assert_eq!(info_h.page_count, 2);
        assert!((page1_dims(&split_h).1 - 200.0).abs() < 1.0);
    }

    #[test]
    fn test_overlay_and_image_watermark() {
        let base = sample_bytes(&["Base1", "Base2"]);
        let ov = sample_bytes(&["Stamp"]);
        let merged = overlay_pdf_bytes(
            &base,
            &ov,
            OverlayPosition::Foreground,
            OverlayRepeat::RepeatAll,
        )
        .unwrap();
        assert_eq!(pdf_info_bytes(&merged).unwrap().page_count, 2);

        let wm = tiny_png_bytes(220, 40, 40, 128);
        let watermarked = add_image_watermark_bytes(
            &base,
            &wm,
            &ImageWatermarkOptions {
                tile: true,
                rotation_deg: 30.0,
                opacity: 0.3,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(pdf_info_bytes(&watermarked).unwrap().page_count, 2);
        let imgs = extract_images_from_pdf_bytes(&watermarked).unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].width, 16);

        let no_imgs = remove_images_from_pdf_bytes(&watermarked).unwrap();
        assert!(extract_images_from_pdf_bytes(&no_imgs).unwrap().is_empty());
    }

    #[test]
    fn test_remove_blank_pages_and_sanitize() {
        let base = sample_bytes(&["Content Page"]);
        let with_blank = insert_blank_pages_bytes(&base, &[1], None).unwrap();
        assert_eq!(pdf_info_bytes(&with_blank).unwrap().page_count, 2);
        let cleaned = remove_blank_pages_bytes(&with_blank, &BlankPageOptions::default()).unwrap();
        assert_eq!(pdf_info_bytes(&cleaned).unwrap().page_count, 1);

        // Inject metadata, JS action, and attachment, then sanitize.
        let mut doc = load_doc_mem(&base).unwrap();
        let js_id = doc.add_object(Object::Dictionary({
            let mut d = Dictionary::new();
            d.set(b"S", Object::Name(b"JavaScript".to_vec()));
            d.set(b"JS", encode_pdf_text_object("app.alert('hi');"));
            d
        }));
        let cat_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_dictionary_mut(cat_id)
            .unwrap()
            .set(b"OpenAction", Object::Reference(js_id));
        doc.trailer.set(
            b"Info",
            Object::Dictionary({
                let mut d = Dictionary::new();
                d.set(b"Author", encode_pdf_text_object("Secret Author"));
                d
            }),
        );
        let dirty = embed_attachment_bytes(&save_doc_to_bytes(&mut doc).unwrap(), "note.txt", b"secret", Some("text/plain")).unwrap();
        assert_eq!(list_attachments_bytes(&dirty).unwrap(), vec!["note.txt"]);

        let sanitized = sanitize_pdf_bytes(&dirty, &SanitizeOptions::default()).unwrap();
        let sdoc = load_doc_mem(&sanitized).unwrap();
        assert!(!sdoc.trailer.has(b"Info"));
        assert!(!sdoc.catalog().unwrap().has(b"OpenAction"));
        assert!(list_attachments_bytes(&sanitized).unwrap().is_empty());
    }

    #[test]
    fn test_bookmarks_roundtrip_and_split() {
        let src = sample_bytes(&["Ch1", "Ch1b", "Ch2", "Ch2b"]);
        let bms = vec![
            BookmarkEntry {
                title: "Capítulo 1".into(),
                page: 1,
                children: vec![BookmarkEntry {
                    title: "Sección 1.1".into(),
                    page: 2,
                    children: vec![],
                }],
            },
            BookmarkEntry {
                title: "Capítulo 2".into(),
                page: 3,
                children: vec![],
            },
        ];
        let with_bm = set_bookmarks_bytes(&src, &bms).unwrap();
        let extracted = extract_bookmarks_bytes(&with_bm).unwrap();
        assert_eq!(extracted, bms);

        let parts = split_pdf_by_bookmarks_bytes(&with_bm, 1).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].0, "Capítulo 1");
        assert_eq!(pdf_info_bytes(&parts[0].1).unwrap().page_count, 2);
        assert_eq!(parts[1].0, "Capítulo 2");
        assert_eq!(pdf_info_bytes(&parts[1].1).unwrap().page_count, 2);
    }

    #[test]
    fn test_remove_images_handles_indirect_resources_dict() {
        let base = sample_bytes(&["Indirect Res Page"]);
        let mut doc = load_doc_mem(&base).unwrap();
        let pid = doc.get_pages()[&1];
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([20, 120, 220, 255]),
        ));
        let img_id = make_rgba_xobject(&mut doc, &img);
        let mut xdict = Dictionary::new();
        xdict.set(b"Im1", Object::Reference(img_id));
        let mut res_dict = Dictionary::new();
        res_dict.set(b"XObject", Object::Dictionary(xdict));
        let res_id = doc.add_object(Object::Dictionary(res_dict));
        doc.get_dictionary_mut(pid)
            .unwrap()
            .set(b"Resources", Object::Reference(res_id));
        append_isolated_overlay(&mut doc, pid, b"10 0 0 10 0 0 cm /Im1 Do\n".to_vec()).unwrap();

        let with_img = save_doc_to_bytes(&mut doc).unwrap();
        assert_eq!(extract_images_from_pdf_bytes(&with_img).unwrap().len(), 1);
        let cleaned = remove_images_from_pdf_bytes(&with_img).unwrap();
        assert!(extract_images_from_pdf_bytes(&cleaned).unwrap().is_empty());
    }

    #[test]
    fn test_attachments_roundtrip() {
        let src = sample_bytes(&["Main"]);
        let attached = embed_attachment_bytes(&src, "datos.csv", b"a,b\n1,2\n", Some("text/csv")).unwrap();
        let atts = extract_attachments_bytes(&attached).unwrap();
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].name, "datos.csv");
        assert_eq!(atts[0].bytes, b"a,b\n1,2\n");
    }
}
