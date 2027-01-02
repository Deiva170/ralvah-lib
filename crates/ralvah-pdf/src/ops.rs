use crate::error::{PdfError, PdfResult};
#[cfg(feature = "pdfium")]
use crate::platform::{push_library_candidates, system_search_dirs};
use image::{ColorType, DynamicImage, ImageEncoder, ImageFormat, Rgb, RgbImage};
use lopdf::content::{Content, Operation};
use lopdf::{
    decode_text_string, text_string, Dictionary, Document, EncryptionState, EncryptionVersion,
    Object, ObjectId, Permissions, Stream, StringFormat,
};
#[cfg(feature = "pdfium")]
use pdfium_render::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
#[cfg(any(feature = "pdfium", feature = "render-pure", test))]
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::str::FromStr;
#[cfg(feature = "pdfium")]
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub(crate) const MAX_RENDER_DIM: i32 = 6000;
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub(crate) const MAX_RENDER_PIXELS: u64 = 36_000_000;

/// Split strategy for [`split_pdf`] and [`split_pdf_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitMode<'a> {
    /// Emit one PDF per page.
    All,
    /// Emit one PDF per comma-separated range group (e.g. `"1-3, 5"`).
    Ranges(&'a str),
}

/// Unit for crop margins in [`crop_pdf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CropUnit {
    Points,
    Percent,
}

impl FromStr for CropUnit {
    type Err = PdfError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pt" | "pts" | "point" | "points" => Ok(Self::Points),
            "pct" | "%" | "percent" => Ok(Self::Percent),
            other => Err(PdfError::InvalidArgument(format!(
                "Invalid crop unit '{other}' (expected 'pt' or 'pct')"
            ))),
        }
    }
}

/// Anchor position for [`add_page_numbers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageNumberPosition {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl FromStr for PageNumberPosition {
    type Err = PdfError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace('-', "_")
            .replace(' ', "_")
            .as_str()
        {
            "top_left" => Ok(Self::TopLeft),
            "top_center" | "top" => Ok(Self::TopCenter),
            "top_right" => Ok(Self::TopRight),
            "bottom_left" => Ok(Self::BottomLeft),
            "bottom_center" | "bottom" => Ok(Self::BottomCenter),
            "bottom_right" => Ok(Self::BottomRight),
            other => Err(PdfError::InvalidArgument(format!(
                "Invalid page number position '{other}'"
            ))),
        }
    }
}

/// Output raster image format for [`pdf_to_images`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageOutputFormat {
    Png,
    Jpeg,
}

impl ImageOutputFormat {
    pub fn as_ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

impl FromStr for ImageOutputFormat {
    type Err = PdfError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "png" => Ok(Self::Png),
            "jpg" | "jpeg" => Ok(Self::Jpeg),
            other => Err(PdfError::InvalidArgument(format!(
                "Invalid image format '{other}' (expected 'png' or 'jpg')"
            ))),
        }
    }
}

#[cfg(feature = "pdfium")]
static PDFIUM_PATH: OnceLock<PathBuf> = OnceLock::new();
#[cfg(feature = "pdfium")]
static CUSTOM_PDFIUM_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
#[cfg(feature = "pdfium")]
static PDFIUM_INIT_LOCK: Mutex<()> = Mutex::new(());

/// Override the path to the PDFium dynamic library (`pdfium.dll`, `libpdfium.so`, or `libpdfium.dylib`).
/// You may pass either the file path itself or the directory containing it.
#[cfg(feature = "pdfium")]
pub fn set_pdfium_path<P: AsRef<Path>>(path: P) {
    let slot = CUSTOM_PDFIUM_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(path.as_ref().to_path_buf());
    }
}

// ---------------------------------------------------------------------------
// Public DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdfInfo {
    pub path: String,
    pub page_count: u32,
    pub encrypted: bool,
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompressResult {
    pub output_path: String,
    pub original_bytes: u64,
    pub compressed_bytes: u64,
}

#[cfg(feature = "pdfium")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactResult {
    pub output_path: String,
    pub redactions: usize,
}

#[cfg(feature = "pdfium")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareResult {
    pub pages_a: u32,
    pub pages_b: u32,
    pub changed_pages: Vec<u32>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MetadataInput {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
}

// ---------------------------------------------------------------------------
// Pdfium Binding
// ---------------------------------------------------------------------------

