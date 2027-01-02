//! Pure-Rust document-to-PDF and PDF/A-2b rendering engine built on `krilla`,
//! `fontdb`, and `ttf-parser`.
//!
//! Renders DOCX, ODT, RTF, HTML, Markdown, TXT, XLSX, XLS, ODS, CSV, PPTX, ODP,
//! and archival PDF/A-2b outputs without any external office suite dependency.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use fontdb::{Database, Family, Query, Style, Weight, ID as FontId};
use krilla::color::rgb;
use krilla::configure::{Archival, ConfigurationBuilder};
use krilla::document::Document;
use krilla::geom::{PathBuilder, Point, Rect, Size, Transform};
use krilla::image::Image;
use krilla::metadata::{DateTime, Metadata};
use krilla::num::NormalizedF32;
use krilla::page::PageSettings;
use krilla::paint::{Fill, FillRule, Stroke, StrokeDash};
use krilla::surface::Surface;
use krilla::text::{Font, TextDirection};
use krilla::{Data, SerializeSettings};
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
#[cfg(feature = "pdf-import")]
use ralvah_pdf::bind_pdfium;
use crate::error::{OfficeError, OfficeResult};
use crate::office::PageLayoutMeta;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use ttf_parser::Face;
use unicode_bidi::{BidiInfo, Level};
use uuid::Uuid;
use zip::ZipArchive;

use crate::office::{
    attr_value_by_local, load_spreadsheet_with_origins, local_name, markdown_to_html,
    parse_docx_slice, parse_html_to_docx_blocks, parse_odt_slice, parse_rtf_slice,
    plain_text_to_html, write_bytes_atomic, DocxBlock, DocxCell, DocxRun, DocxTableData,
    OfficeFormat, SheetData,
};

const EMU_PER_PT: f32 = 12_700.0;
const A4_W_PT: f32 = 595.28;
const A4_H_PT: f32 = 841.89;

// ---------------------------------------------------------------------------
// Font Registry (system fonts + RALVAH_FONTS_DIR + add_font_dir)
// ---------------------------------------------------------------------------

struct CachedFont {
    bytes: Arc<Vec<u8>>,
    face_index: u32,
    krilla_font: Font,
}

struct FontRegistry {
    db: Database,
    cache: HashMap<FontId, Arc<CachedFont>>,
    fallback_cache: HashMap<(char, bool, bool), Option<FontId>>,
    loaded_dirs: Vec<PathBuf>,
}

static FONT_REGISTRY: OnceLock<RwLock<FontRegistry>> = OnceLock::new();

fn split_font_dirs(raw: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::env::split_paths(raw) {
        let s = entry.to_string_lossy();
        for part in s.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                out.push(PathBuf::from(trimmed));
            }
        }
    }
    out
}

fn registry() -> &'static RwLock<FontRegistry> {
    FONT_REGISTRY.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        let mut loaded_dirs = Vec::new();
        if let Ok(env_dirs) = std::env::var("RALVAH_FONTS_DIR") {
            for p in split_font_dirs(&env_dirs) {
                if p.is_dir() {
                    db.load_fonts_dir(&p);
                    loaded_dirs.push(p);
                }
            }
        }
        RwLock::new(FontRegistry {
            db,
            cache: HashMap::new(),
            fallback_cache: HashMap::new(),
            loaded_dirs,
        })
    })
}

/// Register an additional directory of `.ttf` / `.otf` fonts for PDF rendering.
///
/// Returns the number of newly loaded font faces (or `0` if the directory was already loaded).
/// Useful in headless or minimal container environments that lack system fonts.
/// You can also pass OS path-separated (`:` on Linux/macOS, `;` on Windows) or
/// comma-separated paths via `RALVAH_FONTS_DIR`.
pub fn add_font_dir(path: impl AsRef<Path>) -> OfficeResult<usize> {
    let p = path.as_ref().to_path_buf();
    if !p.is_dir() {
        return Err(OfficeError::Io(format!(
            "Font directory does not exist or is not a directory: '{}'",
            p.display()
        )));
    }
    let mut reg = registry()
        .write()
        .map_err(|_| OfficeError::Render("Font registry lock poisoned".to_string()))?;
    if reg.loaded_dirs.contains(&p) {
        return Ok(0);
    }
    let before = reg.db.len();
    reg.db.load_fonts_dir(&p);
    let after = reg.db.len();
    reg.loaded_dirs.push(p);
    // Invalidate negative fallback cache entries since newly loaded fonts may cover them.
    reg.fallback_cache.retain(|_, v| v.is_some());
    Ok(after.saturating_sub(before))
}

impl FontRegistry {
    fn load_id(&mut self, id: FontId) -> Option<Arc<CachedFont>> {
        if let Some(c) = self.cache.get(&id) {
            return Some(Arc::clone(c));
        }
        let (bytes_vec, face_index) = self.db.with_face_data(id, |data, idx| (data.to_vec(), idx))?;
        let bytes = Arc::new(bytes_vec);
        let krilla_font = Font::new(Data::from(Arc::clone(&bytes)), face_index)?;
        let cached = Arc::new(CachedFont {
            bytes,
            face_index,
            krilla_font,
        });
        self.cache.insert(id, Arc::clone(&cached));
        Some(cached)
    }

    fn resolve(&mut self, family: Option<&str>, bold: bool, italic: bool) -> Option<Arc<CachedFont>> {
        let weight = if bold { Weight::BOLD } else { Weight::NORMAL };
        let style = if italic { Style::Italic } else { Style::Normal };

        let mut families_owned: Vec<String> = Vec::new();
        let mut generic = Family::SansSerif;

        if let Some(raw) = family {
            for part in raw.split(',') {
                let clean = part.trim().trim_matches('"').trim_matches('\'').trim();
                if clean.is_empty() {
                    continue;
                }
                let lower = clean.to_lowercase();
                match lower.as_str() {
                    "serif" => generic = Family::Serif,
                    "monospace" | "mono" => generic = Family::Monospace,
                    "sans-serif" | "sans" => generic = Family::SansSerif,
                    "cursive" => generic = Family::Cursive,
                    "fantasy" => generic = Family::Fantasy,
                    _ => {
                        if lower.contains("times")
                            || lower.contains("georgia")
                            || lower.contains("cambria")
                            || lower.contains("palatino")
                            || lower.contains("garamond")
                            || lower.contains("serif")
                        {
                            generic = Family::Serif;
                        } else if lower.contains("mono")
                            || lower.contains("consolas")
                            || lower.contains("courier")
                            || lower.contains("menlo")
                            || lower.contains("cascadia")
                        {
                            generic = Family::Monospace;
                        }
                        families_owned.push(clean.to_string());
                    }
                }
            }
        }

        let mut chain: Vec<Family<'_>> = families_owned
            .iter()
            .map(|s| Family::Name(s.as_str()))
            .collect();

        match generic {
            Family::Serif => {
                for n in [
                    "Times New Roman",
                    "Georgia",
                    "Cambria",
                    "Caladea",
                    "Tinos",
                    "Liberation Serif",
                    "DejaVu Serif",
                    "Noto Serif",
                    "FreeSerif",
                    "Nimbus Roman",
                ] {
                    chain.push(Family::Name(n));
                }
                chain.push(Family::Serif);
            }
            Family::Monospace => {
                for n in [
                    "Consolas",
                    "Courier New",
                    "Cascadia Mono",
                    "Cousine",
                    "Liberation Mono",
                    "DejaVu Sans Mono",
                    "Noto Sans Mono",
                    "Ubuntu Mono",
                    "FreeMono",
                ] {
                    chain.push(Family::Name(n));
                }
                chain.push(Family::Monospace);
            }
            _ => {
                for n in [
                    "Arial",
                    "Calibri",
                    "Carlito",
                    "Arimo",
                    "Segoe UI",
                    "Helvetica",
                    "Liberation Sans",
                    "DejaVu Sans",
                    "Noto Sans",
                    "Ubuntu",
                    "Cantarell",
                    "Roboto",
                    "Inter",
                    "FreeSans",
                ] {
                    chain.push(Family::Name(n));
                }
                chain.push(Family::SansSerif);
            }
        }

        // Exact match with desired weight/style first
        if let Some(id) = self.db.query(&Query {
            families: &chain,
            weight,
            style,
            ..Default::default()
        }) {
            if let Some(loaded) = self.load_id(id) {
                return Some(loaded);
            }
        }

        // Fallback: score all faces (skipping emoji/symbol fonts first) and pick the first loadable one.
        let want_weight = if bold { 700i32 } else { 400i32 };
        let mut candidates: Vec<(i32, FontId)> = self
            .db
            .faces()
            .map(|f| {
                let name = f
                    .families
                    .first()
                    .map(|(n, _)| n.to_lowercase())
                    .unwrap_or_default();
                let is_symbol_or_emoji = name.contains("emoji")
                    || name.contains("symbol")
                    || name.contains("dingbat")
                    || name.contains("wingding")
                    || name.contains("webding");
                let penalty = if is_symbol_or_emoji { 10_000 } else { 0 };
                let style_penalty = if f.style == style { 0 } else { 200 };
                let weight_penalty = (f.weight.0 as i32 - want_weight).abs();
                (penalty + style_penalty + weight_penalty, f.id)
            })
            .collect();
        candidates.sort_by_key(|(score, _)| *score);

        for (_, id) in candidates {
            if let Some(loaded) = self.load_id(id) {
                return Some(loaded);
            }
        }
        None
    }

    fn is_preferred_fallback_family(name: &str) -> bool {
        [
            "microsoft yahei",
            "yahei",
            "yu gothic",
            "yugoth",
            "malgun",
            "meiryo",
            "simsun",
            "simhei",
            "mingliu",
            "pingfang",
            "hiragino",
            "source han",
            "wenquanyi",
            "tahoma",
            "nirmala",
            "arial unicode",
            "noto",
            "dejavu",
            "segoe ui",
            "arial",
            "symbol",
        ]
        .iter()
        .any(|kw| name.contains(kw))
    }

    fn find_fallback_for_char(&mut self, ch: char, bold: bool, italic: bool) -> Option<Arc<CachedFont>> {
        let key = (ch, bold, italic);
        if let Some(&cached_id) = self.fallback_cache.get(&key) {
            return cached_id.and_then(|id| self.load_id(id));
        }

        let want_bold = if bold { 700u16 } else { 400u16 };
        let want_italic = if italic { Style::Italic } else { Style::Normal };
        let is_emoji_ch = ('\u{1F000}'..='\u{1FAFF}').contains(&ch);

        // Pass 1: probe already-loaded fonts in memory before touching disk.
        let mut best_cached: Option<(i32, FontId)> = None;
        for (&id, cached) in &self.cache {
            let Some(face_info) = self.db.face(id) else {
                continue;
            };
            let name = face_info
                .families
                .first()
                .map(|(n, _)| n.to_lowercase())
                .unwrap_or_default();
            if name.contains("emoji") && !is_emoji_ch {
                continue;
            }
            let has_glyph = Face::parse(&cached.bytes, cached.face_index)
                .ok()
                .is_some_and(|face| face.glyph_index(ch).is_some());
            if has_glyph {
                let mut score = 0i32;
                if Self::is_preferred_fallback_family(&name) {
                    score += 50;
                }
                if face_info.style == want_italic {
                    score += 20;
                }
                let w_diff = (face_info.weight.0 as i32 - want_bold as i32).abs();
                score -= w_diff / 100;
                if best_cached.map(|(bs, _)| score > bs).unwrap_or(true) {
                    best_cached = Some((score, id));
                }
            }
        }
        if let Some((score, id)) = best_cached {
            let good_style_weight = self.db.face(id).is_some_and(|f| {
                f.style == want_italic && (f.weight.0 as i32 - want_bold as i32).abs() <= 300
            });
            if score >= 55 || good_style_weight {
                self.fallback_cache.insert(key, Some(id));
                return self.cache.get(&id).cloned();
            }
        }

        // Pass 2: full font database scan with early exit on preferred families.
        let mut best: Option<(i32, FontId)> = None;

        let ids: Vec<(FontId, u16, Style, String)> = self
            .db
            .faces()
            .map(|f| {
                let name = f
                    .families
                    .first()
                    .map(|(n, _)| n.to_lowercase())
                    .unwrap_or_default();
                (f.id, f.weight.0, f.style, name)
            })
            .collect();

        for (id, w, st, name) in ids {
            if name.contains("emoji") && !is_emoji_ch {
                continue;
            }
            // Probe glyph coverage without copying/loading the entire font into RAM.
            let has_glyph = self
                .db
                .with_face_data(id, |data, idx| {
                    Face::parse(data, idx)
                        .ok()
                        .is_some_and(|face| face.glyph_index(ch).is_some())
                })
                .unwrap_or(false);
            if has_glyph {
                let mut score = 0i32;
                if Self::is_preferred_fallback_family(&name) {
                    score += 50;
                }
                if st == want_italic {
                    score += 20;
                }
                let w_diff = (w as i32 - want_bold as i32).abs();
                score -= w_diff / 100;
                if best.map(|(bs, _)| score > bs).unwrap_or(true) {
                    best = Some((score, id));
                }
                if score >= 65 {
                    break;
                }
            }
        }

        let chosen = best.map(|(_, id)| id);
        self.fallback_cache.insert(key, chosen);
        chosen.and_then(|id| self.load_id(id))
    }
}

fn resolve_font(family: Option<&str>, bold: bool, italic: bool) -> Result<Arc<CachedFont>, String> {
    let mut reg = registry()
        .write()
        .map_err(|_| "Font registry lock poisoned".to_string())?;
    reg.resolve(family, bold, italic).ok_or_else(|| {
        "No usable TrueType/OpenType font found. Install system fonts or configure RALVAH_FONTS_DIR / ralvah_office::add_font_dir()."
            .to_string()
    })
}

fn lookup_fallback_font(ch: char, bold: bool, italic: bool) -> Option<Arc<CachedFont>> {
    let key = (ch, bold, italic);
    if let Ok(reg) = registry().read() {
        if let Some(&cached_opt) = reg.fallback_cache.get(&key) {
            return match cached_opt {
                None => None,
                Some(id) => {
                    if let Some(font) = reg.cache.get(&id) {
                        return Some(Arc::clone(font));
                    }
                    drop(reg);
                    registry().write().ok().and_then(|mut w| w.load_id(id))
                }
            };
        }
    }
    registry()
        .write()
        .ok()
        .and_then(|mut w| w.find_fallback_for_char(ch, bold, italic))
}

fn split_by_glyph_support(
    text: &str,
    primary: &Arc<CachedFont>,
    bold: bool,
    italic: bool,
) -> Vec<(Arc<CachedFont>, String)> {
    if text.is_empty() {
        return Vec::new();
    }
    let primary_face = Face::parse(&primary.bytes, primary.face_index).ok();
    let mut out: Vec<(Arc<CachedFont>, String)> = Vec::new();
    let mut cur_font = Arc::clone(primary);
    let mut cur_text = String::new();

    for ch in text.chars() {
        let supported = ch.is_control()
            || ch == '\u{00A0}'
            || primary_face
                .as_ref()
                .is_none_or(|face| face.glyph_index(ch).is_some());
        let target_font = if supported {
            Arc::clone(primary)
        } else {
            lookup_fallback_font(ch, bold, italic).unwrap_or_else(|| Arc::clone(primary))
        };

        if !cur_text.is_empty() && !Arc::ptr_eq(&cur_font, &target_font) {
            out.push((cur_font, std::mem::take(&mut cur_text)));
        }
        cur_font = target_font;
        cur_text.push(ch);
    }

    if !cur_text.is_empty() {
        out.push((cur_font, cur_text));
    }
    out
}

#[derive(Clone, Copy)]
struct FontMetricsPt {
    ascent: f32,
    descent: f32, // positive magnitude
    underline_pos: f32,
    underline_thickness: f32,
    strike_pos: f32,
}

fn font_metrics_pt(font: &CachedFont, font_size_pt: f32) -> FontMetricsPt {
    if let Ok(face) = Face::parse(&font.bytes, font.face_index) {
        let upem = face.units_per_em().max(1) as f32;
        let scale = font_size_pt / upem;
        let ascent = (face.ascender() as f32 * scale).max(font_size_pt * 0.65);
        let descent = (-face.descender() as f32 * scale).max(font_size_pt * 0.15);
        let (ul_pos, ul_thick) = match face.underline_metrics() {
            Some(m) => (
                -m.position as f32 * scale,
                (m.thickness as f32 * scale).max(0.45),
            ),
            None => (font_size_pt * 0.12, (font_size_pt * 0.055).max(0.45)),
        };
        let strike_pos = match face.strikeout_metrics() {
            Some(m) => (m.position as f32 * scale).max(font_size_pt * 0.18),
            None => font_size_pt * 0.28,
        };
        FontMetricsPt {
            ascent,
            descent,
            underline_pos: ul_pos,
            underline_thickness: ul_thick,
            strike_pos,
        }
    } else {
        FontMetricsPt {
            ascent: font_size_pt * 0.8,
            descent: font_size_pt * 0.2,
            underline_pos: font_size_pt * 0.12,
            underline_thickness: (font_size_pt * 0.055).max(0.45),
            strike_pos: font_size_pt * 0.28,
        }
    }
}

fn measure_text_single_font(font: &CachedFont, text: &str, font_size_pt: f32) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let Ok(face) = Face::parse(&font.bytes, font.face_index) else {
        return text.chars().count() as f32 * font_size_pt * 0.52;
    };
    let upem = face.units_per_em().max(1) as f32;
    let scale = font_size_pt / upem;
    let kern_tables = face.tables().kern;

    let mut total = 0.0f32;
    let mut prev_gid: Option<ttf_parser::GlyphId> = None;

    for ch in text.chars() {
        let ch_eff = if ch == '\u{00A0}' { ' ' } else { ch };
        if let Some(gid) = face.glyph_index(ch_eff) {
            if let (Some(prev), Some(kern)) = (prev_gid, kern_tables) {
                for sub in kern.subtables {
                    if sub.horizontal && !sub.variable {
                        if let Some(k) = sub.glyphs_kerning(prev, gid) {
                            total += k as f32 * scale;
                            break;
                        }
                    }
                }
            }
            let adv = face.glyph_hor_advance(gid).unwrap_or((upem * 0.5) as u16) as f32;
            total += adv * scale;
            prev_gid = Some(gid);
        } else {
            total += font_size_pt * 0.5;
            prev_gid = None;
        }
    }
    total
}

fn measure_text_with_fallback(
    text: &str,
    primary: &Arc<CachedFont>,
    font_size_pt: f32,
    bold: bool,
    italic: bool,
) -> f32 {
    let segs = split_by_glyph_support(text, primary, bold, italic);
    segs.iter()
        .map(|(f, s)| measure_text_single_font(f, s, font_size_pt))
        .sum()
}

// ---------------------------------------------------------------------------
// Drawing primitives & Document creation
// ---------------------------------------------------------------------------

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() == 6 {
        let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
        let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
        let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
        Some((r, g, b))
    } else if clean.len() == 3 {
        let r = u8::from_str_radix(&clean[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&clean[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&clean[2..3], 16).ok()? * 17;
        Some((r, g, b))
    } else {
        None
    }
}

fn make_fill(rgb_col: (u8, u8, u8), opacity: f32) -> Fill {
    Fill {
        paint: rgb::Color::new(rgb_col.0, rgb_col.1, rgb_col.2).into(),
        opacity: NormalizedF32::new(opacity.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE),
        rule: FillRule::NonZero,
    }
}

fn make_stroke(rgb_col: (u8, u8, u8), width: f32) -> Stroke {
    Stroke {
        paint: rgb::Color::new(rgb_col.0, rgb_col.1, rgb_col.2).into(),
        width: width.max(0.1),
        ..Default::default()
    }
}

fn make_stroke_styled(rgb_col: (u8, u8, u8), width: f32, dashed: bool) -> Stroke {
    let mut st = make_stroke(rgb_col, width);
    if dashed {
        st.dash = Some(StrokeDash {
            array: vec![4.0, 2.5],
            offset: 0.0,
        });
    }
    st
}

fn rect_path(x: f32, y: f32, w: f32, h: f32) -> Option<krilla::geom::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let rect = Rect::from_xywh(x, y, w, h)?;
    let mut pb = PathBuilder::new();
    pb.push_rect(rect);
    pb.finish()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<krilla::geom::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, (w.min(h) * 0.5).max(0.0));
    if r <= 0.1 {
        return rect_path(x, y, w, h);
    }
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_rect(surface: &mut Surface<'_>, x: f32, y: f32, w: f32, h: f32, rgb_col: (u8, u8, u8), opacity: f32) {
    if let Some(path) = rect_path(x, y, w, h) {
        surface.set_fill(Some(make_fill(rgb_col, opacity)));
        surface.set_stroke(None);
        surface.draw_path(&path);
    }
}

fn stroke_rect(surface: &mut Surface<'_>, x: f32, y: f32, w: f32, h: f32, rgb_col: (u8, u8, u8), width: f32) {
    if let Some(path) = rect_path(x, y, w, h) {
        surface.set_fill(None);
        surface.set_stroke(Some(make_stroke(rgb_col, width)));
        surface.draw_path(&path);
    }
}

fn fill_rounded_rect_styled(
    surface: &mut Surface<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    fill_rgb: Option<(u8, u8, u8)>,
    border_rgb: Option<(u8, u8, u8)>,
    border_w: f32,
    dashed: bool,
) {
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    if let Some(frgb) = fill_rgb {
        surface.set_fill(Some(make_fill(frgb, 1.0)));
        surface.set_stroke(None);
        surface.draw_path(&path);
    }
    if let Some(brgb) = border_rgb {
        if border_w > 0.05 {
            surface.set_fill(None);
            surface.set_stroke(Some(make_stroke_styled(brgb, border_w, dashed)));
            surface.draw_path(&path);
        }
    }
}

fn draw_line(surface: &mut Surface<'_>, x1: f32, y1: f32, x2: f32, y2: f32, rgb_col: (u8, u8, u8), width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(x1, y1);
    pb.line_to(x2, y2);
    if let Some(path) = pb.finish() {
        surface.set_fill(None);
        surface.set_stroke(Some(make_stroke(rgb_col, width)));
        surface.draw_path(&path);
    }
}