/// Locate the PDFium shared library. Checks `set_pdfium_path`, `RALVAH_PDFIUM_PATH`,
/// executable directory, current working directory, and platform library directories
/// (`LD_LIBRARY_PATH` / FHS paths on Linux, `DYLD_LIBRARY_PATH` / Homebrew on macOS).
#[cfg(feature = "pdfium")]
pub fn find_pdfium_library() -> PdfResult<PathBuf> {
    if let Some(p) = PDFIUM_PATH.get() {
        if p.is_file() {
            return Ok(p.clone());
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(slot) = CUSTOM_PDFIUM_PATH.get() {
        if let Ok(g) = slot.lock() {
            if let Some(ref custom) = *g {
                push_library_candidates(&mut candidates, custom.clone());
            }
        }
    }
    if let Ok(env_path) = std::env::var("RALVAH_PDFIUM_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            push_library_candidates(&mut candidates, PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push_library_candidates(&mut candidates, dir.to_path_buf());
            push_library_candidates(&mut candidates, dir.join("resources"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_library_candidates(&mut candidates, cwd.join("resources"));
        push_library_candidates(&mut candidates, cwd);
    }
    for dir in system_search_dirs() {
        push_library_candidates(&mut candidates, dir);
    }

    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }

    #[cfg(feature = "auto-pdfium")]
    if let Some(cached) = crate::auto_pdfium::cached_pdfium_path() {
        return Ok(cached);
    }

    Err(PdfError::PdfiumBind(format!(
        "Could not locate PDFium library (set RALVAH_PDFIUM_PATH or call ralvah_pdf::set_pdfium_path). Searched: {}",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

#[cfg(feature = "pdfium")]
#[doc(hidden)]
#[deprecated(note = "use find_pdfium_library instead")]
pub fn find_pdfium_dll() -> PdfResult<PathBuf> {
    find_pdfium_library()
}

#[cfg(feature = "pdfium")]
pub fn bind_pdfium() -> PdfResult<Pdfium> {
    let _guard = PDFIUM_INIT_LOCK
        .lock()
        .map_err(|e| PdfError::PdfiumBind(format!("Pdfium initialization lock poisoned: {e}")))?;

    if let Ok(lib_path) = find_pdfium_library() {
        match Pdfium::bind_to_library(&lib_path) {
            Ok(bindings) => {
                let _ = PDFIUM_PATH.set(lib_path);
                return Ok(Pdfium::new(bindings));
            }
            Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => {
                return Ok(Pdfium::default());
            }
            Err(e) => {
                return Err(PdfError::PdfiumBind(format!(
                    "Failed to bind PDFium at {}: {e}",
                    lib_path.display()
                )));
            }
        }
    }

    match Pdfium::bind_to_system_library() {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Ok(Pdfium::default()),
        Err(e) => {
            #[cfg(feature = "auto-pdfium")]
            {
                let _ = e;
                let downloaded = crate::auto_pdfium::ensure_pdfium_library()?;
                return match Pdfium::bind_to_library(&downloaded) {
                    Ok(bindings) => {
                        let _ = PDFIUM_PATH.set(downloaded);
                        Ok(Pdfium::new(bindings))
                    }
                    Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => {
                        Ok(Pdfium::default())
                    }
                    Err(bind_err) => Err(PdfError::PdfiumBind(format!(
                        "Failed to bind downloaded PDFium at {}: {bind_err}",
                        downloaded.display()
                    ))),
                };
            }
            #[cfg(not(feature = "auto-pdfium"))]
            Err(PdfError::PdfiumBind(format!(
                "Could not bind PDFium (set RALVAH_PDFIUM_PATH or call ralvah_pdf::set_pdfium_path): {e}"
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

pub(crate) fn ensure_parent_dir(path: &Path) -> PdfResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                PdfError::Io(format!("Failed to create directory {}: {e}", parent.display()))
            })?;
        }
    }
    Ok(())
}

fn temp_sibling_path(target: &Path, ext: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".ralvah_tmp_{}.{}", Uuid::new_v4(), ext))
}

pub(crate) fn save_doc_atomic(doc: &mut Document, output_path: &Path) -> PdfResult<PathBuf> {
    ensure_parent_dir(output_path)?;
    let tmp = temp_sibling_path(output_path, "pdf");

    if let Err(e) = doc.save(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(PdfError::Io(format!("Failed to save PDF to temp file: {e}")));
    }
    if let Err(e) = fs::rename(&tmp, output_path) {
        let _ = fs::remove_file(&tmp);
        return Err(PdfError::Io(format!(
            "Failed to move temp PDF into {}: {e}",
            output_path.display()
        )));
    }
    Ok(output_path.to_path_buf())
}

pub(crate) fn write_bytes_atomic(output_path: &Path, bytes: &[u8]) -> PdfResult<PathBuf> {
    ensure_parent_dir(output_path)?;
    let tmp = temp_sibling_path(output_path, "pdf");

    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(PdfError::Io(format!("Failed to write temp PDF: {e}")));
    }
    if let Err(e) = fs::rename(&tmp, output_path) {
        let _ = fs::remove_file(&tmp);
        return Err(PdfError::Io(format!(
            "Failed to move temp PDF into {}: {e}",
            output_path.display()
        )));
    }
    Ok(output_path.to_path_buf())
}

pub(crate) fn save_doc_to_bytes(doc: &mut Document) -> PdfResult<Vec<u8>> {
    let mut buf = Vec::new();
    doc.save_to(&mut buf)
        .map_err(|e| PdfError::PdfParse(format!("Failed to serialize PDF: {e}")))?;
    Ok(buf)
}

pub(crate) fn load_doc(path: &Path) -> PdfResult<Document> {
    match Document::load(path) {
        Ok(doc) => Ok(doc),
        Err(first_err) => match Document::load_with_password(path, "") {
            Ok(doc) => Ok(doc),
            Err(_) => Err(PdfError::PdfParse(format!(
                "Failed to open PDF '{}': {first_err}",
                path.display()
            ))),
        },
    }
}

pub(crate) fn load_doc_mem(bytes: &[u8]) -> PdfResult<Document> {
    Document::load_mem(bytes)
        .map_err(|e| PdfError::PdfParse(format!("Failed to parse PDF bytes: {e}")))
}

fn decode_info_field(doc: &Document, info_dict: &Dictionary, key: &[u8]) -> String {
    let obj = match info_dict.get(key) {
        Ok(o) => o,
        Err(_) => return String::new(),
    };
    let resolved = match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    };
    match resolved {
        Some(o) => decode_text_string(o).unwrap_or_default(),
        None => String::new(),
    }
}

fn get_info_dict<'a>(doc: &'a Document) -> Option<&'a Dictionary> {
    let info_obj = doc.trailer.get(b"Info").ok()?;
    match info_obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        _ => None,
    }
}

fn get_or_create_info_id(doc: &mut Document) -> ObjectId {
    if let Ok(Object::Reference(id)) = doc.trailer.get(b"Info") {
        let id = *id;
        if doc.get_dictionary(id).is_ok() {
            return id;
        }
    }
    let existing = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| o.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    let id = doc.add_object(Object::Dictionary(existing));
    doc.trailer.set(b"Info", Object::Reference(id));
    id
}

pub(crate) fn parse_rect(obj: &Object) -> Option<[f32; 4]> {
    let arr = obj.as_array().ok()?;
    if arr.len() != 4 {
        return None;
    }
    let num = |o: &Object| -> Option<f32> {
        match o {
            Object::Real(r) => Some(*r as f32),
            Object::Integer(i) => Some(*i as f32),
            _ => None,
        }
    };
    Some([num(&arr[0])?, num(&arr[1])?, num(&arr[2])?, num(&arr[3])?])
}

pub(crate) fn get_inherited_box(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<[f32; 4]> {
    let mut current_id = Some(page_id);
    let mut visited = HashSet::new();
    while let Some(id) = current_id {
        if !visited.insert(id) {
            break;
        }
        let dict = doc.get_dictionary(id).ok()?;
        if let Ok(val) = dict.get(key) {
            let resolved = match val {
                Object::Reference(rid) => doc.get_object(*rid).ok(),
                other => Some(other),
            };
            if let Some(obj) = resolved {
                if let Some(r) = parse_rect(obj) {
                    return Some(r);
                }
            }
        }
        current_id = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

fn get_page_box(doc: &Document, page_id: ObjectId) -> [f32; 4] {
    get_inherited_box(doc, page_id, b"CropBox")
        .or_else(|| get_inherited_box(doc, page_id, b"MediaBox"))
        .unwrap_or([0.0, 0.0, 595.28, 841.89])
}

pub(crate) fn get_inherited_int(doc: &Document, page_id: ObjectId, key: &[u8]) -> i64 {
    let mut current_id = Some(page_id);
    let mut visited = HashSet::new();
    while let Some(id) = current_id {
        if !visited.insert(id) {
            break;
        }
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(val) = dict.get(key) {
            let resolved = match val {
                Object::Reference(rid) => doc.get_object(*rid).ok(),
                other => Some(other),
            };
            if let Some(Object::Integer(i)) = resolved {
                return *i;
            }
        }
        current_id = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    0
}

pub(crate) fn get_inherited_resources_dict(doc: &Document, page_id: ObjectId) -> Option<Object> {
    let mut current_id = Some(page_id);
    let mut visited = HashSet::new();
    while let Some(id) = current_id {
        if !visited.insert(id) {
            break;
        }
        let dict = doc.get_dictionary(id).ok()?;
        if let Ok(val) = dict.get(b"Resources") {
            return Some(val.clone());
        }
        current_id = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

/// Parses a 1-based page specification like "1-3, 5, 8-10" into a list of page numbers.
pub(crate) fn parse_page_list(spec: &str, max_pages: u32) -> PdfResult<Vec<u32>> {
    let mut out = Vec::new();
    for raw_part in spec.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a_str, b_str)) = part.split_once('-') {
            let a: u32 = a_str
                .trim()
                .parse()
                .map_err(|_| PdfError::InvalidRange(format!("Invalid page number '{a_str}' in range '{part}'")))?;
            let b: u32 = b_str
                .trim()
                .parse()
                .map_err(|_| PdfError::InvalidRange(format!("Invalid page number '{b_str}' in range '{part}'")))?;
            if a == 0 || b == 0 || a > max_pages || b > max_pages {
                return Err(PdfError::InvalidRange(format!(
                    "Page range '{part}' is out of bounds (1..={max_pages})"
                )));
            }
            if a <= b {
                for p in a..=b {
                    out.push(p);
                }
            } else {
                for p in (b..=a).rev() {
                    out.push(p);
                }
            }
        } else {
            let p: u32 = part
                .parse()
                .map_err(|_| PdfError::InvalidRange(format!("Invalid page number '{part}'")))?;
            if p == 0 || p > max_pages {
                return Err(PdfError::PageOutOfBounds { page: p, total: max_pages });
            }
            out.push(p);
        }
    }
    Ok(out)
}

/// Parses comma-separated range groups like "1-3, 5" -> [[1,2,3], [5]].
fn parse_range_groups(spec: &str, max_pages: u32) -> PdfResult<Vec<Vec<u32>>> {
    let mut groups = Vec::new();
    for raw_part in spec.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let pages = parse_page_list(part, max_pages)?;
        if !pages.is_empty() {
            groups.push(pages);
        }
    }
    if groups.is_empty() {
        return Err(PdfError::InvalidRange("No valid page ranges specified".to_string()));
    }
    Ok(groups)
}

fn collect_refs_in_object(obj: &Object, stack: &mut Vec<ObjectId>, skip_parent: bool) {
    match obj {
        Object::Reference(id) => stack.push(*id),
        Object::Array(arr) => {
            for item in arr {
                collect_refs_in_object(item, stack, false);
            }
        }
        Object::Dictionary(dict) => {
            for (k, v) in dict.iter() {
                if skip_parent && k == b"Parent" {
                    continue;
                }
                collect_refs_in_object(v, stack, false);
            }
        }
        Object::Stream(stream) => {
            for (k, v) in stream.dict.iter() {
                if skip_parent && k == b"Parent" {
                    continue;
                }
                collect_refs_in_object(v, stack, false);
            }
        }
        _ => {}
    }
}

/// Collects only objects reachable from `seeds` without walking `/Parent` links,
/// avoiding copying unrelated sibling pages during `split_pdf` / `organize_pdf`.
pub(crate) fn collect_reachable_objects(
    src_doc: &Document,
    seeds: &[ObjectId],
    extra_objs: &[Object],
) -> HashSet<ObjectId> {
    let mut visited = HashSet::new();
    let mut stack: Vec<ObjectId> = seeds.to_vec();
    for obj in extra_objs {
        collect_refs_in_object(obj, &mut stack, true);
    }
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Ok(obj) = src_doc.get_object(id) {
            collect_refs_in_object(obj, &mut stack, true);
        }
    }
    visited
}

/// Recursively shifts all ObjectId references inside an Object by `offset`.
pub(crate) fn offset_object_refs(obj: &mut Object, offset: u32) {
    match obj {
        Object::Reference(id) => {
            id.0 += offset;
        }
        Object::Array(arr) => {
            for item in arr.iter_mut() {
                offset_object_refs(item, offset);
            }
        }
        Object::Dictionary(dict) => {
            for (_, val) in dict.iter_mut() {
                offset_object_refs(val, offset);
            }
        }
        Object::Stream(stream) => {
            for (_, val) in stream.dict.iter_mut() {
                offset_object_refs(val, offset);
            }
        }
        _ => {}
    }
}

/// Builds a fresh PDF document containing the selected pages (with optional duplication and rotation)
/// from multiple `(&Document, page_numbers, rotations)` entries, copying only reachable objects.
pub(crate) fn build_document_from_pages(
    sources: &[(&Document, Vec<u32>, Vec<Option<i64>>)],
) -> PdfResult<Document> {
    let mut out = Document::with_version("1.5");
    let pages_id = out.new_object_id();
    let mut all_page_ids: Vec<ObjectId> = Vec::new();

    for (src_doc, page_nums, rotations) in sources {
        if page_nums.is_empty() {
            continue;
        }
        let src_pages = src_doc.get_pages();
        let mut seed_ids = Vec::with_capacity(page_nums.len());
        let mut extra_res: Vec<Object> = Vec::new();
        let total = src_pages.len() as u32;
        for &pnum in page_nums {
            let &orig_page_id = src_pages
                .get(&pnum)
                .ok_or(PdfError::PageOutOfBounds { page: pnum, total })?;
            seed_ids.push(orig_page_id);
            if let Some(res) = get_inherited_resources_dict(src_doc, orig_page_id) {
                extra_res.push(res);
            }
        }
        let reachable = collect_reachable_objects(src_doc, &seed_ids, &extra_res);

        // Copy only reachable source objects under a disjoint ID offset.
        let offset = out.max_id;
        let mut max_src_id = offset;
        for id in reachable {
            if let Some(obj) = src_doc.objects.get(&id) {
                let mut cloned = obj.clone();
                offset_object_refs(&mut cloned, offset);
                let new_id = (id.0 + offset, id.1);
                if new_id.0 > max_src_id {
                    max_src_id = new_id.0;
                }
                out.objects.insert(new_id, cloned);
            }
        }
        out.max_id = max_src_id;

        let mut seen_src_pages: HashSet<u32> = HashSet::new();
        for (idx, &pnum) in page_nums.iter().enumerate() {
            let &orig_page_id = src_pages
                .get(&pnum)
                .ok_or(PdfError::PageOutOfBounds { page: pnum, total })?;

            // Capture inherited attributes from original source doc before reparenting.
            let media_box = get_inherited_box(src_doc, orig_page_id, b"MediaBox");
            let crop_box = get_inherited_box(src_doc, orig_page_id, b"CropBox");
            let inherited_res = get_inherited_resources_dict(src_doc, orig_page_id).map(|mut r| {
                offset_object_refs(&mut r, offset);
                r
            });
            let orig_rotate = get_inherited_int(src_doc, orig_page_id, b"Rotate");

            let mapped_id = (orig_page_id.0 + offset, orig_page_id.1);
            let target_page_id = if seen_src_pages.insert(pnum) {
                mapped_id
            } else {
                // Duplicate page gets its own page dictionary object so rotations/edits stay independent.
                let dup_dict = out
                    .get_dictionary(mapped_id)
                    .map_err(|e| PdfError::PdfParse(format!("Failed to duplicate page {pnum}: {e}")))?
                    .clone();
                out.add_object(Object::Dictionary(dup_dict))
            };

            let page_dict = out
                .get_dictionary_mut(target_page_id)
                .map_err(|e| PdfError::PdfParse(format!("Page dictionary missing for page {pnum}: {e}")))?;
            page_dict.set(b"Parent", Object::Reference(pages_id));

            if !page_dict.has(b"MediaBox") {
                if let Some(mb) = media_box {
                    page_dict.set(
                        b"MediaBox",
                        Object::Array(mb.iter().map(|&v| Object::Real(v as f64)).collect()),
                    );
                }
            }
            if !page_dict.has(b"CropBox") {
                if let Some(cb) = crop_box {
                    page_dict.set(
                        b"CropBox",
                        Object::Array(cb.iter().map(|&v| Object::Real(v as f64)).collect()),
                    );
                }
            }
            if !page_dict.has(b"Resources") {
                if let Some(res) = inherited_res {
                    page_dict.set(b"Resources", res);
                }
            }

            if let Some(Some(delta)) = rotations.get(idx) {
                let new_rot = (orig_rotate + delta).rem_euclid(360);
                let snapped = ((new_rot as f64 / 90.0).round() as i64 * 90).rem_euclid(360);
                page_dict.set(b"Rotate", Object::Integer(snapped));
            } else if orig_rotate != 0 && !page_dict.has(b"Rotate") {
                page_dict.set(b"Rotate", Object::Integer(orig_rotate.rem_euclid(360)));
            }

            all_page_ids.push(target_page_id);
        }
    }

    if all_page_ids.is_empty() {
        return Err(PdfError::InvalidArgument(
            "Resulting PDF would have zero pages".to_string(),
        ));
    }

    let mut pages_dict = Dictionary::new();
    pages_dict.set(b"Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set(b"Count", Object::Integer(all_page_ids.len() as i64));
    pages_dict.set(
        b"Kids",
        Object::Array(all_page_ids.iter().map(|&id| Object::Reference(id)).collect()),
    );
    out.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set(b"Type", Object::Name(b"Catalog".to_vec()));
    catalog.set(b"Pages", Object::Reference(pages_id));
    let catalog_id = out.add_object(Object::Dictionary(catalog));
    out.trailer.set(b"Root", Object::Reference(catalog_id));

    out.prune_objects();
    out.renumber_objects();
    Ok(out)
}

/// Ensures existing page content is wrapped inside `q ... Q` and appends an isolated overlay stream.
pub(crate) fn append_isolated_overlay(
    doc: &mut Document,
    page_id: ObjectId,
    overlay_bytes: Vec<u8>,
) -> PdfResult<()> {
    let q_start = doc.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec()));
    let q_end = doc.add_object(Stream::new(Dictionary::new(), b"\nQ\n".to_vec()));
    let mut wrapped_overlay = Vec::with_capacity(overlay_bytes.len() + 6);
    wrapped_overlay.extend_from_slice(b"q\n");
    wrapped_overlay.extend_from_slice(&overlay_bytes);
    wrapped_overlay.extend_from_slice(b"\nQ\n");
    let mut overlay_stream = Stream::new(Dictionary::new(), wrapped_overlay);
    let _ = overlay_stream.compress();
    let overlay_id = doc.add_object(overlay_stream);

    let existing_refs: Vec<ObjectId> = {
        let page = doc
            .get_dictionary(page_id)
            .map_err(|e| PdfError::PdfParse(format!("Page dict error: {e}")))?;
        match page.get(b"Contents") {
            Ok(Object::Reference(id)) => {
                let id = *id;
                if let Ok(Object::Array(arr)) = doc.get_object(id) {
                    arr.iter().filter_map(|o| o.as_reference().ok()).collect()
                } else {
                    vec![id]
                }
            }
            Ok(Object::Array(arr)) => arr.iter().filter_map(|o| o.as_reference().ok()).collect(),
            _ => Vec::new(),
        }
    };

    let mut new_contents: Vec<Object> = Vec::with_capacity(existing_refs.len() + 3);
    if !existing_refs.is_empty() {
        new_contents.push(Object::Reference(q_start));
        for r in existing_refs {
            new_contents.push(Object::Reference(r));
        }
        new_contents.push(Object::Reference(q_end));
    }
    new_contents.push(Object::Reference(overlay_id));

    let page = doc
        .get_dictionary_mut(page_id)
        .map_err(|e| PdfError::PdfParse(format!("Page dict mut error: {e}")))?;
    page.set(b"Contents", Object::Array(new_contents));
    Ok(())
}

/// Ensures a Type1 standard font (e.g., Helvetica) is registered in the page's Resources/Font dict.
pub(crate) fn ensure_standard_font(
    doc: &mut Document,
    page_id: ObjectId,
    res_name: &[u8],
    base_font: &[u8],
) -> PdfResult<()> {
    let mut font_dict = Dictionary::new();
    font_dict.set(b"Type", Object::Name(b"Font".to_vec()));
    font_dict.set(b"Subtype", Object::Name(b"Type1".to_vec()));
    font_dict.set(b"BaseFont", Object::Name(base_font.to_vec()));
    font_dict.set(b"Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
    let font_id = doc.add_object(Object::Dictionary(font_dict));

    let res_obj = doc
        .get_or_create_resources(page_id)
        .map_err(|e| PdfError::PdfParse(format!("Failed to get page resources: {e}")))?;
    let res_dict = res_obj
        .as_dict_mut()
        .map_err(|e| PdfError::PdfParse(format!("Resources is not a dict: {e}")))?;

    if !res_dict.has(b"Font") {
        res_dict.set(b"Font", Object::Dictionary(Dictionary::new()));
    }

    let font_ref_id = res_dict.get(b"Font").and_then(Object::as_reference).ok();
    if let Some(mut fid) = font_ref_id {
        while let Ok(Object::Reference(next)) = doc.get_object(fid) {
            fid = *next;
        }
        let fdict = doc
            .get_dictionary_mut(fid)
            .map_err(|e| PdfError::PdfParse(format!("Font resource dict error: {e}")))?;
        fdict.set(res_name.to_vec(), Object::Reference(font_id));
    } else {
        let res_obj = doc
            .get_or_create_resources(page_id)
            .map_err(|e| PdfError::PdfParse(format!("Failed to get page resources: {e}")))?;
        let res_dict = res_obj
            .as_dict_mut()
            .map_err(|e| PdfError::PdfParse(format!("Resources is not a dict: {e}")))?;
        let fonts = res_dict
            .get_mut(b"Font")
            .and_then(Object::as_dict_mut)
            .map_err(|e| PdfError::PdfParse(format!("Font entry is not a dict: {e}")))?;
        fonts.set(res_name.to_vec(), Object::Reference(font_id));
    }
    Ok(())
}

fn is_win_ansi_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0000}'..='\u{007F}'
            | '\u{00A0}'..='\u{00FF}'
            | '€'
            | '‚'
            | 'ƒ'
            | '„'
            | '…'
            | '†'
            | '‡'
            | 'ˆ'
            | '‰'
            | 'Š'
            | '‹'
            | 'Œ'
            | 'Ž'
            | '‘'
            | '’'
            | '“'
            | '”'
            | '•'
            | '–'
            | '—'
            | '˜'
            | '™'
            | 'š'
            | '›'
            | 'œ'
            | 'ž'
            | 'Ÿ'
    )
}

fn needs_unicode_actual_text(s: &str) -> bool {
    s.chars().any(|ch| !is_win_ansi_char(ch))
}

pub(crate) fn encode_utf16be_with_bom(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.extend_from_slice(&[0xFE, 0xFF]);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_be_bytes());
    }
    out
}

/// Converts UTF-8 text to Windows-1252 bytes suitable for WinAnsiEncoding PDF Type1 fonts.
pub(crate) fn to_win_ansi_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let b = match ch {
            '\u{0000}'..='\u{007F}' => ch as u8,
            '\u{00A0}'..='\u{00FF}' => ch as u8,
            '€' => 0x80,
            '‚' => 0x82,
            'ƒ' => 0x83,
            '„' => 0x84,
            '…' => 0x85,
            '†' => 0x86,
            '‡' => 0x87,
            'ˆ' => 0x88,
            '‰' => 0x89,
            'Š' => 0x8A,
            '‹' => 0x8B,
            'Œ' => 0x8C,
            'Ž' => 0x8E,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '•' => 0x95,
            '–' => 0x96,
            '—' => 0x97,
            '˜' => 0x98,
            '™' => 0x99,
            'š' => 0x9A,
            '›' => 0x9B,
            'œ' => 0x9C,
            'ž' => 0x9E,
            'Ÿ' => 0x9F,
            _ => b'?',
        };
        out.push(b);
    }
    out
}

pub(crate) fn encode_jpeg(rgb: &RgbImage, quality: u8) -> PdfResult<Vec<u8>> {
    let mut buf = Vec::new();
    let encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(15, 98));
    encoder
        .write_image(rgb.as_raw(), rgb.width(), rgb.height(), ColorType::Rgb8.into())
        .map_err(|e| PdfError::Image(format!("JPEG encode failed: {e}")))?;
    Ok(buf)
}