fn draw_text_line_dir(
    surface: &mut Surface<'_>,
    x: f32,
    baseline_y: f32,
    font: &Arc<CachedFont>,
    font_size_pt: f32,
    text: &str,
    rgb_col: (u8, u8, u8),
    bold: bool,
    italic: bool,
    dir: TextDirection,
) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    surface.set_fill(Some(make_fill(rgb_col, 1.0)));
    surface.set_stroke(None);
    let mut segments = split_by_glyph_support(text, font, bold, italic);
    if dir == TextDirection::RightToLeft {
        segments.reverse();
    }
    let mut cur_x = x;
    for (seg_font, seg_text) in segments {
        surface.draw_text(
            Point::from_xy(cur_x, baseline_y),
            seg_font.krilla_font.clone(),
            font_size_pt,
            &seg_text,
            false,
            dir,
        );
        cur_x += measure_text_single_font(&seg_font, &seg_text, font_size_pt);
    }
    cur_x - x
}

fn draw_text_line(
    surface: &mut Surface<'_>,
    x: f32,
    baseline_y: f32,
    font: &Arc<CachedFont>,
    font_size_pt: f32,
    text: &str,
    rgb_col: (u8, u8, u8),
    bold: bool,
    italic: bool,
) -> f32 {
    draw_text_line_dir(
        surface,
        x,
        baseline_y,
        font,
        font_size_pt,
        text,
        rgb_col,
        bold,
        italic,
        TextDirection::Auto,
    )
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let comma = url.find(',')?;
    let header = &url[..comma];
    if !header.contains("base64") {
        return None;
    }
    BASE64.decode(url[comma + 1..].trim()).ok()
}

fn decode_krilla_image(bytes: &[u8]) -> Result<(Image, u32, u32), String> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        if let Ok(img) = Image::from_png(Data::from(bytes.to_vec()), false) {
            let (w, h) = img.size();
            return Ok((img, w, h));
        }
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        if let Ok(img) = Image::from_jpeg(Data::from(bytes.to_vec()), false) {
            let (w, h) = img.size();
            return Ok((img, w, h));
        }
    }
    let dyn_img = image::load_from_memory(bytes)
        .map_err(|e| format!("Failed to decode embedded image: {e}"))?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut png_buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut png_buf, image::ImageFormat::Png)
        .map_err(|e| format!("Failed to re-encode image to PNG: {e}"))?;
    let img = Image::from_png(Data::from(png_buf.into_inner()), false)?;
    Ok((img, w, h))
}

fn draw_image_at(surface: &mut Surface<'_>, img: Image, x: f32, y: f32, w: f32, h: f32) {
    let Some(size) = Size::from_wh(w.max(0.5), h.max(0.5)) else {
        return;
    };
    surface.push_transform(&Transform::from_translate(x, y));
    surface.draw_image(img, size);
    surface.pop();
}

fn make_document(pdfa_2b: bool, title: Option<&str>) -> Result<Document, String> {
    let mut doc = if pdfa_2b {
        let cfg = ConfigurationBuilder::new()
            .with_archival_validator(Archival::A2_B)
            .finish()
            .map_err(|e| format!("PDF/A-2b configuration error: {e:?}"))?;
        let settings = SerializeSettings {
            configuration: cfg,
            no_device_cs: true,
            xmp_metadata: true,
            ..Default::default()
        };
        Document::new_with(settings)
    } else {
        Document::new()
    };

    let mut meta = Metadata::new()
        .creator("ralvah-office".to_string())
        .producer("ralvah-office".to_string())
        .creation_date(
            DateTime::new(2026)
                .month(1)
                .day(1)
                .hour(0)
                .minute(0)
                .second(0),
        );
    if let Some(t) = title {
        if !t.trim().is_empty() {
            meta = meta.title(t.trim().to_string());
        }
    }
    if pdfa_2b {
        meta = meta.document_id(Uuid::new_v4().to_string());
    }
    doc.set_metadata(meta);
    Ok(doc)
}

fn finish_document(doc: Document) -> Result<Vec<u8>, String> {
    doc.finish()
        .map_err(|e| format!("Failed to finalize PDF document: {e:?}"))
}

// ---------------------------------------------------------------------------
// RichText Layout & Renderer (DOCX / ODT / RTF / HTML / MD / TXT)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum LineItem {
    Text {
        text: String,
        font: Arc<CachedFont>,
        font_size_pt: f32,
        width_pt: f32,
        baseline_offset_pt: f32,
        color: (u8, u8, u8),
        bg_color: Option<(u8, u8, u8)>,
        bold: bool,
        italic: bool,
        underline: bool,
        strike: bool,
        is_space: bool,
    },
    InlineImage {
        image: Image,
        w_pt: f32,
        h_pt: f32,
    },
}

#[derive(Clone)]
struct LayoutLine {
    items: Vec<LineItem>,
    width_pt: f32,
    ascent_pt: f32,
    height_pt: f32,
    is_last_in_para: bool,
}

fn heading_defaults(style: Option<&str>) -> (f32, bool, f32, f32) {
    // (font_size_pt, bold, margin_top_pt, margin_bottom_pt)
    match style {
        Some("Heading1") => (18.0, true, 10.0, 4.5),
        Some("Heading2") => (14.5, true, 8.5, 3.5),
        Some("Heading3") => (12.0, true, 6.5, 2.5),
        Some("Heading4") => (11.0, true, 5.0, 2.0),
        _ => (10.5, false, 0.0, 5.0),
    }
}

fn is_rtl_char(c: char) -> bool {
    matches!(
        c,
        '\u{0590}'..='\u{05FF}'
            | '\u{0600}'..='\u{06FF}'
            | '\u{0750}'..='\u{077F}'
            | '\u{08A0}'..='\u{08FF}'
            | '\u{FB50}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFF}'
    )
}

fn is_arabic_indic_digit(c: char) -> bool {
    matches!(c, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}')
}

fn is_ltr_strong_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || is_arabic_indic_digit(c)
        || ('\u{00C0}'..='\u{024F}').contains(&c)
        || ('\u{0370}'..='\u{03FF}').contains(&c)
        || ('\u{0400}'..='\u{04FF}').contains(&c)
}

fn is_glued_unit_token(tok: &str) -> bool {
    tok.starts_with("°C") || tok.starts_with("°F") || tok.starts_with('%')
}

fn tokenize_run_text(text: &str) -> Vec<(String, bool)> {
    // Returns (token, is_whitespace)
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut cur_ws: Option<bool> = None;

    for ch in text.chars() {
        let is_ws = ch == ' ' || ch == '\t' || ch == '\r';
        if ch == '\t' {
            if let Some(false) = cur_ws {
                out.push((std::mem::take(&mut buf), false));
            }
            out.push(("    ".to_string(), true));
            cur_ws = None;
            continue;
        }
        if ch == '\r' {
            continue;
        }
        match cur_ws {
            Some(prev) if prev == is_ws => buf.push(ch),
            Some(prev) => {
                out.push((std::mem::take(&mut buf), prev));
                buf.push(ch);
                cur_ws = Some(is_ws);
            }
            None => {
                buf.push(ch);
                cur_ws = Some(is_ws);
            }
        }
    }
    if !buf.is_empty() {
        out.push((buf, cur_ws.unwrap_or(false)));
    }

    // Keep short measurement units attached to the preceding number (e.g. "39.0 °C.").
    let mut glued: Vec<(String, bool)> = Vec::with_capacity(out.len());
    let mut i = 0;
    while i < out.len() {
        if i + 2 < out.len()
            && !out[i].1
            && out[i + 1].1
            && !out[i + 2].1
            && out[i]
                .0
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_digit() || is_arabic_indic_digit(c))
            && is_glued_unit_token(&out[i + 2].0)
        {
            let mut combined = out[i].0.clone();
            combined.push_str(&out[i + 1].0);
            combined.push_str(&out[i + 2].0);
            glued.push((combined, false));
            i += 3;
            continue;
        }
        glued.push(out[i].clone());
        i += 1;
    }
    glued
}

fn first_strong_is_rtl_in_items(items: &[LineItem]) -> Option<bool> {
    for item in items {
        if let LineItem::Text { text, .. } = item {
            for ch in text.chars() {
                if ch.is_alphabetic() && is_rtl_char(ch) {
                    return Some(true);
                }
                if ch.is_alphabetic() && is_ltr_strong_char(ch) {
                    return Some(false);
                }
            }
        }
    }
    None
}

fn paragraph_is_rtl(lines: &[LayoutLine]) -> bool {
    for line in lines {
        if let Some(is_rtl) = first_strong_is_rtl_in_items(&line.items) {
            return is_rtl;
        }
    }
    false
}

fn order_line_items_bidi(
    items: &[LineItem],
    force_rtl: Option<bool>,
) -> (bool, Vec<(usize, TextDirection)>) {
    let is_rtl = force_rtl.unwrap_or_else(|| first_strong_is_rtl_in_items(items) == Some(true));

    if !is_rtl {
        let visual = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let dir = match item {
                    LineItem::Text { text, .. }
                        if text.chars().any(is_arabic_indic_digit)
                            && !text.chars().any(|c| c.is_alphabetic() && is_rtl_char(c)) =>
                    {
                        TextDirection::LeftToRight
                    }
                    _ => TextDirection::Auto,
                };
                (i, dir)
            })
            .collect();
        return (false, visual);
    }

    // Build full line string and byte ranges for Unicode UAX #9 BiDi resolution.
    let mut line_str = String::new();
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(items.len());
    for item in items {
        let start = line_str.len();
        match item {
            LineItem::Text { text, .. } => line_str.push_str(text),
            LineItem::InlineImage { .. } => line_str.push('\u{FFFC}'),
        }
        ranges.push((start, line_str.len()));
    }
    if line_str.is_empty() {
        return (true, Vec::new());
    }

    let bidi = BidiInfo::new(&line_str, Some(Level::rtl()));
    let para = &bidi.paragraphs[0];
    let (levels, vis_runs) = bidi.visual_runs(para, 0..line_str.len());

    // Assign each item index to a single owning visual run so no item is duplicated or dropped.
    let mut item_run: Vec<Option<(usize, bool)>> = vec![None; items.len()];
    for (run_ord, range) in vis_runs.iter().enumerate() {
        let run_is_rtl = levels
            .get(range.start)
            .is_some_and(|lvl| lvl.is_rtl());
        for (idx, &(s, e)) in ranges.iter().enumerate() {
            if s >= e {
                continue;
            }
            let ov_start = s.max(range.start);
            let ov_end = e.min(range.end);
            if ov_start >= ov_end {
                continue;
            }
            let slice = &line_str[ov_start..ov_end];
            let has_strong_alnum = slice.chars().any(|c| {
                (c.is_alphabetic() && is_rtl_char(c)) || is_ltr_strong_char(c)
            });
            match item_run[idx] {
                None => item_run[idx] = Some((run_ord, run_is_rtl)),
                Some((_, _)) if has_strong_alnum => {
                    // Prefer the run containing strong alphanumeric characters over trailing punctuation (e.g. "39.0 °C،").
                    if let LineItem::Text { text, .. } = &items[idx] {
                        let prev_is_ltr = item_run[idx].is_some_and(|(_, r)| !r);
                        if !prev_is_ltr && !run_is_rtl {
                            item_run[idx] = Some((run_ord, false));
                        } else if !text.chars().any(|c| c.is_alphabetic() && is_rtl_char(c)) && !run_is_rtl {
                            item_run[idx] = Some((run_ord, false));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut buckets: Vec<(bool, Vec<usize>)> = vis_runs
        .iter()
        .map(|r| (levels.get(r.start).is_some_and(|lvl| lvl.is_rtl()), Vec::new()))
        .collect();
    for (idx, entry) in item_run.into_iter().enumerate() {
        let (run_ord, _) = entry.unwrap_or((0, true));
        if let Some((_, list)) = buckets.get_mut(run_ord) {
            list.push(idx);
        }
    }
    buckets.retain(|(_, idxs)| !idxs.is_empty());

    // Keep logically adjacent LTR number + space + unit (e.g. "118/74 mmHg") in LTR order
    // even when UAX #9 resolves the preceding number as AN after Arabic text.
    let mut b = 0;
    while b + 2 < buckets.len() {
        let is_ws_only = buckets[b + 1].1.iter().all(|&idx| {
            matches!(&items[idx], LineItem::Text { is_space: true, .. })
        });
        if !buckets[b].0 && buckets[b + 1].0 && is_ws_only && !buckets[b + 2].0 {
            let right_first = buckets[b].1[0];
            let ws_first = buckets[b + 1].1[0];
            let ws_last = *buckets[b + 1].1.last().unwrap();
            let left_last = *buckets[b + 2].1.last().unwrap();
            let logically_adjacent = left_last + 1 == ws_first && ws_last + 1 == right_first;
            if logically_adjacent {
                buckets.swap(b, b + 2);
                buckets[b + 1].0 = false;
                b += 3;
                continue;
            }
        }
        b += 1;
    }

    let mut visual = Vec::with_capacity(items.len());
    for (run_is_rtl, mut idxs) in buckets {
        if run_is_rtl {
            idxs.reverse();
            for idx in idxs {
                visual.push((idx, TextDirection::RightToLeft));
            }
        } else {
            for idx in idxs {
                visual.push((idx, TextDirection::LeftToRight));
            }
        }
    }
    (true, visual)
}

fn layout_runs(
    runs: &[DocxRun],
    avail_w: f32,
    default_size: f32,
    default_bold: bool,
    line_height_mult: f32,
) -> Result<Vec<LayoutLine>, String> {
    let max_w = avail_w.max(20.0);
    let mut lines: Vec<LayoutLine> = Vec::new();
    let mut cur_items: Vec<LineItem> = Vec::new();
    let mut cur_w = 0.0f32;
    let mut cur_ascent = default_size * 0.8;
    let mut cur_descent = default_size * 0.25;

    let finalize_line = |lines: &mut Vec<LayoutLine>,
                         items: &mut Vec<LineItem>,
                         cur_w: &mut f32,
                         cur_ascent: &mut f32,
                         cur_descent: &mut f32,
                         is_last: bool| {
        // Trim trailing whitespace on wrapped lines
        if !is_last {
            while let Some(LineItem::Text { is_space: true, width_pt, .. }) = items.last() {
                *cur_w = (*cur_w - *width_pt).max(0.0);
                items.pop();
            }
        }
        let raw_h = *cur_ascent + *cur_descent;
        let line_h = raw_h.max(default_size * 1.1) * line_height_mult.clamp(0.95, 2.5) / 1.15;
        lines.push(LayoutLine {
            items: std::mem::take(items),
            width_pt: *cur_w,
            ascent_pt: *cur_ascent,
            height_pt: line_h.max(raw_h),
            is_last_in_para: is_last,
        });
        *cur_w = 0.0;
        *cur_ascent = default_size * 0.8;
        *cur_descent = default_size * 0.25;
    };

    for run in runs {
        if let Some(ref url) = run.image_data_url {
            if let Some(bytes) = decode_data_url(url) {
                if let Ok((img, px_w, px_h)) = decode_krilla_image(&bytes) {
                    let nat_w = (px_w as f32 * 0.75).max(1.0);
                    let nat_h = (px_h as f32 * 0.75).max(1.0);
                    let mut w_pt = run.image_w_pt.unwrap_or(nat_w).max(1.0);
                    let mut h_pt = run.image_h_pt.unwrap_or_else(|| w_pt * (nat_h / nat_w)).max(1.0);
                    if w_pt > max_w {
                        let s = max_w / w_pt;
                        w_pt *= s;
                        h_pt *= s;
                    }
                    if !cur_items.is_empty() && cur_w + w_pt > max_w {
                        finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, false);
                    }
                    cur_ascent = cur_ascent.max(h_pt);
                    cur_w += w_pt;
                    cur_items.push(LineItem::InlineImage { image: img, w_pt, h_pt });
                    continue;
                }
            }
        }

        if run.text.is_empty() {
            continue;
        }

        let bold = run.bold || default_bold;
        let italic = run.italic;
        let base_size = run.font_size_pt.unwrap_or(default_size).max(4.0);
        let (eff_size, baseline_off) = if run.sup {
            (base_size * 0.68, -base_size * 0.34)
        } else if run.sub {
            (base_size * 0.68, base_size * 0.2)
        } else {
            (base_size, 0.0)
        };
        let font = resolve_font(run.font_family.as_deref(), bold, italic)?;
        let fm = font_metrics_pt(&font, eff_size);
        let color = run
            .color
            .as_deref()
            .and_then(parse_hex_rgb)
            .unwrap_or((17, 24, 39));
        let bg_color = run.bg_color.as_deref().and_then(parse_hex_rgb);

        for (seg_idx, hard_seg) in run.text.split('\n').enumerate() {
            if seg_idx > 0 {
                finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, true);
            }
            for (tok, is_ws) in tokenize_run_text(hard_seg) {
                let tw = measure_text_with_fallback(&tok, &font, eff_size, bold, italic);
                if is_ws {
                    if cur_items.is_empty() {
                        continue;
                    }
                    if cur_w + tw > max_w {
                        finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, false);
                        continue;
                    }
                    cur_ascent = cur_ascent.max(fm.ascent - baseline_off.min(0.0));
                    cur_descent = cur_descent.max(fm.descent + baseline_off.max(0.0));
                    cur_w += tw;
                    cur_items.push(LineItem::Text {
                        text: tok,
                        font: Arc::clone(&font),
                        font_size_pt: eff_size,
                        width_pt: tw,
                        baseline_offset_pt: baseline_off,
                        color,
                        bg_color,
                        bold,
                        italic,
                        underline: run.underline,
                        strike: run.strike,
                        is_space: true,
                    });
                    continue;
                }

                if !cur_items.is_empty() && cur_w + tw > max_w {
                    finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, false);
                }

                // Character-break overly long single words
                if tw > max_w {
                    let mut chunk = String::new();
                    let mut chunk_w = 0.0f32;
                    for ch in tok.chars() {
                        let cs = ch.to_string();
                        let cw = measure_text_with_fallback(&cs, &font, eff_size, bold, italic);
                        if !chunk.is_empty() && cur_w + chunk_w + cw > max_w {
                            cur_ascent = cur_ascent.max(fm.ascent - baseline_off.min(0.0));
                            cur_descent = cur_descent.max(fm.descent + baseline_off.max(0.0));
                            cur_w += chunk_w;
                            cur_items.push(LineItem::Text {
                                text: std::mem::take(&mut chunk),
                                font: Arc::clone(&font),
                                font_size_pt: eff_size,
                                width_pt: chunk_w,
                                baseline_offset_pt: baseline_off,
                                color,
                                bg_color,
                                bold,
                                italic,
                                underline: run.underline,
                                strike: run.strike,
                                is_space: false,
                            });
                            chunk_w = 0.0;
                            finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, false);
                        }
                        chunk.push(ch);
                        chunk_w += cw;
                    }
                    if !chunk.is_empty() {
                        cur_ascent = cur_ascent.max(fm.ascent - baseline_off.min(0.0));
                        cur_descent = cur_descent.max(fm.descent + baseline_off.max(0.0));
                        cur_w += chunk_w;
                        cur_items.push(LineItem::Text {
                            text: chunk,
                            font: Arc::clone(&font),
                            font_size_pt: eff_size,
                            width_pt: chunk_w,
                            baseline_offset_pt: baseline_off,
                            color,
                            bg_color,
                            bold,
                            italic,
                            underline: run.underline,
                            strike: run.strike,
                            is_space: false,
                        });
                    }
                } else {
                    cur_ascent = cur_ascent.max(fm.ascent - baseline_off.min(0.0));
                    cur_descent = cur_descent.max(fm.descent + baseline_off.max(0.0));
                    cur_w += tw;
                    cur_items.push(LineItem::Text {
                        text: tok,
                        font: Arc::clone(&font),
                        font_size_pt: eff_size,
                        width_pt: tw,
                        baseline_offset_pt: baseline_off,
                        color,
                        bg_color,
                        bold,
                        italic,
                        underline: run.underline,
                        strike: run.strike,
                        is_space: false,
                    });
                }
            }
        }
    }

    if !cur_items.is_empty() {
        finalize_line(&mut lines, &mut cur_items, &mut cur_w, &mut cur_ascent, &mut cur_descent, true);
    }
    Ok(lines)
}

fn draw_layout_line(
    surface: &mut Surface<'_>,
    line: &LayoutLine,
    x_start: f32,
    avail_w: f32,
    top_y: f32,
    align: Option<&str>,
    para_rtl: bool,
) {
    let (is_rtl_line, visual_order) = order_line_items_bidi(&line.items, Some(para_rtl));
    let al = match align {
        Some(a) => a.to_lowercase(),
        None if is_rtl_line => "right".to_string(),
        None => "left".to_string(),
    };
    let extra = (avail_w - line.width_pt).max(0.0);
    let mut x = match al.as_str() {
        "center" => x_start + extra * 0.5,
        "right" => x_start + extra,
        _ => x_start,
    };

    let space_count = if al == "justify" && !line.is_last_in_para {
        line.items
            .iter()
            .filter(|it| matches!(it, LineItem::Text { is_space: true, .. }))
            .count()
    } else {
        0
    };
    let justify_add = if space_count > 0 && extra > 0.5 && extra < avail_w * 0.45 {
        extra / space_count as f32
    } else {
        0.0
    };

    let baseline_y = top_y + line.ascent_pt;

    for (idx, dir) in visual_order {
        let item = &line.items[idx];
        match item {
            LineItem::InlineImage { image, w_pt, h_pt } => {
                draw_image_at(surface, image.clone(), x, baseline_y - *h_pt, *w_pt, *h_pt);
                x += *w_pt;
            }
            LineItem::Text {
                text,
                font,
                font_size_pt,
                width_pt,
                baseline_offset_pt,
                color,
                bg_color,
                bold,
                italic,
                underline,
                strike,
                is_space,
            } => {
                let eff_w = *width_pt + if *is_space { justify_add } else { 0.0 };
                let item_base = baseline_y + *baseline_offset_pt;
                let fm = font_metrics_pt(font, *font_size_pt);
                if let Some(bg) = *bg_color {
                    fill_rect(
                        surface,
                        x,
                        item_base - fm.ascent,
                        eff_w,
                        fm.ascent + fm.descent,
                        bg,
                        1.0,
                    );
                }
                if !is_space || *underline || *strike {
                    draw_text_line_dir(
                        surface,
                        x,
                        item_base,
                        font,
                        *font_size_pt,
                        text,
                        *color,
                        *bold,
                        *italic,
                        dir,
                    );
                }
                if *underline {
                    draw_line(
                        surface,
                        x,
                        item_base + fm.underline_pos,
                        x + eff_w,
                        item_base + fm.underline_pos,
                        *color,
                        fm.underline_thickness,
                    );
                }
                if *strike {
                    draw_line(
                        surface,
                        x,
                        item_base - fm.strike_pos,
                        x + eff_w,
                        item_base - fm.strike_pos,
                        *color,
                        (fm.underline_thickness * 0.95).max(0.5),
                    );
                }
                x += eff_w;
            }
        }
    }
}

fn measure_blocks_height_styled(blocks: &[DocxBlock], avail_w: f32, in_box: bool) -> Result<f32, String> {
    let mut total = 0.0f32;
    for block in blocks {
        match block {
            DocxBlock::PageBreak | DocxBlock::SectionColumns { .. } => {}
            DocxBlock::Paragraph {
                style,
                ordered,
                margin_left_pt,
                margin_top_pt,
                margin_bottom_pt,
                line_height,
                is_divider,
                runs,
                ..
            } => {
                if *is_divider {
                    total += if in_box {
                        6.0
                    } else {
                        8.0 + margin_top_pt.unwrap_or(2.0) + margin_bottom_pt.unwrap_or(2.0)
                    };
                    continue;
                }
                let (def_sz, def_b, def_mt, def_mb) = heading_defaults(*style);
                let li_ind = if ordered.is_some() {
                    if in_box { 14.0 } else { 16.0 }
                } else {
                    0.0
                };
                let indent = margin_left_pt.unwrap_or(0.0) + li_ind;
                let default_lh = if in_box { 1.18 } else { 1.22 };
                let lines = layout_runs(
                    runs,
                    (avail_w - indent).max(if in_box { 16.0 } else { 20.0 }),
                    def_sz,
                    def_b,
                    line_height.unwrap_or(default_lh),
                )?;
                let h = if lines.is_empty() {
                    def_sz * line_height.unwrap_or(if in_box { 0.65 } else { 0.8 })
                } else {
                    lines.iter().map(|l| l.height_pt).sum()
                };
                let mt = margin_top_pt.unwrap_or(if in_box { def_mt * 0.6 } else { def_mt });
                let mb = margin_bottom_pt.unwrap_or(if in_box { def_mb * 0.6 } else { def_mb });
                total += mt + h + mb;
            }
            DocxBlock::Callout { inner_html, .. } => {
                let inner_blocks = parse_html_to_docx_blocks(inner_html);
                let pad_x = if in_box { 14.0 } else { 20.0 };
                let inner_h = measure_blocks_height_styled(&inner_blocks, (avail_w - pad_x).max(16.0), true)?;
                total += inner_h + if in_box { 14.0 } else { 12.0 + 6.0 };
            }
            DocxBlock::Table(tbl) => {
                let col_widths = compute_table_col_widths(tbl, avail_w);
                let grid = build_table_grid(tbl, col_widths.len());
                let row_heights = compute_table_row_heights(&grid, &col_widths)?;
                total += row_heights.iter().sum::<f32>() + if in_box { 4.0 } else { 10.0 };
            }
        }
    }
    Ok(total)
}

#[allow(dead_code)]
fn measure_blocks_height(blocks: &[DocxBlock], avail_w: f32) -> Result<f32, String> {
    measure_blocks_height_styled(blocks, avail_w, false)
}

#[derive(Clone)]
struct PlacedCell {
    cell: DocxCell,
    row: usize,
    col: usize,
    colspan: usize,
    rowspan: usize,
}

fn build_table_grid(tbl: &DocxTableData, num_cols: usize) -> Vec<Vec<Option<PlacedCell>>> {
    let nrows = tbl.rows.len();
    let mut grid: Vec<Vec<Option<PlacedCell>>> = vec![vec![None; num_cols]; nrows];
    let mut occupied: Vec<Vec<bool>> = vec![vec![false; num_cols]; nrows];

    for (ri, row) in tbl.rows.iter().enumerate() {
        let mut ci = 0usize;
        for cell in row {
            while ci < num_cols && occupied[ri][ci] {
                ci += 1;
            }
            if ci >= num_cols {
                break;
            }
            let cspan = cell.colspan.max(1).min(num_cols - ci);
            let rspan = cell.rowspan.max(1).min(nrows - ri);
            for rr in ri..(ri + rspan) {
                for cc in ci..(ci + cspan) {
                    occupied[rr][cc] = true;
                }
            }
            grid[ri][ci] = Some(PlacedCell {
                cell: cell.clone(),
                row: ri,
                col: ci,
                colspan: cspan,
                rowspan: rspan,
            });
            ci += cspan;
        }
    }
    grid
}

fn compute_table_col_widths(tbl: &DocxTableData, avail_w: f32) -> Vec<f32> {
    let max_cols = tbl
        .rows
        .iter()
        .map(|r| r.iter().map(|c| c.colspan.max(1)).sum::<usize>())
        .max()
        .unwrap_or(1)
        .max(1);

    if tbl.col_widths_pct.len() == max_cols {
        let sum: f32 = tbl.col_widths_pct.iter().map(|p| p.max(1.0)).sum();
        if sum > 0.0 {
            return tbl
                .col_widths_pct
                .iter()
                .map(|p| (p.max(1.0) / sum) * avail_w)
                .collect();
        }
    }
    vec![avail_w / max_cols as f32; max_cols]
}

fn measure_cell_height(cell: &DocxCell, cell_w: f32) -> Result<f32, String> {
    let pad_x = 6.0;
    let pad_y = 4.0;
    let inner_w = (cell_w - pad_x * 2.0).max(16.0);
    let content_h = if let Some(ref html) = cell.inner_html {
        let blocks = parse_html_to_docx_blocks(html);
        measure_blocks_height_styled(&blocks, inner_w, true)?
    } else {
        let lines = layout_runs(&cell.runs, inner_w, 9.5, cell.is_header, 1.18)?;
        if lines.is_empty() {
            11.0
        } else {
            lines.iter().map(|l| l.height_pt).sum()
        }
    };
    Ok((content_h + pad_y * 2.0).max(18.0))
}

fn compute_table_row_heights(
    grid: &[Vec<Option<PlacedCell>>],
    col_widths: &[f32],
) -> Result<Vec<f32>, String> {
    let nrows = grid.len();
    let mut row_heights = vec![18.0f32; nrows];

    // Single-row cells first
    for ri in 0..nrows {
        for pc in grid[ri].iter().flatten() {
            if pc.rowspan == 1 {
                let cw: f32 = col_widths[pc.col..(pc.col + pc.colspan)].iter().sum();
                let ch = measure_cell_height(&pc.cell, cw)?;
                if ch > row_heights[ri] {
                    row_heights[ri] = ch;
                }
            }
        }
    }

    // Multi-row cells
    for ri in 0..nrows {
        for pc in grid[ri].iter().flatten() {
            if pc.rowspan > 1 {
                let cw: f32 = col_widths[pc.col..(pc.col + pc.colspan)].iter().sum();
                let ch = measure_cell_height(&pc.cell, cw)?;
                let existing: f32 = row_heights[ri..(ri + pc.rowspan)].iter().sum();
                if ch > existing {
                    let add = (ch - existing) / pc.rowspan as f32;
                    for rh in &mut row_heights[ri..(ri + pc.rowspan)] {
                        *rh += add;
                    }
                }
            }
        }
    }

    Ok(row_heights)
}

fn draw_header_footer(
    surface: &mut Surface<'_>,
    page_w: f32,
    page_h: f32,
    margin_l: f32,
    margin_r: f32,
    header_text: Option<&str>,
    footer_text: Option<&str>,
    page_num: usize,
) {
    let Ok(font) = resolve_font(Some("Arial"), false, false) else {
        return;
    };
    let gray = (100, 116, 139);
    let avail_w = (page_w - margin_l - margin_r).max(60.0);
    let page_str = page_num.to_string();

    if let Some(ht) = header_text {
        let trimmed = ht.trim();
        if !trimmed.is_empty() {
            let resolved = trimmed.replace("{PAGE}", &page_str);
            draw_text_line(surface, margin_l, 24.0, &font, 8.5, &resolved, gray, false, false);
            draw_line(surface, margin_l, 29.0, margin_l + avail_w, 29.0, (226, 232, 240), 0.5);
        }
    }
    if let Some(ft) = footer_text {
        let trimmed = ft.trim();
        if !trimmed.is_empty() {
            let resolved = trimmed.replace("{PAGE}", &page_str);
            let y = page_h - 18.0;
            draw_line(surface, margin_l, y - 9.0, margin_l + avail_w, y - 9.0, (226, 232, 240), 0.5);
            draw_text_line(surface, margin_l, y, &font, 8.5, &resolved, gray, false, false);
        }
    }
}

struct RichTextRenderer {
    doc: Document,
    page_w: f32,
    page_h: f32,
    margin_l: f32,
    margin_r: f32,
    margin_t: f32,
    margin_b: f32,
    header_text: Option<String>,
    footer_text: Option<String>,
    ordered_counter: usize,
}

impl RichTextRenderer {
    fn new(
        page_meta: Option<&PageLayoutMeta>,
        header_text: Option<String>,
        footer_text: Option<String>,
        pdfa_2b: bool,
        title: Option<&str>,
    ) -> Result<Self, String> {
        let default_meta = PageLayoutMeta::default();
        let meta = page_meta.unwrap_or(&default_meta);
        let page_w = if meta.width_pt > 100.0 { meta.width_pt } else { A4_W_PT };
        let page_h = if meta.height_pt > 100.0 { meta.height_pt } else { A4_H_PT };
        let margin_l = meta.margin_left_pt.clamp(14.0, page_w * 0.35);
        let margin_r = meta.margin_right_pt.clamp(14.0, page_w * 0.35);
        let margin_t = meta.margin_top_pt.clamp(14.0, page_h * 0.3);
        let margin_b = meta.margin_bottom_pt.clamp(14.0, page_h * 0.3);
        let doc = make_document(pdfa_2b, title)?;
        Ok(Self {
            doc,
            page_w,
            page_h,
            margin_l,
            margin_r,
            margin_t,
            margin_b,
            header_text,
            footer_text,
            ordered_counter: 0,
        })
    }

    fn content_w(&self) -> f32 {
        (self.page_w - self.margin_l - self.margin_r).max(60.0)
    }

    fn bottom_limit(&self) -> f32 {
        self.page_h - self.margin_b
    }

    fn render_blocks(&mut self, blocks: &[DocxBlock]) -> Result<Vec<u8>, String> {
        let content_w = self.content_w();
        let bottom_limit = self.bottom_limit();
        let content_x = self.margin_l;
        let settings = PageSettings::from_wh(self.page_w, self.page_h)
            .ok_or_else(|| "Invalid page dimensions".to_string())?;

        // Build per-page drawing commands by tracking cursor, columns & active floats explicitly
        let mut page_num: usize = 1;
        let mut page = self.doc.start_page_with(settings.clone());
        let mut surface = page.surface();
        draw_header_footer(
            &mut surface,
            self.page_w,
            self.page_h,
            self.margin_l,
            self.margin_r,
            self.header_text.as_deref(),
            self.footer_text.as_deref(),
            page_num,
        );
        let mut cursor_y = self.margin_t;
        let mut col_count: usize = 1;
        let mut col_gap_pt: f32 = 36.0;
        let mut cur_col: usize = 0;
        let mut section_start_y = self.margin_t;
        let mut section_max_y = self.margin_t;
        let mut active_float: Option<(f32, &'static str, f32)> = None; // (end_y, "left"|"right", reserved_w)

        macro_rules! new_page {
            () => {{
                surface.finish();
                page.finish();
                page_num += 1;
                page = self.doc.start_page_with(settings.clone());
                surface = page.surface();
                draw_header_footer(
                    &mut surface,
                    self.page_w,
                    self.page_h,
                    self.margin_l,
                    self.margin_r,
                    self.header_text.as_deref(),
                    self.footer_text.as_deref(),
                    page_num,
                );
                cursor_y = self.margin_t;
                cur_col = 0;
                section_start_y = self.margin_t;
                section_max_y = self.margin_t;
                active_float = None;
            }};
        }

        macro_rules! advance_col_or_page {
            () => {{
                section_max_y = section_max_y.max(cursor_y);
                if cur_col + 1 < col_count {
                    cur_col += 1;
                    cursor_y = section_start_y;
                    active_float = None;
                } else {
                    new_page!();
                }
            }};
        }

        for (bi, block) in blocks.iter().enumerate() {
            if let Some((end_y, _, _)) = active_float {
                if cursor_y >= end_y {
                    active_float = None;
                }
            }
            let col_w = ((content_w - col_gap_pt * col_count.saturating_sub(1) as f32) / col_count as f32).max(60.0);
            let col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);

            match block {
                DocxBlock::SectionColumns {
                    count,
                    gap_pt,
                    continuous,
                } => {
                    self.ordered_counter = 0;
                    let target_cols = (*count).clamp(1, 3);
                    let target_gap = (*gap_pt).clamp(8.0, 72.0);
                    if !*continuous {
                        if cursor_y > self.margin_t + 1.0 || cur_col > 0 {
                            new_page!();
                        }
                    } else {
                        cursor_y = section_max_y.max(cursor_y);
                        cur_col = 0;
                        section_start_y = cursor_y;
                        section_max_y = cursor_y;
                        active_float = None;
                    }
                    col_count = target_cols;
                    col_gap_pt = target_gap;
                }
                DocxBlock::PageBreak => {
                    self.ordered_counter = 0;
                    new_page!();
                }
                DocxBlock::Paragraph {
                    style,
                    ordered,
                    align,
                    bg_color,
                    margin_left_pt,
                    margin_top_pt,
                    margin_bottom_pt,
                    line_height,
                    is_divider,
                    keep_next,
                    keep_lines,
                    runs,
                } => {
                    if *ordered == Some(true) {
                        self.ordered_counter += 1;
                    } else {
                        self.ordered_counter = 0;
                    }

                    if *is_divider {
                        let mt = margin_top_pt.unwrap_or(4.0);
                        let mb = margin_bottom_pt.unwrap_or(4.0);
                        if cursor_y + mt + 4.0 + mb > bottom_limit && cursor_y > section_start_y + 1.0 {
                            advance_col_or_page!();
                        }
                        cursor_y += mt + 2.0;
                        draw_line(&mut surface, col_x, cursor_y, col_x + col_w, cursor_y, (203, 213, 225), 0.8);
                        cursor_y += 2.0 + mb;
                        continue;
                    }

                    // Handle standalone anchored floating or centered image paragraphs.
                    if runs.len() == 1 {
                        if let (Some(ref url), Some(ref img_fl)) = (&runs[0].image_data_url, &runs[0].image_float) {
                            if let Some(bytes) = decode_data_url(url) {
                                if let Ok((img, px_w, px_h)) = decode_krilla_image(&bytes) {
                                    let aspect = if px_w > 0 { px_h as f32 / px_w as f32 } else { 0.75 };
                                    let mut draw_w = runs[0].image_w_pt.unwrap_or(px_w as f32 * 0.75).clamp(24.0, col_w);
                                    let mut draw_h = runs[0].image_h_pt.unwrap_or(draw_w * aspect).max(16.0);
                                    let max_w = if img_fl == "center" { col_w } else { col_w * 0.68 };
                                    if draw_w > max_w {
                                        let s = max_w / draw_w;
                                        draw_w *= s;
                                        draw_h *= s;
                                    }
                                    let max_h = (bottom_limit - self.margin_t).max(80.0);
                                    if draw_h > max_h {
                                        let s = max_h / draw_h;
                                        draw_w *= s;
                                        draw_h *= s;
                                    }
                                    if cursor_y + draw_h > bottom_limit && cursor_y > section_start_y + 1.0 {
                                        advance_col_or_page!();
                                    }
                                    let draw_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                                    if img_fl == "center" {
                                        let ix = draw_col_x + (col_w - draw_w) * 0.5;
                                        draw_image_at(&mut surface, img, ix, cursor_y, draw_w, draw_h);
                                        cursor_y += draw_h + 6.0;
                                    } else {
                                        let side: &'static str = if img_fl == "right" { "right" } else { "left" };
                                        let ix = if side == "right" {
                                            draw_col_x + col_w - draw_w
                                        } else {
                                            draw_col_x
                                        };
                                        draw_image_at(&mut surface, img, ix, cursor_y, draw_w, draw_h);
                                        active_float = Some((cursor_y + draw_h + 6.0, side, draw_w + 10.0));
                                    }
                                    continue;
                                }
                            }
                        }
                    }

                    let (eff_x, eff_w) = match active_float {
                        Some((end_y, "left", rw)) if cursor_y < end_y => (col_x + rw, (col_w - rw).max(60.0)),
                        Some((end_y, "right", rw)) if cursor_y < end_y => (col_x, (col_w - rw).max(60.0)),
                        _ => (col_x, col_w),
                    };

                    let (def_sz, def_b, def_mt, def_mb) = heading_defaults(*style);
                    let mt = margin_top_pt.unwrap_or(def_mt);
                    let mb = margin_bottom_pt.unwrap_or(def_mb);
                    let extra_ml = margin_left_pt.unwrap_or(0.0);
                    let list_indent = if ordered.is_some() { 16.0 } else { 0.0 };
                    let p_w = (eff_w - extra_ml - list_indent).max(30.0);
                    let mut lines = layout_runs(runs, p_w, def_sz, def_b, line_height.unwrap_or(1.22))?;

                    let total_lines_h: f32 = lines.iter().map(|l| l.height_pt).sum();
                    let col_full_h = (bottom_limit - self.margin_t).max(60.0);
                    let need_keep_next = *keep_next || matches!(*style, Some("Heading1" | "Heading2" | "Heading3"));
                    let mut moved_to_new_col = false;

                    if !lines.is_empty() && cursor_y > section_start_y + 1.0 {
                        let min_next_h = if need_keep_next {
                            match blocks.get(bi + 1) {
                                Some(DocxBlock::Paragraph {
                                    style: ns,
                                    line_height: nlh,
                                    runs: nruns,
                                    ..
                                }) => {
                                    let (nsz, nb, _, _) = heading_defaults(*ns);
                                    layout_runs(nruns, col_w, nsz, nb, nlh.unwrap_or(1.22))
                                        .map(|nl| nl.iter().take(2).map(|l| l.height_pt).sum::<f32>())
                                        .unwrap_or(nsz * 2.4)
                                        .min(96.0)
                                }
                                Some(DocxBlock::Table(nt)) if !nt.rows.is_empty() => {
                                    let ncw = compute_table_col_widths(nt, col_w);
                                    let ng = build_table_grid(nt, ncw.len());
                                    compute_table_row_heights(&ng, &ncw)
                                        .map(|rhs| rhs.iter().take(2).sum::<f32>())
                                        .unwrap_or(32.0)
                                        .min(96.0)
                                }
                                Some(DocxBlock::Callout { .. }) => 48.0,
                                _ => 0.0,
                            }
                        } else {
                            0.0
                        };

                        let keep_block_h = mt + total_lines_h + mb + min_next_h;
                        let only_one_line_fits = lines.len() >= 2
                            && cursor_y + mt + lines[0].height_pt <= bottom_limit
                            && cursor_y + mt + lines[0].height_pt + lines[1].height_pt > bottom_limit;

                        if ((*keep_lines || need_keep_next) && keep_block_h <= col_full_h && cursor_y + keep_block_h > bottom_limit)
                            || only_one_line_fits
                        {
                            advance_col_or_page!();
                            moved_to_new_col = true;
                        }
                    }

                    let (mut draw_base_x, mut draw_base_w) = if moved_to_new_col {
                        let nx = content_x + cur_col as f32 * (col_w + col_gap_pt);
                        lines = layout_runs(runs, (col_w - extra_ml - list_indent).max(30.0), def_sz, def_b, line_height.unwrap_or(1.22))?;
                        (nx, col_w)
                    } else {
                        (eff_x, eff_w)
                    };
                    let mut p_x = draw_base_x + extra_ml + list_indent;
                    let mut p_w = (draw_base_w - extra_ml - list_indent).max(30.0);

                    cursor_y += mt;
                    if lines.is_empty() {
                        let empty_h = def_sz * line_height.unwrap_or(0.8);
                        if cursor_y + empty_h > bottom_limit && cursor_y > section_start_y + 1.0 {
                            advance_col_or_page!();
                        }
                        cursor_y += empty_h + mb;
                        continue;
                    }

                    let para_rtl = paragraph_is_rtl(&lines);
                    let bg_rgb = bg_color.as_deref().and_then(parse_hex_rgb);
                    for (li, line) in lines.iter().enumerate() {
                        let widow_risk = lines.len() >= 3
                            && li + 2 == lines.len()
                            && cursor_y + line.height_pt + lines[li + 1].height_pt > bottom_limit;
                        if (cursor_y + line.height_pt > bottom_limit || widow_risk)
                            && cursor_y > section_start_y + 1.0
                        {
                            advance_col_or_page!();
                            draw_base_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                            draw_base_w = col_w;
                            p_x = draw_base_x + extra_ml + list_indent;
                            p_w = (draw_base_w - extra_ml - list_indent).max(30.0);
                        }
                        if let Some(bg) = bg_rgb {
                            fill_rect(&mut surface, draw_base_x + extra_ml, cursor_y, draw_base_w - extra_ml, line.height_pt, bg, 1.0);
                        }
                        if li == 0 {
                            if let Some(is_ord) = *ordered {
                                if let Ok(bf) = resolve_font(Some("Arial"), false, false) {
                                    let marker = if is_ord {
                                        format!("{}.", self.ordered_counter)
                                    } else {
                                        "•".to_string()
                                    };
                                    draw_text_line(
                                        &mut surface,
                                        draw_base_x + extra_ml + 2.0,
                                        cursor_y + line.ascent_pt,
                                        &bf,
                                        def_sz,
                                        &marker,
                                        (51, 65, 85),
                                        false,
                                        false,
                                    );
                                }
                            }
                        }
                        draw_layout_line(&mut surface, line, p_x, p_w, cursor_y, align.as_deref(), para_rtl);
                        cursor_y += line.height_pt;
                    }
                    cursor_y += mb;
                }
                DocxBlock::Callout {
                    bg_color,
                    border_color,
                    border_width_pt,
                    border_dashed,
                    inner_html,
                } => {
                    self.ordered_counter = 0;
                    let inner_blocks = parse_html_to_docx_blocks(inner_html);
                    let pad_x = 10.0;
                    let pad_y = 6.0;
                    let inner_w = (col_w - pad_x * 2.0).max(30.0);
                    let inner_h = measure_blocks_height_styled(&inner_blocks, inner_w, true)?.max(12.0);
                    let box_h = inner_h + pad_y * 2.0;

                    if cursor_y + box_h > bottom_limit && cursor_y > section_start_y + 1.0 && box_h < (bottom_limit - self.margin_t) {
                        advance_col_or_page!();
                    }
                    let draw_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);

                    let fill_rgb = bg_color.as_deref().and_then(parse_hex_rgb);
                    let stroke_rgb = border_color.as_deref().and_then(parse_hex_rgb);
                    fill_rounded_rect_styled(
                        &mut surface,
                        draw_col_x,
                        cursor_y,
                        col_w,
                        box_h,
                        4.0,
                        fill_rgb,
                        stroke_rgb,
                        *border_width_pt,
                        *border_dashed,
                    );
                    render_blocks_in_box(
                        &mut surface,
                        &inner_blocks,
                        draw_col_x + pad_x,
                        cursor_y + pad_y,
                        inner_w,
                    )?;
                    cursor_y += box_h + 6.0;
                }
                DocxBlock::Table(tbl) => {
                    self.ordered_counter = 0;
                    if tbl.rows.is_empty() {
                        continue;
                    }
                    let eff_tbl_w = tbl
                        .width_pct
                        .map(|wp| (col_w * (wp / 100.0)).clamp(72.0, col_w))
                        .unwrap_or(col_w);
                    let col_widths = compute_table_col_widths(tbl, eff_tbl_w);
                    let grid = build_table_grid(tbl, col_widths.len());
                    let row_heights = compute_table_row_heights(&grid, &col_widths)?;
                    let border_rgb = parse_hex_rgb(&tbl.border_color).unwrap_or((203, 213, 225));
                    let bstyle = tbl.border_style.as_str();
                    let total_tbl_h: f32 = row_heights.iter().sum();

                    // Floating narrow table: draw anchored to left/right and wrap following text beside it.
                    if let Some(ref fside) = tbl.float_side {
                        if eff_tbl_w <= col_w * 0.68 {
                            if cursor_y + total_tbl_h > bottom_limit && cursor_y > section_start_y + 1.0 && total_tbl_h < (bottom_limit - self.margin_t) {
                                advance_col_or_page!();
                                let _ = active_float;
                            }
                            let draw_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                            let side: &'static str = if fside == "right" { "right" } else { "left" };
                            let tx = if side == "right" {
                                draw_col_x + col_w - eff_tbl_w
                            } else {
                                draw_col_x
                            };
                            let mut ty = cursor_y;
                            for ri in 0..grid.len() {
                                draw_table_row(
                                    &mut surface,
                                    &grid[ri],
                                    &col_widths,
                                    &row_heights,
                                    ri,
                                    tx,
                                    ty,
                                    bstyle,
                                    border_rgb,
                                )?;
                                ty += row_heights[ri];
                            }
                            if bstyle == "horizontal" {
                                draw_line(&mut surface, tx, ty, tx + eff_tbl_w, ty, border_rgb, 0.7);
                            }
                            active_float = Some((ty + 6.0, side, eff_tbl_w + 10.0));
                            continue;
                        }
                    }

                    // Non-floating table clears any active float so it never overlaps it.
                    if let Some((end_y, _, _)) = active_float.take() {
                        cursor_y = cursor_y.max(end_y);
                    }
                    let tx = match tbl.align.as_deref() {
                        Some("right") => col_x + col_w - eff_tbl_w,
                        Some("center") => col_x + (col_w - eff_tbl_w) * 0.5,
                        _ => col_x,
                    };

                    // Identify leading header rows to repeat on pagination
                    let header_row_count = tbl
                        .rows
                        .iter()
                        .take_while(|r| !r.is_empty() && r.iter().all(|c| c.is_header))
                        .count();

                    cursor_y += 3.0;
                    for ri in 0..grid.len() {
                        let rh = row_heights[ri];
                        if cursor_y + rh > bottom_limit && cursor_y > section_start_y + 1.0 {
                            advance_col_or_page!();
                            let n_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                            let n_tx = match tbl.align.as_deref() {
                                Some("right") => n_col_x + col_w - eff_tbl_w,
                                Some("center") => n_col_x + (col_w - eff_tbl_w) * 0.5,
                                _ => n_col_x,
                            };
                            if ri >= header_row_count {
                                for hri in 0..header_row_count {
                                    let hrh = row_heights[hri];
                                    draw_table_row(
                                        &mut surface,
                                        &grid[hri],
                                        &col_widths,
                                        &row_heights,
                                        hri,
                                        n_tx,
                                        cursor_y,
                                        bstyle,
                                        border_rgb,
                                    )?;
                                    cursor_y += hrh;
                                }
                            }
                        }

                        let cur_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                        let cur_tx = if cur_col_x == col_x {
                            tx
                        } else {
                            match tbl.align.as_deref() {
                                Some("right") => cur_col_x + col_w - eff_tbl_w,
                                Some("center") => cur_col_x + (col_w - eff_tbl_w) * 0.5,
                                _ => cur_col_x,
                            }
                        };
                        draw_table_row(
                            &mut surface,
                            &grid[ri],
                            &col_widths,
                            &row_heights,
                            ri,
                            cur_tx,
                            cursor_y,
                            bstyle,
                            border_rgb,
                        )?;
                        cursor_y += rh;
                    }
                    if bstyle == "horizontal" {
                        let cur_col_x = content_x + cur_col as f32 * (col_w + col_gap_pt);
                        let cur_tx = match tbl.align.as_deref() {
                            Some("right") => cur_col_x + col_w - eff_tbl_w,
                            Some("center") => cur_col_x + (col_w - eff_tbl_w) * 0.5,
                            _ => cur_col_x,
                        };
                        draw_line(&mut surface, cur_tx, cursor_y, cur_tx + eff_tbl_w, cursor_y, border_rgb, 0.7);
                    }
                    cursor_y += 6.0;
                }
            }
        }