fn composite_rgba_on_white(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, p) in rgba.enumerate_pixels() {
        let a = p[3] as f32 / 255.0;
        let inv = 1.0 - a;
        let r = (p[0] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let g = (p[1] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let b = (p[2] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    rgb
}

pub(crate) fn make_jpeg_xobject(doc: &mut Document, width: u32, height: u32, jpeg_bytes: Vec<u8>) -> ObjectId {
    let mut dict = Dictionary::new();
    dict.set(b"Type", Object::Name(b"XObject".to_vec()));
    dict.set(b"Subtype", Object::Name(b"Image".to_vec()));
    dict.set(b"Width", Object::Integer(width as i64));
    dict.set(b"Height", Object::Integer(height as i64));
    dict.set(b"ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    dict.set(b"BitsPerComponent", Object::Integer(8));
    dict.set(b"Filter", Object::Name(b"DCTDecode".to_vec()));
    dict.set(b"Length", Object::Integer(jpeg_bytes.len() as i64));
    doc.add_object(Stream::new(dict, jpeg_bytes))
}

pub(crate) fn make_rgba_xobject(doc: &mut Document, img: &DynamicImage) -> ObjectId {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let pixel_count = (w as usize) * (h as usize);
    let mut rgb_raw = Vec::with_capacity(pixel_count * 3);
    let mut alpha_raw = Vec::with_capacity(pixel_count);
    let mut has_transparency = false;

    for p in rgba.pixels() {
        rgb_raw.push(p[0]);
        rgb_raw.push(p[1]);
        rgb_raw.push(p[2]);
        alpha_raw.push(p[3]);
        if p[3] < 255 {
            has_transparency = true;
        }
    }

    let mut smask_id: Option<ObjectId> = None;
    if has_transparency {
        let mut sdict = Dictionary::new();
        sdict.set(b"Type", Object::Name(b"XObject".to_vec()));
        sdict.set(b"Subtype", Object::Name(b"Image".to_vec()));
        sdict.set(b"Width", Object::Integer(w as i64));
        sdict.set(b"Height", Object::Integer(h as i64));
        sdict.set(b"ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        sdict.set(b"BitsPerComponent", Object::Integer(8));
        let mut sstream = Stream::new(sdict, alpha_raw);
        let _ = sstream.compress();
        smask_id = Some(doc.add_object(sstream));
    }

    let mut dict = Dictionary::new();
    dict.set(b"Type", Object::Name(b"XObject".to_vec()));
    dict.set(b"Subtype", Object::Name(b"Image".to_vec()));
    dict.set(b"Width", Object::Integer(w as i64));
    dict.set(b"Height", Object::Integer(h as i64));
    dict.set(b"ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    dict.set(b"BitsPerComponent", Object::Integer(8));
    if let Some(sid) = smask_id {
        dict.set(b"SMask", Object::Reference(sid));
    }
    let mut stream = Stream::new(dict, rgb_raw);
    let _ = stream.compress();
    doc.add_object(stream)
}

fn ensure_trailer_id(doc: &mut Document) {
    if doc.trailer.get(b"ID").is_ok() {
        return;
    }
    let id1 = Uuid::new_v4().into_bytes().to_vec();
    let id2 = Uuid::new_v4().into_bytes().to_vec();
    doc.trailer.set(
        b"ID",
        Object::Array(vec![
            Object::String(id1, StringFormat::Hexadecimal),
            Object::String(id2, StringFormat::Hexadecimal),
        ]),
    );
}

#[cfg(feature = "pdfium")]
fn render_page_to_rgb(page: &PdfPage<'_>, dpi: u32) -> PdfResult<RgbImage> {
    let scale = (dpi.clamp(36, 600) as f32) / 72.0;
    let mut target_w = (page.width().value * scale).round().max(16.0);
    let mut target_h = (page.height().value * scale).round().max(16.0);

    // Cap dimensions and total pixel count to prevent OOM DoS on pathological pages.
    let max_side = MAX_RENDER_DIM as f32;
    if target_w > max_side || target_h > max_side {
        let ratio = (max_side / target_w).min(max_side / target_h);
        target_w = (target_w * ratio).max(16.0);
        target_h = (target_h * ratio).max(16.0);
    }
    let pixels = (target_w as f64) * (target_h as f64);
    if pixels > MAX_RENDER_PIXELS as f64 {
        let ratio = ((MAX_RENDER_PIXELS as f64) / pixels).sqrt() as f32;
        target_w = (target_w * ratio).max(16.0);
        target_h = (target_h * ratio).max(16.0);
    }

    let cfg = PdfRenderConfig::new()
        .set_target_width(target_w.round() as i32)
        .set_target_height(target_h.round() as i32)
        .render_form_data(true)
        .render_annotations(true);
    let bitmap = page
        .render_with_config(&cfg)
        .map_err(|e| PdfError::Pdfium(format!("Failed to render PDF page: {e}")))?;
    let dyn_img = bitmap
        .as_image()
        .map_err(|e| PdfError::Image(format!("Failed to convert rendered bitmap to image: {e}")))?;
    Ok(composite_rgba_on_white(&dyn_img))
}

#[cfg(feature = "pdfium")]
fn replace_page_with_image(
    doc: &mut Document,
    page_id: ObjectId,
    img_id: ObjectId,
    box_rect: [f32; 4],
) -> PdfResult<()> {
    let [x0, y0, x1, y1] = box_rect;
    let w = (x1 - x0).max(1.0);
    let h = (y1 - y0).max(1.0);
    let img_name = b"ImRedact".to_vec();

    let mut xobj_dict = Dictionary::new();
    xobj_dict.set(img_name.clone(), Object::Reference(img_id));
    let mut res = Dictionary::new();
    res.set(b"XObject", Object::Dictionary(xobj_dict));

    let content_bytes = format!(
        "q\n{w:.3} 0 0 {h:.3} {x0:.3} {y0:.3} cm\n/ImRedact Do\nQ\n"
    )
    .into_bytes();
    let mut content_stream = Stream::new(Dictionary::new(), content_bytes);
    let _ = content_stream.compress();
    let content_id = doc.add_object(content_stream);

    let page = doc
        .get_dictionary_mut(page_id)
        .map_err(|e| PdfError::PdfParse(format!("Failed to access page dictionary: {e}")))?;
    page.set(b"Resources", Object::Dictionary(res));
    page.set(b"Contents", Object::Reference(content_id));
    page.set(b"Rotate", Object::Integer(0));
    page.set(
        b"MediaBox",
        Object::Array(vec![
            Object::Real(x0 as f64),
            Object::Real(y0 as f64),
            Object::Real(x1 as f64),
            Object::Real(y1 as f64),
        ]),
    );
    page.remove(b"CropBox");
    page.remove(b"Annots");
    Ok(())
}

// ---------------------------------------------------------------------------
// Public PDF Operations
// ---------------------------------------------------------------------------

pub fn pdf_info(path: impl AsRef<Path>) -> PdfResult<PdfInfo> {
    let path = path.as_ref();
    let file_size = fs::metadata(path)
        .map_err(|e| PdfError::Io(format!("Cannot read file metadata for '{}': {e}", path.display())))?
        .len();

    let doc = match Document::load(path) {
        Ok(d) => d,
        Err(err) => {
            // Encrypted PDF requiring a user password still reports encrypted=true cleanly.
            #[cfg(feature = "pdfium")]
            if let Ok(pdfium) = bind_pdfium() {
                if let Err(pe) = pdfium.load_pdf_from_file(path, None) {
                    let msg = format!("{pe}");
                    if msg.to_lowercase().contains("password") {
                        return Ok(PdfInfo {
                            path: path.to_string_lossy().to_string(),
                            page_count: 0,
                            encrypted: true,
                            title: String::new(),
                            author: String::new(),
                            subject: String::new(),
                            keywords: String::new(),
                            file_size,
                        });
                    }
                }
            }
            #[cfg(not(feature = "pdfium"))]
            {
                let lower = err.to_string().to_lowercase();
                if lower.contains("decrypt")
                    || lower.contains("encrypt")
                    || lower.contains("password")
                {
                    return Ok(PdfInfo {
                        path: path.to_string_lossy().to_string(),
                        page_count: 0,
                        encrypted: true,
                        title: String::new(),
                        author: String::new(),
                        subject: String::new(),
                        keywords: String::new(),
                        file_size,
                    });
                }
            }
            return Err(PdfError::PdfParse(format!(
                "Failed to load PDF '{}': {err}",
                path.display()
            )));
        }
    };

    let encrypted = doc.is_encrypted();
    let page_count = doc.get_pages().len() as u32;
    let (title, author, subject, keywords) = match get_info_dict(&doc) {
        Some(info) => (
            decode_info_field(&doc, info, b"Title"),
            decode_info_field(&doc, info, b"Author"),
            decode_info_field(&doc, info, b"Subject"),
            decode_info_field(&doc, info, b"Keywords"),
        ),
        None => (String::new(), String::new(), String::new(), String::new()),
    };

    Ok(PdfInfo {
        path: path.to_string_lossy().to_string(),
        page_count,
        encrypted,
        title,
        author,
        subject,
        keywords,
        file_size,
    })
}

/// Inspect PDF metadata and page count directly from memory bytes.
pub fn pdf_info_bytes(bytes: &[u8]) -> PdfResult<PdfInfo> {
    let file_size = bytes.len() as u64;
    let doc = load_doc_mem(bytes)?;
    let encrypted = doc.is_encrypted();
    let page_count = doc.get_pages().len() as u32;
    let (title, author, subject, keywords) = match get_info_dict(&doc) {
        Some(info) => (
            decode_info_field(&doc, info, b"Title"),
            decode_info_field(&doc, info, b"Author"),
            decode_info_field(&doc, info, b"Subject"),
            decode_info_field(&doc, info, b"Keywords"),
        ),
        None => (String::new(), String::new(), String::new(), String::new()),
    };
    Ok(PdfInfo {
        path: String::new(),
        page_count,
        encrypted,
        title,
        author,
        subject,
        keywords,
        file_size,
    })
}

pub fn merge_pdfs<P: AsRef<Path>>(paths: &[P], output_path: impl AsRef<Path>) -> PdfResult<PathBuf> {
    if paths.is_empty() {
        return Err(PdfError::InvalidArgument(
            "At least one PDF path is required to merge".to_string(),
        ));
    }
    let mut loaded_docs = Vec::with_capacity(paths.len());
    for p in paths {
        loaded_docs.push(load_doc(p.as_ref())?);
    }
    let sources: Vec<(&Document, Vec<u32>, Vec<Option<i64>>)> = loaded_docs
        .iter()
        .map(|doc| {
            let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
            let rots = vec![None; pages.len()];
            (doc, pages, rots)
        })
        .collect();
    let mut merged = build_document_from_pages(&sources)?;
    merged.compress();
    save_doc_atomic(&mut merged, output_path.as_ref())
}

/// Merge multiple in-memory PDF byte slices into a single PDF buffer.
pub fn merge_pdfs_bytes(inputs: &[&[u8]]) -> PdfResult<Vec<u8>> {
    if inputs.is_empty() {
        return Err(PdfError::InvalidArgument(
            "At least one PDF input is required to merge".to_string(),
        ));
    }
    let mut loaded_docs = Vec::with_capacity(inputs.len());
    for bytes in inputs {
        loaded_docs.push(load_doc_mem(bytes)?);
    }
    let sources: Vec<(&Document, Vec<u32>, Vec<Option<i64>>)> = loaded_docs
        .iter()
        .map(|doc| {
            let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
            let rots = vec![None; pages.len()];
            (doc, pages, rots)
        })
        .collect();
    let mut merged = build_document_from_pages(&sources)?;
    merged.compress();
    save_doc_to_bytes(&mut merged)
}

pub fn split_pdf(
    path: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    mode: SplitMode<'_>,
) -> PdfResult<Vec<PathBuf>> {
    let path = path.as_ref();
    let out_dir = output_dir.as_ref();
    let doc = load_doc(path)?;
    let total = doc.get_pages().len() as u32;
    if total == 0 {
        return Err(PdfError::PdfParse("PDF contains no pages".to_string()));
    }

    fs::create_dir_all(out_dir).map_err(|e| {
        PdfError::Io(format!("Failed to create output directory '{}': {e}", out_dir.display()))
    })?;

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");

    let (groups, is_all) = match mode {
        SplitMode::All => ((1..=total).map(|p| vec![p]).collect::<Vec<_>>(), true),
        SplitMode::Ranges(spec) => {
            let spec = spec.trim();
            if spec.is_empty() {
                return Err(PdfError::InvalidRange(
                    "Ranges string cannot be empty".to_string(),
                ));
            }
            (parse_range_groups(spec, total)?, false)
        }
    };

    let mut outputs = Vec::with_capacity(groups.len());
    for (idx, group) in groups.iter().enumerate() {
        let file_name = if is_all {
            format!("{stem}_page_{:03}.pdf", group[0])
        } else {
            format!("{stem}_part_{:03}.pdf", idx + 1)
        };
        let out_path = out_dir.join(file_name);
        let rots = vec![None; group.len()];
        let mut part_doc = build_document_from_pages(&[(&doc, group.clone(), rots)])?;
        part_doc.compress();
        save_doc_atomic(&mut part_doc, &out_path)?;
        outputs.push(out_path);
    }
    Ok(outputs)
}

/// Split an in-memory PDF into multiple PDF byte buffers.
pub fn split_pdf_bytes(bytes: &[u8], mode: SplitMode<'_>) -> PdfResult<Vec<Vec<u8>>> {
    let doc = load_doc_mem(bytes)?;
    let total = doc.get_pages().len() as u32;
    if total == 0 {
        return Err(PdfError::PdfParse("PDF contains no pages".to_string()));
    }
    let groups: Vec<Vec<u32>> = match mode {
        SplitMode::All => (1..=total).map(|p| vec![p]).collect(),
        SplitMode::Ranges(spec) => {
            let spec = spec.trim();
            if spec.is_empty() {
                return Err(PdfError::InvalidRange(
                    "Ranges string cannot be empty".to_string(),
                ));
            }
            parse_range_groups(spec, total)?
        }
    };
    let mut outputs = Vec::with_capacity(groups.len());
    for group in groups {
        let rots = vec![None; group.len()];
        let mut part_doc = build_document_from_pages(&[(&doc, group, rots)])?;
        part_doc.compress();
        outputs.push(save_doc_to_bytes(&mut part_doc)?);
    }
    Ok(outputs)
}

fn rotate_doc_pages(doc: &mut Document, angle: i64, pages: Option<&str>) -> PdfResult<()> {
    let page_map = doc.get_pages();
    let total = page_map.len() as u32;
    if total == 0 {
        return Err(PdfError::PdfParse("PDF contains no pages".to_string()));
    }

    let target_pages: HashSet<u32> = match pages.map(str::trim) {
        Some(spec) if !spec.is_empty() => parse_page_list(spec, total)?.into_iter().collect(),
        _ => page_map.keys().copied().collect(),
    };

    let snapped_delta = ((angle as f64 / 90.0).round() as i64) * 90;
    for (pnum, page_id) in page_map {
        if target_pages.contains(&pnum) {
            let current = get_inherited_int(doc, page_id, b"Rotate");
            let next = (current + snapped_delta).rem_euclid(360);
            let dict = doc
                .get_dictionary_mut(page_id)
                .map_err(|e| PdfError::PdfParse(format!("Failed to update rotation for page {pnum}: {e}")))?;
            dict.set(b"Rotate", Object::Integer(next));
        }
    }
    Ok(())
}

pub fn rotate_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    angle: i64,
    pages: Option<&str>,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    rotate_doc_pages(&mut doc, angle, pages)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

/// Rotate pages of an in-memory PDF and return the updated PDF bytes.
pub fn rotate_pdf_bytes(bytes: &[u8], angle_deg: i64, pages_spec: Option<&str>) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    rotate_doc_pages(&mut doc, angle_deg, pages_spec)?;
    save_doc_to_bytes(&mut doc)
}

pub fn organize_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    page_order: &[u32],
    rotations: Option<&HashMap<usize, i64>>,
) -> PdfResult<PathBuf> {
    if page_order.is_empty() {
        return Err(PdfError::InvalidArgument("page_order cannot be empty".to_string()));
    }
    let doc = load_doc(path.as_ref())?;
    let total = doc.get_pages().len() as u32;

    let mut per_entry_rot: Vec<Option<i64>> = Vec::with_capacity(page_order.len());
    for (idx, &p) in page_order.iter().enumerate() {
        if p == 0 || p > total {
            return Err(PdfError::PageOutOfBounds { page: p, total });
        }
        // Look up rotation by output slot (1-based) so duplicated pages rotate independently
        let slot_key = idx + 1;
        let rot = rotations
            .and_then(|map| map.get(&slot_key).copied())
            .filter(|&r| r != 0);
        per_entry_rot.push(rot);
    }

    let mut out_doc = build_document_from_pages(&[(&doc, page_order.to_vec(), per_entry_rot)])?;
    out_doc.compress();
    save_doc_atomic(&mut out_doc, output_path.as_ref())
}

pub fn crop_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    unit: CropUnit,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let is_pct = unit == CropUnit::Percent;

    for (pnum, page_id) in doc.get_pages() {
        let [x0, y0, x1, y1] = get_page_box(&doc, page_id);
        let w = (x1 - x0).max(1.0);
        let h = (y1 - y0).max(1.0);

        let (dl, dt, dr, db) = if is_pct {
            (
                w * (left.max(0.0) / 100.0),
                h * (top.max(0.0) / 100.0),
                w * (right.max(0.0) / 100.0),
                h * (bottom.max(0.0) / 100.0),
            )
        } else {
            (left.max(0.0), top.max(0.0), right.max(0.0), bottom.max(0.0))
        };

        let nx0 = x0 + dl;
        let ny0 = y0 + db;
        let nx1 = x1 - dr;
        let ny1 = y1 - dt;
        if nx1 <= nx0 + 1.0 || ny1 <= ny0 + 1.0 {
            return Err(PdfError::InvalidArgument(format!(
                "Crop margins are too large for page {pnum}"
            )));
        }

        let dict = doc
            .get_dictionary_mut(page_id)
            .map_err(|e| PdfError::PdfParse(format!("Failed to crop page {pnum}: {e}")))?;
        dict.set(
            b"CropBox",
            Object::Array(vec![
                Object::Real(nx0 as f64),
                Object::Real(ny0 as f64),
                Object::Real(nx1 as f64),
                Object::Real(ny1 as f64),
            ]),
        );
    }

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn add_watermark(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    text: &str,
    angle: f32,
    opacity: f32,
    font_size: f32,
) -> PdfResult<PathBuf> {
    if text.trim().is_empty() {
        return Err(PdfError::InvalidArgument(
            "Watermark text cannot be empty".to_string(),
        ));
    }
    let mut doc = load_doc(path.as_ref())?;
    let clamped_opacity = opacity.clamp(0.02, 1.0);
    let fsize = font_size.clamp(6.0, 240.0);
    let rad = angle.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let encoded_text = to_win_ansi_bytes(text);
    // Rough Helvetica average glyph width ~0.55 * font_size for centering.
    let est_width = encoded_text.len() as f32 * fsize * 0.55;

    for (_pnum, page_id) in doc.get_pages() {
        let [x0, y0, x1, y1] = get_page_box(&doc, page_id);
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;

        let tx = cx - (est_width * 0.5) * cos_a + (fsize * 0.35) * sin_a;
        let ty = cy - (est_width * 0.5) * sin_a - (fsize * 0.35) * cos_a;

        let mut gs = Dictionary::new();
        gs.set(b"Type", Object::Name(b"ExtGState".to_vec()));
        gs.set(b"ca", Object::Real(clamped_opacity as f64));
        gs.set(b"CA", Object::Real(clamped_opacity as f64));
        let gs_id = doc.add_object(Object::Dictionary(gs));
        doc.add_graphics_state(page_id, b"GSAlvahWM", gs_id)
            .map_err(|e| PdfError::PdfParse(format!("Failed to add watermark graphics state: {e}")))?;

        ensure_standard_font(&mut doc, page_id, b"FAlvahWM", b"Helvetica-Bold")?;

        let ops = vec![
            Operation::new("gs", vec![Object::Name(b"GSAlvahWM".to_vec())]),
            Operation::new("rg", vec![Object::Real(0.5), Object::Real(0.5), Object::Real(0.5)]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"FAlvahWM".to_vec()), Object::Real(fsize as f64)]),
            Operation::new(
                "Tm",
                vec![
                    Object::Real(cos_a as f64),
                    Object::Real(sin_a as f64),
                    Object::Real(-sin_a as f64),
                    Object::Real(cos_a as f64),
                    Object::Real(tx as f64),
                    Object::Real(ty as f64),
                ],
            ),
            Operation::new(
                "Tj",
                vec![Object::String(encoded_text.clone(), StringFormat::Literal)],
            ),
            Operation::new("ET", vec![]),
        ];
        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| PdfError::PdfParse(format!("Failed to encode watermark content: {e}")))?;
        append_isolated_overlay(&mut doc, page_id, content_bytes)?;
    }

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn add_signature(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    image_path: impl AsRef<Path>,
    page: u32,
    x_pct: f32,
    y_pct: f32,
    width_pct: f32,
) -> PdfResult<PathBuf> {
    let image_path = image_path.as_ref();
    let mut doc = load_doc(path.as_ref())?;
    let page_map = doc.get_pages();
    let total = page_map.len() as u32;
    let &page_id = page_map
        .get(&page)
        .ok_or(PdfError::PageOutOfBounds { page, total })?;

    let img = image::open(image_path)
        .map_err(|e| PdfError::Image(format!("Failed to open signature image '{}': {e}", image_path.display())))?;
    let aspect = (img.height() as f32) / (img.width().max(1) as f32);

    let [x0, y0, x1, y1] = get_page_box(&doc, page_id);
    let pw = (x1 - x0).max(1.0);
    let ph = (y1 - y0).max(1.0);

    let draw_w = (pw * (width_pct.clamp(1.0, 100.0) / 100.0)).max(8.0);
    let draw_h = (draw_w * aspect).max(4.0);
    // x_pct, y_pct specify the signature CENTER from top-left (matching UI translate(-50%, -50%)).
    let cx = x0 + pw * (x_pct.clamp(0.0, 100.0) / 100.0);
    let cy = y1 - ph * (y_pct.clamp(0.0, 100.0) / 100.0);
    let draw_x = (cx - draw_w * 0.5).clamp(x0, (x1 - draw_w).max(x0));
    let draw_y = (cy - draw_h * 0.5).clamp(y0, (y1 - draw_h).max(y0));

    let img_id = make_rgba_xobject(&mut doc, &img);
    let obj_name = format!("ImSig{}", &Uuid::new_v4().simple().to_string()[..8]);
    doc.add_xobject(page_id, obj_name.as_bytes().to_vec(), img_id)
        .map_err(|e| PdfError::PdfParse(format!("Failed to attach signature image XObject: {e}")))?;

    let content_bytes = format!(
        "{draw_w:.3} 0 0 {draw_h:.3} {draw_x:.3} {draw_y:.3} cm\n/{obj_name} Do\n"
    )
    .into_bytes();
    append_isolated_overlay(&mut doc, page_id, content_bytes)?;

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn add_page_numbers(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    position: PageNumberPosition,
    format_str: &str,
    start_num: u32,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let pages: Vec<(u32, ObjectId)> = doc.get_pages().into_iter().collect();
    let total = pages.len() as u32;
    let fsize: f32 = 10.0;
    let margin: f32 = 28.0;
    let tpl = if format_str.trim().is_empty() {
        "{n} / {total}"
    } else {
        format_str
    };

    for (idx, (_pnum, page_id)) in pages.into_iter().enumerate() {
        let display_n = start_num.saturating_add(idx as u32);
        let label = tpl
            .replace("{n}", &display_n.to_string())
            .replace("{total}", &total.to_string());
        let encoded = to_win_ansi_bytes(&label);
        let est_w = encoded.len() as f32 * fsize * 0.52;

        let [x0, y0, x1, y1] = get_page_box(&doc, page_id);
        let x = match position {
            PageNumberPosition::TopLeft | PageNumberPosition::BottomLeft => x0 + margin,
            PageNumberPosition::TopRight | PageNumberPosition::BottomRight => {
                (x1 - margin - est_w).max(x0 + margin)
            }
            PageNumberPosition::TopCenter | PageNumberPosition::BottomCenter => {
                (x0 + x1 - est_w) * 0.5
            }
        };
        let y = match position {
            PageNumberPosition::TopLeft
            | PageNumberPosition::TopCenter
            | PageNumberPosition::TopRight => (y1 - margin - fsize).max(y0 + margin),
            PageNumberPosition::BottomLeft
            | PageNumberPosition::BottomCenter
            | PageNumberPosition::BottomRight => y0 + margin,
        };

        ensure_standard_font(&mut doc, page_id, b"FAlvahPN", b"Helvetica")?;

        let ops = vec![
            Operation::new("rg", vec![Object::Real(0.25), Object::Real(0.25), Object::Real(0.25)]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"FAlvahPN".to_vec()), Object::Real(fsize as f64)]),
            Operation::new(
                "Tm",
                vec![
                    Object::Real(1.0),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(1.0),
                    Object::Real(x as f64),
                    Object::Real(y as f64),
                ],
            ),
            Operation::new("Tj", vec![Object::String(encoded, StringFormat::Literal)]),
            Operation::new("ET", vec![]),
        ];
        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| PdfError::PdfParse(format!("Failed to encode page number content: {e}")))?;
        append_isolated_overlay(&mut doc, page_id, content_bytes)?;
    }

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn set_metadata(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    meta: &MetadataInput,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let info_id = get_or_create_info_id(&mut doc);
    let dict = doc
        .get_dictionary_mut(info_id)
        .map_err(|e| PdfError::PdfParse(format!("Failed to access Info dictionary: {e}")))?;

    if let Some(ref v) = meta.title {
        dict.set(b"Title", text_string(v));
    }
    if let Some(ref v) = meta.author {
        dict.set(b"Author", text_string(v));
    }
    if let Some(ref v) = meta.subject {
        dict.set(b"Subject", text_string(v));
    }
    if let Some(ref v) = meta.keywords {
        dict.set(b"Keywords", text_string(v));
    }

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn protect_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    user_password: &str,
    owner_password: Option<&str>,
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    if doc.is_encrypted() {
        return Err(PdfError::Encrypted(
            "PDF is already encrypted; unlock it first".to_string(),
        ));
    }
    ensure_trailer_id(&mut doc);

    let owner = owner_password
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(user_password);

    let version = EncryptionVersion::V2 {
        document: &doc,
        owner_password: owner,
        user_password,
        key_length: 128,
        permissions: Permissions::PRINTABLE
            | Permissions::PRINTABLE_IN_HIGH_QUALITY
            | Permissions::COPYABLE_FOR_ACCESSIBILITY,
    };
    let state = EncryptionState::try_from(version)
        .map_err(|e| PdfError::PdfParse(format!("Failed to initialize PDF encryption state: {e}")))?;
    doc.encrypt(&state)
        .map_err(|e| PdfError::PdfParse(format!("Failed to encrypt PDF: {e}")))?;

    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn unlock_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    password: &str,
) -> PdfResult<PathBuf> {
    let mut doc = Document::load_with_password(path.as_ref(), password).map_err(|e| {
        PdfError::InvalidPassword(format!(
            "Failed to unlock PDF (wrong password or unreadable file): {e}"
        ))
    })?;
    if doc.is_encrypted() {
        doc.decrypt(password).map_err(|e| {
            PdfError::InvalidPassword(format!("Failed to decrypt PDF with provided password: {e}"))
        })?;
    }
    doc.trailer.remove(b"Encrypt");
    save_doc_atomic(&mut doc, output_path.as_ref())
}

fn stream_filter_name(dict: &Dictionary) -> Option<&[u8]> {
    match dict.get(b"Filter").ok()? {
        Object::Name(n) => Some(n.as_slice()),
        Object::Array(arr) if arr.len() == 1 => arr[0].as_name().ok(),
        _ => None,
    }
}

fn is_cmyk_or_icc_colorspace(dict: &Dictionary) -> bool {
    match dict.get(b"ColorSpace").ok() {
        Some(Object::Name(n)) => n == b"DeviceCMYK" || n == b"ICCBased",
        Some(Object::Array(arr)) => arr
            .first()
            .and_then(|o| o.as_name().ok())
            .map(|n| n == b"ICCBased" || n == b"DeviceCMYK")
            .unwrap_or(false),
        _ => false,
    }
}

fn compress_doc_images(doc: &mut Document, quality: u8, max_dpi: u32) {
    let q = quality.clamp(15, 95);
    let max_px = if max_dpi == 0 {
        u32::MAX
    } else {
        ((max_dpi.clamp(36, 600) as f32) * 8.5).max(320.0) as u32
    };

    // Collect candidate image XObject IDs.
    let img_ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            if let Object::Stream(stream) = obj {
                let is_image = stream
                    .dict
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .map(|n| n == b"Image")
                    .unwrap_or(false);
                if is_image {
                    return Some(id);
                }
            }
            None
        })
        .collect();

    for id in img_ids {
        let Ok(Object::Stream(stream)) = doc.get_object(id) else {
            continue;
        };
        // Skip image masks, alpha-masked images, or unusual bit depths.
        if stream
            .dict
            .get(b"ImageMask")
            .and_then(Object::as_bool)
            .unwrap_or(false)
            || stream.dict.has(b"SMask")
            || stream.dict.has(b"Mask")
        {
            continue;
        }
        let bpc = stream
            .dict
            .get(b"BitsPerComponent")
            .and_then(Object::as_i64)
            .unwrap_or(8);
        if bpc != 8 {
            continue;
        }
        let raw_w = stream.dict.get(b"Width").and_then(Object::as_i64).unwrap_or(0);
        let raw_h = stream.dict.get(b"Height").and_then(Object::as_i64).unwrap_or(0);
        if raw_w < 8 || raw_h < 8 || raw_w > 65_535 || raw_h > 65_535 {
            continue;
        }
        let width = raw_w as u32;
        let height = raw_h as u32;
        let filter_name = stream_filter_name(&stream.dict);
        let cs_name = stream.dict.get(b"ColorSpace").and_then(Object::as_name).ok();
        let old_len = stream.content.len();

        let decoded_img: Option<DynamicImage> = match filter_name {
            Some(b"DCTDecode") if !is_cmyk_or_icc_colorspace(&stream.dict) => {
                image::load_from_memory_with_format(&stream.content, ImageFormat::Jpeg).ok()
            }
            Some(b"FlateDecode") | None => {
                let cloned = stream.clone();
                let raw = if filter_name == Some(b"FlateDecode") {
                    cloned.decompressed_content().ok()
                } else {
                    Some(cloned.content)
                };
                match (raw, cs_name) {
                    (Some(bytes), Some(b"DeviceRGB"))
                        if bytes.len() == (width as usize) * (height as usize) * 3 =>
                    {
                        RgbImage::from_raw(width, height, bytes).map(DynamicImage::ImageRgb8)
                    }
                    (Some(bytes), Some(b"DeviceGray"))
                        if bytes.len() == (width as usize) * (height as usize) =>
                    {
                        image::GrayImage::from_raw(width, height, bytes).map(DynamicImage::ImageLuma8)
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        if let Some(mut img) = decoded_img {
            let max_dim = img.width().max(img.height());
            if max_dim > max_px {
                img = img.resize(max_px, max_px, image::imageops::FilterType::Lanczos3);
            }
            let rgb = img.to_rgb8();
            if let Ok(new_jpeg) = encode_jpeg(&rgb, q) {
                if new_jpeg.len() + 64 < old_len {
                    if let Ok(Object::Stream(st_mut)) = doc.get_object_mut(id) {
                        st_mut.dict.set(b"Width", Object::Integer(rgb.width() as i64));
                        st_mut.dict.set(b"Height", Object::Integer(rgb.height() as i64));
                        st_mut.dict.set(b"ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
                        st_mut.dict.set(b"BitsPerComponent", Object::Integer(8));
                        st_mut.dict.set(b"Filter", Object::Name(b"DCTDecode".to_vec()));
                        st_mut.dict.set(b"Length", Object::Integer(new_jpeg.len() as i64));
                        st_mut.dict.remove(b"DecodeParms");
                        st_mut.set_content(new_jpeg);
                    }
                }
            }
        }
    }

    doc.prune_objects();
    doc.compress();
}

pub fn compress_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    quality: u8,
    max_dpi: u32,
) -> PdfResult<CompressResult> {
    let path = path.as_ref();
    let output_path = output_path.as_ref();
    let original_data = fs::read(path)
        .map_err(|e| PdfError::Io(format!("Failed to read '{}': {e}", path.display())))?;
    let original_bytes = original_data.len() as u64;
    let mut doc = load_doc(path)?;
    compress_doc_images(&mut doc, quality, max_dpi);
    let compressed_data = save_doc_to_bytes(&mut doc)?;

    let (final_bytes, kept_original) = if (compressed_data.len() as u64) >= original_bytes {
        (&original_data[..], true)
    } else {
        (&compressed_data[..], false)
    };
    let same_path = kept_original
        && match (fs::canonicalize(path), fs::canonicalize(output_path)) {
            (Ok(a), Ok(b)) => a == b,
            _ => path == output_path,
        };
    if !same_path {
        write_bytes_atomic(output_path, final_bytes)?;
    }

    Ok(CompressResult {
        output_path: output_path.to_string_lossy().to_string(),
        original_bytes,
        compressed_bytes: final_bytes.len() as u64,
    })
}

/// Compress embedded images inside an in-memory PDF buffer.
pub fn compress_pdf_bytes(bytes: &[u8], quality: u8, max_dpi: u32) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(bytes)?;
    compress_doc_images(&mut doc, quality, max_dpi);
    let compressed = save_doc_to_bytes(&mut doc)?;
    if compressed.len() >= bytes.len() {
        Ok(bytes.to_vec())
    } else {
        Ok(compressed)
    }
}

#[cfg(feature = "pdfium")]
pub fn redact_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    query: &str,
    page: Option<u32>,
) -> PdfResult<RedactResult> {
    let path = path.as_ref();
    let output_path = output_path.as_ref();
    let q = query.trim();
    if q.is_empty() {
        return Err(PdfError::InvalidArgument(
            "Redaction search query cannot be empty".to_string(),
        ));
    }

    let mut doc = load_doc(path)?;
    let page_map = doc.get_pages();
    let redact_dpi: u32 = 200;
    let mut total_redactions: usize = 0;
    let mut rendered_redactions: Vec<(u32, RgbImage, [f32; 4])> = Vec::new();

    {
        let pdfium = bind_pdfium()?;
        let pdfium_doc = pdfium.load_pdf_from_file(path, None).map_err(|e| {
            PdfError::Pdfium(format!("Failed to open PDF with Pdfium for redaction: {e}"))
        })?;
        let total_pages = pdfium_doc.pages().len() as u32;
        if total_pages == 0 {
            return Err(PdfError::PdfParse("PDF contains no pages".to_string()));
        }

        let target_pages: Vec<u32> = match page {
            Some(p) if p >= 1 && p <= total_pages => vec![p],
            Some(p) => {
                return Err(PdfError::PageOutOfBounds {
                    page: p,
                    total: total_pages,
                })
            }
            None => (1..=total_pages).collect(),
        };

        let search_opts = PdfSearchOptions::new().match_case(false);

        for pnum in target_pages {
            let p = pdfium_doc
                .pages()
                .get((pnum - 1) as i32)
                .map_err(|e| PdfError::Pdfium(format!("Failed to access page {pnum}: {e}")))?;
            let text = p.text().map_err(|e| {
                PdfError::Pdfium(format!("Failed to extract text on page {pnum}: {e}"))
            })?;
            let search = text
                .search(q, &search_opts)
                .map_err(|e| PdfError::Pdfium(format!("Search error on page {pnum}: {e}")))?;

            let mut rects = Vec::new();
            for segments in search.iter(PdfSearchDirection::SearchForward) {
                for seg in segments.iter() {
                    rects.push(seg.bounds());
                }
                total_redactions += 1;
            }
            if rects.is_empty() {
                continue;
            }

            // Normalize search rects against visible CropBox (fallback MediaBox).
            let (ox, oy, crop_w, crop_h) = match p
                .boundaries()
                .crop()
                .or_else(|_| p.boundaries().media())
                .ok()
                .map(|b| b.bounds)
            {
                Some(cr) => (
                    cr.left().value,
                    cr.bottom().value,
                    (cr.right().value - cr.left().value).max(1.0),
                    (cr.top().value - cr.bottom().value).max(1.0),
                ),
                None => (0.0, 0.0, p.width().value.max(1.0), p.height().value.max(1.0)),
            };

            let mut rgb = render_page_to_rgb(&p, redact_dpi)?;
            let img_w = rgb.width() as f32;
            let img_h = rgb.height() as f32;
            let sx = img_w / crop_w;
            let sy = img_h / crop_h;

            let pad_px = 3.0_f32;
            for r in rects {
                let x0 = (((r.left().value - ox) * sx) - pad_px).floor().max(0.0) as u32;
                let x1 = (((r.right().value - ox) * sx) + pad_px).ceil().min(img_w) as u32;
                // Flip Y from bottom-left PDF space to top-left raster space.
                let y0 = (((crop_h - (r.top().value - oy)) * sy) - pad_px)
                    .floor()
                    .max(0.0) as u32;
                let y1 = (((crop_h - (r.bottom().value - oy)) * sy) + pad_px)
                    .ceil()
                    .min(img_h) as u32;
                for py in y0..y1 {
                    for px in x0..x1 {
                        rgb.put_pixel(px, py, Rgb([0, 0, 0]));
                    }
                }
            }
            rendered_redactions.push((pnum, rgb, [ox, oy, ox + crop_w, oy + crop_h]));
        }
        // pdfium_doc & pdfium drop here before saving (enables safe in-place overwrite).
    }

    if total_redactions == 0 {
        save_doc_atomic(&mut doc, output_path)?;
        return Ok(RedactResult {
            output_path: output_path.to_string_lossy().to_string(),
            redactions: 0,
        });
    }

    for (pnum, rgb, box_rect) in rendered_redactions {
        let jpeg_bytes = encode_jpeg(&rgb, 90)?;
        let img_id = make_jpeg_xobject(&mut doc, rgb.width(), rgb.height(), jpeg_bytes);
        if let Some(&page_id) = page_map.get(&pnum) {
            replace_page_with_image(&mut doc, page_id, img_id, box_rect)?;
        }
    }

    doc.prune_objects();
    doc.compress();
    save_doc_atomic(&mut doc, output_path)?;
    Ok(RedactResult {
        output_path: output_path.to_string_lossy().to_string(),
        redactions: total_redactions,
    })
}

pub fn flatten_pdf(path: impl AsRef<Path>, output_path: impl AsRef<Path>) -> PdfResult<PathBuf> {
    let mut doc = load_doc(path.as_ref())?;
    let page_map = doc.get_pages();

    for (_pnum, page_id) in page_map {
        // Collect normal appearance streams from annotations before removing them.
        let mut ap_entries: Vec<(ObjectId, [f32; 4])> = Vec::new();
        let annot_ids: Vec<ObjectId> = {
            let Ok(page) = doc.get_dictionary(page_id) else {
                continue;
            };
            match page.get(b"Annots") {
                Ok(Object::Array(arr)) => arr.iter().filter_map(|o| o.as_reference().ok()).collect(),
                Ok(Object::Reference(rid)) => doc
                    .get_object(*rid)
                    .and_then(Object::as_array)
                    .ok()
                    .map(|arr| arr.iter().filter_map(|o| o.as_reference().ok()).collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        };

        for aid in annot_ids {
            let Ok(adict) = doc.get_dictionary(aid) else {
                continue;
            };
            let rect = adict
                .get(b"Rect")
                .ok()
                .and_then(parse_rect)
                .unwrap_or([0.0, 0.0, 0.0, 0.0]);
            if let Ok(ap_obj) = adict.get(b"AP") {
                let ap_dict = match ap_obj {
                    Object::Dictionary(d) => Some(d),
                    Object::Reference(rid) => doc.get_dictionary(*rid).ok(),
                    _ => None,
                };
                if let Some(apd) = ap_dict {
                    if let Ok(Object::Reference(n_id)) = apd.get(b"N") {
                        if let Ok(Object::Stream(st)) = doc.get_object(*n_id) {
                            let is_form = st
                                .dict
                                .get(b"Subtype")
                                .and_then(Object::as_name)
                                .map(|n| n == b"Form")
                                .unwrap_or(false);
                            if is_form {
                                ap_entries.push((*n_id, rect));
                            }
                        }
                    }
                }
            }
        }

        // Bake any Form XObject appearance streams onto the page.
        if !ap_entries.is_empty() {
            let mut overlay = String::new();
            for (idx, (form_id, rect)) in ap_entries.into_iter().enumerate() {
                let name = format!("AlvahFlat{idx}");
                if doc
                    .add_xobject(page_id, name.as_bytes().to_vec(), form_id)
                    .is_ok()
                {
                    let [x0, y0, x1, y1] = rect;
                    if x1 > x0 && y1 > y0 {
                        overlay.push_str(&format!("q\n1 0 0 1 {x0:.3} {y0:.3} cm\n/{name} Do\nQ\n"));
                    }
                }
            }
            if !overlay.is_empty() {
                let _ = append_isolated_overlay(&mut doc, page_id, overlay.into_bytes());
            }
        }

        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.remove(b"Annots");
        }
    }

    // Remove interactive AcroForm from document catalog.
    if let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(catalog) = doc.get_dictionary_mut(catalog_id) {
            catalog.remove(b"AcroForm");
        }
    }

    doc.prune_objects();
    doc.compress();
    save_doc_atomic(&mut doc, output_path.as_ref())
}

pub fn repair_pdf(path: impl AsRef<Path>, output_path: impl AsRef<Path>) -> PdfResult<PathBuf> {
    let path = path.as_ref();
    let output_path = output_path.as_ref();
    if let Ok(mut doc) = load_doc(path) {
        if !doc.get_pages().is_empty() {
            doc.prune_objects();
            doc.renumber_objects();
            doc.compress();
            if save_doc_atomic(&mut doc, output_path).is_ok() {
                return Ok(output_path.to_path_buf());
            }
        }
    }

    // Fallback: salvage every renderable page into a brand-new clean PDF when a renderer is enabled.
    #[cfg(any(feature = "pdfium", feature = "render-pure"))]
    {
        let pages = render_pdf_pages_to_rgb(path, 150)?;
        if pages.is_empty() {
            return Err(PdfError::PdfParse("No pages could be salvaged from PDF".to_string()));
        }

        let mut out = Document::with_version("1.5");
        let pages_id = out.new_object_id();
        let mut page_ids = Vec::with_capacity(pages.len());

        for (rgb, pw, ph) in pages {
            let jpeg = encode_jpeg(&rgb, 88)?;
            let img_id = make_jpeg_xobject(&mut out, rgb.width(), rgb.height(), jpeg);

            let mut xobjs = Dictionary::new();
            xobjs.set(b"Im0", Object::Reference(img_id));
            let mut res = Dictionary::new();
            res.set(b"XObject", Object::Dictionary(xobjs));

            let content = format!("q\n{pw:.3} 0 0 {ph:.3} 0 0 cm\n/Im0 Do\nQ\n").into_bytes();
            let mut cstream = Stream::new(Dictionary::new(), content);
            let _ = cstream.compress();
            let cid = out.add_object(cstream);

            let mut pdict = Dictionary::new();
            pdict.set(b"Type", Object::Name(b"Page".to_vec()));
            pdict.set(b"Parent", Object::Reference(pages_id));
            pdict.set(
                b"MediaBox",
                Object::Array(vec![
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(pw as f64),
                    Object::Real(ph as f64),
                ]),
            );
            pdict.set(b"Resources", Object::Dictionary(res));
            pdict.set(b"Contents", Object::Reference(cid));
            page_ids.push(out.add_object(Object::Dictionary(pdict)));
        }

        let mut pages_dict = Dictionary::new();
        pages_dict.set(b"Type", Object::Name(b"Pages".to_vec()));
        pages_dict.set(b"Count", Object::Integer(page_ids.len() as i64));
        pages_dict.set(
            b"Kids",
            Object::Array(page_ids.iter().map(|&id| Object::Reference(id)).collect()),
        );
        out.objects.insert(pages_id, Object::Dictionary(pages_dict));

        let mut catalog = Dictionary::new();
        catalog.set(b"Type", Object::Name(b"Catalog".to_vec()));
        catalog.set(b"Pages", Object::Reference(pages_id));
        let cat_id = out.add_object(Object::Dictionary(catalog));
        out.trailer.set(b"Root", Object::Reference(cat_id));
        out.renumber_objects();

        save_doc_atomic(&mut out, output_path)
    }
    #[cfg(not(any(feature = "pdfium", feature = "render-pure")))]
    {
        Err(PdfError::PdfParse(
            "Could not repair damaged PDF without a rendering backend (enable feature 'pdfium' or 'render-pure')"
                .to_string(),
        ))
    }
}

#[cfg(feature = "pdfium")]
pub fn compare_pdfs(path_a: impl AsRef<Path>, path_b: impl AsRef<Path>) -> PdfResult<CompareResult> {
    let path_a = path_a.as_ref();
    let path_b = path_b.as_ref();
    let pdfium = bind_pdfium()?;
    let doc_a = pdfium
        .load_pdf_from_file(path_a, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF A '{}': {e}", path_a.display())))?;
    let doc_b = pdfium
        .load_pdf_from_file(path_b, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF B '{}': {e}", path_b.display())))?;

    let pages_a = doc_a.pages().len() as u32;
    let pages_b = doc_b.pages().len() as u32;
    let common = pages_a.min(pages_b);
    let max_p = pages_a.max(pages_b);
    let mut changed_pages = Vec::new();

    for i in 0..common {
        let pa = doc_a
            .pages()
            .get(i as i32)
            .map_err(|e| PdfError::Pdfium(format!("Error reading page {} of A: {e}", i + 1)))?;
        let pb = doc_b
            .pages()
            .get(i as i32)
            .map_err(|e| PdfError::Pdfium(format!("Error reading page {} of B: {e}", i + 1)))?;

        let ta = pa
            .text()
            .map(|t| t.all().split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let tb = pb
            .text()
            .map(|t| t.all().split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();

        if ta != tb {
            changed_pages.push(i + 1);
            continue;
        }

        // Visual thumbnail comparison (200px wide).
        let cfg_a = PdfRenderConfig::new().set_target_width(200);
        let cfg_b = PdfRenderConfig::new().set_target_width(200);
        let img_a = pa
            .render_with_config(&cfg_a)
            .and_then(|b| b.as_image())
            .map_err(|e| PdfError::Pdfium(format!("Render error on page {} of A: {e}", i + 1)))?
            .to_rgb8();
        let img_b = pb
            .render_with_config(&cfg_b)
            .and_then(|b| b.as_image())
            .map_err(|e| PdfError::Pdfium(format!("Render error on page {} of B: {e}", i + 1)))?
            .to_rgb8();

        if img_a.dimensions() != img_b.dimensions() {
            changed_pages.push(i + 1);
            continue;
        }
        let total_px = (img_a.width() as usize) * (img_a.height() as usize);
        let diff_px = img_a
            .pixels()
            .zip(img_b.pixels())
            .filter(|(a, b)| {
                a[0].abs_diff(b[0]) > 8
                    || a[1].abs_diff(b[1]) > 8
                    || a[2].abs_diff(b[2]) > 8
            })
            .count();
        if total_px > 0 && (diff_px as f64 / total_px as f64) > 0.001 {
            changed_pages.push(i + 1);
        }
    }

    for p in (common + 1)..=max_p {
        changed_pages.push(p);
    }

    let summary = if changed_pages.is_empty() && pages_a == pages_b {
        format!("Identical ({pages_a} page(s))")
    } else {
        format!(
            "A: {pages_a} page(s), B: {pages_b} page(s); {} differing page(s)",
            changed_pages.len()
        )
    };

    Ok(CompareResult {
        pages_a,
        pages_b,
        changed_pages,
        summary,
    })
}

fn build_pdf_from_images(images: &[DynamicImage]) -> PdfResult<Document> {
    if images.is_empty() {
        return Err(PdfError::InvalidArgument(
            "At least one image is required".to_string(),
        ));
    }

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut page_ids = Vec::with_capacity(images.len());
    let margin: f32 = 24.0;

    for img in images {
        let iw = img.width().max(1) as f32;
        let ih = img.height().max(1) as f32;

        // Auto-orient A4 page to match image aspect.
        let (pw, ph) = if iw > ih {
            (841.89_f32, 595.28_f32)
        } else {
            (595.28_f32, 841.89_f32)
        };
        let avail_w = pw - 2.0 * margin;
        let avail_h = ph - 2.0 * margin;
        let scale = (avail_w / iw).min(avail_h / ih);
        let draw_w = iw * scale;
        let draw_h = ih * scale;
        let draw_x = (pw - draw_w) * 0.5;
        let draw_y = (ph - draw_h) * 0.5;

        let rgb = composite_rgba_on_white(img);
        let jpeg_bytes = encode_jpeg(&rgb, 92)?;
        let img_id = make_jpeg_xobject(&mut doc, rgb.width(), rgb.height(), jpeg_bytes);

        let mut xobjs = Dictionary::new();
        xobjs.set(b"Im0", Object::Reference(img_id));
        let mut res = Dictionary::new();
        res.set(b"XObject", Object::Dictionary(xobjs));

        let content = format!(
            "q\n{draw_w:.3} 0 0 {draw_h:.3} {draw_x:.3} {draw_y:.3} cm\n/Im0 Do\nQ\n"
        )
        .into_bytes();
        let mut cstream = Stream::new(Dictionary::new(), content);
        let _ = cstream.compress();
        let cid = doc.add_object(cstream);

        let mut pdict = Dictionary::new();
        pdict.set(b"Type", Object::Name(b"Page".to_vec()));
        pdict.set(b"Parent", Object::Reference(pages_id));
        pdict.set(
            b"MediaBox",
            Object::Array(vec![
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(pw as f64),
                Object::Real(ph as f64),
            ]),
        );
        pdict.set(b"Resources", Object::Dictionary(res));
        pdict.set(b"Contents", Object::Reference(cid));
        page_ids.push(doc.add_object(Object::Dictionary(pdict)));
    }

    let mut pages_dict = Dictionary::new();
    pages_dict.set(b"Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set(b"Count", Object::Integer(page_ids.len() as i64));
    pages_dict.set(
        b"Kids",
        Object::Array(page_ids.iter().map(|&id| Object::Reference(id)).collect()),
    );
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set(b"Type", Object::Name(b"Catalog".to_vec()));
    catalog.set(b"Pages", Object::Reference(pages_id));
    let cat_id = doc.add_object(Object::Dictionary(catalog));
    doc.trailer.set(b"Root", Object::Reference(cat_id));
    doc.renumber_objects();
    Ok(doc)
}

pub fn images_to_pdf<P: AsRef<Path>>(
    image_paths: &[P],
    output_path: impl AsRef<Path>,
) -> PdfResult<PathBuf> {
    if image_paths.is_empty() {
        return Err(PdfError::InvalidArgument(
            "At least one image path is required".to_string(),
        ));
    }
    let mut loaded = Vec::with_capacity(image_paths.len());
    for img_path in image_paths {
        let p = img_path.as_ref();
        let img = image::open(p)
            .map_err(|e| PdfError::Image(format!("Failed to load image '{}': {e}", p.display())))?;
        loaded.push(img);
    }
    let mut doc = build_pdf_from_images(&loaded)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

/// Convert in-memory encoded image byte slices (PNG/JPEG/WebP/etc.) into a PDF buffer.
pub fn images_to_pdf_bytes(images: &[&[u8]]) -> PdfResult<Vec<u8>> {
    if images.is_empty() {
        return Err(PdfError::InvalidArgument(
            "At least one image is required".to_string(),
        ));
    }
    let mut loaded = Vec::with_capacity(images.len());
    for (idx, raw) in images.iter().enumerate() {
        let img = image::load_from_memory(raw)
            .map_err(|e| PdfError::Image(format!("Failed to decode image #{idx}: {e}")))?;
        loaded.push(img);
    }
    let mut doc = build_pdf_from_images(&loaded)?;
    save_doc_to_bytes(&mut doc)
}

/// Render all pages of a PDF file to RGB images using PDFium (when enabled and available)
/// or pure-Rust `hayro` (`render-pure` feature). Returns `(image, width_pt, height_pt)` per page.
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn render_pdf_pages_to_rgb(
    path: impl AsRef<Path>,
    dpi: u32,
) -> PdfResult<Vec<(RgbImage, f32, f32)>> {
    let path = path.as_ref();
    #[cfg(feature = "pdfium")]
    match bind_pdfium() {
        Ok(pdfium) => {
            let doc = pdfium.load_pdf_from_file(path, None).map_err(|e| {
                PdfError::Pdfium(format!("Failed to open PDF '{}': {e}", path.display()))
            })?;
            let count = doc.pages().len();
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let p = doc.pages().get(i).map_err(|e| {
                    PdfError::Pdfium(format!("Failed to access page {}: {e}", i + 1))
                })?;
                let rgb = render_page_to_rgb(&p, dpi)?;
                out.push((rgb, p.width().value.max(1.0), p.height().value.max(1.0)));
            }
            return Ok(out);
        }
        Err(err) => {
            #[cfg(feature = "render-pure")]
            {
                let _ = err;
                return crate::pure_render::render_pdf_pages_to_rgb_pure(path, dpi);
            }
            #[cfg(not(feature = "render-pure"))]
            return Err(err);
        }
    }
    #[cfg(all(feature = "render-pure", not(feature = "pdfium")))]
    crate::pure_render::render_pdf_pages_to_rgb_pure(path, dpi)
}

/// Render all pages of an in-memory PDF to RGB images using PDFium (when enabled and available)
/// or pure-Rust `hayro` (`render-pure` feature). Returns `(image, width_pt, height_pt)` per page.
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn render_pdf_bytes_to_rgb(
    pdf_bytes: &[u8],
    dpi: u32,
) -> PdfResult<Vec<(RgbImage, f32, f32)>> {
    #[cfg(feature = "pdfium")]
    match bind_pdfium() {
        Ok(pdfium) => {
            let doc = pdfium
                .load_pdf_from_byte_slice(pdf_bytes, None)
                .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF bytes: {e}")))?;
            let count = doc.pages().len();
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let p = doc.pages().get(i).map_err(|e| {
                    PdfError::Pdfium(format!("Failed to access page {}: {e}", i + 1))
                })?;
                let rgb = render_page_to_rgb(&p, dpi)?;
                out.push((rgb, p.width().value.max(1.0), p.height().value.max(1.0)));
            }
            return Ok(out);
        }
        Err(err) => {
            #[cfg(feature = "render-pure")]
            {
                let _ = err;
                return crate::pure_render::render_pdf_bytes_to_rgb_pure(pdf_bytes, dpi);
            }
            #[cfg(not(feature = "render-pure"))]
            return Err(err);
        }
    }
    #[cfg(all(feature = "render-pure", not(feature = "pdfium")))]
    crate::pure_render::render_pdf_bytes_to_rgb_pure(pdf_bytes, dpi)
}

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
fn encode_rendered_page(rgb: &RgbImage, format: ImageOutputFormat) -> PdfResult<Vec<u8>> {
    if format == ImageOutputFormat::Jpeg {
        encode_jpeg(rgb, 90)
    } else {
        let mut cursor = Cursor::new(Vec::new());
        rgb.write_to(&mut cursor, ImageFormat::Png)
            .map_err(|e| PdfError::Image(format!("Failed to encode PNG: {e}")))?;
        Ok(cursor.into_inner())
    }
}

/// Rasterize all pages of an in-memory PDF into encoded PNG or JPEG byte buffers.
#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn pdf_to_images_bytes(
    pdf_bytes: &[u8],
    format: ImageOutputFormat,
    dpi: u32,
) -> PdfResult<Vec<Vec<u8>>> {
    let pages = render_pdf_bytes_to_rgb(pdf_bytes, dpi)?;
    let mut outputs = Vec::with_capacity(pages.len());
    for (rgb, _, _) in pages {
        outputs.push(encode_rendered_page(&rgb, format)?);
    }
    Ok(outputs)
}

#[cfg(any(feature = "pdfium", feature = "render-pure"))]
pub fn pdf_to_images(
    path: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    format: ImageOutputFormat,
    dpi: u32,
) -> PdfResult<Vec<PathBuf>> {
    let path = path.as_ref();
    let out_dir = output_dir.as_ref();
    let pages = render_pdf_pages_to_rgb(path, dpi)?;

    fs::create_dir_all(out_dir).map_err(|e| {
        PdfError::Io(format!("Failed to create output directory '{}': {e}", out_dir.display()))
    })?;

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("page");
    let ext = format.as_ext();
    let mut outputs = Vec::with_capacity(pages.len());

    for (i, (rgb, _, _)) in pages.into_iter().enumerate() {
        let out_path = out_dir.join(format!("{stem}_page_{:03}.{ext}", i + 1));
        let bytes = encode_rendered_page(&rgb, format)?;
        fs::write(&out_path, bytes).map_err(|e| {
            PdfError::Io(format!(
                "Failed to write {} {}: {e}",
                ext.to_ascii_uppercase(),
                out_path.display()
            ))
        })?;
        outputs.push(out_path);
    }

    Ok(outputs)
}

fn apply_searchable_page_texts(doc: &mut Document, page_texts: &[String]) -> PdfResult<()> {
    let pages: Vec<(u32, ObjectId)> = doc.get_pages().into_iter().collect();

    for (idx, (_pnum, page_id)) in pages.into_iter().enumerate() {
        let Some(text) = page_texts.get(idx) else {
            continue;
        };
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }

        let [x0, y0, _x1, y1] = get_page_box(doc, page_id);
        let h = (y1 - y0).max(1.0);
        let margin_x = 24.0_f32;
        let margin_y = 24.0_f32;
        let usable_h = (h - 2.0 * margin_y).max(12.0);
        let step_y = (usable_h / lines.len() as f32).clamp(6.0, 22.0);
        let fsize = (step_y * 0.72).clamp(5.0, 14.0);

        ensure_standard_font(doc, page_id, b"FAlvahOCR", b"Helvetica")?;

        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tr", vec![Object::Integer(3)]), // Invisible selectable/searchable text
            Operation::new(
                "Tf",
                vec![
                    Object::Name(b"FAlvahOCR".to_vec()),
                    Object::Real(fsize as f64),
                ],
            ),
        ];

        for (li, line) in lines.iter().enumerate() {
            let y = y1 - margin_y - fsize - (li as f32 * step_y);
            if y < y0 + 2.0 {
                break;
            }
            ops.push(Operation::new(
                "Tm",
                vec![
                    Object::Real(1.0),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(1.0),
                    Object::Real((x0 + margin_x) as f64),
                    Object::Real(y as f64),
                ],
            ));
            if needs_unicode_actual_text(line) {
                let mut span_dict = Dictionary::new();
                span_dict.set(
                    b"ActualText",
                    Object::String(encode_utf16be_with_bom(line), StringFormat::Hexadecimal),
                );
                ops.push(Operation::new(
                    "BDC",
                    vec![
                        Object::Name(b"Span".to_vec()),
                        Object::Dictionary(span_dict),
                    ],
                ));
                ops.push(Operation::new(
                    "Tj",
                    vec![Object::String(vec![b'X'], StringFormat::Literal)],
                ));
                ops.push(Operation::new("EMC", vec![]));
            } else {
                ops.push(Operation::new(
                    "Tj",
                    vec![Object::String(to_win_ansi_bytes(line), StringFormat::Literal)],
                ));
            }
        }
        ops.push(Operation::new("ET", vec![]));

        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| PdfError::PdfParse(format!("Failed to encode OCR text layer: {e}")))?;
        append_isolated_overlay(doc, page_id, content_bytes)?;
    }

    doc.compress();
    Ok(())
}

/// Overlay invisible searchable text layers (WinAnsi or UTF-16BE `/ActualText` for Unicode) onto a PDF file.
pub fn build_searchable_pdf_from_page_texts(
    pdf_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    page_texts: &[String],
) -> PdfResult<PathBuf> {
    let mut doc = load_doc(pdf_path.as_ref())?;
    apply_searchable_page_texts(&mut doc, page_texts)?;
    save_doc_atomic(&mut doc, output_path.as_ref())
}

/// Overlay invisible searchable text layers (WinAnsi or UTF-16BE `/ActualText` for Unicode) onto in-memory PDF bytes.
pub fn build_searchable_pdf_from_page_texts_bytes(
    pdf_bytes: &[u8],
    page_texts: &[String],
) -> PdfResult<Vec<u8>> {
    let mut doc = load_doc_mem(pdf_bytes)?;
    apply_searchable_page_texts(&mut doc, page_texts)?;
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// Test helper (pub(crate) so office.rs tests can reuse)
// ---------------------------------------------------------------------------

#[doc(hidden)]
pub fn create_sample_pdf(path: &Path, page_texts: &[&str]) {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut page_ids = Vec::new();

    let mut font = Dictionary::new();
    font.set(b"Type", Object::Name(b"Font".to_vec()));
    font.set(b"Subtype", Object::Name(b"Type1".to_vec()));
    font.set(b"BaseFont", Object::Name(b"Helvetica".to_vec()));
    font.set(b"Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
    let font_id = doc.add_object(Object::Dictionary(font));

    for txt in page_texts {
        let mut fonts = Dictionary::new();
        fonts.set(b"F1", Object::Reference(font_id));
        let mut res = Dictionary::new();
        res.set(b"Font", Object::Dictionary(fonts));

        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), Object::Real(16.0)]),
        ];
        for (li, line) in txt.lines().enumerate() {
            let y = 760.0 - li as f32 * 24.0;
            ops.push(Operation::new(
                "Tm",
                vec![
                    Object::Real(1.0),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(1.0),
                    Object::Real(60.0),
                    Object::Real(y as f64),
                ],
            ));
            ops.push(Operation::new(
                "Tj",
                vec![Object::String(to_win_ansi_bytes(line), StringFormat::Literal)],
            ));
        }
        ops.push(Operation::new("ET", vec![]));

        let bytes = Content { operations: ops }.encode().unwrap();
        let cid = doc.add_object(Stream::new(Dictionary::new(), bytes));

        let mut pdict = Dictionary::new();
        pdict.set(b"Type", Object::Name(b"Page".to_vec()));
        pdict.set(b"Parent", Object::Reference(pages_id));
        pdict.set(
            b"MediaBox",
            Object::Array(vec![
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(595.28),
                Object::Real(841.89),
            ]),
        );
        pdict.set(b"Resources", Object::Dictionary(res));
        pdict.set(b"Contents", Object::Reference(cid));
        page_ids.push(doc.add_object(Object::Dictionary(pdict)));
    }

    let mut pages_dict = Dictionary::new();
    pages_dict.set(b"Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set(b"Count", Object::Integer(page_ids.len() as i64));
    pages_dict.set(
        b"Kids",
        Object::Array(page_ids.iter().map(|&id| Object::Reference(id)).collect()),
    );
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set(b"Type", Object::Name(b"Catalog".to_vec()));
    catalog.set(b"Pages", Object::Reference(pages_id));
    let cat_id = doc.add_object(Object::Dictionary(catalog));
    doc.trailer.set(b"Root", Object::Reference(cat_id));

    ensure_parent_dir(path).unwrap();
    doc.save(path).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ralvah_ops_test_{}", Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_merge_split_rotate_organize_crop() {
        let d = temp_dir();
        let a = d.join("a.pdf");
        let b = d.join("b.pdf");
        create_sample_pdf(&a, &["Alpha Page 1", "Alpha Page 2"]);
        create_sample_pdf(&b, &["Beta Page 1"]);

        let merged = d.join("merged.pdf");
        merge_pdfs(&[&a, &b], &merged).unwrap();
        assert_eq!(pdf_info(&merged).unwrap().page_count, 3);

        let split_all_dir = d.join("split_all");
        let all_files = split_pdf(&merged, &split_all_dir, SplitMode::All).unwrap();
        assert_eq!(all_files.len(), 3);

        let split_range_dir = d.join("split_range");
        let range_files =
            split_pdf(&merged, &split_range_dir, SplitMode::Ranges("1-2, 3")).unwrap();
        assert_eq!(range_files.len(), 2);
        assert_eq!(pdf_info(&range_files[0]).unwrap().page_count, 2);
        assert_eq!(pdf_info(&range_files[1]).unwrap().page_count, 1);

        let rotated = d.join("rotated.pdf");
        rotate_pdf(&merged, &rotated, 90, Some("2")).unwrap();
        let rdoc = Document::load(&rotated).unwrap();
        let rpages = rdoc.get_pages();
        assert_eq!(get_inherited_int(&rdoc, rpages[&1], b"Rotate"), 0);
        assert_eq!(get_inherited_int(&rdoc, rpages[&2], b"Rotate"), 90);

        // Organize: reorder, duplicate page 1, delete page 2, rotate output slot 1
        let organized = d.join("organized.pdf");
        let mut rots = HashMap::new();
        rots.insert(1usize, 180);
        organize_pdf(&merged, &organized, &[3, 1, 1], Some(&rots)).unwrap();
        assert_eq!(pdf_info(&organized).unwrap().page_count, 3);
        let odoc = Document::load(&organized).unwrap();
        assert_eq!(get_inherited_int(&odoc, odoc.get_pages()[&1], b"Rotate"), 180);

        let cropped = d.join("cropped.pdf");
        crop_pdf(&merged, &cropped, 10.0, 5.0, 10.0, 5.0, CropUnit::Percent).unwrap();
        let cdoc = Document::load(&cropped).unwrap();
        let cb = get_inherited_box(&cdoc, cdoc.get_pages()[&1], b"CropBox").unwrap();
        assert!(cb[0] > 50.0 && cb[2] < 550.0);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_byte_apis_and_enum_parsing() {
        let d = temp_dir();
        let a = d.join("a.pdf");
        let b = d.join("b.pdf");
        create_sample_pdf(&a, &["Page 1", "Page 2"]);
        create_sample_pdf(&b, &["Page 3"]);
        let a_bytes = fs::read(&a).unwrap();
        let b_bytes = fs::read(&b).unwrap();

        let merged = merge_pdfs_bytes(&[&a_bytes, &b_bytes]).unwrap();
        assert_eq!(pdf_info_bytes(&merged).unwrap().page_count, 3);

        let parts = split_pdf_bytes(&merged, SplitMode::Ranges("1-2, 3")).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(pdf_info_bytes(&parts[0]).unwrap().page_count, 2);
        assert_eq!(pdf_info_bytes(&parts[1]).unwrap().page_count, 1);

        let rotated = rotate_pdf_bytes(&parts[1], 90, None).unwrap();
        let rdoc = load_doc_mem(&rotated).unwrap();
        assert_eq!(get_inherited_int(&rdoc, rdoc.get_pages()[&1], b"Rotate"), 90);

        let compressed = compress_pdf_bytes(&merged, 60, 150).unwrap();
        assert_eq!(pdf_info_bytes(&compressed).unwrap().page_count, 3);

        let mut img_buf = Cursor::new(Vec::new());
        RgbImage::from_pixel(64, 48, Rgb([20, 120, 220]))
            .write_to(&mut img_buf, ImageFormat::Png)
            .unwrap();
        let img_pdf = images_to_pdf_bytes(&[img_buf.get_ref().as_slice()]).unwrap();
        assert_eq!(pdf_info_bytes(&img_pdf).unwrap().page_count, 1);

        assert!("bad".parse::<CropUnit>().is_err());
        assert!("invalid".parse::<PageNumberPosition>().is_err());
        assert!("bmp".parse::<ImageOutputFormat>().is_err());
        assert_eq!("pct".parse::<CropUnit>().unwrap(), CropUnit::Percent);
        assert_eq!(
            "bottom-right".parse::<PageNumberPosition>().unwrap(),
            PageNumberPosition::BottomRight
        );
        assert_eq!("jpeg".parse::<ImageOutputFormat>().unwrap(), ImageOutputFormat::Jpeg);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_compress_ignores_negative_image_dimensions() {
        let mut doc = Document::with_version("1.5");
        let mut dict = Dictionary::new();
        dict.set(b"Type", Object::Name(b"XObject".to_vec()));
        dict.set(b"Subtype", Object::Name(b"Image".to_vec()));
        dict.set(b"Width", Object::Integer(-100));
        dict.set(b"Height", Object::Integer(-200));
        dict.set(b"BitsPerComponent", Object::Integer(8));
        dict.set(b"ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        doc.add_object(Stream::new(dict, vec![0u8; 16]));
        compress_doc_images(&mut doc, 50, 100);
    }

    #[test]
    fn test_watermark_signature_page_numbers_metadata_flatten_repair() {
        let d = temp_dir();
        let src = d.join("src.pdf");
        create_sample_pdf(&src, &["Hola Mundo", "Segunda Página"]);

        let wm = d.join("wm.pdf");
        add_watermark(&src, &wm, "CONFIDENCIAL", 45.0, 0.35, 42.0).unwrap();
        assert_eq!(pdf_info(&wm).unwrap().page_count, 2);

        // Signature PNG with alpha
        let sig_png = d.join("sig.png");
        let mut rgba = image::RgbaImage::new(60, 20);
        for (x, y, p) in rgba.enumerate_pixels_mut() {
            *p = if (x + y) % 2 == 0 {
                image::Rgba([0, 0, 128, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
        }
        rgba.save(&sig_png).unwrap();
        let signed = d.join("signed.pdf");
        add_signature(&wm, &signed, &sig_png, 1, 60.0, 80.0, 25.0).unwrap();
        assert_eq!(pdf_info(&signed).unwrap().page_count, 2);

        let numbered = d.join("numbered.pdf");
        add_page_numbers(
            &signed,
            &numbered,
            PageNumberPosition::BottomCenter,
            "Página {n} de {total}",
            1,
        )
        .unwrap();

        let meta_out = d.join("meta.pdf");
        set_metadata(
            &numbered,
            &meta_out,
            &MetadataInput {
                title: Some("Mi Título".into()),
                author: Some("RAlvah".into()),
                subject: Some("Pruebas".into()),
                keywords: Some("rust,pdf".into()),
            },
        )
        .unwrap();
        let info = pdf_info(&meta_out).unwrap();
        assert_eq!(info.title, "Mi Título");
        assert_eq!(info.author, "RAlvah");
        assert_eq!(info.subject, "Pruebas");
        assert_eq!(info.keywords, "rust,pdf");

        let flat = d.join("flat.pdf");
        flatten_pdf(&meta_out, &flat).unwrap();
        assert_eq!(pdf_info(&flat).unwrap().page_count, 2);

        let repaired = d.join("repaired.pdf");
        repair_pdf(&flat, &repaired).unwrap();
        assert_eq!(pdf_info(&repaired).unwrap().page_count, 2);

        // Searchable OCR overlay helper
        let ocr_out = d.join("ocr.pdf");
        build_searchable_pdf_from_page_texts(
            &src,
            &ocr_out,
            &["Texto invisible OCR".into(), "Página dos OCR".into()],
        )
        .unwrap();
        #[cfg(feature = "pdfium")]
        {
            let pdfium = bind_pdfium().unwrap();
            let odoc = pdfium.load_pdf_from_file(&ocr_out, None).unwrap();
            let p1_text = odoc.pages().get(0).unwrap().text().unwrap().all();
            assert!(p1_text.contains("Texto invisible OCR"));
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_protect_and_unlock_pdf() {
        let d = temp_dir();
        let src = d.join("plain.pdf");
        create_sample_pdf(&src, &["Secret Document"]);

        let locked = d.join("locked.pdf");
        protect_pdf(&src, &locked, "user123", Some("owner456")).unwrap();
        let locked_doc = Document::load_with_password(&locked, "user123").unwrap();
        assert_eq!(locked_doc.get_pages().len(), 1);

        let unlocked = d.join("unlocked.pdf");
        unlock_pdf(&locked, &unlocked, "user123").unwrap();
        let uinfo = pdf_info(&unlocked).unwrap();
        assert!(!uinfo.encrypted);
        assert_eq!(uinfo.page_count, 1);

        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(any(feature = "pdfium", feature = "render-pure"))]
    #[test]
    fn test_images_to_pdf_to_images_and_compress() {
        let d = temp_dir();

        // Create a textured image so compression has meaningful work.
        let img_path = d.join("sample.png");
        let mut img = RgbImage::new(800, 600);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([
                ((x * 3) % 256) as u8,
                ((y * 5) % 256) as u8,
                (((x ^ y) * 7) % 256) as u8,
            ]);
        }
        img.save(&img_path).unwrap();

        let img_pdf = d.join("from_img.pdf");
        images_to_pdf(&[&img_path], &img_pdf).unwrap();
        assert_eq!(pdf_info(&img_pdf).unwrap().page_count, 1);

        let imgs_dir = d.join("rendered");
        let rendered = pdf_to_images(&img_pdf, &imgs_dir, ImageOutputFormat::Png, 96).unwrap();
        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].is_file());

        let compressed = d.join("compressed.pdf");
        let cres = compress_pdf(&img_pdf, &compressed, 50, 100).unwrap();
        assert!(cres.compressed_bytes > 0);
        assert!(cres.compressed_bytes <= cres.original_bytes);

        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(feature = "pdfium")]
    #[test]
    fn test_compare_and_redact_pdf() {
        let d = temp_dir();

        // Compare identical & differing PDFs
        let a = d.join("cmp_a.pdf");
        let b = d.join("cmp_b.pdf");
        create_sample_pdf(&a, &["Same text", "Original line"]);
        create_sample_pdf(&b, &["Same text", "Modified line"]);
        let same_res = compare_pdfs(&a, &a).unwrap();
        assert!(same_res.changed_pages.is_empty());
        let diff_res = compare_pdfs(&a, &b).unwrap();
        assert_eq!(diff_res.changed_pages, vec![2]);

        // Redact must permanently erase target text from extractable content!
        let rsrc = d.join("secret.pdf");
        create_sample_pdf(
            &rsrc,
            &["Public header\nTOPSECRETTOKEN\nPublic footer", "Untouched page two"],
        );
        let rout = d.join("redacted.pdf");
        let rres = redact_pdf(&rsrc, &rout, "TOPSECRETTOKEN", None).unwrap();
        assert!(rres.redactions >= 1);

        let pdfium = bind_pdfium().unwrap();
        let after = pdfium.load_pdf_from_file(&rout, None).unwrap();
        let p1_after = after.pages().get(0).unwrap().text().unwrap().all();
        assert!(
            !p1_after.contains("TOPSECRETTOKEN"),
            "Redacted text must not remain extractable, got: {p1_after}"
        );
        let p2_after = after.pages().get(1).unwrap().text().unwrap().all();
        assert!(p2_after.contains("Untouched page two"));

        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(feature = "render-pure")]
    #[test]
    fn test_pure_rust_hayro_render_and_pdf_to_images() {
        let d = temp_dir();
        let src = d.join("hayro_src.pdf");
        create_sample_pdf(&src, &["Hello Hayro Pure Rust"]);
        let pdf_bytes = fs::read(&src).unwrap();

        let pages = crate::pure_render::render_pdf_bytes_to_rgb_pure(&pdf_bytes, 150).unwrap();
        assert_eq!(pages.len(), 1);
        let (rgb, w_pt, h_pt) = &pages[0];
        assert!((w_pt - 595.28).abs() < 1.0 && (h_pt - 841.89).abs() < 1.0);
        assert!(
            (rgb.width() as i32 - 1240).abs() <= 4 && (rgb.height() as i32 - 1754).abs() <= 4,
            "unexpected dimensions: {}x{}",
            rgb.width(),
            rgb.height()
        );
        assert_eq!(*rgb.get_pixel(0, 0), Rgb([255, 255, 255]));
        let dark_pixels = rgb
            .pixels()
            .filter(|p| p[0] < 100 && p[1] < 100 && p[2] < 100)
            .count();
        assert!(dark_pixels > 50, "expected rendered dark text pixels, got {dark_pixels}");

        let encoded = pdf_to_images_bytes(&pdf_bytes, ImageOutputFormat::Png, 96).unwrap();
        assert_eq!(encoded.len(), 1);
        assert!(encoded[0].starts_with(b"\x89PNG"));

        let out_dir = d.join("out_imgs");
        let files = pdf_to_images(&src, &out_dir, ImageOutputFormat::Jpeg, 96).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].is_file());

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_compress_pdf_is_monotonic() {
        let d = temp_dir();
        let src = d.join("already_small.pdf");
        create_sample_pdf(&src, &["Compact text page one", "Compact text page two"]);
        let orig = fs::read(&src).unwrap();

        let comp_bytes = compress_pdf_bytes(&orig, 65, 150).unwrap();
        assert!(
            comp_bytes.len() <= orig.len(),
            "compress_pdf_bytes grew {} -> {}",
            orig.len(),
            comp_bytes.len()
        );

        let out = d.join("already_small_compressed.pdf");
        let res = compress_pdf(&src, &out, 65, 150).unwrap();
        assert!(
            res.compressed_bytes <= res.original_bytes,
            "compress_pdf grew {} -> {}",
            res.original_bytes,
            res.compressed_bytes
        );
        assert_eq!(fs::metadata(&out).unwrap().len(), res.compressed_bytes);

        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(feature = "pdfium")]
    #[test]
    fn test_searchable_pdf_unicode_actual_text_extracted_by_pdfium() {
        let d = temp_dir();
        let src = d.join("uni_src.pdf");
        create_sample_pdf(&src, &[""]);
        let orig = fs::read(&src).unwrap();

        let text = "Niño español\nПневмония Ґрунтовна\n营养平衡 補完食 폐렴\nالتوازن المائي".to_string();
        let out_bytes = build_searchable_pdf_from_page_texts_bytes(&orig, &[text]).unwrap();

        let pdfium = bind_pdfium().unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&out_bytes, None).unwrap();
        let extracted = doc.pages().get(0).unwrap().text().unwrap().all();

        for expected in [
            "Niño",
            "Пневмония",
            "Ґрунтовна",
            "营养平衡",
            "補完食",
            "폐렴",
            "التوازن",
            "المائي",
        ] {
            let rev: String = expected.chars().rev().collect();
            assert!(
                extracted.contains(expected) || extracted.contains(&rev),
                "expected '{expected}' extracted from Unicode searchable PDF, got: {extracted:?}"
            );
        }

        let _ = fs::remove_dir_all(&d);
    }
}