        surface.finish();
        page.finish();
        finish_document(std::mem::replace(&mut self.doc, Document::new()))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_table_row(
    surface: &mut Surface<'_>,
    row_cells: &[Option<PlacedCell>],
    col_widths: &[f32],
    row_heights: &[f32],
    ri: usize,
    table_x: f32,
    row_y: f32,
    border_style: &str,
    border_rgb: (u8, u8, u8),
) -> Result<(), String> {
    let mut x = table_x;
    for (ci, col_w) in col_widths.iter().enumerate() {
        if let Some(Some(pc)) = row_cells.get(ci) {
            let cw: f32 = col_widths[pc.col..(pc.col + pc.colspan)].iter().sum();
            let ch: f32 = row_heights[pc.row..(pc.row + pc.rowspan)].iter().sum();

            let fill_rgb = pc
                .cell
                .bg_color
                .as_deref()
                .and_then(parse_hex_rgb)
                .or_else(|| if pc.cell.is_header { Some((241, 245, 249)) } else { None });
            if let Some(bg) = fill_rgb {
                fill_rect(surface, x, row_y, cw, ch, bg, 1.0);
            }

            let pad_x = 6.0;
            let pad_y = 4.0;
            let inner_w = (cw - pad_x * 2.0).max(16.0);
            if let Some(ref html) = pc.cell.inner_html {
                let inner_blocks = parse_html_to_docx_blocks(html);
                render_blocks_in_box(surface, &inner_blocks, x + pad_x, row_y + pad_y, inner_w)?;
            } else {
                let lines = layout_runs(&pc.cell.runs, inner_w, 9.5, pc.cell.is_header, 1.18)?;
                let para_rtl = paragraph_is_rtl(&lines);
                let mut cy = row_y + pad_y;
                for line in &lines {
                    draw_layout_line(surface, line, x + pad_x, inner_w, cy, pc.cell.align.as_deref(), para_rtl);
                    cy += line.height_pt;
                }
            }

            match border_style {
                "grid" => stroke_rect(surface, x, row_y, cw, ch, border_rgb, 0.55),
                "horizontal" => {
                    if ri == 0 {
                        draw_line(surface, x, row_y, x + cw, row_y, border_rgb, 0.7);
                    }
                    draw_line(surface, x, row_y + ch, x + cw, row_y + ch, border_rgb, 0.55);
                }
                _ => {}
            }
        }
        x += *col_w;
    }
    Ok(())
}

fn render_blocks_in_box(
    surface: &mut Surface<'_>,
    blocks: &[DocxBlock],
    x: f32,
    start_y: f32,
    avail_w: f32,
) -> Result<f32, String> {
    let mut y = start_y;
    let mut ord_counter = 0usize;

    for block in blocks {
        match block {
            DocxBlock::PageBreak | DocxBlock::SectionColumns { .. } => {}
            DocxBlock::Paragraph {
                style,
                ordered,
                align,
                bg_color,
                margin_left_pt,
                margin_top_pt,
                margin_bottom_pt,
                line_height,
                is_divider,
                runs,
                ..
            } => {
                if *ordered == Some(true) {
                    ord_counter += 1;
                } else {
                    ord_counter = 0;
                }
                if *is_divider {
                    y += 3.0;
                    draw_line(surface, x, y, x + avail_w, y, (203, 213, 225), 0.7);
                    y += 3.0;
                    continue;
                }
                let (def_sz, def_b, def_mt, def_mb) = heading_defaults(*style);
                let ml = margin_left_pt.unwrap_or(0.0);
                let li_ind = if ordered.is_some() { 14.0 } else { 0.0 };
                let lines = layout_runs(runs, (avail_w - ml - li_ind).max(16.0), def_sz, def_b, line_height.unwrap_or(1.18))?;
                y += margin_top_pt.unwrap_or(def_mt * 0.6);
                let para_rtl = paragraph_is_rtl(&lines);
                let bg_rgb = bg_color.as_deref().and_then(parse_hex_rgb);
                for (li, line) in lines.iter().enumerate() {
                    if let Some(bg) = bg_rgb {
                        fill_rect(surface, x + ml, y, avail_w - ml, line.height_pt, bg, 1.0);
                    }
                    if li == 0 {
                        if let Some(is_ord) = *ordered {
                            if let Ok(bf) = resolve_font(Some("Arial"), false, false) {
                                let marker = if is_ord { format!("{ord_counter}.") } else { "•".to_string() };
                                draw_text_line(surface, x + ml, y + line.ascent_pt, &bf, def_sz, &marker, (51, 65, 85), false, false);
                            }
                        }
                    }
                    draw_layout_line(surface, line, x + ml + li_ind, (avail_w - ml - li_ind).max(16.0), y, align.as_deref(), para_rtl);
                    y += line.height_pt;
                }
                if lines.is_empty() {
                    y += def_sz * line_height.unwrap_or(0.65);
                }
                y += margin_bottom_pt.unwrap_or(def_mb * 0.6);
            }
            DocxBlock::Callout { bg_color, border_color, border_width_pt, border_dashed, inner_html } => {
                let inner_blocks = parse_html_to_docx_blocks(inner_html);
                let inner_w = (avail_w - 14.0).max(16.0);
                let ih = measure_blocks_height_styled(&inner_blocks, inner_w, true)?;
                fill_rounded_rect_styled(
                    surface,
                    x,
                    y,
                    avail_w,
                    ih + 10.0,
                    3.0,
                    bg_color.as_deref().and_then(parse_hex_rgb),
                    border_color.as_deref().and_then(parse_hex_rgb),
                    *border_width_pt,
                    *border_dashed,
                );
                render_blocks_in_box(surface, &inner_blocks, x + 7.0, y + 5.0, inner_w)?;
                y += ih + 14.0;
            }
            DocxBlock::Table(tbl) => {
                if !tbl.rows.is_empty() {
                    let cw = compute_table_col_widths(tbl, avail_w);
                    let grid = build_table_grid(tbl, cw.len());
                    let rhs = compute_table_row_heights(&grid, &cw)?;
                    let brgb = parse_hex_rgb(&tbl.border_color).unwrap_or((203, 213, 225));
                    for ri in 0..grid.len() {
                        draw_table_row(surface, &grid[ri], &cw, &rhs, ri, x, y, &tbl.border_style, brgb)?;
                        y += rhs[ri];
                    }
                    y += 4.0;
                }
            }
        }
    }
    Ok(y)
}

fn extract_docx_header_footer_slice(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return (None, None);
    };
    let read_plain = |zip: &mut ZipArchive<Cursor<&[u8]>>, name: &str| -> Option<String> {
        let mut xml = String::new();
        zip.by_name(name).ok()?.read_to_string(&mut xml).ok()?;
        let mut reader = XmlReader::from_str(&xml);
        let mut buf = Vec::new();
        let mut out = String::new();
        let mut in_t = false;
        let mut in_instr = false;
        let mut in_field_result = false;
        let mut instr_buf = String::new();
        let mut field_is_page = false;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let name = e.name();
                    let ln = local_name(name.as_ref());
                    match ln {
                        b"t" => in_t = true,
                        b"instrText" => {
                            in_instr = true;
                            instr_buf.clear();
                        }
                        b"fldSimple" => {
                            if let Some(instr) = attr_value_by_local(&e, b"instr") {
                                let up = instr.to_ascii_uppercase();
                                if up.contains("PAGE") && !up.contains("NUMPAGES") {
                                    out.push_str("{PAGE}");
                                    in_field_result = true;
                                }
                            }
                        }
                        b"fldChar" => {
                            let ft = attr_value_by_local(&e, b"fldCharType")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            match ft.as_str() {
                                "begin" => {
                                    field_is_page = false;
                                    in_field_result = false;
                                }
                                "separate" => {
                                    if field_is_page {
                                        out.push_str("{PAGE}");
                                        in_field_result = true;
                                    }
                                }
                                "end" => {
                                    field_is_page = false;
                                    in_field_result = false;
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => {
                    let name = e.name();
                    let ln = local_name(name.as_ref());
                    if ln == b"fldChar" {
                        let ft = attr_value_by_local(&e, b"fldCharType")
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        match ft.as_str() {
                            "begin" => {
                                field_is_page = false;
                                in_field_result = false;
                            }
                            "separate" => {
                                if field_is_page {
                                    out.push_str("{PAGE}");
                                    in_field_result = true;
                                }
                            }
                            "end" => {
                                field_is_page = false;
                                in_field_result = false;
                            }
                            _ => {}
                        }
                    } else if ln == b"fldSimple" {
                        if let Some(instr) = attr_value_by_local(&e, b"instr") {
                            let up = instr.to_ascii_uppercase();
                            if up.contains("PAGE") && !up.contains("NUMPAGES") {
                                out.push_str("{PAGE}");
                            }
                        }
                    }
                }
                Ok(Event::End(e)) => {
                    let name = e.name();
                    let ln = local_name(name.as_ref());
                    match ln {
                        b"t" => in_t = false,
                        b"instrText" => {
                            in_instr = false;
                            let up = instr_buf.to_ascii_uppercase();
                            if up.contains("PAGE") && !up.contains("NUMPAGES") {
                                field_is_page = true;
                            }
                        }
                        b"fldSimple" => in_field_result = false,
                        b"p" => {
                            if !out.ends_with(' ') && !out.is_empty() {
                                out.push(' ');
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Text(e)) => {
                    if in_instr {
                        if let Ok(t) = e.unescape() {
                            instr_buf.push_str(&t);
                        }
                    } else if in_t && !in_field_result {
                        if let Ok(t) = e.unescape() {
                            out.push_str(&t);
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        let trimmed = out.trim().to_string();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    };
    let hdr = read_plain(&mut zip, "word/header1.xml");
    let ftr = read_plain(&mut zip, "word/footer1.xml");
    (hdr, ftr)
}

// ---------------------------------------------------------------------------
// Spreadsheet Renderer (XLSX / XLS / ODS / CSV)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct XlsxSheetLayout {
    origin_row: usize,
    origin_col: usize,
    col_widths_chars: HashMap<usize, f32>,
    merges: Vec<(usize, usize, usize, usize)>, // (r0, c0, r1, c1) relative to origin
}

fn parse_xlsx_cell_ref(cell: &str) -> Option<(usize, usize)> {
    let mut col: usize = 0;
    let mut saw_col = false;
    let mut row_digits = String::new();
    for ch in cell.trim().chars() {
        if ch.is_ascii_alphabetic() && row_digits.is_empty() {
            saw_col = true;
            col = col * 26 + ((ch.to_ascii_uppercase() as usize) - (b'A' as usize) + 1);
        } else if ch.is_ascii_digit() {
            row_digits.push(ch);
        }
    }
    if !saw_col || row_digits.is_empty() {
        return None;
    }
    let row = row_digits.parse::<usize>().ok()?;
    Some((row.checked_sub(1)?, col.checked_sub(1)?))
}

fn parse_xlsx_sheet_layouts(bytes: &[u8], origins: &[(usize, usize)]) -> Vec<XlsxSheetLayout> {
    let Ok(mut zip) = ZipArchive::new(Cursor::new(bytes)) else {
        return Vec::new();
    };
    let wb_xml = match read_zip_string(&mut zip, "xl/workbook.xml") {
        Some(s) => s,
        None => return Vec::new(),
    };
    let rels_map = read_zip_string(&mut zip, "xl/_rels/workbook.xml.rels")
        .map(|s| parse_pptx_rels_map(&s))
        .unwrap_or_default();

    let mut sheet_paths = Vec::new();
    let mut reader = XmlReader::from_str(&wb_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local_name(e.name().as_ref()) == b"sheet" => {
                if let Some(rid) = attr_value_by_local(&e, b"id") {
                    if let Some(target) = rels_map.get(&rid) {
                        sheet_paths.push(resolve_pptx_zip_path("xl/workbook.xml", target));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let mut layouts = Vec::with_capacity(sheet_paths.len());
    for (idx, sp) in sheet_paths.into_iter().enumerate() {
        let (orig_r, orig_c) = origins.get(idx).copied().unwrap_or((0, 0));
        let mut layout = XlsxSheetLayout {
            origin_row: orig_r,
            origin_col: orig_c,
            ..Default::default()
        };
        if let Some(sxml) = read_zip_string(&mut zip, &sp) {
            let mut sr = XmlReader::from_str(&sxml);
            let mut sbuf = Vec::new();
            loop {
                match sr.read_event_into(&mut sbuf) {
                    Ok(Event::Empty(e)) | Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                        b"col" => {
                            if let (Some(min_c), Some(max_c), Some(w)) = (
                                attr_value_by_local(&e, b"min").and_then(|v| v.parse::<usize>().ok()),
                                attr_value_by_local(&e, b"max").and_then(|v| v.parse::<usize>().ok()),
                                attr_value_by_local(&e, b"width").and_then(|v| v.parse::<f32>().ok()),
                            ) {
                                if w > 0.5 && min_c >= 1 && max_c >= min_c && max_c - min_c <= 512 {
                                    for c1 in min_c..=max_c {
                                        let c0 = c1 - 1;
                                        if c0 >= layout.origin_col {
                                            layout.col_widths_chars.insert(c0 - layout.origin_col, w);
                                        }
                                    }
                                }
                            }
                        }
                        b"mergeCell" => {
                            if let Some(rstr) = attr_value_by_local(&e, b"ref") {
                                if let Some((a, b)) = rstr.split_once(':') {
                                    if let (Some((r0, c0)), Some((r1, c1))) =
                                        (parse_xlsx_cell_ref(a), parse_xlsx_cell_ref(b))
                                    {
                                        let lo_r = r0.min(r1);
                                        let hi_r = r0.max(r1);
                                        let lo_c = c0.min(c1);
                                        let hi_c = c0.max(c1);
                                        if hi_r >= layout.origin_row && hi_c >= layout.origin_col {
                                            let rr0 = lo_r.saturating_sub(layout.origin_row);
                                            let cc0 = lo_c.saturating_sub(layout.origin_col);
                                            let rr1 = hi_r - layout.origin_row;
                                            let cc1 = hi_c - layout.origin_col;
                                            if rr1 > rr0 || cc1 > cc0 {
                                                layout.merges.push((rr0, cc0, rr1, cc1));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    },
                    Ok(Event::Eof) | Err(_) => break,
                    _ => {}
                }
                sbuf.clear();
            }
        }
        layouts.push(layout);
    }
    layouts
}

fn render_spreadsheet_to_pdf(
    sheets: &[SheetData],
    layouts: Option<&[XlsxSheetLayout]>,
    pdfa_2b: bool,
    title: Option<&str>,
) -> Result<Vec<u8>, String> {
    let mut doc = make_document(pdfa_2b, title)?;
    let font_reg = resolve_font(Some("Arial"), false, false)?;
    let font_bold = resolve_font(Some("Arial"), true, false)?;

    let effective: Vec<SheetData> = if sheets.is_empty() {
        vec![SheetData {
            name: "Sheet1".to_string(),
            rows: vec![vec!["(empty)".to_string()]],
        }]
    } else {
        sheets.to_vec()
    };

    for (si, sheet) in effective.iter().enumerate() {
        let layout = layouts.and_then(|ls| ls.get(si));
        let max_merge_col = layout
            .map(|l| l.merges.iter().map(|m| m.3 + 1).max().unwrap_or(0))
            .unwrap_or(0);
        let max_cols = sheet
            .rows
            .iter()
            .map(|r| r.len())
            .max()
            .unwrap_or(1)
            .max(max_merge_col)
            .max(1);
        let (page_w, page_h) = if max_cols > 6 {
            (A4_H_PT, A4_W_PT) // landscape
        } else {
            (A4_W_PT, A4_H_PT)
        };
        let margin = 36.0;
        let content_w = page_w - margin * 2.0;
        let bottom_limit = page_h - margin - 14.0;
        let settings = PageSettings::from_wh(page_w, page_h)
            .ok_or_else(|| "Invalid spreadsheet page dimensions".to_string())?;

        // Build merge span map & covered cells
        let mut origin_spans: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
        let mut covered: HashSet<(usize, usize)> = HashSet::new();
        if let Some(l) = layout {
            for &(r0, c0, r1, c1) in &l.merges {
                if r0 >= sheet.rows.len() || c0 >= max_cols {
                    continue;
                }
                let end_r = r1.min(sheet.rows.len().saturating_sub(1));
                let end_c = c1.min(max_cols.saturating_sub(1));
                let cs = end_c - c0 + 1;
                let rs = end_r - r0 + 1;
                if cs > 1 || rs > 1 {
                    origin_spans.insert((r0, c0), (cs, rs));
                    for rr in r0..=end_r {
                        for cc in c0..=end_c {
                            if (rr, cc) != (r0, c0) {
                                covered.insert((rr, cc));
                            }
                        }
                    }
                }
            }
        }

        // Column widths: explicit Excel <col width="..."/> takes priority, else auto-fit from content.
        let mut raw_widths = vec![42.0f32; max_cols];
        let mut has_explicit = vec![false; max_cols];
        if let Some(l) = layout {
            for (ci, &wc) in &l.col_widths_chars {
                if *ci < max_cols {
                    raw_widths[*ci] = (wc * 5.4 + 8.0).clamp(24.0, 320.0);
                    has_explicit[*ci] = true;
                }
            }
        }
        for (ri, row) in sheet.rows.iter().take(200).enumerate() {
            for (ci, val) in row.iter().enumerate() {
                if ci >= max_cols || has_explicit[ci] || covered.contains(&(ri, ci)) {
                    continue;
                }
                if origin_spans.get(&(ri, ci)).map(|&(cs, _)| cs > 1).unwrap_or(false) {
                    continue;
                }
                let w = (measure_text_with_fallback(val, &font_reg, 8.5, ri == 0, false) + 12.0).clamp(32.0, 220.0);
                if w > raw_widths[ci] {
                    raw_widths[ci] = w;
                }
            }
        }
        let raw_sum: f32 = raw_widths.iter().sum();
        let col_widths: Vec<f32> = if raw_sum > 0.0 {
            raw_widths.iter().map(|w| (w / raw_sum) * content_w).collect()
        } else {
            vec![content_w / max_cols as f32; max_cols]
        };
        let mut col_x_offsets = Vec::with_capacity(max_cols + 1);
        let mut acc_x = margin;
        for &cw in &col_widths {
            col_x_offsets.push(acc_x);
            acc_x += cw;
        }
        col_x_offsets.push(acc_x);

        // Precompute cell layouts & row heights honoring colspan wrap width and rowspan overflow.
        let f_size = 8.5f32;
        let mut row_heights = vec![16.0f32; sheet.rows.len()];
        let mut pre_lines: HashMap<(usize, usize), Vec<LayoutLine>> = HashMap::new();
        for (ri, row) in sheet.rows.iter().enumerate() {
            let is_header = ri == 0;
            for ci in 0..max_cols {
                if covered.contains(&(ri, ci)) {
                    continue;
                }
                let (cs, rs) = origin_spans.get(&(ri, ci)).copied().unwrap_or((1, 1));
                let cell_w: f32 = col_widths[ci..(ci + cs).min(max_cols)].iter().sum();
                let text = row.get(ci).map(|s| s.as_str()).unwrap_or("");
                let run = DocxRun {
                    text: text.to_string(),
                    bold: is_header || (cs > 1 && ri <= 1),
                    font_size_pt: Some(f_size),
                    color: Some(if is_header { "0F172A".to_string() } else { "1E293B".to_string() }),
                    ..Default::default()
                };
                let lines = layout_runs(&[run], (cell_w - 8.0).max(12.0), f_size, is_header || (cs > 1 && ri <= 1), 1.15)?;
                let h = lines.iter().map(|l| l.height_pt).sum::<f32>() + 6.0;
                if rs == 1 && h > row_heights[ri] {
                    row_heights[ri] = h;
                }
                pre_lines.insert((ri, ci), lines);
            }
        }
        for (&(r0, c0), &(_cs, rs)) in &origin_spans {
            if rs > 1 {
                let end_r = (r0 + rs - 1).min(sheet.rows.len().saturating_sub(1));
                let span_h: f32 = row_heights[r0..=end_r].iter().sum();
                let need_h = pre_lines
                    .get(&(r0, c0))
                    .map(|ls| ls.iter().map(|l| l.height_pt).sum::<f32>() + 6.0)
                    .unwrap_or(16.0);
                if need_h > span_h {
                    row_heights[end_r] += need_h - span_h;
                }
            }
        }

        let mut sheet_page = 1usize;
        let mut page = doc.start_page_with(settings.clone());
        let mut surface = page.surface();

        let draw_sheet_chrome = |surface: &mut Surface<'_>, s_name: &str, p_num: usize| {
            draw_text_line(surface, margin, margin + 12.0, &font_bold, 12.0, s_name, (15, 23, 42), true, false);
            draw_line(surface, margin, margin + 18.0, margin + content_w, margin + 18.0, (59, 130, 246), 1.2);
            let footer = format!("{s_name} — Page {p_num}");
            draw_text_line(surface, margin, page_h - 16.0, &font_reg, 8.0, &footer, (100, 116, 139), false, false);
        };

        draw_sheet_chrome(&mut surface, &sheet.name, sheet_page);
        let mut cursor_y = margin + 26.0;

        let draw_row = |surface: &mut Surface<'_>,
                        ri: usize,
                        y: f32,
                        max_y: f32| {
            let is_header = ri == 0;
            for ci in 0..max_cols {
                if covered.contains(&(ri, ci)) {
                    continue;
                }
                let (cs, rs) = origin_spans.get(&(ri, ci)).copied().unwrap_or((1, 1));
                let x = col_x_offsets[ci];
                let cw = col_x_offsets[(ci + cs).min(max_cols)] - x;
                let mut ch: f32 = row_heights[ri..(ri + rs).min(row_heights.len())].iter().sum();
                if rs > 1 && y + ch > max_y {
                    ch = (max_y - y).max(row_heights[ri]);
                }

                if is_header {
                    fill_rect(surface, x, y, cw, ch, (239, 246, 255), 1.0);
                } else if rs > 1 {
                    fill_rect(surface, x, y, cw, ch, (241, 245, 249), 1.0);
                } else if ri % 2 == 0 {
                    fill_rect(surface, x, y, cw, ch, (248, 250, 252), 1.0);
                }
                stroke_rect(surface, x, y, cw, ch, (203, 213, 225), 0.45);

                if let Some(lines) = pre_lines.get(&(ri, ci)) {
                    let text = sheet.rows[ri].get(ci).map(|s| s.trim()).unwrap_or("");
                    let is_num = !is_header
                        && cs == 1
                        && !text.is_empty()
                        && text.replace([',', '$', '%', ' '], "").parse::<f64>().is_ok();
                    let align = if cs > 1 && rs == 1 && ri <= 1 {
                        Some("center")
                    } else if is_num {
                        Some("right")
                    } else {
                        Some("left")
                    };
                    let para_rtl = paragraph_is_rtl(lines);
                    let total_text_h: f32 = lines.iter().map(|l| l.height_pt).sum();
                    let mut cy = if rs > 1 && ch > total_text_h + 6.0 {
                        y + (ch - total_text_h) * 0.5
                    } else {
                        y + 3.0
                    };
                    for line in lines {
                        draw_layout_line(surface, line, x + 4.0, (cw - 8.0).max(12.0), cy, align, para_rtl);
                        cy += line.height_pt;
                    }
                }
            }
        };

        for ri in 0..sheet.rows.len() {
            let rh = row_heights[ri];
            if cursor_y + rh > bottom_limit && ri > 0 {
                surface.finish();
                page.finish();
                sheet_page += 1;
                page = doc.start_page_with(settings.clone());
                surface = page.surface();
                draw_sheet_chrome(&mut surface, &sheet.name, sheet_page);
                cursor_y = margin + 26.0;
                if !sheet.rows.is_empty() {
                    draw_row(&mut surface, 0, cursor_y, bottom_limit);
                    cursor_y += row_heights[0];
                }
            }
            draw_row(&mut surface, ri, cursor_y, bottom_limit);
            cursor_y += rh;
        }

        surface.finish();
        page.finish();
    }

    finish_document(doc)
}

// ---------------------------------------------------------------------------
// Visual PPTX & ODP Parser + Renderer
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SlideRun {
    text: String,
    bold: bool,
    italic: bool,
    underline: bool,
    font_size_pt: f32,
    font_family: Option<String>,
    color: (u8, u8, u8),
}

#[derive(Clone)]
struct SlidePara {
    align: String,
    bullet: Option<String>,
    runs: Vec<SlideRun>,
}

#[derive(Clone)]
enum SlideVisualEl {
    Shape {
        x_pt: f32,
        y_pt: f32,
        w_pt: f32,
        h_pt: f32,
        fill_rgb: Option<(u8, u8, u8)>,
        stroke_rgb: Option<(u8, u8, u8)>,
        stroke_w: f32,
        inset_l: f32,
        inset_t: f32,
        inset_r: f32,
        paras: Vec<SlidePara>,
    },
    Picture {
        x_pt: f32,
        y_pt: f32,
        w_pt: f32,
        h_pt: f32,
        bytes: Vec<u8>,
    },
}

struct VisualSlide {
    bg_rgb: Option<(u8, u8, u8)>,
    elements: Vec<SlideVisualEl>,
}

struct VisualPresentation {
    width_pt: f32,
    height_pt: f32,
    slides: Vec<VisualSlide>,
}

#[derive(Default, Clone)]
struct PptxTheme {
    colors: HashMap<String, (u8, u8, u8)>,
    major_font: Option<String>,
    minor_font: Option<String>,
}

#[derive(Default, Clone)]
struct PptxTextStyle {
    bold: Option<bool>,
    italic: Option<bool>,
    font_size_pt: Option<f32>,
    font_family: Option<String>,
    color: Option<(u8, u8, u8)>,
    align: Option<String>,
}

impl PptxTextStyle {
    fn merge_over(&self, base: &Self) -> Self {
        Self {
            bold: self.bold.or(base.bold),
            italic: self.italic.or(base.italic),
            font_size_pt: self.font_size_pt.or(base.font_size_pt),
            font_family: self.font_family.clone().or_else(|| base.font_family.clone()),
            color: self.color.or(base.color),
            align: self.align.clone().or_else(|| base.align.clone()),
        }
    }
}

#[derive(Default, Clone)]
struct PptxPlaceholderInfo {
    ph_type: Option<String>,
    ph_idx: Option<String>,
    x_pt: f32,
    y_pt: f32,
    w_pt: f32,
    h_pt: f32,
    has_xfrm: bool,
    fill_rgb: Option<(u8, u8, u8)>,
    no_fill: bool,
    stroke_rgb: Option<(u8, u8, u8)>,
    stroke_w: f32,
    insets: Option<(f32, f32, f32, f32)>,
    text_style: PptxTextStyle,
}

#[derive(Default, Clone)]
struct PptxLayerInfo {
    bg_rgb: Option<(u8, u8, u8)>,
    clr_map: HashMap<String, String>,
    show_master_sp: bool,
    title_style: PptxTextStyle,
    body_style: PptxTextStyle,
    other_style: PptxTextStyle,
    placeholders: Vec<PptxPlaceholderInfo>,
    static_elements: Vec<SlideVisualEl>,
}

impl PptxLayerInfo {
    fn find_placeholder(&self, ph_type: Option<&str>, ph_idx: Option<&str>) -> Option<&PptxPlaceholderInfo> {
        if let (Some(t), Some(i)) = (ph_type, ph_idx) {
            if let Some(p) = self.placeholders.iter().find(|p| p.ph_type.as_deref() == Some(t) && p.ph_idx.as_deref() == Some(i)) {
                return Some(p);
            }
        }
        if let Some(i) = ph_idx {
            if let Some(p) = self.placeholders.iter().find(|p| p.ph_idx.as_deref() == Some(i)) {
                return Some(p);
            }
        }
        if let Some(t) = ph_type {
            if let Some(p) = self.placeholders.iter().find(|p| p.ph_type.as_deref() == Some(t)) {
                return Some(p);
            }
            // Treat ctrTitle and title interchangeably when matching templates
            let alt = match t {
                "ctrTitle" => Some("title"),
                "title" => Some("ctrTitle"),
                "subTitle" => Some("body"),
                _ => None,
            };
            if let Some(a) = alt {
                if let Some(p) = self.placeholders.iter().find(|p| p.ph_type.as_deref() == Some(a)) {
                    return Some(p);
                }
            }
        }
        None
    }
}

fn parse_pptx_theme(xml: &str) -> PptxTheme {
    let mut theme = PptxTheme::default();
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut cur_slot: Option<String> = None;
    let mut in_major = false;
    let mut in_minor = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let ln = String::from_utf8_lossy(local_name(e.name().as_ref())).to_string();
                match ln.as_str() {
                    "dk1" | "lt1" | "dk2" | "lt2" | "accent1" | "accent2" | "accent3"
                    | "accent4" | "accent5" | "accent6" | "hlink" | "folHlink" => {
                        cur_slot = Some(ln);
                    }
                    "majorFont" => in_major = true,
                    "minorFont" => in_minor = true,
                    "srgbClr" => {
                        if let (Some(slot), Some(val)) = (&cur_slot, attr_value_by_local(&e, b"val")) {
                            if let Some(rgb) = parse_hex_rgb(&val) {
                                theme.colors.insert(slot.clone(), rgb);
                            }
                        }
                    }
                    "sysClr" => {
                        if let (Some(slot), Some(val)) = (&cur_slot, attr_value_by_local(&e, b"lastClr")) {
                            if let Some(rgb) = parse_hex_rgb(&val) {
                                theme.colors.insert(slot.clone(), rgb);
                            }
                        }
                    }
                    "latin" if in_major || in_minor => {
                        if let Some(tf) = attr_value_by_local(&e, b"typeface").filter(|s| !s.trim().is_empty()) {
                            if in_major && theme.major_font.is_none() {
                                theme.major_font = Some(tf);
                            } else if in_minor && theme.minor_font.is_none() {
                                theme.minor_font = Some(tf);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let ln = String::from_utf8_lossy(local_name(e.name().as_ref())).to_string();
                if ln == "srgbClr" {
                    if let (Some(slot), Some(val)) = (&cur_slot, attr_value_by_local(&e, b"val")) {
                        if let Some(rgb) = parse_hex_rgb(&val) {
                            theme.colors.insert(slot.clone(), rgb);
                        }
                    }
                } else if ln == "sysClr" {
                    if let (Some(slot), Some(val)) = (&cur_slot, attr_value_by_local(&e, b"lastClr")) {
                        if let Some(rgb) = parse_hex_rgb(&val) {
                            theme.colors.insert(slot.clone(), rgb);
                        }
                    }
                } else if ln == "latin" && (in_major || in_minor) {
                    if let Some(tf) = attr_value_by_local(&e, b"typeface").filter(|s| !s.trim().is_empty()) {
                        if in_major && theme.major_font.is_none() {
                            theme.major_font = Some(tf);
                        } else if in_minor && theme.minor_font.is_none() {
                            theme.minor_font = Some(tf);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let ln = String::from_utf8_lossy(local_name(e.name().as_ref())).to_string();
                if cur_slot.as_deref() == Some(ln.as_str()) {
                    cur_slot = None;
                } else if ln == "majorFont" {
                    in_major = false;
                } else if ln == "minorFont" {
                    in_minor = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    theme
}

fn resolve_pptx_font(tf: &str, theme: &PptxTheme) -> Option<String> {
    let trimmed = tf.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("+mj-") {
        theme.major_font.clone()
    } else if trimmed.starts_with("+mn-") {
        theme.minor_font.clone()
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_scheme_color(
    name: &str,
    theme: &PptxTheme,
    clr_map: &HashMap<String, String>,
) -> Option<(u8, u8, u8)> {
    let mapped = clr_map.get(name).map(|s| s.as_str()).unwrap_or_else(|| match name {
        "tx1" => "dk1",
        "bg1" => "lt1",
        "tx2" => "dk2",
        "bg2" => "lt2",
        other => other,
    });
    theme.colors.get(mapped).copied()
}

fn parse_pptx_rels_map(xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local_name(e.name().as_ref()) == b"Relationship" => {
                if let (Some(id), Some(target)) = (
                    attr_value_by_local(&e, b"Id"),
                    attr_value_by_local(&e, b"Target"),
                ) {
                    map.insert(id, target);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

fn resolve_pptx_zip_path(base_part: &str, target: &str) -> String {
    let raw = target.trim().replace('\\', "/");
    if let Some(abs) = raw.strip_prefix('/') {
        return abs.to_string();
    }
    let mut parts: Vec<&str> = base_part
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn pptx_rels_path_for(part_path: &str) -> String {
    match part_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part_path}.rels"),
    }
}

fn parse_pptx_align(a: &str) -> &'static str {
    match a {
        "ctr" => "center",
        "r" => "right",
        "just" => "justify",
        _ => "left",
    }
}

fn parse_pptx_layer_xml(
    xml: &str,
    part_path: &str,
    zip: &mut ZipArchive<Cursor<&[u8]>>,
    rels: &HashMap<String, String>,
    theme: &PptxTheme,
    clr_map_override: Option<&HashMap<String, String>>,
    layout: Option<&PptxLayerInfo>,
    master: Option<&PptxLayerInfo>,
    is_content_slide: bool,
    width_pt: f32,
    height_pt: f32,
) -> PptxLayerInfo {
    let mut info = PptxLayerInfo {
        show_master_sp: true,
        ..Default::default()
    };
    let mut local_clr_map: HashMap<String, String> = clr_map_override.cloned().unwrap_or_default();

    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut in_bg = false;
    let mut in_tx_styles = false;
    let mut tx_style_slot: u8 = 0; // 1=title, 2=body, 3=other
    let mut in_sp = false;
    let mut in_pic = false;
    let mut in_sppr = false;
    let mut in_ln = false;
    let mut in_txbody = false;
    let mut in_lst_style = false;
    let mut in_lvl1_ppr = false;
    let mut in_def_rpr = false;
    let mut in_p = false;
    let mut in_ppr = false;
    let mut in_r = false;
    let mut in_rpr = false;
    let mut in_t = false;
    let mut in_solid_fill = false;
    let mut fill_target = 0u8; // 1=bg, 2=shape fill, 3=shape stroke, 4=run color, 5=defRPr color

    let mut ph_seen = false;
    let mut ph_type: Option<String> = None;
    let mut ph_idx: Option<String> = None;
    let mut has_xfrm = false;
    let mut box_xy = (0.0f32, 0.0f32);
    let mut box_wh = (0.0f32, 0.0f32);
    let mut sh_fill: Option<(u8, u8, u8)> = None;
    let mut sh_no_fill = false;
    let mut sh_stroke: Option<(u8, u8, u8)> = None;
    let mut sh_stroke_w = 0.75f32;
    let mut sh_insets: Option<(f32, f32, f32, f32)> = None;
    let mut sh_lst_style = PptxTextStyle::default();
    let mut pic_rid: Option<String> = None;

    struct RawSlideRun {
        text: String,
        style: PptxTextStyle,
        underline: bool,
    }
    struct RawSlidePara {
        align: Option<String>,
        bullet: Option<String>,
        def_style: PptxTextStyle,
        runs: Vec<RawSlideRun>,
    }

    let mut paras: Vec<RawSlidePara> = Vec::new();
    let mut cur_para = RawSlidePara {
        align: None,
        bullet: None,
        def_style: PptxTextStyle::default(),
        runs: Vec::new(),
    };
    let mut cur_run = RawSlideRun {
        text: String::new(),
        style: PptxTextStyle::default(),
        underline: false,
    };

    let apply_rpr_style = |e: &quick_xml::events::BytesStart<'_>, st: &mut PptxTextStyle, ul: Option<&mut bool>| {
        if let Some(b) = attr_value_by_local(e, b"b") {
            st.bold = Some(b == "1" || b.eq_ignore_ascii_case("true"));
        }
        if let Some(it) = attr_value_by_local(e, b"i") {
            st.italic = Some(it == "1" || it.eq_ignore_ascii_case("true"));
        }
        if let Some(ul_ref) = ul {
            if let Some(u) = attr_value_by_local(e, b"u") {
                *ul_ref = u != "none" && u != "0";
            }
        }
        if let Some(sz) = attr_value_by_local(e, b"sz").and_then(|v| v.parse::<f32>().ok()) {
            if sz > 100.0 {
                st.font_size_pt = Some(sz / 100.0);
            }
        }
    };

    fn target_def_style<'a>(
        in_tx_styles: bool,
        tx_style_slot: u8,
        in_lst_style: bool,
        in_ppr: bool,
        info: &'a mut PptxLayerInfo,
        sh_lst_style: &'a mut PptxTextStyle,
        cur_para: &'a mut RawSlidePara,
    ) -> &'a mut PptxTextStyle {
        if in_tx_styles {
            match tx_style_slot {
                1 => &mut info.title_style,
                2 => &mut info.body_style,
                _ => &mut info.other_style,
            }
        } else if in_lst_style {
            sh_lst_style
        } else {
            let _ = in_ppr;
            &mut cur_para.def_style
        }
    }

    let parse_color = |e: &quick_xml::events::BytesStart<'_>, is_scheme: bool, cmap: &HashMap<String, String>| {
        let val = attr_value_by_local(e, b"val")?;
        if is_scheme {
            resolve_scheme_color(&val, theme, cmap)
        } else {
            parse_hex_rgb(&val)
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"sld" | b"sldLayout" => {
                    if let Some(sm) = attr_value_by_local(&e, b"showMasterSp") {
                        info.show_master_sp = sm != "0" && !sm.eq_ignore_ascii_case("false");
                    }
                }
                b"clrMap" => {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(local_name(attr.key.as_ref())).to_string();
                        if let Ok(v) = attr.unescape_value() {
                            let vs = v.to_string();
                            info.clr_map.insert(k.clone(), vs.clone());
                            local_clr_map.insert(k, vs);
                        }
                    }
                }
                b"bg" => in_bg = true,
                b"txStyles" => in_tx_styles = true,
                b"titleStyle" if in_tx_styles => tx_style_slot = 1,
                b"bodyStyle" if in_tx_styles => tx_style_slot = 2,
                b"otherStyle" if in_tx_styles => tx_style_slot = 3,
                b"lvl1pPr" => {
                    in_lvl1_ppr = true;
                    if let Some(a) = attr_value_by_local(&e, b"algn") {
                        let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                        st.align = Some(parse_pptx_align(&a).to_string());
                    }
                }
                b"defRPr" => {
                    in_def_rpr = true;
                    let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                    apply_rpr_style(&e, st, None);
                }
                b"sp" => {
                    in_sp = true;
                    ph_seen = false;
                    ph_type = None;
                    ph_idx = None;
                    has_xfrm = false;
                    box_xy = (0.0, 0.0);
                    box_wh = (0.0, 0.0);
                    sh_fill = None;
                    sh_no_fill = false;
                    sh_stroke = None;
                    sh_stroke_w = 0.75;
                    sh_insets = None;
                    sh_lst_style = PptxTextStyle::default();
                    paras.clear();
                }
                b"pic" => {
                    in_pic = true;
                    has_xfrm = false;
                    box_xy = (0.0, 0.0);
                    box_wh = (0.0, 0.0);
                    pic_rid = None;
                }
                b"ph" if in_sp => {
                    ph_seen = true;
                    ph_type = attr_value_by_local(&e, b"type");
                    ph_idx = attr_value_by_local(&e, b"idx");
                }
                b"spPr" if in_sp || in_pic => in_sppr = true,
                b"ln" if in_sppr => {
                    in_ln = true;
                    if let Some(w) = attr_value_by_local(&e, b"w").and_then(|v| v.parse::<f32>().ok()) {
                        sh_stroke_w = (w / EMU_PER_PT).max(0.25);
                    }
                }
                b"solidFill" => {
                    in_solid_fill = true;
                    fill_target = if in_rpr {
                        4
                    } else if in_def_rpr {
                        5
                    } else if in_ln {
                        3
                    } else if in_sppr && in_sp {
                        2
                    } else if in_bg {
                        1
                    } else {
                        0
                    };
                }
                b"srgbClr" | b"schemeClr" if in_solid_fill => {
                    let is_scheme = local_name(e.name().as_ref()) == b"schemeClr";
                    if let Some(rgb) = parse_color(&e, is_scheme, &local_clr_map) {
                        match fill_target {
                            1 => info.bg_rgb = Some(rgb),
                            2 => sh_fill = Some(rgb),
                            3 => sh_stroke = Some(rgb),
                            4 => cur_run.style.color = Some(rgb),
                            5 => {
                                let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                                st.color = Some(rgb);
                            }
                            _ => {}
                        }
                    }
                }
                b"txBody" if in_sp => in_txbody = true,
                b"lstStyle" if in_txbody => in_lst_style = true,
                b"p" if in_txbody => {
                    in_p = true;
                    cur_para = RawSlidePara {
                        align: None,
                        bullet: None,
                        def_style: PptxTextStyle::default(),
                        runs: Vec::new(),
                    };
                }
                b"bodyPr" if in_txbody => {
                    let l = attr_value_by_local(&e, b"lIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let t = attr_value_by_local(&e, b"tIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let r = attr_value_by_local(&e, b"rIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let b = attr_value_by_local(&e, b"bIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    if l.is_some() || t.is_some() || r.is_some() || b.is_some() {
                        sh_insets = Some((l.unwrap_or(0.0), t.unwrap_or(0.0), r.unwrap_or(0.0), b.unwrap_or(0.0)));
                    }
                }
                b"pPr" if in_p => {
                    in_ppr = true;
                    if let Some(a) = attr_value_by_local(&e, b"algn") {
                        cur_para.align = Some(parse_pptx_align(&a).to_string());
                    }
                }
                b"r" if in_p => {
                    in_r = true;
                    cur_run = RawSlideRun {
                        text: String::new(),
                        style: PptxTextStyle::default(),
                        underline: false,
                    };
                }
                b"rPr" if in_r => {
                    in_rpr = true;
                    apply_rpr_style(&e, &mut cur_run.style, Some(&mut cur_run.underline));
                }
                b"latin" if in_rpr || in_def_rpr => {
                    if let Some(tf) = attr_value_by_local(&e, b"typeface").and_then(|s| resolve_pptx_font(&s, theme)) {
                        if in_rpr {
                            cur_run.style.font_family = Some(tf);
                        } else {
                            let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                            st.font_family = Some(tf);
                        }
                    }
                }
                b"t" if in_r => in_t = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"clrMap" => {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(local_name(attr.key.as_ref())).to_string();
                        if let Ok(v) = attr.unescape_value() {
                            let vs = v.to_string();
                            info.clr_map.insert(k.clone(), vs.clone());
                            local_clr_map.insert(k, vs);
                        }
                    }
                }
                b"bodyPr" if in_txbody => {
                    let l = attr_value_by_local(&e, b"lIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let t = attr_value_by_local(&e, b"tIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let r = attr_value_by_local(&e, b"rIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    let b = attr_value_by_local(&e, b"bIns").and_then(|v| v.parse::<f32>().ok()).map(|n| n / EMU_PER_PT);
                    if l.is_some() || t.is_some() || r.is_some() || b.is_some() {
                        sh_insets = Some((l.unwrap_or(0.0), t.unwrap_or(0.0), r.unwrap_or(0.0), b.unwrap_or(0.0)));
                    }
                }
                b"ph" if in_sp => {
                    ph_seen = true;
                    ph_type = attr_value_by_local(&e, b"type");
                    ph_idx = attr_value_by_local(&e, b"idx");
                }
                b"off" if in_sppr => {
                    has_xfrm = true;
                    if let (Some(x), Some(y)) = (attr_value_by_local(&e, b"x"), attr_value_by_local(&e, b"y")) {
                        if let (Ok(xn), Ok(yn)) = (x.parse::<f32>(), y.parse::<f32>()) {
                            box_xy = (xn / EMU_PER_PT, yn / EMU_PER_PT);
                        }
                    }
                }
                b"ext" if in_sppr => {
                    if let (Some(cx), Some(cy)) = (attr_value_by_local(&e, b"cx"), attr_value_by_local(&e, b"cy")) {
                        if let (Ok(cxn), Ok(cyn)) = (cx.parse::<f32>(), cy.parse::<f32>()) {
                            box_wh = (cxn / EMU_PER_PT, cyn / EMU_PER_PT);
                        }
                    }
                }
                b"blip" if in_pic => {
                    pic_rid = attr_value_by_local(&e, b"embed");
                }
                b"noFill" if in_sppr => {
                    if in_ln {
                        sh_stroke = None;
                    } else {
                        sh_fill = None;
                        sh_no_fill = true;
                    }
                }
                b"srgbClr" | b"schemeClr" if in_solid_fill => {
                    let is_scheme = local_name(e.name().as_ref()) == b"schemeClr";
                    if let Some(rgb) = parse_color(&e, is_scheme, &local_clr_map) {
                        match fill_target {
                            1 => info.bg_rgb = Some(rgb),
                            2 => sh_fill = Some(rgb),
                            3 => sh_stroke = Some(rgb),
                            4 => cur_run.style.color = Some(rgb),
                            5 => {
                                let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                                st.color = Some(rgb);
                            }
                            _ => {}
                        }
                    }
                }
                b"lvl1pPr" => {
                    if let Some(a) = attr_value_by_local(&e, b"algn") {
                        let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                        st.align = Some(parse_pptx_align(&a).to_string());
                    }
                }
                b"defRPr" => {
                    let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                    apply_rpr_style(&e, st, None);
                }
                b"pPr" if in_p => {
                    if let Some(a) = attr_value_by_local(&e, b"algn") {
                        cur_para.align = Some(parse_pptx_align(&a).to_string());
                    }
                }
                b"buChar" if in_p => {
                    cur_para.bullet = attr_value_by_local(&e, b"char").or_else(|| Some("•".to_string()));
                }
                b"rPr" if in_r => {
                    apply_rpr_style(&e, &mut cur_run.style, Some(&mut cur_run.underline));
                }
                b"latin" if in_rpr || in_def_rpr || (in_lvl1_ppr && !in_p) => {
                    if let Some(tf) = attr_value_by_local(&e, b"typeface").and_then(|s| resolve_pptx_font(&s, theme)) {
                        if in_rpr {
                            cur_run.style.font_family = Some(tf);
                        } else {
                            let st = target_def_style(in_tx_styles, tx_style_slot, in_lst_style, in_ppr, &mut info, &mut sh_lst_style, &mut cur_para);
                            st.font_family = Some(tf);
                        }
                    }
                }
                b"br" if in_p => {
                    cur_para.runs.push(RawSlideRun {
                        text: "\n".to_string(),
                        style: cur_run.style.clone(),
                        underline: false,
                    });
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_t => {
                if let Ok(t) = e.unescape() {
                    cur_run.text.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"bg" => in_bg = false,
                b"txStyles" => {
                    in_tx_styles = false;
                    tx_style_slot = 0;
                }
                b"titleStyle" | b"bodyStyle" | b"otherStyle" if in_tx_styles => tx_style_slot = 0,
                b"lvl1pPr" => in_lvl1_ppr = false,
                b"defRPr" => in_def_rpr = false,
                b"solidFill" => {
                    in_solid_fill = false;
                    fill_target = 0;
                }
                b"ln" => in_ln = false,
                b"spPr" => in_sppr = false,
                b"t" => in_t = false,
                b"rPr" => in_rpr = false,
                b"r" if in_r => {
                    if !cur_run.text.is_empty() {
                        cur_para.runs.push(std::mem::replace(
                            &mut cur_run,
                            RawSlideRun {
                                text: String::new(),
                                style: PptxTextStyle::default(),
                                underline: false,
                            },
                        ));
                    }
                    in_r = false;
                }
                b"pPr" => in_ppr = false,
                b"p" if in_p => {
                    paras.push(std::mem::replace(
                        &mut cur_para,
                        RawSlidePara {
                            align: None,
                            bullet: None,
                            def_style: PptxTextStyle::default(),
                            runs: Vec::new(),
                        },
                    ));
                    in_p = false;
                }
                b"lstStyle" => in_lst_style = false,
                b"txBody" => in_txbody = false,
                b"sp" if in_sp => {
                    if !is_content_slide && ph_seen {
                        // Store placeholder geometry & text style only (never render template hint text).
                        info.placeholders.push(PptxPlaceholderInfo {
                            ph_type: ph_type.take(),
                            ph_idx: ph_idx.take(),
                            x_pt: box_xy.0,
                            y_pt: box_xy.1,
                            w_pt: box_wh.0,
                            h_pt: box_wh.1,
                            has_xfrm,
                            fill_rgb: sh_fill,
                            no_fill: sh_no_fill,
                            stroke_rgb: sh_stroke,
                            stroke_w: sh_stroke_w,
                            insets: sh_insets,
                            text_style: sh_lst_style.clone(),
                        });
                    } else {
                        let layout_ph = if ph_seen {
                            layout.and_then(|l| l.find_placeholder(ph_type.as_deref(), ph_idx.as_deref()))
                        } else {
                            None
                        };
                        let master_ph = if ph_seen {
                            master.and_then(|m| m.find_placeholder(ph_type.as_deref(), ph_idx.as_deref()))
                        } else {
                            None
                        };

                        if !has_xfrm || (box_wh.0 <= 1.0 && box_wh.1 <= 1.0) {
                            if let Some(lp) = layout_ph.filter(|p| p.has_xfrm && p.w_pt > 1.0 && p.h_pt > 1.0) {
                                box_xy = (lp.x_pt, lp.y_pt);
                                box_wh = (lp.w_pt, lp.h_pt);
                                has_xfrm = true;
                            } else if let Some(mp) = master_ph.filter(|p| p.has_xfrm && p.w_pt > 1.0 && p.h_pt > 1.0) {
                                box_xy = (mp.x_pt, mp.y_pt);
                                box_wh = (mp.w_pt, mp.h_pt);
                                has_xfrm = true;
                            }
                        }
                        if !has_xfrm || (box_wh.0 <= 1.0 && box_wh.1 <= 1.0) {
                            match ph_type.as_deref() {
                                Some("title") | Some("ctrTitle") => {
                                    box_xy = (48.0, 36.0);
                                    box_wh = (width_pt - 96.0, 84.0);
                                }
                                _ => {
                                    box_xy = (48.0, 132.0);
                                    box_wh = (width_pt - 96.0, height_pt - 172.0);
                                }
                            }
                        }

                        if !sh_no_fill && sh_fill.is_none() {
                            sh_fill = layout_ph
                                .filter(|p| !p.no_fill)
                                .and_then(|p| p.fill_rgb)
                                .or_else(|| master_ph.filter(|p| !p.no_fill).and_then(|p| p.fill_rgb));
                        }
                        if sh_stroke.is_none() {
                            sh_stroke = layout_ph
                                .and_then(|p| p.stroke_rgb)
                                .or_else(|| master_ph.and_then(|p| p.stroke_rgb));
                            if let Some(lp) = layout_ph.filter(|p| p.stroke_rgb.is_some()) {
                                sh_stroke_w = lp.stroke_w;
                            } else if let Some(mp) = master_ph.filter(|p| p.stroke_rgb.is_some()) {
                                sh_stroke_w = mp.stroke_w;
                            }
                        }
                        if sh_insets.is_none() {
                            sh_insets = layout_ph
                                .and_then(|p| p.insets)
                                .or_else(|| master_ph.and_then(|p| p.insets));
                        }

                        let is_title = matches!(ph_type.as_deref(), Some("title") | Some("ctrTitle"));
                        let is_body = matches!(ph_type.as_deref(), Some("body") | Some("subTitle")) || ph_seen && !is_title;
                        let mut base_style = PptxTextStyle {
                            bold: Some(is_title),
                            italic: Some(false),
                            font_size_pt: Some(if is_title { 28.0 } else { 16.0 }),
                            font_family: None,
                            color: Some((17, 24, 39)),
                            align: Some("left".to_string()),
                        };
                        if let Some(m) = master {
                            let m_tx = if is_title {
                                &m.title_style
                            } else if is_body {
                                &m.body_style
                            } else {
                                &m.other_style
                            };
                            base_style = m_tx.merge_over(&base_style);
                        }
                        if let Some(mp) = master_ph {
                            base_style = mp.text_style.merge_over(&base_style);
                        }
                        if let Some(lp) = layout_ph {
                            base_style = lp.text_style.merge_over(&base_style);
                        }
                        let shape_style = sh_lst_style.merge_over(&base_style);

                        let resolved_paras: Vec<SlidePara> = paras
                            .drain(..)
                            .map(|rp| {
                                let p_style = rp.def_style.merge_over(&shape_style);
                                let align = rp
                                    .align
                                    .or_else(|| p_style.align.clone())
                                    .unwrap_or_else(|| "left".to_string());
                                let runs = rp
                                    .runs
                                    .into_iter()
                                    .map(|rr| {
                                        let rs = rr.style.merge_over(&p_style);
                                        SlideRun {
                                            text: rr.text,
                                            bold: rs.bold.unwrap_or(false),
                                            italic: rs.italic.unwrap_or(false),
                                            underline: rr.underline,
                                            font_size_pt: rs.font_size_pt.unwrap_or(14.0),
                                            font_family: rs.font_family,
                                            color: rs.color.unwrap_or((17, 24, 39)),
                                        }
                                    })
                                    .collect();
                                SlidePara {
                                    align,
                                    bullet: rp.bullet,
                                    runs,
                                }
                            })
                            .collect();

                        if sh_fill.is_some()
                            || sh_stroke.is_some()
                            || resolved_paras.iter().any(|p| !p.runs.is_empty())
                        {
                            let (il, it, ir, _ib) = sh_insets.unwrap_or_else(|| {
                                if sh_fill.is_some() || sh_stroke.is_some() {
                                    (6.0, 4.0, 6.0, 4.0)
                                } else {
                                    (0.0, 0.0, 0.0, 0.0)
                                }
                            });
                            info.static_elements.push(SlideVisualEl::Shape {
                                x_pt: box_xy.0,
                                y_pt: box_xy.1,
                                w_pt: box_wh.0,
                                h_pt: box_wh.1,
                                fill_rgb: sh_fill,
                                stroke_rgb: sh_stroke,
                                stroke_w: sh_stroke_w,
                                inset_l: il,
                                inset_t: it,
                                inset_r: ir,
                                paras: resolved_paras,
                            });
                        }
                    }
                    in_sp = false;
                }
                b"pic" if in_pic => {
                    if let Some(rid) = pic_rid.take() {
                        if let Some(target) = rels.get(&rid) {
                            let zip_target = resolve_pptx_zip_path(part_path, target);
                            if let Ok(mut entry) = zip.by_name(&zip_target) {
                                let mut img_bytes = Vec::new();
                                if entry.read_to_end(&mut img_bytes).is_ok() && !img_bytes.is_empty() {
                                    info.static_elements.push(SlideVisualEl::Picture {
                                        x_pt: box_xy.0,
                                        y_pt: box_xy.1,
                                        w_pt: box_wh.0.max(10.0),
                                        h_pt: box_wh.1.max(10.0),
                                        bytes: img_bytes,
                                    });
                                }
                            }
                        }
                    }
                    in_pic = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    info
}

fn read_zip_string(zip: &mut ZipArchive<Cursor<&[u8]>>, path: &str) -> Option<String> {
    let mut entry = zip.by_name(path).ok()?;
    let mut s = String::new();
    entry.read_to_string(&mut s).ok()?;
    Some(s)
}

fn parse_pptx_visual_slides_slice(bytes: &[u8]) -> Result<VisualPresentation, String> {
    let mut zip = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("Invalid PPTX archive: {e}"))?;

    // Slide dimensions from ppt/presentation.xml
    let (mut width_pt, mut height_pt) = (960.0f32, 540.0f32);
    if let Some(xml) = read_zip_string(&mut zip, "ppt/presentation.xml") {
        let mut r = XmlReader::from_str(&xml);
        let mut buf = Vec::new();
        loop {
            match r.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if local_name(e.name().as_ref()) == b"sldSz" => {
                    if let (Some(cx), Some(cy)) = (attr_value_by_local(&e, b"cx"), attr_value_by_local(&e, b"cy")) {
                        if let (Ok(cxn), Ok(cyn)) = (cx.parse::<f32>(), cy.parse::<f32>()) {
                            if cxn > 10_000.0 && cyn > 10_000.0 {
                                width_pt = cxn / EMU_PER_PT;
                                height_pt = cyn / EMU_PER_PT;
                            }
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    // Theme colors and major/minor fonts
    let theme = read_zip_string(&mut zip, "ppt/theme/theme1.xml")
        .map(|xml| parse_pptx_theme(&xml))
        .unwrap_or_default();

    // Ordered slides
    let mut slide_entries: BTreeMap<usize, String> = BTreeMap::new();
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index(i) {
            let name = entry.name().to_string();
            if let Some(rest) = name.strip_prefix("ppt/slides/slide").and_then(|s| s.strip_suffix(".xml")) {
                if let Ok(n) = rest.parse::<usize>() {
                    slide_entries.insert(n, name);
                }
            }
        }
    }

    let mut master_cache: HashMap<String, PptxLayerInfo> = HashMap::new();
    let mut layout_cache: HashMap<String, (PptxLayerInfo, Option<String>)> = HashMap::new();
    let mut slides = Vec::new();

    for (_num, slide_path) in slide_entries {
        let slide_rels = read_zip_string(&mut zip, &pptx_rels_path_for(&slide_path))
            .map(|s| parse_pptx_rels_map(&s))
            .unwrap_or_default();

        let layout_path = slide_rels
            .values()
            .find(|t| t.contains("slideLayout"))
            .map(|t| resolve_pptx_zip_path(&slide_path, t));

        let (layout_info, master_path) = if let Some(lp) = layout_path {
            if let Some(cached) = layout_cache.get(&lp) {
                (Some(cached.0.clone()), cached.1.clone())
            } else {
                let l_rels = read_zip_string(&mut zip, &pptx_rels_path_for(&lp))
                    .map(|s| parse_pptx_rels_map(&s))
                    .unwrap_or_default();
                let mp = l_rels
                    .values()
                    .find(|t| t.contains("slideMaster"))
                    .map(|t| resolve_pptx_zip_path(&lp, t));

                let m_info = if let Some(ref mp_str) = mp {
                    if let Some(mc) = master_cache.get(mp_str) {
                        Some(mc.clone())
                    } else if let Some(m_xml) = read_zip_string(&mut zip, mp_str) {
                        let m_rels = read_zip_string(&mut zip, &pptx_rels_path_for(mp_str))
                            .map(|s| parse_pptx_rels_map(&s))
                            .unwrap_or_default();
                        let parsed = parse_pptx_layer_xml(
                            &m_xml, mp_str, &mut zip, &m_rels, &theme, None, None, None, false, width_pt, height_pt,
                        );
                        master_cache.insert(mp_str.clone(), parsed.clone());
                        Some(parsed)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let parsed_l = read_zip_string(&mut zip, &lp).map(|l_xml| {
                    parse_pptx_layer_xml(
                        &l_xml,
                        &lp,
                        &mut zip,
                        &l_rels,
                        &theme,
                        m_info.as_ref().map(|m| &m.clr_map),
                        None,
                        m_info.as_ref(),
                        false,
                        width_pt,
                        height_pt,
                    )
                });
                if let Some(ref pl) = parsed_l {
                    layout_cache.insert(lp.clone(), (pl.clone(), mp.clone()));
                }
                (parsed_l, mp)
            }
        } else {
            (None, None)
        };

        let master_info = master_path.and_then(|mp| master_cache.get(&mp).cloned());

        let xml = read_zip_string(&mut zip, &slide_path)
            .ok_or_else(|| format!("Failed reading {slide_path}"))?;

        let slide_layer = parse_pptx_layer_xml(
            &xml,
            &slide_path,
            &mut zip,
            &slide_rels,
            &theme,
            master_info.as_ref().map(|m| &m.clr_map),
            layout_info.as_ref(),
            master_info.as_ref(),
            true,
            width_pt,
            height_pt,
        );

        let bg_rgb = slide_layer
            .bg_rgb
            .or_else(|| layout_info.as_ref().and_then(|l| l.bg_rgb))
            .or_else(|| master_info.as_ref().and_then(|m| m.bg_rgb));

        let show_master = slide_layer.show_master_sp
            && layout_info.as_ref().map(|l| l.show_master_sp).unwrap_or(true);

        let mut elements = Vec::new();
        if show_master {
            if let Some(m) = master_info {
                elements.extend(m.static_elements);
            }
        }
        if let Some(l) = layout_info {
            elements.extend(l.static_elements);
        }
        elements.extend(slide_layer.static_elements);

        slides.push(VisualSlide { bg_rgb, elements });
    }

    Ok(VisualPresentation {
        width_pt,
        height_pt,
        slides,
    })
}

fn parse_odp_len_pt(raw: &str) -> f32 {
    let s = raw.trim().to_lowercase();
    if let Some(v) = s.strip_suffix("pt") {
        v.trim().parse::<f32>().unwrap_or(0.0)
    } else if let Some(v) = s.strip_suffix("cm") {
        v.trim().parse::<f32>().unwrap_or(0.0) * 28.346_457
    } else if let Some(v) = s.strip_suffix("mm") {
        v.trim().parse::<f32>().unwrap_or(0.0) * 2.834_645_7
    } else if let Some(v) = s.strip_suffix("in") {
        v.trim().parse::<f32>().unwrap_or(0.0) * 72.0
    } else {
        s.parse::<f32>().unwrap_or(0.0)
    }
}

fn parse_odp_visual_slides_slice(bytes: &[u8]) -> Result<VisualPresentation, String> {
    let mut zip = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("Invalid ODP archive: {e}"))?;
    let mut content_xml = String::new();
    zip.by_name("content.xml")
        .map_err(|e| format!("Missing content.xml in ODP: {e}"))?
        .read_to_string(&mut content_xml)
        .map_err(|e| format!("Failed decoding ODP content.xml: {e}"))?;

    let mut slides = Vec::new();
    let mut reader = XmlReader::from_str(&content_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut in_page = false;
    let mut in_frame = false;
    let mut in_p = false;
    let mut frame_xy = (36.0f32, 36.0f32);
    let mut frame_wh = (720.0f32, 120.0f32);
    let mut cur_els: Vec<SlideVisualEl> = Vec::new();
    let mut cur_paras: Vec<SlidePara> = Vec::new();
    let mut cur_text = String::new();
    let mut pic_href: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"page" => {
                    in_page = true;
                    cur_els.clear();
                }
                b"frame" if in_page => {
                    in_frame = true;
                    frame_xy = (
                        attr_value_by_local(&e, b"x").map(|v| parse_odp_len_pt(&v)).unwrap_or(36.0),
                        attr_value_by_local(&e, b"y").map(|v| parse_odp_len_pt(&v)).unwrap_or(36.0),
                    );
                    frame_wh = (
                        attr_value_by_local(&e, b"width").map(|v| parse_odp_len_pt(&v)).unwrap_or(720.0),
                        attr_value_by_local(&e, b"height").map(|v| parse_odp_len_pt(&v)).unwrap_or(100.0),
                    );
                    cur_paras.clear();
                    pic_href = None;
                }
                b"image" if in_frame => {
                    pic_href = attr_value_by_local(&e, b"href");
                }
                b"p" if in_frame => {
                    in_p = true;
                    cur_text.clear();
                }
                _ => {}
            },
            Ok(Event::Empty(e)) if in_frame && local_name(e.name().as_ref()) == b"image" => {
                pic_href = attr_value_by_local(&e, b"href");
            }
            Ok(Event::Text(e)) if in_p => {
                if let Ok(t) = e.unescape() {
                    cur_text.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"p" if in_p => {
                    if !cur_text.trim().is_empty() {
                        cur_paras.push(SlidePara {
                            align: "left".to_string(),
                            bullet: None,
                            runs: vec![SlideRun {
                                text: cur_text.trim().to_string(),
                                bold: false,
                                italic: false,
                                underline: false,
                                font_size_pt: 16.0,
                                font_family: None,
                                color: (17, 24, 39),
                            }],
                        });
                    }
                    in_p = false;
                }
                b"frame" if in_frame => {
                    if let Some(href) = pic_href.take() {
                        if let Ok(mut entry) = zip.by_name(&href) {
                            let mut bytes = Vec::new();
                            if entry.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                                cur_els.push(SlideVisualEl::Picture {
                                    x_pt: frame_xy.0,
                                    y_pt: frame_xy.1,
                                    w_pt: frame_wh.0.max(10.0),
                                    h_pt: frame_wh.1.max(10.0),
                                    bytes,
                                });
                            }
                        }
                    } else if !cur_paras.is_empty() {
                        cur_els.push(SlideVisualEl::Shape {
                            x_pt: frame_xy.0,
                            y_pt: frame_xy.1,
                            w_pt: frame_wh.0.max(20.0),
                            h_pt: frame_wh.1.max(20.0),
                            fill_rgb: None,
                            stroke_rgb: None,
                            stroke_w: 0.0,
                            inset_l: 0.0,
                            inset_t: 0.0,
                            inset_r: 0.0,
                            paras: std::mem::take(&mut cur_paras),
                        });
                    }
                    in_frame = false;
                }
                b"page" if in_page => {
                    slides.push(VisualSlide {
                        bg_rgb: Some((255, 255, 255)),
                        elements: std::mem::take(&mut cur_els),
                    });
                    in_page = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    Ok(VisualPresentation {
        width_pt: 793.7,
        height_pt: 446.5,
        slides,
    })
}

fn render_presentation_to_pdf(pres: &VisualPresentation, pdfa_2b: bool, title: Option<&str>) -> Result<Vec<u8>, String> {
    let mut doc = make_document(pdfa_2b, title)?;
    let settings = PageSettings::from_wh(pres.width_pt.max(100.0), pres.height_pt.max(100.0))
        .ok_or_else(|| "Invalid slide dimensions".to_string())?;

    let slides = if pres.slides.is_empty() {
        return Err("Presentation contains no slides".to_string());
    } else {
        &pres.slides
    };

    for slide in slides {
        let mut page = doc.start_page_with(settings.clone());
        let mut surface = page.surface();

        if let Some(bg) = slide.bg_rgb {
            fill_rect(&mut surface, 0.0, 0.0, pres.width_pt, pres.height_pt, bg, 1.0);
        }

        for el in &slide.elements {
            match el {
                SlideVisualEl::Picture { x_pt, y_pt, w_pt, h_pt, bytes } => {
                    if let Ok((img, _, _)) = decode_krilla_image(bytes) {
                        draw_image_at(&mut surface, img, *x_pt, *y_pt, *w_pt, *h_pt);
                    }
                }
                SlideVisualEl::Shape { x_pt, y_pt, w_pt, h_pt, fill_rgb, stroke_rgb, stroke_w, inset_l, inset_t, inset_r, paras } => {
                    if let Some(frgb) = *fill_rgb {
                        fill_rect(&mut surface, *x_pt, *y_pt, *w_pt, *h_pt, frgb, 1.0);
                    }
                    if let Some(srgb) = *stroke_rgb {
                        stroke_rect(&mut surface, *x_pt, *y_pt, *w_pt, *h_pt, srgb, (*stroke_w).max(0.5));
                    }
                    let mut cy = *y_pt + *inset_t;
                    let inner_x = *x_pt + *inset_l;
                    let inner_w = (*w_pt - *inset_l - *inset_r).max(20.0);
                    let is_bare_textbox = fill_rgb.is_none() && stroke_rgb.is_none();
                    for para in paras {
                        if para.runs.is_empty() {
                            cy += 8.0;
                            continue;
                        }
                        let runs: Vec<DocxRun> = para
                            .runs
                            .iter()
                            .map(|r| DocxRun {
                                text: r.text.clone(),
                                bold: r.bold,
                                italic: r.italic,
                                underline: r.underline,
                                font_size_pt: Some(r.font_size_pt),
                                font_family: r.font_family.clone(),
                                color: Some(format!("{:02X}{:02X}{:02X}", r.color.0, r.color.1, r.color.2)),
                                ..Default::default()
                            })
                            .collect();
                        let def_sz = para.runs[0].font_size_pt;
                        let bullet_indent = if para.bullet.is_some() { 14.0 } else { 0.0 };
                        let mut wrap_w = (inner_w - bullet_indent).max(16.0);
                        // Avoid spurious wrap on single-line bare textboxes when substituted
                        // font metrics (e.g. Arial vs Roboto/Helvetica) are wider than box width.
                        if is_bare_textbox && paras.len() == 1 && !para.runs.iter().any(|r| r.text.contains('\n')) {
                            let is_single_line_box = *h_pt <= def_sz * 1.65;
                            let nat_w: f32 = para
                                .runs
                                .iter()
                                .map(|r| {
                                    resolve_font(r.font_family.as_deref(), r.bold, r.italic)
                                        .map(|f| measure_text_with_fallback(&r.text, &f, r.font_size_pt, r.bold, r.italic))
                                        .unwrap_or(0.0)
                                })
                                .sum();
                            let max_factor = if is_single_line_box { 1.50 } else { 1.25 };
                            if nat_w + 8.0 > wrap_w && nat_w <= wrap_w * max_factor {
                                wrap_w = (nat_w + 8.0).min((pres.width_pt - inner_x - bullet_indent - 6.0).max(wrap_w));
                            }
                        }
                        let lines = layout_runs(&runs, wrap_w, def_sz, false, 1.18)?;
                        let para_rtl = paragraph_is_rtl(&lines);
                        for (li, line) in lines.iter().enumerate() {
                            if li == 0 {
                                if let Some(ref b) = para.bullet {
                                    if let Ok(bf) = resolve_font(Some("Arial"), false, false) {
                                        draw_text_line(&mut surface, inner_x, cy + line.ascent_pt, &bf, def_sz, b, para.runs[0].color, false, false);
                                    }
                                }
                            }
                            draw_layout_line(&mut surface, line, inner_x + bullet_indent, wrap_w, cy, Some(&para.align), para_rtl);
                            cy += line.height_pt;
                        }
                        cy += 4.0;
                    }
                }
            }
        }

        surface.finish();
        page.finish();
    }

    finish_document(doc)
}

// ---------------------------------------------------------------------------
// Pure-Rust PDF -> PDF/A-2b archival converter
// ---------------------------------------------------------------------------

#[cfg(feature = "pdf-import")]
struct TempDirGuard(PathBuf);

#[cfg(feature = "pdf-import")]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(feature = "pdf-import")]
pub(crate) fn render_pdf_slice_to_pdfa(pdf_bytes: &[u8], title: Option<&str>) -> OfficeResult<Vec<u8>> {
    let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!("ralvah_pdfa_src_{}", Uuid::new_v4())));
    fs::create_dir_all(&tmp_guard.0)
        .map_err(|e| OfficeError::Io(format!("Failed to create temp dir: {e}")))?;
    let src_pdf = tmp_guard.0.join("input.pdf");
    fs::write(&src_pdf, pdf_bytes)
        .map_err(|e| OfficeError::Io(format!("Failed to write temp PDF: {e}")))?;
    render_pdf_bytes_to_pdfa(&src_pdf, title)
}

#[cfg(feature = "pdf-import")]
fn render_pdf_bytes_to_pdfa(input_pdf_path: &Path, title: Option<&str>) -> OfficeResult<Vec<u8>> {
    let pdfium = bind_pdfium()?;
    let src_doc = pdfium
        .load_pdf_from_file(input_pdf_path, None)
        .map_err(|e| OfficeError::Pdf(format!("Failed to open PDF '{}': {e}", input_pdf_path.display())))?;
    let page_count = src_doc.pages().len();
    if page_count == 0 {
        return Err(OfficeError::Parse("Input PDF has no pages".to_string()));
    }
    let mut page_sizes = Vec::with_capacity(page_count as usize);
    for i in 0..page_count {
        let src_page = src_doc
            .pages()
            .get(i)
            .map_err(|e| OfficeError::Pdf(format!("Failed to read page {}: {e}", i + 1)))?;
        page_sizes.push((src_page.width().value.max(72.0), src_page.height().value.max(72.0)));
    }
    drop(src_doc);

    let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!("ralvah_pdfa_img_{}", Uuid::new_v4())));
    let img_paths = ralvah_pdf::pdf_to_images(
        input_pdf_path,
        &tmp_guard.0,
        ralvah_pdf::ImageOutputFormat::Jpeg,
        200,
    )?;

    let mut out_doc = make_document(true, title).map_err(map_render_err)?;
    for (idx, (w_pt, h_pt)) in page_sizes.into_iter().enumerate() {
        let img_path = img_paths
            .get(idx)
            .ok_or_else(|| OfficeError::Render(format!("Missing rendered image for page {}", idx + 1)))?;
        let jpeg_bytes = fs::read(img_path)
            .map_err(|e| OfficeError::Io(format!("Failed to read rendered page {}: {e}", idx + 1)))?;
        let img = Image::from_jpeg(Data::from(jpeg_bytes), false)
            .map_err(OfficeError::Render)?;

        let settings = PageSettings::from_wh(w_pt, h_pt)
            .ok_or_else(|| OfficeError::Render("Invalid page size for PDF/A-2b".to_string()))?;
        let mut page = out_doc.start_page_with(settings);
        let mut surface = page.surface();
        draw_image_at(&mut surface, img, 0.0, 0.0, w_pt, h_pt);
        surface.finish();
        page.finish();
    }

    finish_document(out_doc).map_err(map_render_err)
}

// ---------------------------------------------------------------------------
// Public Native Conversion Entry Points
// ---------------------------------------------------------------------------

fn map_render_err(msg: String) -> OfficeError {
    if msg.contains("No usable TrueType/OpenType font") {
        OfficeError::NoFonts(msg)
    } else {
        OfficeError::Render(msg)
    }
}

fn extract_html_body(raw: &str) -> String {
    static SCRIPT_STYLE_RE: OnceLock<regex::Regex> = OnceLock::new();
    static BODY_RE: OnceLock<regex::Regex> = OnceLock::new();
    let script_re = SCRIPT_STYLE_RE.get_or_init(|| {
        regex::Regex::new(r"(?is)<script[^>]*>.*?</script>|<style[^>]*>.*?</style>").unwrap()
    });
    let safe = script_re.replace_all(raw, "").to_string();
    let body_re = BODY_RE.get_or_init(|| regex::Regex::new(r"(?is)<body[^>]*>(.*?)</body>").unwrap());
    body_re
        .captures(&safe)
        .map(|c| c[1].trim().to_string())
        .unwrap_or_else(|| safe.trim().to_string())
}

pub(crate) fn html_str_to_pdf_bytes_native(
    html: &str,
    page_meta: Option<&PageLayoutMeta>,
    pdfa_2b: bool,
) -> OfficeResult<Vec<u8>> {
    let body = extract_html_body(html);
    let blocks = parse_html_to_docx_blocks(&body);
    let mut renderer = RichTextRenderer::new(page_meta, None, None, pdfa_2b, None).map_err(map_render_err)?;
    renderer.render_blocks(&blocks).map_err(map_render_err)
}

fn render_bytes_to_pdf_with_title(
    bytes: &[u8],
    format: OfficeFormat,
    pdfa_2b: bool,
    title: Option<&str>,
) -> OfficeResult<Vec<u8>> {
    match format {
        OfficeFormat::Docx => {
            let (html, _plain, page_meta) = parse_docx_slice(bytes).map_err(OfficeError::Parse)?;
            let (hdr, ftr) = extract_docx_header_footer_slice(bytes);
            let blocks = parse_html_to_docx_blocks(&html);
            let mut renderer =
                RichTextRenderer::new(page_meta.as_ref(), hdr, ftr, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Odt => {
            let (html, _plain, page_meta) = parse_odt_slice(bytes).map_err(OfficeError::Parse)?;
            let blocks = parse_html_to_docx_blocks(&html);
            let mut renderer =
                RichTextRenderer::new(page_meta.as_ref(), None, None, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Rtf => {
            let (html, _plain, page_meta) = parse_rtf_slice(bytes).map_err(OfficeError::Parse)?;
            let blocks = parse_html_to_docx_blocks(&html);
            let mut renderer =
                RichTextRenderer::new(page_meta.as_ref(), None, None, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Html => {
            let raw = std::str::from_utf8(bytes)
                .map_err(|e| OfficeError::Parse(format!("Invalid UTF-8 in HTML: {e}")))?;
            let body = extract_html_body(raw);
            let blocks = parse_html_to_docx_blocks(&body);
            let mut renderer =
                RichTextRenderer::new(None, None, None, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Markdown => {
            let raw = std::str::from_utf8(bytes)
                .map_err(|e| OfficeError::Parse(format!("Invalid UTF-8 in Markdown: {e}")))?;
            let html = markdown_to_html(raw);
            let blocks = parse_html_to_docx_blocks(&html);
            let mut renderer =
                RichTextRenderer::new(None, None, None, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Txt => {
            let raw = std::str::from_utf8(bytes)
                .map_err(|e| OfficeError::Parse(format!("Invalid UTF-8 in TXT: {e}")))?;
            let html = plain_text_to_html(raw);
            let blocks = parse_html_to_docx_blocks(&html);
            let mut renderer =
                RichTextRenderer::new(None, None, None, pdfa_2b, title).map_err(map_render_err)?;
            renderer.render_blocks(&blocks).map_err(map_render_err)
        }
        OfficeFormat::Xlsx | OfficeFormat::Xls | OfficeFormat::Ods => {
            let (sheets, origins) =
                load_spreadsheet_with_origins(bytes, format.as_ext()).map_err(OfficeError::Parse)?;
            let layouts = if format == OfficeFormat::Xlsx {
                Some(parse_xlsx_sheet_layouts(bytes, &origins))
            } else {
                None
            };
            render_spreadsheet_to_pdf(&sheets, layouts.as_deref(), pdfa_2b, title).map_err(map_render_err)
        }
        OfficeFormat::Csv => {
            let mut rdr = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .from_reader(Cursor::new(bytes));
            let mut rows = Vec::new();
            for rec in rdr.records() {
                let record = rec.map_err(|e| OfficeError::Parse(format!("CSV parse error: {e}")))?;
                rows.push(record.iter().map(|s| s.to_string()).collect());
            }
            let name = title.unwrap_or("Sheet1").to_string();
            render_spreadsheet_to_pdf(&[SheetData { name, rows }], None, pdfa_2b, title).map_err(map_render_err)
        }
        OfficeFormat::Pptx => {
            let pres = parse_pptx_visual_slides_slice(bytes).map_err(OfficeError::Parse)?;
            render_presentation_to_pdf(&pres, pdfa_2b, title).map_err(map_render_err)
        }
        OfficeFormat::Odp => {
            let pres = parse_odp_visual_slides_slice(bytes).map_err(OfficeError::Parse)?;
            render_presentation_to_pdf(&pres, pdfa_2b, title).map_err(map_render_err)
        }
    }
}

pub(crate) fn office_bytes_to_pdf_native(
    bytes: &[u8],
    format: OfficeFormat,
    pdfa_2b: bool,
) -> OfficeResult<Vec<u8>> {
    render_bytes_to_pdf_with_title(bytes, format, pdfa_2b, None)
}

fn render_input_to_pdf_bytes(input_path: &Path, pdfa_2b: bool) -> OfficeResult<Vec<u8>> {
    if !input_path.is_file() {
        return Err(OfficeError::Io(format!("File not found: '{}'", input_path.display())));
    }
    let ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let title = input_path.file_stem().and_then(|s| s.to_str());

    if ext == "pdf" && pdfa_2b {
        #[cfg(feature = "pdf-import")]
        {
            return render_pdf_bytes_to_pdfa(input_path, title);
        }
        #[cfg(not(feature = "pdf-import"))]
        {
            let _ = title;
            return Err(OfficeError::FeatureDisabled("pdf-import"));
        }
    }

    let format = OfficeFormat::from_path(input_path)?;
    let bytes = fs::read(input_path)
        .map_err(|e| OfficeError::Io(format!("Failed to read '{}': {e}", input_path.display())))?;
    render_bytes_to_pdf_with_title(&bytes, format, pdfa_2b, title)
}

pub(crate) fn office_to_pdf_native(input_path: &Path, output_path: Option<&Path>) -> OfficeResult<PathBuf> {
    let default_out = input_path.with_extension("pdf");
    let out = output_path.unwrap_or(&default_out);
    let bytes = render_input_to_pdf_bytes(input_path, false)?;
    write_bytes_atomic(out, &bytes)
}

pub(crate) fn html_to_pdf_native(input_path: &Path, output_path: &Path) -> OfficeResult<PathBuf> {
    let bytes = render_input_to_pdf_bytes(input_path, false)?;
    write_bytes_atomic(output_path, &bytes)
}

pub(crate) fn pdf_to_pdfa_native(input_path: &Path, output_path: &Path) -> OfficeResult<PathBuf> {
    let bytes = render_input_to_pdf_bytes(input_path, true)?;
    write_bytes_atomic(output_path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_font_dirs_handles_os_separator_and_commas() {
        #[cfg(windows)]
        let raw = r"C:\fonts\a;C:\fonts\b,C:\fonts\c";
        #[cfg(not(windows))]
        let raw = "/usr/share/fonts/a:/usr/share/fonts/b,/usr/share/fonts/c";

        let dirs = split_font_dirs(raw);
        assert_eq!(dirs.len(), 3, "Expected 3 font dirs, got {dirs:?}");
    }

    #[test]
    fn test_tokenize_glues_temperature_unit() {
        let toks = tokenize_run_text("الحرارة 39.0 °C. اليوم");
        let texts: Vec<&str> = toks.iter().map(|(t, _)| t.as_str()).collect();
        assert!(
            texts.contains(&"39.0 °C."),
            "expected temperature and unit glued together, got: {texts:?}"
        );
    }

    #[test]
    fn test_order_line_items_bidi_preserves_embedded_ltr() {
        let font = resolve_font(None, false, false).expect("system font");
        let mk_item = |s: &str, is_space: bool| LineItem::Text {
            text: s.to_string(),
            font: Arc::clone(&font),
            font_size_pt: 10.0,
            width_pt: 10.0,
            baseline_offset_pt: 0.0,
            color: (0, 0, 0),
            bg_color: None,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            is_space,
        };
        // Logical: ["ضغط", " ", "118/74", " ", "mmHg", " ", "و", " ", "SpO2", " ", "90%"]
        let items = vec![
            mk_item("ضغط", false),
            mk_item(" ", true),
            mk_item("118/74", false),
            mk_item(" ", true),
            mk_item("mmHg", false),
            mk_item(" ", true),
            mk_item("و", false),
            mk_item(" ", true),
            mk_item("SpO2", false),
            mk_item(" ", true),
            mk_item("90%", false),
        ];
        let (is_rtl, visual) = order_line_items_bidi(&items, None);
        assert!(is_rtl, "expected RTL base direction");
        let rendered: String = visual
            .iter()
            .map(|(idx, _)| match &items[*idx] {
                LineItem::Text { text, .. } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(rendered, "SpO2 90% و 118/74 mmHg ضغط");
        let spo2_dir = visual.iter().find(|(idx, _)| *idx == 8).unwrap().1;
        let ar_dir = visual.iter().find(|(idx, _)| *idx == 0).unwrap().1;
        assert_eq!(spo2_dir, TextDirection::LeftToRight);
        assert_eq!(ar_dir, TextDirection::RightToLeft);

        // Trailing Arabic comma (،) must not flip embedded LTR measurement tokens to RTL.
        let with_ar_comma = vec![
            mk_item("ضغط", false),
            mk_item(" ", true),
            mk_item("118/74", false),
            mk_item(" ", true),
            mk_item("mmHg،", false),
            mk_item(" ", true),
            mk_item("39.0 °C،", false),
        ];
        let (_, vis_comma) = order_line_items_bidi(&with_ar_comma, None);
        let mmhg_dir = vis_comma.iter().find(|(idx, _)| *idx == 4).unwrap().1;
        let temp_dir = vis_comma.iter().find(|(idx, _)| *idx == 6).unwrap().1;
        assert_eq!(mmhg_dir, TextDirection::LeftToRight);
        assert_eq!(temp_dir, TextDirection::LeftToRight);

        // Arabic-Indic digits (٣٨٫٦, ١٢٢/٧٨) must also stay LTR inside an RTL line.
        let with_ar_digits = vec![
            mk_item("الأرقام:", false),
            mk_item(" ", true),
            mk_item("٣٨٫٦", false),
            mk_item(" ", true),
            mk_item("درجة،", false),
            mk_item(" ", true),
            mk_item("١٢٢/٧٨", false),
        ];
        let (is_rtl_digits, vis_digits) = order_line_items_bidi(&with_ar_digits, None);
        assert!(is_rtl_digits);
        assert_eq!(
            vis_digits.iter().find(|(idx, _)| *idx == 2).unwrap().1,
            TextDirection::LeftToRight
        );
        assert_eq!(
            vis_digits.iter().find(|(idx, _)| *idx == 6).unwrap().1,
            TextDirection::LeftToRight
        );

        // Wrapped Arabic paragraph whose line 2 starts with LTR "38.6 °C،"
        let line1 = LayoutLine {
            items: vec![mk_item("المريضة", false), mk_item(" ", true), mk_item("درجة", false)],
            width_pt: 50.0,
            ascent_pt: 8.0,
            height_pt: 12.0,
            is_last_in_para: false,
        };
        let line2_items = vec![
            mk_item("38.6 °C،", false),
            mk_item(" ", true),
            mk_item("الأرقام", false),
            mk_item(" ", true),
            mk_item("الهندية:", false),
            mk_item(" ", true),
            mk_item("٣٨٫٦", false),
            mk_item(" ", true),
            mk_item("درجة،", false),
            mk_item(" ", true),
            mk_item("١٢٢/٧٨.", false),
        ];
        let line2 = LayoutLine {
            items: line2_items.clone(),
            width_pt: 120.0,
            ascent_pt: 8.0,
            height_pt: 12.0,
            is_last_in_para: true,
        };
        let para_lines = vec![line1, line2];
        let para_rtl = paragraph_is_rtl(&para_lines);
        assert!(para_rtl, "wrapped paragraph starting with Arabic must be RTL");
        let (is_rtl_l2, vis_l2) = order_line_items_bidi(&line2_items, Some(para_rtl));
        assert!(is_rtl_l2);
        // Line 2 visually places "38.6 °C،" on the RIGHT (last item) and "١٢٢/٧٨." on the LEFT (first item)
        assert_eq!(vis_l2.last().unwrap().0, 0);
        assert_eq!(vis_l2.last().unwrap().1, TextDirection::LeftToRight);
        assert_eq!(vis_l2.first().unwrap().0, 10);
        assert_eq!(vis_l2.first().unwrap().1, TextDirection::LeftToRight);
        assert_eq!(
            vis_l2.iter().find(|(idx, _)| *idx == 6).unwrap().1,
            TextDirection::LeftToRight
        );

        // Parenthetical English + numbers inside Arabic line (UAX #9).
        let with_paren = vec![
            mk_item("إجمالي", false),
            mk_item(" ", true),
            mk_item("السوائل", false),
            mk_item(" ", true),
            mk_item("(Intake)", false),
            mk_item(" ", true),
            mk_item("122/78", false),
            mk_item(" ", true),
            mk_item("mmHg،", false),
            mk_item(" ", true),
            mk_item("٣٨٫٦", false),
        ];
        let (is_rtl_p, vis_p) = order_line_items_bidi(&with_paren, Some(true));
        assert!(is_rtl_p);
        assert_eq!(vis_p.len(), with_paren.len(), "no item duplicated or dropped");
        assert_eq!(
            vis_p.iter().find(|(idx, _)| *idx == 4).unwrap().1,
            TextDirection::LeftToRight
        );
        assert_eq!(
            vis_p.iter().find(|(idx, _)| *idx == 6).unwrap().1,
            TextDirection::LeftToRight
        );
        assert_eq!(
            vis_p.iter().find(|(idx, _)| *idx == 10).unwrap().1,
            TextDirection::LeftToRight
        );
    }

    #[test]
    fn test_dashed_callout_renders_to_pdf_and_pdfa() {
        let html = r#"<div data-callout="true" style="background:#f8fafc; border:1pt dashed #64748b; padding:6pt;"><p>Dashed note</p></div>"#;
        let pdf = render_bytes_to_pdf_with_title(html.as_bytes(), OfficeFormat::Html, false, None).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
        let pdfa = render_bytes_to_pdf_with_title(html.as_bytes(), OfficeFormat::Html, true, None).unwrap();
        assert!(pdfa.starts_with(b"%PDF-"));
    }

    #[cfg(feature = "pdf-import")]
    #[test]
    fn test_docx_footer_dynamic_page_field() {
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};
        use std::io::Write;

        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>First page body</w:t></w:r></w:p>
    <w:p><w:pPr><w:pageBreakBefore/></w:pPr><w:r><w:t>Second page body</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
        let footer_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p>
    <w:r><w:t xml:space="preserve">Page </w:t></w:r>
    <w:r><w:fldChar w:fldCharType="begin"/></w:r>
    <w:r><w:instrText xml:space="preserve"> PAGE </w:instrText></w:r>
    <w:r><w:fldChar w:fldCharType="separate"/></w:r>
    <w:r><w:t>99</w:t></w:r>
    <w:r><w:fldChar w:fldCharType="end"/></w:r>
  </w:p>
</w:ftr>"#;
        let mut cur = Cursor::new(Vec::new());
        {
            let mut z = ZipWriter::new(&mut cur);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            z.start_file("[Content_Types].xml", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#).unwrap();
            z.start_file("word/document.xml", opts).unwrap();
            z.write_all(doc_xml.as_bytes()).unwrap();
            z.start_file("word/footer1.xml", opts).unwrap();
            z.write_all(footer_xml.as_bytes()).unwrap();
            z.finish().unwrap();
        }
        let pdf_bytes = render_bytes_to_pdf_with_title(&cur.into_inner(), OfficeFormat::Docx, false, None).unwrap();
        let pdfium = bind_pdfium().unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&pdf_bytes, None).unwrap();
        assert_eq!(doc.pages().len(), 2);
        let p1 = doc.pages().get(0).unwrap().text().unwrap().all();
        let p2 = doc.pages().get(1).unwrap().text().unwrap().all();
        assert!(p1.contains("Page 1"), "expected 'Page 1' on page 1, got: {p1:?}");
        assert!(p2.contains("Page 2"), "expected 'Page 2' on page 2, got: {p2:?}");
        assert!(!p1.contains("99") && !p2.contains("99"), "stale cached field text must be replaced");
    }

    #[cfg(feature = "pdf-import")]
    fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let mut cur = Cursor::new(Vec::new());
        {
            let mut z = ZipWriter::new(&mut cur);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, data) in entries {
                z.start_file(*name, opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        }
        cur.into_inner()
    }

    #[cfg(feature = "pdf-import")]
    #[test]
    fn test_pptx_master_layout_theme_inheritance() {
        let pres = br#"<?xml version="1.0" encoding="UTF-8"?><p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:sldSz cx="12192000" cy="6858000"/></p:presentation>"#;
        let theme = br#"<?xml version="1.0" encoding="UTF-8"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:themeElements><a:clrScheme><a:dk1><a:srgbClr val="0F172A"/></a:dk1><a:lt1><a:srgbClr val="F8FAFC"/></a:lt1><a:accent1><a:srgbClr val="1E3A8A"/></a:accent1><a:accent2><a:srgbClr val="F59E0B"/></a:accent2></a:clrScheme><a:fontScheme><a:majorFont><a:latin typeface="Georgia"/></a:majorFont><a:minorFont><a:latin typeface="Calibri"/></a:minorFont></a:fontScheme></a:themeElements></a:theme>"#;
        let master = br#"<?xml version="1.0" encoding="UTF-8"?><p:sldMaster xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:bg><p:bgPr><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></p:bgPr></p:bg><p:spTree><p:sp><p:spPr><a:xfrm><a:off x="0" y="6400800"/><a:ext cx="12192000" cy="457200"/></a:xfrm><a:solidFill><a:schemeClr val="dk1"/></a:solidFill></p:spPr><p:txBody><a:bodyPr/><a:p><a:r><a:rPr sz="1100"><a:solidFill><a:schemeClr val="lt1"/></a:solidFill></a:rPr><a:t>MASTER_FOOTER_STATIC</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="609600" y="457200"/><a:ext cx="10972800" cy="1143000"/></a:xfrm></p:spPr><p:txBody><a:bodyPr/><a:p><a:r><a:t>Click to edit Master title style</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld><p:txStyles><p:titleStyle><a:lvl1pPr><a:defRPr sz="3400" b="1"><a:solidFill><a:schemeClr val="accent2"/></a:solidFill><a:latin typeface="+mj-lt"/></a:defRPr></a:lvl1pPr></p:titleStyle><p:bodyStyle><a:lvl1pPr><a:defRPr sz="1800"><a:solidFill><a:schemeClr val="lt1"/></a:solidFill><a:latin typeface="+mn-lt"/></a:defRPr></a:lvl1pPr></p:bodyStyle></p:txStyles></p:sldMaster>"#;
        let layout = br#"<?xml version="1.0" encoding="UTF-8"?><p:sldLayout xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="609600" y="533400"/><a:ext cx="10972800" cy="990600"/></a:xfrm></p:spPr></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="609600" y="1905000"/><a:ext cx="10972800" cy="3962400"/></a:xfrm></p:spPr></p:sp></p:spTree></p:cSld></p:sldLayout>"#;
        let layout_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/></Relationships>"#;
        let slide1 = br#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:bodyPr/><a:p><a:r><a:t>Inherited Title</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:bodyPr/><a:p><a:r><a:t>Inherited Body</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/></Relationships>"#;
        let pptx = build_zip_bytes(&[
            ("ppt/presentation.xml", pres),
            ("ppt/theme/theme1.xml", theme),
            ("ppt/slideMasters/slideMaster1.xml", master),
            ("ppt/slideLayouts/slideLayout1.xml", layout),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
            ("ppt/slides/slide1.xml", slide1),
            ("ppt/slides/_rels/slide1.xml.rels", slide_rels),
        ]);
        let pdf_bytes = render_bytes_to_pdf_with_title(&pptx, OfficeFormat::Pptx, false, None).unwrap();
        let pdfium = bind_pdfium().unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&pdf_bytes, None).unwrap();
        let p0 = doc.pages().get(0).unwrap();
        let txt = p0.text().unwrap().all();
        assert!(txt.contains("Inherited Title") && txt.contains("Inherited Body"));
        assert!(txt.contains("MASTER_FOOTER_STATIC"));
        assert!(!txt.contains("Click to edit"), "master placeholder hint text must not render");
        let rendered = ralvah_pdf::render_pdf_bytes_to_rgb(&pdf_bytes, 72).unwrap();
        let corner = rendered[0].0.get_pixel(10, 10);
        assert!(corner[2] > corner[0].saturating_add(40), "expected inherited dark blue bg pixel, got {corner:?}");
    }

    #[cfg(feature = "pdf-import")]
    #[test]
    fn test_docx_keep_next_prevents_orphan_heading() {
        let make_docx = |with_keep_next: bool| {
            let mut body = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
            );
            // Compact page (220pt tall, 36pt top/bottom margins -> ~148pt body height).
            // 5 short paragraphs with 12pt after-spacing take ~124pt, leaving ~24pt free:
            // enough for KEEPNEXT_HEADING alone (~17pt), NOT enough for heading + 2 lines of body (~42pt).
            for i in 1..=5 {
                body.push_str(&format!(
                    r#"<w:p><w:pPr><w:spacing w:after="240"/></w:pPr><w:r><w:t>Filler line {i:02}</w:t></w:r></w:p>"#
                ));
            }
            if with_keep_next {
                body.push_str(
                    r#"<w:p><w:pPr><w:keepNext/><w:keepLines/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>KEEPNEXT_HEADING</w:t></w:r></w:p>"#,
                );
            } else {
                body.push_str(
                    r#"<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>KEEPNEXT_HEADING</w:t></w:r></w:p>"#,
                );
            }
            body.push_str(
                r#"<w:p><w:r><w:t>KEEPNEXT_BODY: This multi-line clinical paragraph exceeds the remaining space on page one so the heading with keepNext must move to page two alongside it. Adding extra words guarantees clean wrapping across four lines on a compact page.</w:t></w:r></w:p>
                   <w:sectPr><w:pgSz w:w="11906" w:h="4400"/><w:pgMar w:top="720" w:right="1080" w:bottom="720" w:left="1080"/></w:sectPr>
                   </w:body></w:document>"#,
            );
            build_zip_bytes(&[("word/document.xml", body.as_bytes())])
        };

        let pdfium = bind_pdfium().unwrap();

        let ctrl_pdf = render_bytes_to_pdf_with_title(&make_docx(false), OfficeFormat::Docx, false, None).unwrap();
        let ctrl_doc = pdfium.load_pdf_from_byte_slice(&ctrl_pdf, None).unwrap();
        assert!(ctrl_doc.pages().len() >= 2, "control expected overflow to page 2");
        let ctrl_p1 = ctrl_doc.pages().get(0).unwrap().text().unwrap().all();
        assert!(ctrl_p1.contains("KEEPNEXT_HEADING"), "control without keepNext should keep heading on page 1");

        let pdf_bytes = render_bytes_to_pdf_with_title(&make_docx(true), OfficeFormat::Docx, false, None).unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&pdf_bytes, None).unwrap();
        assert!(doc.pages().len() >= 2, "expected overflow to page 2");
        let p1 = doc.pages().get(0).unwrap().text().unwrap().all();
        let p2 = doc.pages().get(1).unwrap().text().unwrap().all();
        assert!(
            !p1.contains("KEEPNEXT_HEADING") && p2.contains("KEEPNEXT_HEADING") && p2.contains("KEEPNEXT_BODY"),
            "keepNext must move heading onto page 2 alongside its body (p1_h={}, p2_h={}, p2_b={})",
            p1.contains("KEEPNEXT_HEADING"),
            p2.contains("KEEPNEXT_HEADING"),
            p2.contains("KEEPNEXT_BODY")
        );
    }

    #[cfg(feature = "pdf-import")]
    #[test]
    fn test_docx_two_columns_and_floating_table_wrap() {
        let mut doc_xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
               <w:tbl><w:tblPr><w:tblW w:w="3000" w:type="dxa"/><w:tblpPr w:tblpXSpec="right"/></w:tblPr>
                 <w:tblGrid><w:gridCol w:w="1500"/><w:gridCol w:w="1500"/></w:tblGrid>
                 <w:tr><w:tc><w:p><w:r><w:t>Vital</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>98%</w:t></w:r></w:p></w:tc></w:tr>
               </w:tbl>
               <w:p><w:r><w:t>WRAP_LEFT_TEXT flowing beside the right-aligned floating table.</w:t></w:r></w:p>
               <w:p><w:pPr><w:sectPr><w:cols w:num="1"/></w:sectPr></w:pPr></w:p>"#,
        );
        for i in 1..=20 {
            doc_xml.push_str(&format!(
                r#"<w:p><w:pPr><w:spacing w:after="120"/></w:pPr><w:r><w:t>COL_ITEM_{i:02}: Editorial column text comparing clinical wait times and readmission rates across wards.</w:t></w:r></w:p>"#
            ));
        }
        doc_xml.push_str(
            r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1080" w:right="1080" w:bottom="1080" w:left="1080"/><w:cols w:num="2" w:space="720"/></w:sectPr></w:body></w:document>"#,
        );
        let docx = build_zip_bytes(&[("word/document.xml", doc_xml.as_bytes())]);
        let pdf_bytes = render_bytes_to_pdf_with_title(&docx, OfficeFormat::Docx, false, None).unwrap();
        let pdfium = bind_pdfium().unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&pdf_bytes, None).unwrap();
        assert!(doc.pages().len() >= 2);
        let p2_text = doc.pages().get(1).unwrap().text().unwrap().all();
        assert!(p2_text.contains("COL_ITEM_01") && p2_text.contains("COL_ITEM_20"));
        let rendered = ralvah_pdf::render_pdf_bytes_to_rgb(&pdf_bytes, 72).unwrap();
        let img = &rendered[1].0;
        let w = img.width();
        let h = img.height();
        let dark_in_band = |x0: u32, x1: u32| -> usize {
            let mut count = 0usize;
            for y in (h / 10)..(h * 9 / 10) {
                for x in x0..x1 {
                    let p = img.get_pixel(x, y);
                    if p[0] < 120 && p[1] < 120 && p[2] < 120 {
                        count += 1;
                    }
                }
            }
            count
        };
        let left_ink = dark_in_band(w / 10, w * 44 / 100);
        let gutter_ink = dark_in_band(w * 48 / 100, w * 52 / 100);
        let right_ink = dark_in_band(w * 54 / 100, w * 9 / 10);
        assert!(left_ink > 100 && right_ink > 100, "expected ink in both columns (left={left_ink}, right={right_ink})");
        assert_eq!(gutter_ink, 0, "expected clean vertical gutter between columns, got {gutter_ink} dark px");
    }

    #[cfg(feature = "pdf-import")]
    #[test]
    fn test_xlsx_merged_cells_and_col_widths() {
        let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
        let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        let wb = br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Merged" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let sheet = br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cols><col min="1" max="1" width="12" customWidth="1"/><col min="2" max="3" width="10" customWidth="1"/><col min="4" max="4" width="42" customWidth="1"/></cols><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>WIDE_MERGED_BANNER_HEADER_SINGLE_LINE</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>GroupA</t></is></c><c r="B2"><v>10</v></c><c r="C2"><v>20</v></c><c r="D2" t="inlineStr"><is><t>Detailed clinical note inside wide column D</t></is></c></row><row r="3"><c r="B3"><v>30</v></c><c r="C3"><v>40</v></c><c r="D3" t="inlineStr"><is><t>Second note</t></is></c></row><row r="4"><c r="B4"><v>50</v></c><c r="C4"><v>60</v></c><c r="D4" t="inlineStr"><is><t>Third note</t></is></c></row></sheetData><mergeCells count="2"><mergeCell ref="A1:D1"/><mergeCell ref="A2:A4"/></mergeCells></worksheet>"#;
        let xlsx = build_zip_bytes(&[
            ("[Content_Types].xml", ct),
            ("_rels/.rels", rels),
            ("xl/workbook.xml", wb),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let pdf_bytes = render_bytes_to_pdf_with_title(&xlsx, OfficeFormat::Xlsx, false, None).unwrap();
        let pdfium = bind_pdfium().unwrap();
        let doc = pdfium.load_pdf_from_byte_slice(&pdf_bytes, None).unwrap();
        let p0 = doc.pages().get(0).unwrap();
        let txt = p0.text().unwrap().all();
        assert!(txt.contains("WIDE_MERGED_BANNER_HEADER_SINGLE_LINE"));
        assert!(txt.contains("GroupA") && txt.contains("Third note"));
        let visual = ralvah_pdf::layout::extract_pdf_visual_document_bytes(&pdf_bytes).unwrap();
        let html = &visual.pages[0].html;
        assert!(html.contains("WIDE_MERGED_BANNER_HEADER_SINGLE_LINE"), "merged banner must stay contiguous on one line");
        let rendered = ralvah_pdf::render_pdf_bytes_to_rgb(&pdf_bytes, 72).unwrap();
        let img = &rendered[0].0;
        let mut banner_rows_with_ink = 0usize;
        // Row 1 banner sits near the top of the sheet table (y ~ 62..84pt at 72 DPI).
        for y in 62..84 {
            let mut row_ink = false;
            for x in 40..(img.width() - 40) {
                let p = img.get_pixel(x, y);
                if p[0] < 90 && p[1] < 90 && p[2] < 90 {
                    row_ink = true;
                    break;
                }
            }
            if row_ink {
                banner_rows_with_ink += 1;
            }
        }
        assert!(
            banner_rows_with_ink > 0 && banner_rows_with_ink <= 12,
            "expected merged banner text on a single line (<=12px tall), got {banner_rows_with_ink}px"
        );
    }
}
