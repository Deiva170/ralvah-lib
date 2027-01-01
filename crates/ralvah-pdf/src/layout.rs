use crate::error::{PdfError, PdfResult};
use crate::ops::bind_pdfium;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::ImageFormat;
use pdfium_render::prelude::{
    PdfDocument, PdfFontWeight, PdfMatrix, PdfPageObject, PdfPageObjectCommon,
    PdfPageObjectsCommon, PdfPageText, PdfPathFillMode, PdfPathSegmentType, PdfPathSegments,
    PdfRenderConfig,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Public IR & Metadata Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PageLayoutMeta {
    pub width_pt: f32,
    pub height_pt: f32,
    pub margin_top_pt: f32,
    pub margin_right_pt: f32,
    pub margin_bottom_pt: f32,
    pub margin_left_pt: f32,
}

impl Default for PageLayoutMeta {
    fn default() -> Self {
        Self {
            width_pt: 595.3,
            height_pt: 841.9,
            margin_top_pt: 54.0,
            margin_right_pt: 54.0,
            margin_bottom_pt: 54.0,
            margin_left_pt: 54.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableBorderStyle {
    None,
    HorizontalOnly,
    Grid,
}

impl TableBorderStyle {
    pub fn as_attr(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::HorizontalOnly => "horizontal",
            Self::Grid => "grid",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedCell {
    pub text: String,
    pub bg_color_hex: Option<String>,
    pub text_color_hex: Option<String>,
    pub is_header: bool,
    pub bold: bool,
    pub align: String,
    pub colspan: usize,
    pub rowspan: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedTable {
    pub col_widths_pct: Vec<f32>,
    pub border_style: TableBorderStyle,
    pub border_color: String,
    pub border_width_pt: f32,
    pub rows: Vec<Vec<ExtractedCell>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PptxElement {
    Rect {
        x_pt: f32,
        y_top_pt: f32,
        w_pt: f32,
        h_pt: f32,
        fill_hex: Option<String>,
        stroke_hex: Option<String>,
        stroke_pt: f32,
    },
    TextBox {
        x_pt: f32,
        y_top_pt: f32,
        w_pt: f32,
        h_pt: f32,
        text: String,
        font_size_pt: f32,
        font_family: String,
        color_hex: String,
        bold: bool,
        italic: bool,
        align: String,
    },
    Image {
        x_pt: f32,
        y_top_pt: f32,
        w_pt: f32,
        h_pt: f32,
        png_bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PptxPageSlide {
    pub page_index: usize,
    pub width_pt: f32,
    pub height_pt: f32,
    pub elements: Vec<PptxElement>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XlsxPageTables {
    pub page_index: usize,
    pub tables: Vec<ExtractedTable>,
    pub fallback_rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedPageModel {
    pub page_index: usize,
    pub width_pt: f32,
    pub height_pt: f32,
    pub html: String,
    pub tables: Vec<ExtractedTable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdfVisualDocument {
    pub html: String,
    pub page_meta: PageLayoutMeta,
    pub pages: Vec<ExtractedPageModel>,
}

// ---------------------------------------------------------------------------
// Internal Geometry Types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct PdfBox {
    left: f32,
    bottom: f32,
    right: f32,
    top: f32,
}

impl PdfBox {
    fn from_pts(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self {
            left: x0.min(x1),
            bottom: y0.min(y1),
            right: x0.max(x1),
            top: y0.max(y1),
        }
    }
    fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }
    fn height(&self) -> f32 {
        (self.top - self.bottom).max(0.0)
    }
    fn area(&self) -> f32 {
        self.width() * self.height()
    }
    fn cx(&self) -> f32 {
        (self.left + self.right) * 0.5
    }
    fn cy(&self) -> f32 {
        (self.bottom + self.top) * 0.5
    }
    fn contains_point(&self, x: f32, y: f32, tol: f32) -> bool {
        x >= self.left - tol
            && x <= self.right + tol
            && y >= self.bottom - tol
            && y <= self.top + tol
    }
    fn intersects(&self, other: &PdfBox, tol: f32) -> bool {
        self.left - tol <= other.right
            && self.right + tol >= other.left
            && self.bottom - tol <= other.top
            && self.top + tol >= other.bottom
    }
    fn union(&self, other: &PdfBox) -> PdfBox {
        PdfBox {
            left: self.left.min(other.left),
            bottom: self.bottom.min(other.bottom),
            right: self.right.max(other.right),
            top: self.top.max(other.top),
        }
    }
}

#[derive(Clone, Debug)]
struct HLine {
    y: f32,
    x0: f32,
    x1: f32,
    thickness: f32,
    color_hex: String,
    from_rect: bool,
    consumed: bool,
}

impl HLine {
    fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }
}

#[derive(Clone, Debug)]
struct VLine {
    x: f32,
    y0: f32,
    y1: f32,
    thickness: f32,
    from_rect: bool,
    consumed: bool,
}

impl VLine {
    fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

#[derive(Clone, Debug)]
struct PdfRectFill {
    bbox: PdfBox,
    color_hex: String,
    consumed: bool,
}

#[derive(Clone, Debug)]
struct PdfRectStroke {
    bbox: PdfBox,
    thickness: f32,
    color_hex: String,
    consumed: bool,
}

#[derive(Clone, Debug)]
struct PdfTextSpan {
    text: String,
    bbox: PdfBox,
    baseline_y: f32,
    font_size: f32,
    font_family: String,
    color_hex: String,
    bg_color_hex: Option<String>,
    bg_rect_idx: Option<usize>,
    stroke_rect_idx: Option<usize>,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    sup: bool,
    sub: bool,
    ends_with_soft_hyphen: bool,
    consumed: bool,
}

#[derive(Clone, Debug)]
struct PdfImageBlock {
    bbox: PdfBox,
    data_url: String,
    png_bytes: Vec<u8>,
}

struct PageGeometry {
    width_pt: f32,
    height_pt: f32,
    page_bg_hex: Option<String>,
    h_lines: Vec<HLine>,
    v_lines: Vec<VLine>,
    fills: Vec<PdfRectFill>,
    white_fills: Vec<PdfRectFill>,
    strokes: Vec<PdfRectStroke>,
    spans: Vec<PdfTextSpan>,
    images: Vec<PdfImageBlock>,
    complex_vectors: Vec<PdfBox>,
}

#[derive(Clone, Debug)]
struct VisualLine {
    spans: Vec<PdfTextSpan>,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    cy: f32,
    baseline_y: f32,
    max_font_size: f32,
    median_font_size: f32,
}

#[derive(Clone, Debug)]
struct VerticalBlock {
    top_y: f32,
    html: String,
}

// ---------------------------------------------------------------------------
// Text, Color & Font Normalization Helpers
// ---------------------------------------------------------------------------

fn rgb_to_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{:02X}{:02X}{:02X}", r, g, b)
}

fn is_near_white(r: u8, g: u8, b: u8) -> bool {
    r >= 251 && g >= 251 && b >= 251
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn format_pt(pt: f32) -> String {
    let clamped = pt.clamp(6.0, 144.0);
    let rounded = (clamped * 2.0).round() / 2.0;
    if rounded.fract().abs() < 0.01 {
        format!("{:.0}pt", rounded)
    } else {
        format!("{:.1}pt", rounded)
    }
}

fn format_pt_num(pt: f32) -> String {
    let rounded = (pt * 10.0).round() / 10.0;
    if rounded.fract().abs() < 0.05 {
        format!("{:.0}", rounded)
    } else {
        format!("{:.1}", rounded)
    }
}

fn normalize_pdf_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\u{FB00}' => out.push_str("ff"),
            '\u{FB01}' => out.push_str("fi"),
            '\u{FB02}' => out.push_str("fl"),
            '\u{FB03}' => out.push_str("ffi"),
            '\u{FB04}' => out.push_str("ffl"),
            '\u{00A0}' => out.push(' '),
            '\r' | '\n' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[doc(hidden)]
pub fn clean_pdf_font_family(raw_name: &str) -> String {
    let mut name = raw_name.trim().to_string();
    if name.is_empty() {
        return String::new();
    }
    if let Some(plus) = name.find('+') {
        if plus == 6 && name[..6].chars().all(|c| c.is_ascii_uppercase()) {
            name = name[plus + 1..].to_string();
        }
    }
    if let Some(comma) = name.find(',') {
        name.truncate(comma);
    }
    for suffix in [
        "-identity-h",
        "-bolditalic",
        "-boldoblique",
        "-semibolditalic",
        "-semibold",
        "-demibold",
        "-extrabold",
        "-ultrabold",
        "-bold",
        "-italic",
        "-oblique",
        "-regular",
        "-medium",
        "-light",
        "-thin",
        "-black",
        "-heavy",
        "-roman",
        "-psmt",
        "-mt",
        "-ps",
    ] {
        if name.len() > suffix.len() {
            let cut = name.len() - suffix.len();
            if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(suffix) {
                name.truncate(cut);
                break;
            }
        }
    }
    let key: String = name
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    if key.starts_with("helvetica") || key.starts_with("arial") || key == "sans" {
        "Arial".to_string()
    } else if key.starts_with("times") {
        "Times New Roman".to_string()
    } else if key.starts_with("courier") {
        "Courier New".to_string()
    } else if key.starts_with("calibri") {
        "Calibri".to_string()
    } else if key.starts_with("cambria") {
        "Cambria".to_string()
    } else if key.starts_with("georgia") {
        "Georgia".to_string()
    } else if key.starts_with("verdana") {
        "Verdana".to_string()
    } else if key.starts_with("tahoma") {
        "Tahoma".to_string()
    } else if key.starts_with("trebuchet") {
        "Trebuchet MS".to_string()
    } else if key.starts_with("garamond") {
        "Garamond".to_string()
    } else if key.starts_with("roboto") {
        "Roboto".to_string()
    } else if key.starts_with("inter") {
        "Inter".to_string()
    } else if key.starts_with("segoe") {
        "Segoe UI".to_string()
    } else if key.starts_with("liberationsans") || key.starts_with("dejavusans") {
        "Arial".to_string()
    } else if key.starts_with("liberationserif") || key.starts_with("dejavuserif") {
        "Times New Roman".to_string()
    } else if key.starts_with("liberationmono") || key.starts_with("dejavusansmono") {
        "Courier New".to_string()
    } else if key.starts_with("microsoftyahei") || key.starts_with("msyh") {
        "Microsoft YaHei".to_string()
    } else if key.starts_with("yugothic") || key.starts_with("yugoth") {
        "Yu Gothic".to_string()
    } else if key.starts_with("malgungothic") || key.starts_with("malgun") {
        "Malgun Gothic".to_string()
    } else if key.starts_with("meiryo") {
        "Meiryo".to_string()
    } else if key.starts_with("simsun") || key.starts_with("nsimsun") {
        "SimSun".to_string()
    } else if key.starts_with("simhei") {
        "SimHei".to_string()
    } else if key.starts_with("notosanscjk") {
        "Noto Sans CJK".to_string()
    } else {
        name.replace(['"', '\''], "").trim().to_string()
    }
}

fn is_bold_font(weight: Option<PdfFontWeight>, raw_name: &str, family: &str, reenforced: bool) -> bool {
    if reenforced {
        return true;
    }
    if let Some(w) = weight {
        match w {
            PdfFontWeight::Weight600
            | PdfFontWeight::Weight700Bold
            | PdfFontWeight::Weight800
            | PdfFontWeight::Weight900 => return true,
            PdfFontWeight::Custom(v) if v >= 600 => return true,
            _ => {}
        }
    }
    let combined = format!("{raw_name} {family}").to_lowercase();
    ["bold", "black", "heavy", "semibold", "semi-bold", "demibold", "demi"]
        .iter()
        .any(|kw| combined.contains(kw))
}

fn is_italic_font(
    is_italic_flag: bool,
    italic_angle: Option<i32>,
    raw_name: &str,
    family: &str,
) -> bool {
    if is_italic_flag || italic_angle.map(|a| a != 0).unwrap_or(false) {
        return true;
    }
    let combined = format!("{raw_name} {family}").to_lowercase();
    ["italic", "oblique", "slanted"]
        .iter()
        .any(|kw| combined.contains(kw))
}

fn transformed_object_box(obj: &PdfPageObject<'_>, parent_matrix: PdfMatrix) -> Option<PdfBox> {
    let quad = obj.bounds().ok()?;
    let rect = quad.transform(parent_matrix).to_rect();
    let left = rect.left().value;
    let bottom = rect.bottom().value;
    let right = rect.right().value;
    let top = rect.top().value;
    if !left.is_finite() || !bottom.is_finite() || !right.is_finite() || !top.is_finite() {
        return None;
    }
    Some(PdfBox::from_pts(left, bottom, right, top))
}

// ---------------------------------------------------------------------------
// Stage 1: Exact Vector Path, Char-Level Text & Image Extraction
// ---------------------------------------------------------------------------

struct SubPath {
    pts: Vec<(f32, f32)>,
    has_curve: bool,
    has_diagonal: bool,
    closed: bool,
}

impl SubPath {
    fn new(x: f32, y: f32) -> Self {
        Self {
            pts: vec![(x, y)],
            has_curve: false,
            has_diagonal: false,
            closed: false,
        }
    }

    fn bbox(&self) -> Option<PdfBox> {
        if self.pts.is_empty() {
            return None;
        }
        let mut l = f32::INFINITY;
        let mut b = f32::INFINITY;
        let mut r = f32::NEG_INFINITY;
        let mut t = f32::NEG_INFINITY;
        for &(x, y) in &self.pts {
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            l = l.min(x);
            b = b.min(y);
            r = r.max(x);
            t = t.max(y);
        }
        if l.is_finite() && r.is_finite() && b.is_finite() && t.is_finite() {
            Some(PdfBox::from_pts(l, b, r, t))
        } else {
            None
        }
    }

    fn is_axis_aligned_rect(&self) -> bool {
        if self.has_curve || self.has_diagonal {
            return false;
        }
        let Some(bb) = self.bbox() else {
            return false;
        };
        if bb.width() < 0.5 || bb.height() < 0.5 {
            return false;
        }
        // Check distinct corner count & alignment to bbox edges
        let mut corners = 0usize;
        for &(x, y) in &self.pts {
            let on_l = (x - bb.left).abs() <= 1.2;
            let on_r = (x - bb.right).abs() <= 1.2;
            let on_b = (y - bb.bottom).abs() <= 1.2;
            let on_t = (y - bb.top).abs() <= 1.2;
            if !((on_l || on_r) && (on_b || on_t)) {
                return false;
            }
            corners += 1;
        }
        corners >= 4
    }

    fn is_rounded_rect(&self) -> bool {
        if !self.closed || !self.has_curve || self.has_diagonal {
            return false;
        }
        let Some(bb) = self.bbox() else {
            return false;
        };
        if bb.width() < 24.0 || bb.height() < 16.0 {
            return false;
        }
        let corner_r = (bb.width().min(bb.height()) * 0.35).min(24.0);
        let (mut has_l, mut has_r, mut has_b, mut has_t) = (false, false, false, false);
        for &(x, y) in &self.pts {
            let dl = (x - bb.left).abs();
            let dr = (x - bb.right).abs();
            let db = (y - bb.bottom).abs();
            let dt = (y - bb.top).abs();
            if dl <= 1.8 {
                has_l = true;
            }
            if dr <= 1.8 {
                has_r = true;
            }
            if db <= 1.8 {
                has_b = true;
            }
            if dt <= 1.8 {
                has_t = true;
            }
            let near_edge = dl <= 1.8 || dr <= 1.8 || db <= 1.8 || dt <= 1.8;
            let in_corner = (dl <= corner_r || dr <= corner_r) && (db <= corner_r || dt <= corner_r);
            if !near_edge && !in_corner {
                return false;
            }
        }
        has_l && has_r && has_b && has_t
    }
}

fn decompose_path_object(
    path_obj: &pdfium_render::prelude::PdfPagePathObject<'_>,
    obj: &PdfPageObject<'_>,
    parent_matrix: PdfMatrix,
    geom: &mut PageGeometry,
) {
    let fill_mode = path_obj.fill_mode().unwrap_or(PdfPathFillMode::None);
    let is_filled = fill_mode != PdfPathFillMode::None;
    let is_stroked = path_obj.is_stroked().unwrap_or(false);
    if !is_filled && !is_stroked {
        return;
    }

    let (fill_rgb, white_fill_hex) = if is_filled {
        match path_obj.fill_color().ok() {
            Some(c) if c.alpha() > 20 => {
                let hex = rgb_to_hex(c.red(), c.green(), c.blue());
                if is_near_white(c.red(), c.green(), c.blue()) {
                    (None, Some(hex))
                } else {
                    (Some(hex), None)
                }
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    let stroke_rgb = if is_stroked {
        path_obj.stroke_color().ok().and_then(|c| {
            if c.alpha() > 20 && !is_near_white(c.red(), c.green(), c.blue()) {
                Some(rgb_to_hex(c.red(), c.green(), c.blue()))
            } else {
                None
            }
        })
    } else {
        None
    };

    if fill_rgb.is_none() && white_fill_hex.is_none() && stroke_rgb.is_none() {
        return;
    }

    let obj_matrix = path_obj.matrix().unwrap_or(PdfMatrix::IDENTITY);
    let full_matrix = obj_matrix * parent_matrix;
    let stroke_scale = ((full_matrix.a().powi(2) + full_matrix.d().powi(2)) * 0.5)
        .sqrt()
        .max(0.2);
    let stroke_w = (path_obj.stroke_width().map(|p| p.value.abs()).unwrap_or(0.75) * stroke_scale)
        .clamp(0.35, 8.0);

    // Decompose into subpaths using transformed segments
    let mut subpaths: Vec<SubPath> = Vec::new();
    let mut cur: Option<SubPath> = None;

    for seg in path_obj.segments().transform(full_matrix).iter() {
        let (px, py) = seg.point();
        let (x, y) = (px.value, py.value);
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        match seg.segment_type() {
            PdfPathSegmentType::MoveTo => {
                if let Some(sp) = cur.take() {
                    if !sp.pts.is_empty() {
                        subpaths.push(sp);
                    }
                }
                cur = Some(SubPath::new(x, y));
            }
            PdfPathSegmentType::LineTo => {
                if let Some(ref mut sp) = cur {
                    if let Some(&(lx, ly)) = sp.pts.last() {
                        let dx = (x - lx).abs();
                        let dy = (y - ly).abs();
                        if dx > 1.2 && dy > 1.2 {
                            sp.has_diagonal = true;
                        }
                    }
                    sp.pts.push((x, y));
                    if seg.is_close() {
                        sp.closed = true;
                    }
                }
            }
            PdfPathSegmentType::BezierTo => {
                if let Some(ref mut sp) = cur {
                    sp.has_curve = true;
                    sp.pts.push((x, y));
                    if seg.is_close() {
                        sp.closed = true;
                    }
                }
            }
            PdfPathSegmentType::Unknown => {}
        }
    }
    if let Some(sp) = cur.take() {
        if !sp.pts.is_empty() {
            subpaths.push(sp);
        }
    }

    let is_full_page = |bb: &PdfBox, pw: f32, ph: f32| -> bool {
        pw > 0.0 && ph > 0.0 && bb.width() >= pw * 0.94 && bb.height() >= ph * 0.94
    };

    // Fallback to object bounding box if segment enumeration yielded nothing
    if subpaths.is_empty() {
        if let Some(bb) = transformed_object_box(obj, parent_matrix) {
            if is_full_page(&bb, geom.width_pt, geom.height_pt) {
                if let Some(ref fc) = fill_rgb {
                    geom.page_bg_hex = Some(fc.clone());
                }
            } else {
                if let Some(ref fc) = fill_rgb {
                    if bb.height() <= 3.2 && bb.width() >= 8.0 {
                        geom.h_lines.push(HLine {
                            y: bb.cy(),
                            x0: bb.left,
                            x1: bb.right,
                            thickness: bb.height().max(0.5),
                            color_hex: fc.clone(),
                            from_rect: false,
                            consumed: false,
                        });
                    } else if bb.width() <= 3.2 && bb.height() >= 8.0 {
                        geom.v_lines.push(VLine {
                            x: bb.cx(),
                            y0: bb.bottom,
                            y1: bb.top,
                            thickness: bb.width().max(0.5),
                            from_rect: false,
                            consumed: false,
                        });
                    } else if bb.width() >= 3.0 && bb.height() >= 3.0 {
                        geom.fills.push(PdfRectFill {
                            bbox: bb,
                            color_hex: fc.clone(),
                            consumed: false,
                        });
                    }
                } else if let Some(ref wf) = white_fill_hex {
                    if bb.width() >= 10.0 && bb.height() >= 10.0 {
                        geom.white_fills.push(PdfRectFill {
                            bbox: bb,
                            color_hex: wf.clone(),
                            consumed: false,
                        });
                    }
                }
            }
        }
        return;
    }

    for sp in &subpaths {
        let Some(bb) = sp.bbox() else { continue };
        if is_full_page(&bb, geom.width_pt, geom.height_pt) {
            if let Some(ref fc) = fill_rgb {
                geom.page_bg_hex = Some(fc.clone());
            }
            continue;
        }

        // Complex vector (curves or diagonal segments) -> track for rasterization
        let is_rounded = sp.is_rounded_rect();
        if (sp.has_curve || sp.has_diagonal) && !is_rounded && (bb.width() >= 6.0 || bb.height() >= 6.0) {
            geom.complex_vectors.push(bb);
            continue;
        }

        // Process fills on axis-aligned rectangles or thin rules
        if let Some(ref fc) = fill_rgb {
            if bb.height() <= 3.2 && bb.width() >= 8.0 {
                geom.h_lines.push(HLine {
                    y: bb.cy(),
                    x0: bb.left,
                    x1: bb.right,
                    thickness: bb.height().max(0.5),
                    color_hex: fc.clone(),
                    from_rect: false,
                    consumed: false,
                });
            } else if bb.width() <= 3.2 && bb.height() >= 8.0 {
                geom.v_lines.push(VLine {
                    x: bb.cx(),
                    y0: bb.bottom,
                    y1: bb.top,
                    thickness: bb.width().max(0.5),
                    from_rect: false,
                    consumed: false,
                });
            } else if bb.width() >= 3.0 && bb.height() >= 3.0 {
                geom.fills.push(PdfRectFill {
                    bbox: bb,
                    color_hex: fc.clone(),
                    consumed: false,
                });
            }
        } else if let Some(ref wf) = white_fill_hex {
            if bb.width() >= 10.0 && bb.height() >= 10.0 {
                geom.white_fills.push(PdfRectFill {
                    bbox: bb,
                    color_hex: wf.clone(),
                    consumed: false,
                });
            }
        }

        // Process strokes
        if let Some(ref sc) = stroke_rgb {
            let is_rect = sp.is_axis_aligned_rect() || is_rounded;
            if is_rect && bb.width() >= 4.0 && bb.height() >= 4.0 {
                geom.strokes.push(PdfRectStroke {
                    bbox: bb,
                    thickness: stroke_w,
                    color_hex: sc.clone(),
                    consumed: false,
                });
                geom.h_lines.push(HLine {
                    y: bb.top,
                    x0: bb.left,
                    x1: bb.right,
                    thickness: stroke_w,
                    color_hex: sc.clone(),
                    from_rect: true,
                    consumed: false,
                });
                geom.h_lines.push(HLine {
                    y: bb.bottom,
                    x0: bb.left,
                    x1: bb.right,
                    thickness: stroke_w,
                    color_hex: sc.clone(),
                    from_rect: true,
                    consumed: false,
                });
                geom.v_lines.push(VLine {
                    x: bb.left,
                    y0: bb.bottom,
                    y1: bb.top,
                    thickness: stroke_w,
                    from_rect: true,
                    consumed: false,
                });
                geom.v_lines.push(VLine {
                    x: bb.right,
                    y0: bb.bottom,
                    y1: bb.top,
                    thickness: stroke_w,
                    from_rect: true,
                    consumed: false,
                });
            } else {
                // Emit individual horizontal / vertical stroked segments
                let mut pairs: Vec<((f32, f32), (f32, f32))> = sp
                    .pts
                    .windows(2)
                    .map(|w| (w[0], w[1]))
                    .collect();
                if sp.closed && sp.pts.len() >= 2 {
                    pairs.push((*sp.pts.last().unwrap(), sp.pts[0]));
                }
                for ((x0, y0), (x1, y1)) in pairs {
                    let dx = (x1 - x0).abs();
                    let dy = (y1 - y0).abs();
                    if dy <= 1.2 && dx >= 6.0 {
                        // A very thick horizontal stroke (e.g. >= 4pt) is a pill/banner fill bar, NOT a rule or strikethrough!
                        if stroke_w >= 4.0 {
                            let ymid = (y0 + y1) * 0.5;
                            geom.fills.push(PdfRectFill {
                                bbox: PdfBox::from_pts(
                                    x0.min(x1),
                                    ymid - stroke_w * 0.5,
                                    x0.max(x1),
                                    ymid + stroke_w * 0.5,
                                ),
                                color_hex: sc.clone(),
                                consumed: false,
                            });
                        } else {
                            geom.h_lines.push(HLine {
                                y: (y0 + y1) * 0.5,
                                x0: x0.min(x1),
                                x1: x0.max(x1),
                                thickness: stroke_w,
                                color_hex: sc.clone(),
                                from_rect: false,
                                consumed: false,
                            });
                        }
                    } else if dx <= 1.2 && dy >= 6.0 {
                        if stroke_w >= 4.0 {
                            let xmid = (x0 + x1) * 0.5;
                            geom.fills.push(PdfRectFill {
                                bbox: PdfBox::from_pts(
                                    xmid - stroke_w * 0.5,
                                    y0.min(y1),
                                    xmid + stroke_w * 0.5,
                                    y0.max(y1),
                                ),
                                color_hex: sc.clone(),
                                consumed: false,
                            });
                        } else {
                            geom.v_lines.push(VLine {
                                x: (x0 + x1) * 0.5,
                                y0: y0.min(y1),
                                y1: y0.max(y1),
                                thickness: stroke_w,
                                from_rect: false,
                                consumed: false,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn extract_text_spans(
    text_obj: &pdfium_render::prelude::PdfPageTextObject<'_>,
    obj: &PdfPageObject<'_>,
    page_text: Option<&PdfPageText<'_>>,
    parent_matrix: PdfMatrix,
    geom: &mut PageGeometry,
) {
    if !text_obj.is_visible() {
        return;
    }

    let obj_bbox = match transformed_object_box(obj, parent_matrix) {
        Some(b) => b,
        None => return,
    };

    let color_hex = match text_obj.fill_color() {
        Ok(c) if c.alpha() > 16 => rgb_to_hex(c.red(), c.green(), c.blue()),
        _ => "#111111".to_string(),
    };

    let base_sz = text_obj.unscaled_font_size().value.abs();
    let scaled_sz = text_obj.scaled_font_size().value.abs();
    let parent_vscale = (parent_matrix.c().powi(2) + parent_matrix.d().powi(2)).sqrt();
    let raw_sz = if scaled_sz > 0.5 { scaled_sz } else { base_sz };
    let font_size = (raw_sz * if parent_vscale > 0.01 { parent_vscale } else { 1.0 })
        .clamp(6.0, 144.0);

    let font = text_obj.font();
    let raw_name = font.name();
    let family = font.family();
    let bold = is_bold_font(font.weight().ok(), &raw_name, &family, false);
    let italic = is_italic_font(
        font.is_italic(),
        font.italic_angle().ok(),
        &raw_name,
        &family,
    );
    let font_family = clean_pdf_font_family(if !raw_name.is_empty() {
        &raw_name
    } else {
        &family
    });

    // Try char-level splitting when parent_matrix is identity so tight_bounds match page space
    let is_identity_parent = (parent_matrix.a() - 1.0).abs() < 0.01
        && (parent_matrix.d() - 1.0).abs() < 0.01
        && parent_matrix.b().abs() < 0.01
        && parent_matrix.c().abs() < 0.01
        && parent_matrix.e().abs() < 0.1
        && parent_matrix.f().abs() < 0.1;

    if is_identity_parent {
        if let Some(pt) = page_text {
            if let Ok(chars) = text_obj.chars(pt) {
                let mut cur_text = String::new();
                let mut cur_box: Option<PdfBox> = None;
                let mut cur_baseline = obj_bbox.bottom;
                let mut cur_bold = bold;
                let mut cur_italic = italic;
                let mut cur_color = color_hex.clone();
                let mut last_non_ws_right: Option<f32> = None;
                let mut prev_was_ws = false;
                let mut cur_ends_soft_hyphen = false;
                let mut emitted_any = false;
                let split_gap = (font_size * 1.15).max(8.0);

                for ch in chars.iter() {
                    let Some(c_raw) = ch.unicode_char() else {
                        continue;
                    };
                    if (c_raw as u32) < 0x20 && c_raw != ' ' {
                        continue;
                    }
                    let c_norm_str = match c_raw {
                        '\u{FB00}' => "ff",
                        '\u{FB01}' => "fi",
                        '\u{FB02}' => "fl",
                        '\u{FB03}' => "ffi",
                        '\u{FB04}' => "ffl",
                        '\u{00A0}' => " ",
                        _ => "",
                    };
                    let is_ws = c_raw.is_whitespace();
                    let cb = ch
                        .tight_bounds()
                        .or_else(|_| ch.loose_bounds())
                        .ok()
                        .map(|r| {
                            PdfBox::from_pts(
                                r.left().value,
                                r.bottom().value,
                                r.right().value,
                                r.top().value,
                            )
                        });

                    if is_ws {
                        prev_was_ws = true;
                        if !cur_text.is_empty() && !cur_text.ends_with(' ') {
                            cur_text.push(' ');
                        }
                        continue;
                    }

                    // Flush if large horizontal gap between non-whitespace chars
                    if let (Some(prev_r), Some(b)) = (last_non_ws_right, cb) {
                        if (b.left - prev_r) > split_gap && !cur_text.trim().is_empty() {
                            if let Some(span_box) = cur_box.take() {
                                geom.spans.push(PdfTextSpan {
                                    text: cur_text.trim().to_string(),
                                    bbox: span_box,
                                    baseline_y: cur_baseline,
                                    font_size,
                                    font_family: font_family.clone(),
                                    color_hex: cur_color.clone(),
                                    bg_color_hex: None,
                                    bg_rect_idx: None,
                                    stroke_rect_idx: None,
                                    bold: cur_bold,
                                    italic: cur_italic,
                                    underline: false,
                                    strikethrough: false,
                                    sup: false,
                                    sub: false,
                                    ends_with_soft_hyphen: cur_ends_soft_hyphen,
                                    consumed: false,
                                });
                                emitted_any = true;
                            }
                            cur_text.clear();
                        } else if !cur_text.is_empty()
                            && !cur_text.ends_with(' ')
                            && (prev_was_ws || {
                                let gap_mult = match cur_text.chars().last() {
                                    Some(p)
                                        if is_cjk_ideograph_or_kana(p)
                                            && is_cjk_ideograph_or_kana(c_raw) =>
                                    {
                                        0.60
                                    }
                                    Some(p) if is_hangul(p) && is_hangul(c_raw) => 0.50,
                                    Some(p) if is_rtl_script(p) && is_rtl_script(c_raw) => 0.45,
                                    _ => 0.28,
                                };
                                (b.left - prev_r) > font_size * gap_mult
                            })
                        {
                            cur_text.push(' ');
                        }
                    }

                    if cur_text.is_empty() {
                        cur_bold = bold || ch.font_is_bold_reenforced();
                        cur_italic = italic || ch.font_is_italic();
                        cur_color = ch
                            .fill_color()
                            .ok()
                            .filter(|c| c.alpha() > 16)
                            .map(|c| rgb_to_hex(c.red(), c.green(), c.blue()))
                            .unwrap_or_else(|| color_hex.clone());
                        cur_baseline = ch.origin_y().map(|p| p.value).unwrap_or(obj_bbox.bottom);
                    }

                    if !c_norm_str.is_empty() {
                        cur_text.push_str(c_norm_str);
                    } else {
                        cur_text.push(c_raw);
                    }
                    cur_ends_soft_hyphen = ch.is_hyphen().unwrap_or(false)
                        || (c_raw == '\u{00AD}');
                    if let Some(b) = cb {
                        if b.width().is_finite() && b.height().is_finite() && b.right >= b.left {
                            cur_box = Some(match cur_box {
                                Some(existing) => existing.union(&b),
                                None => b,
                            });
                            last_non_ws_right = Some(b.right);
                        }
                    }
                    prev_was_ws = false;
                }

                if !cur_text.trim().is_empty() {
                    let span_box = cur_box.unwrap_or(obj_bbox);
                    geom.spans.push(PdfTextSpan {
                        text: cur_text.trim().to_string(),
                        bbox: span_box,
                        baseline_y: cur_baseline,
                        font_size,
                        font_family: font_family.clone(),
                        color_hex: cur_color,
                        bg_color_hex: None,
                        bg_rect_idx: None,
                        stroke_rect_idx: None,
                        bold: cur_bold,
                        italic: cur_italic,
                        underline: false,
                        strikethrough: false,
                        sup: false,
                        sub: false,
                        ends_with_soft_hyphen: cur_ends_soft_hyphen,
                        consumed: false,
                    });
                    emitted_any = true;
                }
                if emitted_any {
                    return;
                }
            }
        }
    }

    // Fallback: whole text object
    let raw_text = page_text
        .map(|pt| pt.for_object(text_obj))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text_obj.text());
    let norm = normalize_pdf_text(&raw_text);
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return;
    }
    geom.spans.push(PdfTextSpan {
        text: trimmed.to_string(),
        bbox: obj_bbox,
        baseline_y: obj_bbox.bottom,
        font_size,
        font_family,
        color_hex,
        bg_color_hex: None,
        bg_rect_idx: None,
        stroke_rect_idx: None,
        bold,
        italic,
        underline: false,
        strikethrough: false,
        sup: false,
        sub: false,
        ends_with_soft_hyphen: false,
        consumed: false,
    });
}

fn collect_page_geometry(
    doc: &PdfDocument<'_>,
    page_text: Option<&PdfPageText<'_>>,
    obj: &PdfPageObject<'_>,
    parent_matrix: PdfMatrix,
    geom: &mut PageGeometry,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    match obj {
        PdfPageObject::XObjectForm(form_obj) => {
            let child_matrix = form_obj
                .matrix()
                .map(|m| m * parent_matrix)
                .unwrap_or(parent_matrix);
            for child in form_obj.iter() {
                collect_page_geometry(doc, page_text, &child, child_matrix, geom, depth + 1);
            }
        }
        PdfPageObject::Path(path_obj) => {
            decompose_path_object(path_obj, obj, parent_matrix, geom);
        }
        PdfPageObject::Text(text_obj) => {
            extract_text_spans(text_obj, obj, page_text, parent_matrix, geom);
        }
        PdfPageObject::Image(img_obj) => {
            let Some(bbox) = transformed_object_box(obj, parent_matrix) else {
                return;
            };
            if bbox.width() < 2.0 || bbox.height() < 2.0 {
                return;
            }
            let dyn_img = match img_obj
                .get_processed_image(doc)
                .or_else(|_| img_obj.get_raw_image())
            {
                Ok(img) => img,
                Err(_) => return,
            };
            if dyn_img.width() == 0 || dyn_img.height() == 0 {
                return;
            }
            let mut png_bytes = Vec::new();
            if dyn_img
                .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
                .is_err()
                || png_bytes.is_empty()
            {
                return;
            }
            let data_url = format!("data:image/png;base64,{}", BASE64.encode(&png_bytes));
            geom.images.push(PdfImageBlock {
                bbox,
                data_url,
                png_bytes,
            });
        }
        _ => {}
    }
}

fn normalize_geom_to_visible_crop(
    page: &pdfium_render::prelude::PdfPage<'_>,
    geom: &mut PageGeometry,
) {
    let crop_rect = page
        .boundaries()
        .crop()
        .or_else(|_| page.boundaries().media())
        .ok()
        .map(|b| b.bounds);
    let Some(cr) = crop_rect else {
        return;
    };
    let ox = cr.left().value;
    let oy = cr.bottom().value;
    let cw = (cr.right().value - ox).max(1.0);
    let ch = (cr.top().value - oy).max(1.0);
    geom.width_pt = cw;
    geom.height_pt = ch;

    let shift_box = |b: &mut PdfBox| {
        b.left -= ox;
        b.right -= ox;
        b.bottom -= oy;
        b.top -= oy;
    };
    let in_page = |b: &PdfBox| -> bool {
        b.right >= 1.0 && b.left <= cw - 1.0 && b.top >= 1.0 && b.bottom <= ch - 1.0
    };

    for h in &mut geom.h_lines {
        h.y -= oy;
        h.x0 -= ox;
        h.x1 -= ox;
    }
    geom.h_lines.retain(|h| {
        h.y >= -2.0 && h.y <= ch + 2.0 && h.x1 >= 1.0 && h.x0 <= cw - 1.0
    });

    for v in &mut geom.v_lines {
        v.x -= ox;
        v.y0 -= oy;
        v.y1 -= oy;
    }
    geom.v_lines.retain(|v| {
        v.x >= -2.0 && v.x <= cw + 2.0 && v.y1 >= 1.0 && v.y0 <= ch - 1.0
    });

    for f in &mut geom.fills {
        shift_box(&mut f.bbox);
    }
    geom.fills.retain(|f| in_page(&f.bbox));

    for wf in &mut geom.white_fills {
        shift_box(&mut wf.bbox);
    }
    geom.white_fills.retain(|wf| in_page(&wf.bbox));

    for st in &mut geom.strokes {
        shift_box(&mut st.bbox);
    }
    geom.strokes.retain(|st| in_page(&st.bbox));

    for sp in &mut geom.spans {
        shift_box(&mut sp.bbox);
        sp.baseline_y -= oy;
    }
    // Filter out off-page printer slugs/bleed metadata (e.g. "Z02_Roadmap_TB_A2_27863.indd")
    geom.spans.retain(|sp| {
        sp.bbox.cx() >= 0.0
            && sp.bbox.cx() <= cw
            && sp.bbox.cy() >= 0.0
            && sp.bbox.cy() <= ch
    });

    for im in &mut geom.images {
        shift_box(&mut im.bbox);
    }
    geom.images.retain(|im| in_page(&im.bbox));

    for cv in &mut geom.complex_vectors {
        shift_box(cv);
    }
    geom.complex_vectors.retain(|cv| in_page(cv));
}

fn deduplicate_lines(geom: &mut PageGeometry) {
    // Merge collinear horizontal lines within 2.0pt in Y and overlapping/touching in X
    geom.h_lines.sort_by(|a, b| {
        a.y.partial_cmp(&b.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut merged_h: Vec<HLine> = Vec::new();
    for line in geom.h_lines.drain(..) {
        if let Some(prev) = merged_h.iter_mut().rev().find(|p| {
            (p.y - line.y).abs() <= 2.0
                && line.x0 <= p.x1 + 3.0
                && line.x1 >= p.x0 - 3.0
        }) {
            prev.x0 = prev.x0.min(line.x0);
            prev.x1 = prev.x1.max(line.x1);
            prev.thickness = prev.thickness.max(line.thickness);
            if prev.from_rect && !line.from_rect {
                prev.from_rect = false;
            }
        } else {
            merged_h.push(line);
        }
    }
    geom.h_lines = merged_h;

    // Merge collinear vertical lines within 2.0pt in X and overlapping/touching in Y
    geom.v_lines.sort_by(|a, b| {
        a.x.partial_cmp(&b.x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.y0.partial_cmp(&b.y0).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut merged_v: Vec<VLine> = Vec::new();
    for line in geom.v_lines.drain(..) {
        if let Some(prev) = merged_v.iter_mut().rev().find(|p| {
            (p.x - line.x).abs() <= 2.0
                && line.y0 <= p.y1 + 3.0
                && line.y1 >= p.y0 - 3.0
        }) {
            prev.y0 = prev.y0.min(line.y0);
            prev.y1 = prev.y1.max(line.y1);
            prev.thickness = prev.thickness.max(line.thickness);
            if prev.from_rect && !line.from_rect {
                prev.from_rect = false;
            }
        } else {
            merged_v.push(line);
        }
    }
    geom.v_lines = merged_v;
}

fn attach_decorations_and_fills(geom: &mut PageGeometry) {
    // 1. Recover underlines and strikethroughs from short thin HLines
    for span in &mut geom.spans {
        let sw = span.bbox.width().max(4.0);
        for hl in &mut geom.h_lines {
            if hl.consumed || hl.from_rect || hl.thickness >= 3.5 {
                continue;
            }
            if hl.width() > sw * 1.45 || hl.width() < sw * 0.45 {
                continue;
            }
            let overlap = (hl.x1.min(span.bbox.right) - hl.x0.max(span.bbox.left)).max(0.0);
            if overlap < sw * 0.6 {
                continue;
            }
            // Underline immediately beneath text bottom
            if hl.y >= span.bbox.bottom - 3.8 && hl.y <= span.bbox.bottom + 2.0 {
                span.underline = true;
                hl.consumed = true;
            } else if (hl.y - span.bbox.cy()).abs() <= span.font_size * 0.24 {
                // Strikethrough through vertical midline
                span.strikethrough = true;
                hl.consumed = true;
            }
        }
    }

    // 2. Match enclosing non-white filled rectangle & stroked rectangle
    for span in &mut geom.spans {
        let cx = span.bbox.cx();
        let cy = span.bbox.cy();

        let mut best_fill: Option<(usize, f32)> = None;
        for (idx, rect) in geom.fills.iter().enumerate() {
            if rect.bbox.height() >= span.font_size * 0.45
                && rect.bbox.contains_point(cx, cy, 1.5)
            {
                let area = rect.bbox.area();
                if best_fill.map(|(_, a)| area < a).unwrap_or(true) {
                    best_fill = Some((idx, area));
                }
            }
        }
        if let Some((idx, _)) = best_fill {
            span.bg_rect_idx = Some(idx);
            span.bg_color_hex = Some(geom.fills[idx].color_hex.clone());
        }

        let mut best_stroke: Option<(usize, f32)> = None;
        for (idx, rect) in geom.strokes.iter().enumerate() {
            if rect.bbox.height() >= span.font_size * 0.6
                && rect.bbox.contains_point(cx, cy, 1.5)
            {
                let area = rect.bbox.area();
                if best_stroke.map(|(_, a)| area < a).unwrap_or(true) {
                    best_stroke = Some((idx, area));
                }
            }
        }
        if let Some((idx, _)) = best_stroke {
            span.stroke_rect_idx = Some(idx);
        }
    }
}

/// Recover inline fill-in-the-blank lines AFTER table detection so table horizontal borders
/// are never consumed as underlined NBSP blank spans.
fn recover_inline_blanks(geom: &mut PageGeometry) {
    let mut blank_spans: Vec<PdfTextSpan> = Vec::new();
    for hl in &mut geom.h_lines {
        if hl.consumed || hl.from_rect || hl.thickness > 2.2 {
            continue;
        }
        let w = hl.width();
        if w < 16.0 || w > geom.width_pt * 0.65 {
            continue;
        }
        // Reject any horizontal rule that intersects an unconsumed vertical line (table border).
        let hits_vline = geom.v_lines.iter().any(|v| {
            !v.consumed
                && v.x >= hl.x0 - 4.0
                && v.x <= hl.x1 + 4.0
                && hl.y >= v.y0 - 4.0
                && hl.y <= v.y1 + 4.0
        });
        if hits_vline {
            continue;
        }
        // Reject if it horizontally overlaps any existing text span (then it's a rule/border, not a blank).
        let overlaps_text = geom.spans.iter().any(|s| {
            let y_close = hl.y >= s.bbox.bottom - 5.5 && hl.y <= s.bbox.top + 2.0;
            let x_ov = (hl.x1.min(s.bbox.right) - hl.x0.max(s.bbox.left)).max(0.0);
            y_close && x_ov > 2.5
        });
        if overlaps_text {
            continue;
        }
        // Must share the same horizontal band with a nearby text span immediately to its LEFT or RIGHT.
        let neighbor = geom.spans.iter().find(|s| {
            let y_close = hl.y >= s.bbox.bottom - 5.5 && hl.y <= s.bbox.top + 2.0;
            let near_x = (s.bbox.left - hl.x1).abs() <= 28.0
                || (hl.x0 - s.bbox.right).abs() <= 28.0;
            y_close && near_x
        });
        if let Some(nb) = neighbor {
            let ref_sz = nb.font_size.clamp(8.5, 14.0);
            let n_chars = ((w / (ref_sz * 0.34)).round() as usize).clamp(4, 48);
            let text = "\u{00A0}".repeat(n_chars);
            let bbox = PdfBox::from_pts(hl.x0, hl.y, hl.x1, hl.y + ref_sz * 0.9);
            let cx = bbox.cx();
            let cy = bbox.cy();

            let mut best_fill: Option<(usize, f32)> = None;
            for (idx, rect) in geom.fills.iter().enumerate() {
                if !rect.consumed
                    && rect.bbox.height() >= ref_sz * 0.45
                    && rect.bbox.contains_point(cx, cy, 1.5)
                {
                    let area = rect.bbox.area();
                    if best_fill.map(|(_, a)| area < a).unwrap_or(true) {
                        best_fill = Some((idx, area));
                    }
                }
            }
            let bg_rect_idx = best_fill.map(|(idx, _)| idx);
            let bg_color_hex = bg_rect_idx.map(|idx| geom.fills[idx].color_hex.clone());

            let mut best_stroke: Option<(usize, f32)> = None;
            for (idx, rect) in geom.strokes.iter().enumerate() {
                if !rect.consumed
                    && rect.bbox.height() >= ref_sz * 0.6
                    && rect.bbox.contains_point(cx, cy, 1.5)
                {
                    let area = rect.bbox.area();
                    if best_stroke.map(|(_, a)| area < a).unwrap_or(true) {
                        best_stroke = Some((idx, area));
                    }
                }
            }
            let stroke_rect_idx = best_stroke.map(|(idx, _)| idx);

            blank_spans.push(PdfTextSpan {
                text,
                bbox,
                baseline_y: hl.y,
                font_size: ref_sz,
                font_family: nb.font_family.clone(),
                color_hex: hl.color_hex.clone(),
                bg_color_hex,
                bg_rect_idx,
                stroke_rect_idx,
                bold: false,
                italic: false,
                underline: true,
                strikethrough: false,
                sup: false,
                sub: false,
                ends_with_soft_hyphen: false,
                consumed: false,
            });
            hl.consumed = true;
        }
    }
    geom.spans.extend(blank_spans);
}

fn rasterize_complex_vector_clusters(
    page: &pdfium_render::prelude::PdfPage<'_>,
    geom: &mut PageGeometry,
) {
    if geom.complex_vectors.is_empty() {
        return;
    }

    // Cluster nearby complex vector boxes within 8pt
    let mut clusters: Vec<PdfBox> = Vec::new();
    for bb in &geom.complex_vectors {
        if let Some(existing) = clusters.iter_mut().find(|c| c.intersects(bb, 8.0)) {
            *existing = existing.union(bb);
        } else {
            clusters.push(*bb);
        }
    }
    // Second pass merge in case clusters bridged
    let mut merged = true;
    while merged {
        merged = false;
        let mut i = 0;
        while i < clusters.len() {
            let mut j = i + 1;
            while j < clusters.len() {
                if clusters[i].intersects(&clusters[j], 8.0) {
                    let u = clusters[i].union(&clusters[j]);
                    clusters[i] = u;
                    clusters.remove(j);
                    merged = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }

    let page_area = (geom.width_pt * geom.height_pt).max(1.0);
    let qualifying: Vec<PdfBox> = clusters
        .into_iter()
        .filter_map(|mut c| {
            // Ignore printer crop marks outside visible page bounds
            if c.right < 2.0 || c.left > geom.width_pt - 2.0 || c.top < 2.0 || c.bottom > geom.height_pt - 2.0 {
                return None;
            }
            // Clamp inside visible page bounds
            c.left = c.left.max(0.0);
            c.bottom = c.bottom.max(0.0);
            c.right = c.right.min(geom.width_pt);
            c.top = c.top.min(geom.height_pt);
            // Raise min size so tiny circles/checkboxes (○) never turn into giant stacked image blocks!
            if c.width() < 36.0 || c.height() < 36.0 || c.area() < 1100.0 || c.area() >= page_area * 0.85 {
                return None;
            }
            if geom.images.iter().any(|im| im.bbox.intersects(&c, 2.0)) {
                return None;
            }
            // Trim cluster right edge if it grazes a heading/body text span extending past it
            // (prevents e.g. the 10C striped chevron from photographing "Gra" of "Grammar 2"!)
            for s in &geom.spans {
                if s.bbox.cy() >= c.bottom && s.bbox.cy() <= c.top {
                    if s.bbox.left >= c.left + 12.0
                        && s.bbox.left < c.right
                        && s.bbox.right > c.right + 4.0
                    {
                        c.right = (s.bbox.left - 3.0).max(c.left + 20.0);
                    }
                }
            }
            let enclosed_chars: usize = geom
                .spans
                .iter()
                .filter(|s| c.contains_point(s.bbox.cx(), s.bbox.cy(), 1.0))
                .map(|s| s.text.chars().count())
                .sum();
            if enclosed_chars >= 40 {
                return None;
            }
            Some(c)
        })
        .collect();

    if qualifying.is_empty() {
        return;
    }

    // Render page once at 200 DPI
    const DPI: f32 = 200.0;
    let target_w = ((geom.width_pt * DPI) / 72.0).round().clamp(100.0, 3200.0) as i32;
    let Ok(bitmap) = page.render_with_config(
        &PdfRenderConfig::new()
            .set_target_width(target_w)
            .set_maximum_height(3200),
    ) else {
        return;
    };
    let Ok(full_img) = bitmap.as_image() else {
        return;
    };
    let img_w = full_img.width() as f32;
    let img_h = full_img.height() as f32;
    if img_w <= 1.0 || img_h <= 1.0 {
        return;
    }

    for cluster in qualifying {
        let sx = img_w / geom.width_pt.max(1.0);
        let sy = img_h / geom.height_pt.max(1.0);
        let pad = 2.0_f32;
        // Clamp right crop strictly before any adjacent unconsumed text span to avoid clipping glyphs ("Gra")
        let mut right_limit = cluster.right + pad;
        for s in &geom.spans {
            if s.bbox.cy() >= cluster.bottom && s.bbox.cy() <= cluster.top {
                if s.bbox.left >= cluster.left + 12.0
                    && s.bbox.left <= right_limit + 1.0
                    && s.bbox.right > cluster.right + 2.0
                {
                    right_limit = right_limit.min((s.bbox.left - 1.5).max(cluster.left + 20.0));
                }
            }
        }
        // Clamp bottom crop strictly above any lower unconsumed text/pill or horizontal divider
        // (prevents e.g. the "10C" chevron crop from peeking onto the "Student A" pill or dashed border!)
        let mut bottom_limit = cluster.bottom - pad;
        for s in &geom.spans {
            if !s.consumed && s.bbox.right >= cluster.left && s.bbox.left <= right_limit {
                if s.bbox.top <= cluster.bottom + 32.0
                    && s.bbox.top >= bottom_limit - 1.0
                    && s.bbox.cy() < cluster.cy()
                {
                    bottom_limit = bottom_limit.max(s.bbox.top + 3.0);
                }
            }
        }
        for f in &geom.fills {
            if f.bbox.right >= cluster.left && f.bbox.left <= right_limit {
                if f.bbox.top <= cluster.bottom + 32.0
                    && f.bbox.top >= bottom_limit - 1.0
                    && f.bbox.cy() < cluster.cy()
                {
                    bottom_limit = bottom_limit.max(f.bbox.top + 3.0);
                }
            }
        }
        for hl in &geom.h_lines {
            if !hl.consumed && hl.width() >= 100.0 && hl.x0 <= right_limit && hl.x1 >= cluster.left {
                if hl.y <= cluster.bottom + 32.0
                    && hl.y >= bottom_limit - 1.0
                    && hl.y < cluster.cy()
                {
                    bottom_limit = bottom_limit.max(hl.y + 3.0);
                }
            }
        }
        let x0 = ((cluster.left - pad) * sx).floor().clamp(0.0, img_w - 1.0) as u32;
        let x1 = (right_limit * sx).ceil().clamp(x0 as f32 + 1.0, img_w) as u32;
        // PDF Y is bottom-up, image Y is top-down
        let y0 = ((geom.height_pt - (cluster.top + pad)) * sy)
            .floor()
            .clamp(0.0, img_h - 1.0) as u32;
        let y1 = ((geom.height_pt - bottom_limit) * sy)
            .ceil()
            .clamp(y0 as f32 + 1.0, img_h) as u32;
        let cw = x1.saturating_sub(x0);
        let ch = y1.saturating_sub(y0);
        if cw < 4 || ch < 4 {
            continue;
        }
        let crop = full_img.crop_imm(x0, y0, cw, ch);
        let mut png_bytes = Vec::new();
        if crop
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .is_ok()
            && !png_bytes.is_empty()
        {
            let final_bbox = PdfBox::from_pts(
                x0 as f32 / sx,
                geom.height_pt - y1 as f32 / sy,
                x1 as f32 / sx,
                geom.height_pt - y0 as f32 / sy,
            );
            // Mark any short text span fully drawn inside the rasterized graphic (e.g. "10C")
            // as consumed so it doesn't appear duplicated right next to the graphic!
            for s in &mut geom.spans {
                if final_bbox.contains_point(s.bbox.cx(), s.bbox.cy(), 1.0)
                    && s.bbox.right <= final_bbox.right + 4.0
                    && s.text.chars().count() <= 12
                {
                    s.consumed = true;
                }
            }
            let data_url = format!("data:image/png;base64,{}", BASE64.encode(&png_bytes));
            geom.images.push(PdfImageBlock {
                bbox: final_bbox,
                data_url,
                png_bytes,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Span Rendering & Visual Line Grouping
// ---------------------------------------------------------------------------

fn compute_median_font_size(spans: &[PdfTextSpan]) -> f32 {
    if spans.is_empty() {
        return 11.0;
    }
    let mut weighted: Vec<(f32, usize)> = spans
        .iter()
        .map(|s| ((s.font_size * 2.0).round() / 2.0, s.text.chars().count().max(1)))
        .collect();
    weighted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let total: usize = weighted.iter().map(|(_, w)| *w).sum();
    let mid = total / 2;
    let mut acc = 0usize;
    for (sz, w) in weighted {
        acc += w;
        if acc >= mid {
            return sz;
        }
    }
    11.0
}

fn render_span_html(span: &PdfTextSpan, include_bg_mark: bool) -> String {
    let mut styles = Vec::new();
    styles.push(format!("color:{}", span.color_hex));
    styles.push(format!("font-size:{}", format_pt(span.font_size)));
    if !span.font_family.is_empty() {
        styles.push(format!("font-family:{}", escape_html(&span.font_family)));
    }
    let mut out = format!(
        r#"<span style="{};">{}</span>"#,
        styles.join("; "),
        escape_html(&span.text)
    );
    if include_bg_mark {
        if let Some(ref bg) = span.bg_color_hex {
            out = format!(
                r#"<mark data-color="{bg}" style="background-color:{bg};">{out}</mark>"#
            );
        }
    }
    if span.sup {
        out = format!("<sup>{out}</sup>");
    } else if span.sub {
        out = format!("<sub>{out}</sub>");
    }
    if span.strikethrough {
        out = format!("<s>{out}</s>");
    }
    if span.underline {
        out = format!("<u>{out}</u>");
    }
    if span.italic {
        out = format!("<em>{out}</em>");
    }
    if span.bold {
        out = format!("<strong>{out}</strong>");
    }
    out
}

fn is_cjk_ideograph_or_kana(c: char) -> bool {
    matches!(
        c,
        '\u{3000}'..='\u{303F}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF00}'..='\u{FFEF}'
    )
}

fn is_hangul(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}'
    )
}

fn is_rtl_script(c: char) -> bool {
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

fn should_insert_inter_span_space(prev_text: &str, next_text: &str, gap: f32, ref_sz: f32) -> bool {
    if prev_text.ends_with(' ') || next_text.starts_with(' ') {
        return false;
    }
    let last_ch = prev_text.chars().rev().find(|c| !c.is_whitespace());
    let first_ch = next_text.chars().find(|c| !c.is_whitespace());
    let threshold_mult = match (last_ch, first_ch) {
        (Some(p), Some(n)) if is_cjk_ideograph_or_kana(p) && is_cjk_ideograph_or_kana(n) => 0.55,
        (Some(p), Some(n)) if is_hangul(p) && is_hangul(n) => 0.32,
        (Some(p), Some(n)) if is_rtl_script(p) && is_rtl_script(n) => 0.32,
        _ => 0.18,
    };
    gap > ref_sz * threshold_mult
}

fn span_horizontal_gap(prev: &PdfTextSpan, next: &PdfTextSpan) -> f32 {
    if prev.bbox.left > next.bbox.left {
        prev.bbox.left - next.bbox.right
    } else {
        next.bbox.left - prev.bbox.right
    }
}

fn is_arabic_indic_digit(c: char) -> bool {
    matches!(c, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}')
}

fn reorder_visual_line_spans_if_rtl(line_spans: &[PdfTextSpan]) -> Vec<PdfTextSpan> {
    if line_spans.len() <= 1 {
        return line_spans.to_vec();
    }
    let mut rtl_chars = 0usize;
    let mut ltr_chars = 0usize;
    for s in line_spans {
        for c in s.text.chars() {
            if c.is_alphabetic() && is_rtl_script(c) {
                rtl_chars += 1;
            } else if c.is_alphanumeric() {
                ltr_chars += 1;
            }
        }
    }
    if rtl_chars <= ltr_chars {
        return line_spans.to_vec();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DirClass {
        Rtl,
        Ltr,
        Neutral,
    }
    let classes: Vec<DirClass> = line_spans
        .iter()
        .map(|s| {
            let has_rtl = s.text.chars().any(|c| c.is_alphabetic() && is_rtl_script(c));
            let has_ltr = s
                .text
                .chars()
                .any(|c| (!is_rtl_script(c) || is_arabic_indic_digit(c)) && c.is_alphanumeric());
            if has_rtl && !has_ltr {
                DirClass::Rtl
            } else if has_ltr && !has_rtl {
                DirClass::Ltr
            } else if has_rtl {
                DirClass::Rtl
            } else {
                DirClass::Neutral
            }
        })
        .collect();

    // Sort spans left-to-right visually before grouping LTR runs and reversing runs for logical RTL order.
    let mut vis: Vec<(usize, DirClass)> = classes.into_iter().enumerate().collect();
    vis.sort_by(|a, b| {
        line_spans[a.0]
            .bbox
            .left
            .partial_cmp(&line_spans[b.0].bbox.left)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut runs: Vec<Vec<usize>> = Vec::new();
    let mut i = 0;
    while i < vis.len() {
        if vis[i].1 == DirClass::Ltr {
            let start = i;
            let mut last_ltr = i;
            i += 1;
            while i < vis.len() {
                if vis[i].1 == DirClass::Ltr {
                    last_ltr = i;
                    i += 1;
                } else if vis[i].1 == DirClass::Neutral {
                    i += 1;
                } else {
                    break;
                }
            }
            let end = last_ltr + 1;
            runs.push(vis[start..end].iter().map(|&(idx, _)| idx).collect());
            i = end;
        } else {
            runs.push(vec![vis[i].0]);
            i += 1;
        }
    }

    runs.reverse();
    let mut out = Vec::with_capacity(line_spans.len());
    for run in runs {
        for idx in run {
            out.push(line_spans[idx].clone());
        }
    }
    out
}

fn reorder_spans_by_visual_line_if_rtl(spans: &[PdfTextSpan]) -> Vec<PdfTextSpan> {
    if spans.len() <= 1 {
        return spans.to_vec();
    }
    let mut out = Vec::with_capacity(spans.len());
    let mut start = 0;
    while start < spans.len() {
        let mut end = start + 1;
        while end < spans.len() {
            let prev = &spans[end - 1];
            let cur = &spans[end];
            let same_line = (prev.bbox.cy() - cur.bbox.cy()).abs()
                <= prev.font_size.max(cur.font_size) * 0.65;
            if !same_line {
                break;
            }
            end += 1;
        }
        out.extend(reorder_visual_line_spans_if_rtl(&spans[start..end]));
        start = end;
    }
    out
}

fn render_span_sequence_html(spans: &[PdfTextSpan], container_bg: Option<&str>) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let ordered = reorder_spans_by_visual_line_if_rtl(spans);
    let mut coalesced: Vec<PdfTextSpan> = Vec::with_capacity(ordered.len());
    for span in &ordered {
        if let Some(prev) = coalesced.last_mut() {
            let same_line = (prev.bbox.cy() - span.bbox.cy()).abs()
                <= prev.font_size.max(span.font_size) * 0.65;
            let same_style = prev.color_hex.eq_ignore_ascii_case(&span.color_hex)
                && prev.font_family == span.font_family
                && (prev.font_size - span.font_size).abs() < 0.35
                && prev.bold == span.bold
                && prev.italic == span.italic
                && prev.underline == span.underline
                && prev.strikethrough == span.strikethrough
                && prev.sup == span.sup
                && prev.sub == span.sub
                && prev.bg_color_hex == span.bg_color_hex;
            if same_line && same_style {
                let gap = span_horizontal_gap(prev, span);
                let ref_sz = prev.font_size.min(span.font_size).max(6.0);
                if should_insert_inter_span_space(&prev.text, &span.text, gap, ref_sz) {
                    prev.text.push(' ');
                }
                prev.text.push_str(&span.text);
                prev.bbox = prev.bbox.union(&span.bbox);
                prev.ends_with_soft_hyphen = span.ends_with_soft_hyphen;
                continue;
            }
        }
        coalesced.push(span.clone());
    }

    let mut out = String::new();
    for (i, span) in coalesced.iter().enumerate() {
        if i > 0 {
            let prev = &coalesced[i - 1];
            let same_line = (prev.bbox.cy() - span.bbox.cy()).abs()
                <= prev.font_size.max(span.font_size) * 0.65;
            if same_line {
                let gap = span_horizontal_gap(prev, span);
                let ref_sz = prev.font_size.min(span.font_size).max(6.0);
                if should_insert_inter_span_space(&prev.text, &span.text, gap, ref_sz) {
                    out.push(' ');
                }
            } else if !prev.ends_with_soft_hyphen {
                out.push(' ');
            }
        }
        let include_bg_mark = match (container_bg, span.bg_color_hex.as_deref()) {
            (Some(cb), Some(sb)) => !cb.eq_ignore_ascii_case(sb),
            (None, Some(_)) => true,
            _ => false,
        };
        out.push_str(&render_span_html(span, include_bg_mark));
    }
    out
}

fn group_spans_into_lines(mut spans: Vec<PdfTextSpan>) -> Vec<VisualLine> {
    spans.sort_by(|a, b| {
        b.bbox
            .cy()
            .partial_cmp(&a.bbox.cy())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.bbox
                    .left
                    .partial_cmp(&b.bbox.left)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let mut lines: Vec<VisualLine> = Vec::new();
    for span in spans {
        let cy = span.bbox.cy();
        if let Some(last) = lines.last_mut() {
            let tol = last.max_font_size.max(span.font_size) * 0.6;
            if (last.cy - cy).abs() <= tol {
                let n = last.spans.len() as f32;
                last.cy = (last.cy * n + cy) / (n + 1.0);
                last.left = last.left.min(span.bbox.left);
                last.right = last.right.max(span.bbox.right);
                last.top = last.top.max(span.bbox.top);
                last.bottom = last.bottom.min(span.bbox.bottom);
                last.max_font_size = last.max_font_size.max(span.font_size);
                last.spans.push(span);
                continue;
            }
        }
        lines.push(VisualLine {
            left: span.bbox.left,
            right: span.bbox.right,
            top: span.bbox.top,
            bottom: span.bbox.bottom,
            cy,
            baseline_y: span.baseline_y,
            max_font_size: span.font_size,
            median_font_size: span.font_size,
            spans: vec![span],
        });
    }

    for line in &mut lines {
        line.spans.sort_by(|a, b| {
            a.bbox
                .left
                .partial_cmp(&b.bbox.left)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        line.median_font_size = compute_median_font_size(&line.spans);
        // Compute modal baseline from largest-count spans on the line
        let main_baseline = line
            .spans
            .iter()
            .filter(|s| s.font_size >= line.median_font_size * 0.85)
            .map(|s| s.baseline_y)
            .next()
            .unwrap_or(line.baseline_y);
        line.baseline_y = main_baseline;
        // Detect superscript / subscript spans
        let span_count = line.spans.len();
        for s in &mut line.spans {
            if span_count >= 2 && s.font_size <= line.median_font_size * 0.78 {
                if s.baseline_y > main_baseline + line.median_font_size * 0.22 {
                    s.sup = true;
                } else if s.baseline_y < main_baseline - line.median_font_size * 0.14 {
                    s.sub = true;
                }
            }
        }
    }
    lines
}

fn plain_text_of_spans(spans: &[PdfTextSpan]) -> String {
    let ordered = reorder_spans_by_visual_line_if_rtl(spans);
    let mut out = String::new();
    for (i, s) in ordered.iter().enumerate() {
        if i > 0 {
            let prev = &ordered[i - 1];
            let same_line = (prev.bbox.cy() - s.bbox.cy()).abs()
                <= prev.font_size.max(s.font_size) * 0.65;
            if same_line {
                let gap = span_horizontal_gap(prev, s);
                let ref_sz = prev.font_size.min(s.font_size).max(6.0);
                if should_insert_inter_span_space(&out, &s.text, gap, ref_sz) {
                    out.push(' ');
                }
            } else if !prev.ends_with_soft_hyphen && !out.ends_with(' ') {
                out.push(' ');
            }
        }
        out.push_str(&s.text);
    }
    out.trim().to_string()
}

fn detect_align_in_bounds(spans: &[PdfTextSpan], left_bound: f32, right_bound: f32) -> &'static str {
    let avail = (right_bound - left_bound).max(1.0);
    if spans.is_empty() || avail <= 12.0 {
        return "left";
    }
    let min_x = spans.iter().map(|s| s.bbox.left).fold(f32::INFINITY, f32::min);
    let max_x = spans.iter().map(|s| s.bbox.right).fold(f32::NEG_INFINITY, f32::max);
    let span_w = (max_x - min_x).max(0.0);
    if span_w >= avail * 0.80 {
        return "left";
    }
    let lm = (min_x - left_bound).max(0.0);
    let rm = (right_bound - max_x).max(0.0);
    let mid_err = ((min_x + max_x) * 0.5 - (left_bound + right_bound) * 0.5).abs();
    if mid_err <= avail * 0.06 && lm > avail * 0.10 && rm > avail * 0.10 {
        "center"
    } else if lm > avail * 0.35 && rm < avail * 0.16 {
        "right"
    } else {
        "left"
    }
}

// ---------------------------------------------------------------------------
// Stage 2: High-Fidelity Multi-Line Table Detection & Unified Column Grid
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct InternalCell {
    spans: Vec<PdfTextSpan>,
    bg_color_hex: Option<String>,
    align: &'static str,
    colspan: usize,
    rowspan: usize,
    skipped_by_rowspan: bool,
}

fn compute_column_bounds_from_spans(spans: &[PdfTextSpan], table_left: f32, table_right: f32) -> Vec<(f32, f32)> {
    if spans.is_empty() {
        return vec![(table_left, table_right)];
    }
    // Use word/chunk x-intervals projected onto the table width, finding empty vertical gutters
    let mut intervals: Vec<(f32, f32)> = spans
        .iter()
        .map(|s| (s.bbox.left, s.bbox.right))
        .collect();
    intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut merged: Vec<(f32, f32)> = Vec::new();
    for (l, r) in intervals {
        if let Some(last) = merged.last_mut() {
            if l <= last.1 + 4.5 {
                last.1 = last.1.max(r);
            } else {
                merged.push((l, r));
            }
        } else {
            merged.push((l, r));
        }
    }

    if merged.len() <= 1 {
        return vec![(table_left, table_right)];
    }

    // Build contiguous column regions whose boundaries lie at midpoints of the empty gutters
    let mut bounds = Vec::with_capacity(merged.len());
    for i in 0..merged.len() {
        let l = if i == 0 {
            table_left.min(merged[i].0)
        } else {
            (merged[i - 1].1 + merged[i].0) * 0.5
        };
        let r = if i + 1 == merged.len() {
            table_right.max(merged[i].1)
        } else {
            (merged[i].1 + merged[i + 1].0) * 0.5
        };
        bounds.push((l, r));
    }
    bounds
}

fn assign_spans_to_columns(spans: &[PdfTextSpan], col_bounds: &[(f32, f32)]) -> Vec<Vec<PdfTextSpan>> {
    let ncols = col_bounds.len().max(1);
    let mut cols: Vec<Vec<PdfTextSpan>> = vec![Vec::new(); ncols];
    for s in spans {
        let cx = s.bbox.cx();
        let mut best_c = 0usize;
        let mut best_dist = f32::INFINITY;
        for (ci, &(l, r)) in col_bounds.iter().enumerate() {
            if cx >= l && cx <= r {
                best_c = ci;
                break;
            }
            let dist = if cx < l { l - cx } else { cx - r };
            if dist < best_dist {
                best_dist = dist;
                best_c = ci;
            }
        }
        cols[best_c].push(s.clone());
    }
    cols
}

fn col_widths_pct_from_bounds(col_bounds: &[(f32, f32)]) -> Vec<f32> {
    let widths: Vec<f32> = col_bounds
        .iter()
        .map(|(l, r)| (r - l).max(16.0))
        .collect();
    let total: f32 = widths.iter().sum::<f32>().max(1.0);
    widths
        .into_iter()
        .map(|w| ((w / total) * 1000.0).round() / 10.0)
        .collect()
}

fn render_cell_inner_html(spans: &[PdfTextSpan], cell_bg: Option<&str>) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let lines = group_spans_into_lines(spans.to_vec());
    if lines.len() == 1 {
        return render_span_sequence_html(&lines[0].spans, cell_bg);
    }

    let mut line_steps = Vec::new();
    for pair in lines.windows(2) {
        line_steps.push((pair[0].cy - pair[1].cy).abs());
    }
    line_steps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med_step = line_steps
        .get(line_steps.len() / 2)
        .copied()
        .unwrap_or(lines[0].max_font_size * 1.25);

    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            let prev = &lines[i - 1];
            let gap = (prev.cy - line.cy).abs();
            let prev_txt = plain_text_of_spans(&prev.spans);
            let cur_txt = plain_text_of_spans(&line.spans);
            let starts_bullet = is_bullet_prefix(&cur_txt).is_some()
                || is_ordered_prefix(&cur_txt).is_some();
            let hard_break = gap > med_step * 1.38
                || starts_bullet
                || (prev_txt.ends_with(':') && prev_txt.len() < 42);
            if hard_break {
                out.push_str("<br/>");
            } else if prev.spans.last().map(|s| s.ends_with_soft_hyphen).unwrap_or(false) {
                // de-hyphenate
            } else {
                out.push(' ');
            }
        }
        out.push_str(&render_span_sequence_html(&line.spans, cell_bg));
    }
    out
}

fn render_cell_plain_text(spans: &[PdfTextSpan]) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let lines = group_spans_into_lines(spans.to_vec());
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&plain_text_of_spans(&line.spans));
    }
    out
}

fn is_header_row(row: &[InternalCell], next_row: Option<&[InternalCell]>) -> bool {
    let active_spans: Vec<&PdfTextSpan> = row
        .iter()
        .filter(|c| !c.skipped_by_rowspan)
        .flat_map(|c| c.spans.iter())
        .collect();
    if active_spans.is_empty() {
        return false;
    }
    let all_bold = active_spans.iter().all(|s| s.bold);
    let first_bg = row
        .iter()
        .filter(|c| !c.skipped_by_rowspan)
        .find_map(|c| c.bg_color_hex.as_deref());
    let second_bg = next_row.and_then(|nr| {
        nr.iter()
            .filter(|c| !c.skipped_by_rowspan)
            .find_map(|c| c.bg_color_hex.as_deref())
    });
    let distinct_bg = first_bg.is_some() && next_row.is_some() && first_bg != second_bg;
    let next_all_bold = next_row
        .map(|nr| {
            let s: Vec<&PdfTextSpan> = nr.iter().flat_map(|c| c.spans.iter()).collect();
            !s.is_empty() && s.iter().all(|x| x.bold)
        })
        .unwrap_or(false);
    distinct_bg || (all_bold && !next_all_bold && next_row.is_some())
}

fn build_extracted_table(
    rows: Vec<Vec<InternalCell>>,
    col_bounds: &[(f32, f32)],
    border_style: TableBorderStyle,
    border_color: String,
    border_width_pt: f32,
) -> (ExtractedTable, String) {
    let col_widths_pct = col_widths_pct_from_bounds(col_bounds);
    let first_is_header = rows
        .first()
        .map(|r| is_header_row(r, rows.get(1).map(|v| v.as_slice())))
        .unwrap_or(false);

    let mut ext_rows = Vec::with_capacity(rows.len());
    let mut html = format!(
        r#"<table data-border-style="{}" data-border-color="{}" style="--tbl-border:{};">"#,
        border_style.as_attr(),
        escape_html(&border_color),
        escape_html(&border_color),
    );
    html.push_str("<colgroup>");
    for wp in &col_widths_pct {
        html.push_str(&format!(r#"<col style="width:{wp:.1}%;" />"#));
    }
    html.push_str("</colgroup><tbody>\n");

    for (ri, row) in rows.iter().enumerate() {
        let is_hdr = ri == 0 && first_is_header;
        let tag = if is_hdr { "th" } else { "td" };
        html.push_str("<tr>");
        let mut ext_cells = Vec::new();
        let mut col_cursor = 0usize;

        for cell in row {
            if cell.skipped_by_rowspan {
                col_cursor += cell.colspan.max(1);
                continue;
            }
            let cs = cell.colspan.max(1);
            let rs = cell.rowspan.max(1);
            let width_pct: f32 = col_widths_pct
                .iter()
                .skip(col_cursor)
                .take(cs)
                .sum();
            col_cursor += cs;

            let mut attrs = String::new();
            if cs > 1 {
                attrs.push_str(&format!(r#" colspan="{cs}""#));
            }
            if rs > 1 {
                attrs.push_str(&format!(r#" rowspan="{rs}""#));
            }
            let mut styles = Vec::new();
            if width_pct > 0.0 {
                styles.push(format!("width:{width_pct:.1}%"));
            }
            if let Some(ref bg) = cell.bg_color_hex {
                styles.push(format!("background-color:{bg}"));
            }
            if cell.align != "left" {
                styles.push(format!("text-align:{}", cell.align));
            }
            let uniform_color = cell.spans.first().and_then(|fs| {
                if cell
                    .spans
                    .iter()
                    .all(|s| s.color_hex.eq_ignore_ascii_case(&fs.color_hex))
                {
                    Some(fs.color_hex.clone())
                } else {
                    None
                }
            });
            if let Some(ref uc) = uniform_color {
                styles.push(format!("color:{uc}"));
            }
            if !styles.is_empty() {
                attrs.push_str(&format!(r#" style="{};""#, styles.join("; ")));
            }

            let inner_html = render_cell_inner_html(&cell.spans, cell.bg_color_hex.as_deref());
            html.push_str(&format!("<{tag}{attrs}>{inner_html}</{tag}>"));

            ext_cells.push(ExtractedCell {
                text: render_cell_plain_text(&cell.spans),
                bg_color_hex: cell.bg_color_hex.clone(),
                text_color_hex: uniform_color,
                is_header: is_hdr,
                bold: !cell.spans.is_empty() && cell.spans.iter().all(|s| s.bold),
                align: cell.align.to_string(),
                colspan: cs,
                rowspan: rs,
            });
        }
        html.push_str("</tr>\n");
        ext_rows.push(ext_cells);
    }
    html.push_str("</tbody></table>\n");

    let ext_tbl = ExtractedTable {
        col_widths_pct,
        border_style,
        border_color,
        border_width_pt,
        rows: ext_rows,
    };
    (ext_tbl, html)
}

fn dominant_cell_bg(spans: &[PdfTextSpan]) -> Option<String> {
    let first = spans.first()?.bg_color_hex.as_deref()?;
    if spans.iter().all(|s| s.bg_color_hex.as_deref() == Some(first)) {
        Some(first.to_string())
    } else {
        None
    }
}

fn build_row_cells_from_grid(
    row_spans: &[PdfTextSpan],
    col_bounds: &[(f32, f32)],
) -> Vec<InternalCell> {
    let assigned = assign_spans_to_columns(row_spans, col_bounds);
    assigned
        .into_iter()
        .enumerate()
        .map(|(ci, cspans)| {
            let (cl, cr) = col_bounds[ci];
            let bg = dominant_cell_bg(&cspans);
            let align = detect_align_in_bounds(&cspans, cl, cr);
            InternalCell {
                spans: cspans,
                bg_color_hex: bg,
                align,
                colspan: 1,
                rowspan: 1,
                skipped_by_rowspan: false,
            }
        })
        .collect()
}

fn detect_grid_tables(geom: &mut PageGeometry) -> Vec<(VerticalBlock, ExtractedTable)> {
    let mut results = Vec::new();
    let v_indices: Vec<usize> = geom
        .v_lines
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.consumed && v.height() >= 18.0)
        .map(|(i, _)| i)
        .collect();
    let h_indices: Vec<usize> = geom
        .h_lines
        .iter()
        .enumerate()
        .filter(|(_, h)| !h.consumed && h.width() >= 40.0)
        .map(|(i, _)| i)
        .collect();
    if v_indices.is_empty() || h_indices.len() < 2 {
        return results;
    }

    // Build bounding cluster of intersecting H & V lines
    let mut used_h = HashSet::new();
    let mut used_v = HashSet::new();
    for &seed_h in &h_indices {
        if used_h.contains(&seed_h) {
            continue;
        }
        let mut comp_h = vec![seed_h];
        let mut comp_v = Vec::new();
        used_h.insert(seed_h);
        let mut changed = true;
        while changed {
            changed = false;
            for &vi in &v_indices {
                if used_v.contains(&vi) {
                    continue;
                }
                let v = &geom.v_lines[vi];
                let touches = comp_h.iter().any(|&hi| {
                    let h = &geom.h_lines[hi];
                    v.x >= h.x0 - 4.0 && v.x <= h.x1 + 4.0 && h.y >= v.y0 - 4.0 && h.y <= v.y1 + 4.0
                });
                if touches {
                    used_v.insert(vi);
                    comp_v.push(vi);
                    changed = true;
                }
            }
            for &hi in &h_indices {
                if used_h.contains(&hi) {
                    continue;
                }
                let h = &geom.h_lines[hi];
                let touches = comp_v.iter().any(|&vi| {
                    let v = &geom.v_lines[vi];
                    v.x >= h.x0 - 4.0 && v.x <= h.x1 + 4.0 && h.y >= v.y0 - 4.0 && h.y <= v.y1 + 4.0
                });
                if touches {
                    used_h.insert(hi);
                    comp_h.push(hi);
                    changed = true;
                }
            }
        }
        if comp_v.is_empty() || comp_h.len() < 2 {
            continue;
        }

        // Collect unique X coords and Y coords (descending Y)
        let mut xs: Vec<f32> = comp_v.iter().map(|&vi| geom.v_lines[vi].x).collect();
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        xs.dedup_by(|a, b| (*a - *b).abs() <= 4.0);

        let mut ys: Vec<f32> = comp_h.iter().map(|&hi| geom.h_lines[hi].y).collect();
        ys.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        ys.dedup_by(|a, b| (*a - *b).abs() <= 4.0);

        // Open-sided grid tables (e.g. HTML/Tailwind borders with insideV only and no outer left/right border):
        // synthesize outer X boundaries from horizontal rules when spans or fills occupy the outer bands.
        if ys.len() >= 2 && !xs.is_empty() {
            let t_top = *ys.first().unwrap();
            let t_bottom = *ys.last().unwrap();
            let h_min_x = comp_h
                .iter()
                .map(|&hi| geom.h_lines[hi].x0)
                .fold(f32::INFINITY, f32::min);
            let h_max_x = comp_h
                .iter()
                .map(|&hi| geom.h_lines[hi].x1)
                .fold(f32::NEG_INFINITY, f32::max);
            let first_x = xs[0];
            if h_min_x < first_x - 12.0 {
                let left_band = PdfBox::from_pts(h_min_x, t_bottom, first_x, t_top);
                let has_content = geom
                    .spans
                    .iter()
                    .any(|s| !s.consumed && left_band.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0))
                    || geom
                        .fills
                        .iter()
                        .any(|f| !f.consumed && left_band.contains_point(f.bbox.cx(), f.bbox.cy(), 2.0));
                if has_content {
                    xs.insert(0, h_min_x);
                }
            }
            let last_x = *xs.last().unwrap();
            if h_max_x > last_x + 12.0 {
                let right_band = PdfBox::from_pts(last_x, t_bottom, h_max_x, t_top);
                let has_content = geom
                    .spans
                    .iter()
                    .any(|s| !s.consumed && right_band.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0))
                    || geom
                        .fills
                        .iter()
                        .any(|f| !f.consumed && right_band.contains_point(f.bbox.cx(), f.bbox.cy(), 2.0));
                if has_content {
                    xs.push(h_max_x);
                }
            }
        }

        if xs.len() < 3 && ys.len() < 3 {
            // Single 1x1 stroked box -> let Callout Box stage handle it!
            continue;
        }
        // Single-column stacked framed cards (e.g. worksheet "Student A" / "Student B" cut-out boxes):
        // NEVER swallow into a grid table (which collapses 8 questions into 1 giant wrapped paragraph!).
        // Instead register each band as a clean PdfRectStroke so detect_callout_boxes reflows every line!
        if xs.len() == 2 && ys.len() >= 2 {
            let t_left = xs[0];
            let t_right = xs[1];
            let bc = geom.h_lines[comp_h[0]].color_hex.clone();
            let bw = geom.h_lines[comp_h[0]].thickness.clamp(0.5, 2.0);
            for w in ys.windows(2) {
                let (yt, yb) = (w[0], w[1]);
                let box_r = PdfBox::from_pts(t_left, yb, t_right, yt);
                let new_idx = geom.strokes.len();
                geom.strokes.push(PdfRectStroke {
                    bbox: box_r,
                    thickness: bw,
                    color_hex: bc.clone(),
                    consumed: false,
                });
                for s in &mut geom.spans {
                    if !s.consumed && s.stroke_rect_idx.is_none() && box_r.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0) {
                        s.stroke_rect_idx = Some(new_idx);
                    }
                }
            }
            for hi in comp_h {
                geom.h_lines[hi].consumed = true;
            }
            for vi in comp_v {
                geom.v_lines[vi].consumed = true;
            }
            continue;
        }
        if xs.len() < 3 || ys.len() < 2 {
            continue;
        }

        let t_left = *xs.first().unwrap();
        let t_right = *xs.last().unwrap();
        let t_top = *ys.first().unwrap();
        let t_bottom = *ys.last().unwrap();
        let t_box = PdfBox::from_pts(t_left, t_bottom, t_right, t_top);

        // Must contain some text spans
        let member_span_idxs: Vec<usize> = geom
            .spans
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.consumed && t_box.contains_point(s.bbox.cx(), s.bbox.cy(), 2.5))
            .map(|(i, _)| i)
            .collect();
        if member_span_idxs.is_empty() {
            continue;
        }

        let border_color = geom.h_lines[comp_h[0]].color_hex.clone();
        let border_width = geom.h_lines[comp_h[0]].thickness.clamp(0.5, 2.5);

        // Helper: check if a vertical border exists at x across y0..y1
        let has_v_segment = |x: f32, y_bot: f32, y_top: f32| -> bool {
            let need = (y_top - y_bot).max(1.0);
            comp_v.iter().any(|&vi| {
                let v = &geom.v_lines[vi];
                if (v.x - x).abs() > 4.5 {
                    return false;
                }
                let ov = (v.y1.min(y_top) - v.y0.max(y_bot)).max(0.0);
                ov >= need * 0.65
            })
        };
        let has_h_segment = |y: f32, x0: f32, x1: f32| -> bool {
            let need = (x1 - x0).max(1.0);
            comp_h.iter().any(|&hi| {
                let h = &geom.h_lines[hi];
                if (h.y - y).abs() > 4.5 {
                    return false;
                }
                let ov = (h.x1.min(x1) - h.x0.max(x0)).max(0.0);
                ov >= need * 0.65
            })
        };

        let nrows = ys.len() - 1;
        let ncols = xs.len() - 1;
        let col_bounds: Vec<(f32, f32)> = (0..ncols).map(|c| (xs[c], xs[c + 1])).collect();

        let mut grid: Vec<Vec<InternalCell>> = vec![Vec::new(); nrows];
        let mut occupied: Vec<Vec<bool>> = vec![vec![false; ncols]; nrows];

        for r in 0..nrows {
            let y_top = ys[r];
            let y_bot = ys[r + 1];
            let mut c = 0usize;
            while c < ncols {
                if occupied[r][c] {
                    grid[r].push(InternalCell {
                        spans: Vec::new(),
                        bg_color_hex: None,
                        align: "left",
                        colspan: 1,
                        rowspan: 1,
                        skipped_by_rowspan: true,
                    });
                    c += 1;
                    continue;
                }
                // Detect colspan (missing interior vertical segment)
                let mut c_end = c + 1;
                while c_end < ncols && !has_v_segment(xs[c_end], y_bot, y_top) {
                    c_end += 1;
                }
                let colspan = c_end - c;
                // Detect rowspan (missing interior horizontal segment)
                let mut r_end = r + 1;
                while r_end < nrows && !has_h_segment(ys[r_end], xs[c], xs[c_end]) {
                    r_end += 1;
                }
                let rowspan = r_end - r;
                for rr in r..r_end {
                    for cc in c..c_end {
                        occupied[rr][cc] = true;
                    }
                }
                let cell_box = PdfBox::from_pts(xs[c], ys[r_end], xs[c_end], ys[r]);
                let cell_spans: Vec<PdfTextSpan> = member_span_idxs
                    .iter()
                    .map(|&si| &geom.spans[si])
                    .filter(|s| cell_box.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0))
                    .cloned()
                    .collect();

                // Background color from smallest enclosing fill rect inside cell_box
                let bg = dominant_cell_bg(&cell_spans).or_else(|| {
                    geom.fills
                        .iter()
                        .filter(|f| {
                            cell_box.contains_point(f.bbox.cx(), f.bbox.cy(), 2.0)
                                && f.bbox.width() >= cell_box.width() * 0.65
                                && f.bbox.height() >= cell_box.height() * 0.65
                        })
                        .min_by(|a, b| {
                            a.bbox
                                .area()
                                .partial_cmp(&b.bbox.area())
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .map(|f| f.color_hex.clone())
                });
                let align = detect_align_in_bounds(&cell_spans, xs[c], xs[c_end]);
                grid[r].push(InternalCell {
                    spans: cell_spans,
                    bg_color_hex: bg,
                    align,
                    colspan,
                    rowspan,
                    skipped_by_rowspan: false,
                });
                c = c_end;
            }
        }

        // Consume spans, lines, and fills belonging to this grid table
        for si in member_span_idxs {
            geom.spans[si].consumed = true;
        }
        for hi in comp_h {
            geom.h_lines[hi].consumed = true;
        }
        for vi in comp_v {
            geom.v_lines[vi].consumed = true;
        }
        for f in &mut geom.fills {
            if t_box.contains_point(f.bbox.cx(), f.bbox.cy(), 2.0) {
                f.consumed = true;
            }
        }
        for st in &mut geom.strokes {
            if t_box.contains_point(st.bbox.cx(), st.bbox.cy(), 2.0) {
                st.consumed = true;
            }
        }

        let (ext_tbl, tbl_html) = build_extracted_table(
            grid,
            &col_bounds,
            TableBorderStyle::Grid,
            border_color,
            border_width,
        );
        results.push((
            VerticalBlock {
                top_y: t_top,
                html: tbl_html,
            },
            ext_tbl,
        ));
    }
    results
}

fn detect_horizontal_rule_tables(geom: &mut PageGeometry) -> Vec<(VerticalBlock, ExtractedTable)> {
    let mut results = Vec::new();
    let min_w = (geom.width_pt * 0.35).max(160.0);

    // Candidate wide horizontal rules not yet consumed
    let mut wide_idxs: Vec<usize> = geom
        .h_lines
        .iter()
        .enumerate()
        .filter(|(_, h)| !h.consumed && h.width() >= min_w)
        .map(|(i, _)| i)
        .collect();
    // Sort descending Y (top to bottom)
    wide_idxs.sort_by(|&a, &b| {
        geom.h_lines[b]
            .y
            .partial_cmp(&geom.h_lines[a].y)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    if wide_idxs.len() < 2 {
        return results;
    }

    // Group parallel wide horizontal rules with similar left/right edges
    let mut visited = HashSet::new();
    for start in 0..wide_idxs.len() {
        let seed_i = wide_idxs[start];
        if visited.contains(&seed_i) {
            continue;
        }
        let seed = geom.h_lines[seed_i].clone();
        let mut group = vec![seed_i];
        visited.insert(seed_i);

        for &other_i in wide_idxs.iter().skip(start + 1) {
            if visited.contains(&other_i) {
                continue;
            }
            let other = &geom.h_lines[other_i];
            if (other.x0 - seed.x0).abs() <= 18.0 && (other.x1 - seed.x1).abs() <= 18.0 {
                let last_y = geom.h_lines[*group.last().unwrap()].y;
                let dy = last_y - other.y;
                if dy > 6.0 && dy <= 280.0 {
                    // Ensure there is actually text inside this vertical band
                    let band_has_text = geom.spans.iter().any(|s| {
                        !s.consumed
                            && s.bbox.cy() < last_y + 2.0
                            && s.bbox.cy() > other.y - 2.0
                            && s.bbox.cx() >= seed.x0 - 8.0
                            && s.bbox.cx() <= seed.x1 + 8.0
                    });
                    if band_has_text {
                        group.push(other_i);
                        visited.insert(other_i);
                    }
                }
            }
        }
        if group.len() < 2 {
            continue;
        }

        let t_left = group
            .iter()
            .map(|&i| geom.h_lines[i].x0)
            .fold(f32::INFINITY, f32::min);
        let t_right = group
            .iter()
            .map(|&i| geom.h_lines[i].x1)
            .fold(f32::NEG_INFINITY, f32::max);
        let rule_ys: Vec<f32> = group.iter().map(|&i| geom.h_lines[i].y).collect();
        let top_rule = *rule_ys.first().unwrap();
        let bot_rule = *rule_ys.last().unwrap();

        // Collect spans strictly inside the ruled bands first
        let mut band_span_lists: Vec<Vec<usize>> = Vec::new();
        let mut all_member_idxs: Vec<usize> = Vec::new();
        for w in rule_ys.windows(2) {
            let (yt, yb) = (w[0], w[1]);
            let idxs: Vec<usize> = geom
                .spans
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    !s.consumed
                        && s.bbox.cy() < yt + 2.0
                        && s.bbox.cy() > yb - 2.0
                        && s.bbox.cx() >= t_left - 8.0
                        && s.bbox.cx() <= t_right + 8.0
                })
                .map(|(i, _)| i)
                .collect();
            if !idxs.is_empty() {
                all_member_idxs.extend_from_slice(&idxs);
                band_span_lists.push(idxs);
            }
        }
        if band_span_lists.is_empty() {
            continue;
        }

        // Check if this is truly a multi-column table (>= 2 columns across the ruled bands)
        let inner_spans: Vec<PdfTextSpan> = all_member_idxs
            .iter()
            .map(|&i| geom.spans[i].clone())
            .collect();
        let mut col_bounds = compute_column_bounds_from_spans(&inner_spans, t_left, t_right);
        if col_bounds.len() < 2 {
            continue;
        }

        let med_sz = compute_median_font_size(&inner_spans);
        let line_bridges_gutter = |line: &VisualLine| -> bool {
            let mut phrases: Vec<(f32, f32)> = Vec::new();
            for s in &line.spans {
                if let Some(last) = phrases.last_mut() {
                    if s.bbox.left - last.1 <= med_sz * 0.55 {
                        last.1 = last.1.max(s.bbox.right);
                        continue;
                    }
                }
                phrases.push((s.bbox.left, s.bbox.right));
            }
            phrases.iter().any(|&(pl, pr)| {
                let touched = col_bounds
                    .iter()
                    .filter(|&&(cl, cr)| (pr.min(cr) - pl.max(cl)).max(0.0) > 6.0)
                    .count();
                touched >= 2
            })
        };

        // Optional unruled TOP header row immediately above top_rule
        let mut above_idxs: Vec<usize> = geom
            .spans
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                !s.consumed
                    && s.bbox.bottom >= top_rule - 2.0
                    && s.bbox.top <= top_rule + med_sz * 4.5
                    && s.bbox.cx() >= t_left - 8.0
                    && s.bbox.cx() <= t_right + 8.0
            })
            .map(|(i, _)| i)
            .collect();
        if !above_idxs.is_empty() {
            let above_spans: Vec<PdfTextSpan> = above_idxs.iter().map(|&i| geom.spans[i].clone()).collect();
            let above_lines = group_spans_into_lines(above_spans);
            // Only absorb the closest horizontal row band immediately above top_rule if it aligns multi-column
            if let Some(closest) = above_lines.last() {
                let gap = closest.bottom - top_rule;
                let closest_txt = plain_text_of_spans(&closest.spans);
                let above_cols = assign_spans_to_columns(&closest.spans, &col_bounds);
                let populated = above_cols.iter().filter(|c| !c.is_empty()).count();
                if gap <= med_sz * 1.9
                    && populated >= 2
                    && !label_re().is_match(&closest_txt)
                    && !line_bridges_gutter(closest)
                {
                    let chosen: Vec<usize> = above_idxs
                        .drain(..)
                        .filter(|&i| geom.spans[i].bbox.bottom >= closest.bottom - 3.0)
                        .collect();
                    // Also include wrapped lines of that header row if still aligned multi-column
                    if !chosen.is_empty() {
                        let mut hdr_idxs = chosen;
                        if above_lines.len() >= 2 {
                            for extra in above_lines.iter().rev().skip(1) {
                                let vgap = extra.bottom - closest.top;
                                let extra_txt = plain_text_of_spans(&extra.spans);
                                let extra_cols = assign_spans_to_columns(&extra.spans, &col_bounds);
                                if vgap <= med_sz * 0.9
                                    && extra_cols.iter().filter(|c| !c.is_empty()).count() >= 1
                                    && !label_re().is_match(&extra_txt)
                                    && !line_bridges_gutter(extra)
                                {
                                    for &si in &above_idxs {
                                        if geom.spans[si].bbox.cy() >= extra.bottom - 2.0
                                            && geom.spans[si].bbox.cy() <= extra.top + 2.0
                                        {
                                            hdr_idxs.push(si);
                                        }
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                        all_member_idxs.extend_from_slice(&hdr_idxs);
                        band_span_lists.insert(0, hdr_idxs);
                    }
                }
            }
        }

        // Optional unruled TRAILING last row immediately below bot_rule
        let mut below_candidates: Vec<usize> = geom
            .spans
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                !s.consumed
                    && s.bbox.cy() <= bot_rule - 1.0
                    && s.bbox.cx() >= t_left - 8.0
                    && s.bbox.cx() <= t_right + 8.0
            })
            .map(|(i, _)| i)
            .collect();
        below_candidates.sort_by(|&a, &b| {
            geom.spans[b]
                .bbox
                .cy()
                .partial_cmp(&geom.spans[a].bbox.cy())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if !below_candidates.is_empty() {
            let below_spans: Vec<PdfTextSpan> = below_candidates
                .iter()
                .map(|&i| geom.spans[i].clone())
                .collect();
            let below_lines = group_spans_into_lines(below_spans);
            let mut trailing_idxs: Vec<usize> = Vec::new();
            let mut prev_bottom = bot_rule;
            for (li, bline) in below_lines.iter().enumerate() {
                let gap = prev_bottom - bline.top;
                let max_gap = if li == 0 {
                    med_sz * 2.2
                } else {
                    med_sz * 1.15
                };
                if gap > max_gap {
                    break;
                }
                // Stop if a single span bridges across a column gutter (looks like prose/heading)
                let bridges_gutter = bline.spans.iter().any(|s| {
                    let mut touched = 0usize;
                    for &(cl, cr) in &col_bounds {
                        let ov = (s.bbox.right.min(cr) - s.bbox.left.max(cl)).max(0.0);
                        if ov > 8.0 {
                            touched += 1;
                        }
                    }
                    touched >= 2
                });
                let bline_txt = plain_text_of_spans(&bline.spans);
                if bridges_gutter || is_bullet_prefix(&bline_txt).is_some() {
                    break;
                }
                let cols_hit = assign_spans_to_columns(&bline.spans, &col_bounds)
                    .iter()
                    .filter(|c| !c.is_empty())
                    .count();
                if li == 0 && cols_hit < 2 {
                    break;
                }
                for &si in &below_candidates {
                    let scy = geom.spans[si].bbox.cy();
                    if scy >= bline.bottom - 2.0 && scy <= bline.top + 2.0 {
                        trailing_idxs.push(si);
                    }
                }
                prev_bottom = bline.bottom;
            }
            if !trailing_idxs.is_empty() {
                all_member_idxs.extend_from_slice(&trailing_idxs);
                band_span_lists.push(trailing_idxs);
            }
        }

        // Recompute unified column grid across ALL rows (including header & trailing row)
        let full_spans: Vec<PdfTextSpan> = all_member_idxs
            .iter()
            .map(|&i| geom.spans[i].clone())
            .collect();
        col_bounds = compute_column_bounds_from_spans(&full_spans, t_left, t_right);
        if col_bounds.len() < 2 {
            continue;
        }

        // Each band is ONE single logical <tr> row — never shattered across wrapped lines!
        let mut grid_rows: Vec<Vec<InternalCell>> = Vec::with_capacity(band_span_lists.len());
        let mut top_y = top_rule;
        for band_idxs in &band_span_lists {
            let bspans: Vec<PdfTextSpan> = band_idxs
                .iter()
                .map(|&i| geom.spans[i].clone())
                .collect();
            for s in &bspans {
                top_y = top_y.max(s.bbox.top);
            }
            grid_rows.push(build_row_cells_from_grid(&bspans, &col_bounds));
        }

        let border_color = geom.h_lines[group[0]].color_hex.clone();
        let border_width = geom.h_lines[group[0]].thickness.clamp(0.5, 2.0);

        // Consume all matched spans & rules
        for si in all_member_idxs {
            geom.spans[si].consumed = true;
        }
        for hi in group {
            geom.h_lines[hi].consumed = true;
        }

        let (ext_tbl, tbl_html) = build_extracted_table(
            grid_rows,
            &col_bounds,
            TableBorderStyle::HorizontalOnly,
            border_color,
            border_width,
        );
        results.push((
            VerticalBlock {
                top_y,
                html: tbl_html,
            },
            ext_tbl,
        ));
    }

    results
}

fn detect_shaded_cell_tables(geom: &mut PageGeometry) -> Vec<(VerticalBlock, ExtractedTable)> {
    let mut results = Vec::new();
    // Collect remaining spans that sit inside a non-consumed fill rect
    let filled_span_idxs: Vec<usize> = geom
        .spans
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            !s.consumed
                && s.bg_rect_idx
                    .map(|ri| !geom.fills[ri].consumed)
                    .unwrap_or(false)
        })
        .map(|(i, _)| i)
        .collect();
    if filled_span_idxs.is_empty() {
        return results;
    }

    // Group distinct fill rect indices by horizontal row band
    let mut rect_idxs: Vec<usize> = filled_span_idxs
        .iter()
        .filter_map(|&si| geom.spans[si].bg_rect_idx)
        .collect();
    rect_idxs.sort_unstable();
    rect_idxs.dedup();
    rect_idxs.sort_by(|&a, &b| {
        geom.fills[b]
            .bbox
            .cy()
            .partial_cmp(&geom.fills[a].bbox.cy())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                geom.fills[a]
                    .bbox
                    .left
                    .partial_cmp(&geom.fills[b].bbox.left)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    // Cluster rects into rows sharing similar Y center
    let mut row_rect_groups: Vec<Vec<usize>> = Vec::new();
    for ri in rect_idxs {
        let rcy = geom.fills[ri].bbox.cy();
        let rh = geom.fills[ri].bbox.height();
        if let Some(last_row) = row_rect_groups.last_mut() {
            let ref_r = &geom.fills[last_row[0]].bbox;
            if (ref_r.cy() - rcy).abs() <= ref_r.height().max(rh) * 0.55 {
                last_row.push(ri);
                continue;
            }
        }
        row_rect_groups.push(vec![ri]);
    }

    // Find runs of rows where at least one row has >= 2 distinct filled rects
    let mut i = 0;
    while i < row_rect_groups.len() {
        if row_rect_groups[i].len() < 2 {
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < row_rect_groups.len() {
            let prev_bot = row_rect_groups[end - 1]
                .iter()
                .map(|&ri| geom.fills[ri].bbox.bottom)
                .fold(f32::INFINITY, f32::min);
            let next_top = row_rect_groups[end]
                .iter()
                .map(|&ri| geom.fills[ri].bbox.top)
                .fold(f32::NEG_INFINITY, f32::max);
            if prev_bot - next_top <= 24.0 && row_rect_groups[end].len() >= 1 {
                end += 1;
            } else {
                break;
            }
        }

        let tbl_rects: Vec<usize> = row_rect_groups[i..end].iter().flatten().copied().collect();
        let t_left = tbl_rects
            .iter()
            .map(|&ri| geom.fills[ri].bbox.left)
            .fold(f32::INFINITY, f32::min);
        let t_right = tbl_rects
            .iter()
            .map(|&ri| geom.fills[ri].bbox.right)
            .fold(f32::NEG_INFINITY, f32::max);
        let t_top = tbl_rects
            .iter()
            .map(|&ri| geom.fills[ri].bbox.top)
            .fold(f32::NEG_INFINITY, f32::max);
        let t_bottom = tbl_rects
            .iter()
            .map(|&ri| geom.fills[ri].bbox.bottom)
            .fold(f32::INFINITY, f32::min);

        let mut xs: Vec<f32> = Vec::new();
        for &ri in &tbl_rects {
            xs.push(geom.fills[ri].bbox.left);
            xs.push(geom.fills[ri].bbox.right);
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        xs.dedup_by(|a, b| (*a - *b).abs() <= 6.0);
        if xs.len() < 3 {
            i = end;
            continue;
        }
        let col_bounds: Vec<(f32, f32)> = xs.windows(2).map(|w| (w[0], w[1])).collect();

        let mut grid_rows = Vec::new();
        let mut used_spans = Vec::new();
        for rgroup in &row_rect_groups[i..end] {
            let mut sorted_r = rgroup.clone();
            sorted_r.sort_by(|&a, &b| {
                geom.fills[a]
                    .bbox
                    .left
                    .partial_cmp(&geom.fills[b].bbox.left)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut row_cells = Vec::new();
            for &ri in &sorted_r {
                let rbox = geom.fills[ri].bbox;
                let bg = geom.fills[ri].color_hex.clone();
                let mut cs = 1usize;
                let mut c_start = 0usize;
                for (ci, &(cl, cr)) in col_bounds.iter().enumerate() {
                    if (cl - rbox.left).abs() <= 6.0 {
                        c_start = ci;
                    }
                    if ci >= c_start && rbox.right > cr + 6.0 {
                        cs += 1;
                    }
                }
                let cell_spans: Vec<PdfTextSpan> = geom
                    .spans
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.consumed && s.bg_rect_idx == Some(ri))
                    .map(|(si, s)| {
                        used_spans.push(si);
                        s.clone()
                    })
                    .collect();
                let align = detect_align_in_bounds(&cell_spans, rbox.left, rbox.right);
                row_cells.push(InternalCell {
                    spans: cell_spans,
                    bg_color_hex: Some(bg),
                    align,
                    colspan: cs.min(col_bounds.len() - c_start),
                    rowspan: 1,
                    skipped_by_rowspan: false,
                });
            }
            grid_rows.push(row_cells);
        }

        // Check if there are trailing unshaded rows directly under t_bottom sharing the same column grid
        let mut unshaded_tail: Vec<usize> = geom
            .spans
            .iter()
            .enumerate()
            .filter(|(si, s)| {
                !s.consumed
                    && !used_spans.contains(si)
                    && s.bbox.cy() < t_bottom - 1.0
                    && s.bbox.cx() >= t_left - 8.0
                    && s.bbox.cx() <= t_right + 8.0
            })
            .map(|(si, _)| si)
            .collect();
        unshaded_tail.sort_by(|&a, &b| {
            geom.spans[b]
                .bbox
                .cy()
                .partial_cmp(&geom.spans[a].bbox.cy())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if !unshaded_tail.is_empty() {
            let tail_spans: Vec<PdfTextSpan> =
                unshaded_tail.iter().map(|&si| geom.spans[si].clone()).collect();
            let tail_lines = group_spans_into_lines(tail_spans);
            let mut prev_bot = t_bottom;
            for tl in tail_lines {
                if prev_bot - tl.top > tl.max_font_size * 2.0 {
                    break;
                }
                let cols_hit = assign_spans_to_columns(&tl.spans, &col_bounds)
                    .iter()
                    .filter(|c| !c.is_empty())
                    .count();
                if cols_hit < 2 {
                    break;
                }
                grid_rows.push(build_row_cells_from_grid(&tl.spans, &col_bounds));
                for &si in &unshaded_tail {
                    let cy = geom.spans[si].bbox.cy();
                    if cy >= tl.bottom - 2.0 && cy <= tl.top + 2.0 {
                        used_spans.push(si);
                    }
                }
                prev_bot = tl.bottom;
            }
        }

        for si in used_spans {
            geom.spans[si].consumed = true;
        }
        for ri in tbl_rects {
            geom.fills[ri].consumed = true;
        }

        let (ext_tbl, tbl_html) = build_extracted_table(
            grid_rows,
            &col_bounds,
            TableBorderStyle::None,
            "#CBD5E1".to_string(),
            0.5,
        );
        results.push((
            VerticalBlock {
                top_y: t_top,
                html: tbl_html,
            },
            ext_tbl,
        ));
        i = end;
    }

    results
}

fn split_line_into_chunks(line: &VisualLine) -> Vec<(f32, f32, Vec<PdfTextSpan>)> {
    let gap_thr = (line.max_font_size * 1.5).max(14.0);
    let mut chunks: Vec<(f32, f32, Vec<PdfTextSpan>)> = Vec::new();
    for s in &line.spans {
        if let Some(last) = chunks.last_mut() {
            if s.bbox.left - last.1 <= gap_thr {
                last.1 = last.1.max(s.bbox.right);
                last.2.push(s.clone());
                continue;
            }
        }
        chunks.push((s.bbox.left, s.bbox.right, vec![s.clone()]));
    }
    chunks
}

fn detect_borderless_tables(geom: &mut PageGeometry) -> Vec<(VerticalBlock, ExtractedTable)> {
    let mut results = Vec::new();
    let rem_idxs: Vec<usize> = geom
        .spans
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.consumed && s.stroke_rect_idx.is_none() && s.bg_rect_idx.is_none())
        .map(|(i, _)| i)
        .collect();
    if rem_idxs.len() < 4 {
        return results;
    }
    let rem_spans: Vec<PdfTextSpan> = rem_idxs.iter().map(|&i| geom.spans[i].clone()).collect();
    let lines = group_spans_into_lines(rem_spans);
    let chunks_per_line: Vec<Vec<(f32, f32, Vec<PdfTextSpan>)>> =
        lines.iter().map(split_line_into_chunks).collect();

    let shares_cols = |a: &[(f32, f32, Vec<PdfTextSpan>)], b: &[(f32, f32, Vec<PdfTextSpan>)]| -> bool {
        if a.len() < 2 || b.len() < 2 {
            return false;
        }
        let mut hits = 0usize;
        for &(al, ar, _) in a {
            if b.iter().any(|&(bl, br, _)| {
                (al - bl).abs() <= 24.0 || (al < br && ar > bl)
            }) {
                hits += 1;
            }
        }
        hits >= 2
    };

    let mut i = 0usize;
    while i < lines.len() {
        if chunks_per_line[i].len() < 2 {
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() {
            let vgap = lines[end - 1].bottom - lines[end].top;
            let lh = lines[end - 1].max_font_size.max(10.0);
            if vgap > lh * 2.2 {
                break;
            }
            if shares_cols(&chunks_per_line[end - 1], &chunks_per_line[end]) {
                end += 1;
            } else {
                break;
            }
        }

        let row_count = end - i;
        let max_cols = chunks_per_line[i..end]
            .iter()
            .map(|c| c.len())
            .max()
            .unwrap_or(0);
        // Require >= 3 rows OR >= 3 columns so 2-column prose isn't misclassified as a table
        if row_count >= 3 || (row_count >= 2 && max_cols >= 3) {
            let tbl_spans: Vec<PdfTextSpan> = lines[i..end]
                .iter()
                .flat_map(|l| l.spans.iter().cloned())
                .collect();
            let t_left = tbl_spans
                .iter()
                .map(|s| s.bbox.left)
                .fold(f32::INFINITY, f32::min);
            let t_right = tbl_spans
                .iter()
                .map(|s| s.bbox.right)
                .fold(f32::NEG_INFINITY, f32::max);
            let col_bounds = compute_column_bounds_from_spans(&tbl_spans, t_left, t_right);
            if col_bounds.len() >= 2 {
                // Smart multi-line row merging
                let mut logical_rows: Vec<Vec<PdfTextSpan>> = Vec::new();
                for li in i..end {
                    let cur_cols = assign_spans_to_columns(&lines[li].spans, &col_bounds);
                    let col0_empty = cur_cols.first().map(|c| c.is_empty()).unwrap_or(true);
                    let should_merge = if let Some(_prev_row) = logical_rows.last() {
                        let vgap = lines[li - 1].bottom - lines[li].top;
                        let lh = lines[li - 1].max_font_size.max(10.0);
                        vgap <= lh * 0.85 && col0_empty
                    } else {
                        false
                    };
                    if should_merge {
                        logical_rows
                            .last_mut()
                            .unwrap()
                            .extend(lines[li].spans.iter().cloned());
                    } else {
                        logical_rows.push(lines[li].spans.clone());
                    }
                }

                let grid_rows: Vec<Vec<InternalCell>> = logical_rows
                    .iter()
                    .map(|rs| build_row_cells_from_grid(rs, &col_bounds))
                    .collect();

                // Consume matching original spans
                let top_y = lines[i].top;
                let bot_y = lines[end - 1].bottom;
                for s in &mut geom.spans {
                    if !s.consumed
                        && s.bbox.cy() <= top_y + 2.0
                        && s.bbox.cy() >= bot_y - 2.0
                        && s.bbox.cx() >= t_left - 4.0
                        && s.bbox.cx() <= t_right + 4.0
                    {
                        s.consumed = true;
                    }
                }

                let (ext_tbl, tbl_html) = build_extracted_table(
                    grid_rows,
                    &col_bounds,
                    TableBorderStyle::None,
                    "#CBD5E1".to_string(),
                    0.5,
                );
                results.push((
                    VerticalBlock {
                        top_y,
                        html: tbl_html,
                    },
                    ext_tbl,
                ));
                i = end;
                continue;
            }
        }
        i += 1;
    }

    results
}

// ---------------------------------------------------------------------------
// Stage 3: Callout Boxes ("Recuadros") & 2-Column Prose Layouts
// ---------------------------------------------------------------------------

fn detect_callout_boxes(geom: &mut PageGeometry, median_sz: f32) -> Vec<VerticalBlock> {
    let mut blocks = Vec::new();

    // 1. Filled box callouts (all spans sharing the same non-consumed fill rect)
    let mut fill_ids: Vec<usize> = geom
        .spans
        .iter()
        .filter(|s| !s.consumed)
        .filter_map(|s| s.bg_rect_idx)
        .filter(|&ri| !geom.fills[ri].consumed)
        .collect();
    fill_ids.sort_unstable();
    fill_ids.dedup();

    for ri in fill_ids {
        let rbox = geom.fills[ri].bbox;
        let bg = geom.fills[ri].color_hex.clone();
        // Skip full-page sidebars (very tall narrow column) — let 2-column layout handle them
        if rbox.height() >= geom.height_pt * 0.60 && rbox.width() <= geom.width_pt * 0.45 {
            continue;
        }
        // Skip tiny inline pill badges (e.g. "Student A", "Student B", "PHOTOCOPIABLE"):
        // Keep them inline as shaded <mark> tags inside their enclosing box/line!
        if rbox.width() < geom.width_pt * 0.38 && rbox.height() <= 28.0 {
            continue;
        }
        let mut inner_spans: Vec<PdfTextSpan> = Vec::new();
        for s in &mut geom.spans {
            if !s.consumed && s.bg_rect_idx == Some(ri) {
                inner_spans.push(s.clone());
                s.consumed = true;
            }
        }
        if inner_spans.is_empty() {
            continue;
        }
        geom.fills[ri].consumed = true;

        // Check if there's also a matching stroke border on this box
        let border_css = geom
            .strokes
            .iter_mut()
            .find(|st| !st.consumed && st.bbox.intersects(&rbox, 4.0) && (st.bbox.width() - rbox.width()).abs() <= 8.0 && (st.bbox.height() - rbox.height()).abs() <= 8.0)
            .map(|st| {
                st.consumed = true;
                format!("border:{}pt solid {}", format_pt_num(st.thickness.clamp(0.5, 2.5)), st.color_hex)
            })
            .unwrap_or_else(|| "border:none".to_string());

        let inner_html = reflow_prose_region(
            inner_spans,
            rbox.left + 8.0,
            rbox.right - 8.0,
            median_sz,
            Some(&bg),
        );
        let html = format!(
            r#"<div data-callout="true" style="background-color:{bg}; {border_css}; padding:8pt 12pt; border-radius:4pt;">{inner_html}</div>"#
        );
        blocks.push(VerticalBlock {
            top_y: rbox.top,
            html: format!("{html}\n"),
        });
    }

    // 2. Stroked-only box callouts
    let mut stroke_ids: Vec<usize> = geom
        .spans
        .iter()
        .filter(|s| !s.consumed)
        .filter_map(|s| s.stroke_rect_idx)
        .filter(|&si| !geom.strokes[si].consumed)
        .collect();
    stroke_ids.sort_unstable();
    stroke_ids.dedup();

    for si in stroke_ids {
        let sbox = geom.strokes[si].bbox;
        let sc = geom.strokes[si].color_hex.clone();
        let sw = geom.strokes[si].thickness.clamp(0.5, 2.5);
        let mut inner_spans: Vec<PdfTextSpan> = Vec::new();
        for s in &mut geom.spans {
            if !s.consumed && s.stroke_rect_idx == Some(si) {
                inner_spans.push(s.clone());
                s.consumed = true;
            }
        }
        if inner_spans.is_empty() {
            continue;
        }
        geom.strokes[si].consumed = true;

        let inner_html = reflow_prose_region(
            inner_spans,
            sbox.left + 8.0,
            sbox.right - 8.0,
            median_sz,
            None,
        );
        let html = format!(
            r#"<div data-callout="true" style="background-color:transparent; border:{}pt solid {sc}; padding:8pt 12pt; border-radius:4pt;">{inner_html}</div>"#,
            format_pt_num(sw)
        );
        blocks.push(VerticalBlock {
            top_y: sbox.top,
            html: format!("{html}\n"),
        });
    }

    blocks
}

fn detect_two_column_prose(geom: &mut PageGeometry, median_sz: f32) -> Option<VerticalBlock> {
    let rem_spans: Vec<PdfTextSpan> = geom
        .spans
        .iter()
        .filter(|s| !s.consumed)
        .cloned()
        .collect();
    if rem_spans.len() < 8 {
        return None;
    }

    let x_min = (geom.width_pt * 0.24).round() as usize;
    let x_max = (geom.width_pt * 0.76).round() as usize;
    if x_max <= x_min + 20 {
        return None;
    }

    // Find widest clean vertical gutter with 0 spans crossing it
    let mut best_gutter: Option<(f32, f32)> = None;
    let mut cur_start: Option<usize> = None;
    for x in x_min..=x_max {
        let xf = x as f32;
        let blocked = rem_spans
            .iter()
            .any(|s| s.bbox.left < xf && s.bbox.right > xf);
        if !blocked {
            if cur_start.is_none() {
                cur_start = Some(x);
            }
        } else if let Some(st) = cur_start.take() {
            let w = (x - st) as f32;
            if w >= 14.0 && best_gutter.map(|(gl, gr)| w > (gr - gl)).unwrap_or(true) {
                best_gutter = Some((st as f32, x as f32));
            }
        }
    }
    if let Some(st) = cur_start {
        let w = (x_max - st) as f32;
        if w >= 14.0 && best_gutter.map(|(gl, gr)| w > (gr - gl)).unwrap_or(true) {
            best_gutter = Some((st as f32, x_max as f32));
        }
    }

    let (g_left, g_right) = best_gutter?;
    let split_x = (g_left + g_right) * 0.5;

    let left_spans: Vec<PdfTextSpan> = rem_spans
        .iter()
        .filter(|s| s.bbox.right <= split_x + 2.0)
        .cloned()
        .collect();
    let right_spans: Vec<PdfTextSpan> = rem_spans
        .iter()
        .filter(|s| s.bbox.left >= split_x - 2.0)
        .cloned()
        .collect();

    let left_lines = group_spans_into_lines(left_spans.clone());
    let right_lines = group_spans_into_lines(right_spans.clone());
    if left_lines.len() < 4 || right_lines.len() < 4 {
        return None;
    }

    // Check vertical overlap between left and right columns
    let l_top = left_lines.first().unwrap().top;
    let l_bot = left_lines.last().unwrap().bottom;
    let r_top = right_lines.first().unwrap().top;
    let r_bot = right_lines.last().unwrap().bottom;
    let ov_top = l_top.min(r_top);
    let ov_bot = l_bot.max(r_bot);
    if ov_top - ov_bot < 40.0 {
        return None;
    }

    // Use actual span edges of left vs right column for crisp width & background matching
    let left_min_x = left_spans.iter().map(|s| s.bbox.left).fold(f32::INFINITY, f32::min);
    let left_max_x = left_spans.iter().map(|s| s.bbox.right).fold(f32::NEG_INFINITY, f32::max);
    let right_min_x = right_spans.iter().map(|s| s.bbox.left).fold(f32::INFINITY, f32::min);
    let right_max_x = right_spans.iter().map(|s| s.bbox.right).fold(f32::NEG_INFINITY, f32::max);
    let real_split_x = (left_max_x + right_min_x) * 0.5;

    // Detect optional full-column sidebar background fill by span overlap (robust against wide sidebars!)
    let left_bg = geom
        .fills
        .iter()
        .find(|f| {
            !f.consumed
                && f.bbox.height() >= (l_top - l_bot) * 0.55
                && left_spans
                    .iter()
                    .filter(|s| f.bbox.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0))
                    .count()
                    >= (left_spans.len() * 3) / 5
        })
        .map(|f| (f.color_hex.clone(), f.bbox));
    let right_bg = geom
        .fills
        .iter()
        .find(|f| {
            !f.consumed
                && f.bbox.height() >= (r_top - r_bot) * 0.55
                && right_spans
                    .iter()
                    .filter(|s| f.bbox.contains_point(s.bbox.cx(), s.bbox.cy(), 2.0))
                    .count()
                    >= (right_spans.len() * 3) / 5
        })
        .map(|f| (f.color_hex.clone(), f.bbox));

    let page_left = left_bg
        .as_ref()
        .map(|(_, b)| b.left.min(left_min_x))
        .unwrap_or(left_min_x);
    let page_right = right_bg
        .as_ref()
        .map(|(_, b)| b.right.max(right_max_x))
        .unwrap_or(right_max_x);
    let col_boundary = match (&left_bg, &right_bg) {
        (Some((_, lb)), _) if lb.right <= right_min_x + 4.0 => lb.right,
        _ => real_split_x,
    };
    let total_w = (page_right - page_left).max(1.0);
    let lw_pct = ((((col_boundary - page_left) / total_w) * 1000.0).round() / 10.0).clamp(22.0, 78.0);
    let rw_pct = ((100.0 - lw_pct) * 10.0).round() / 10.0;

    let left_bg_hex = left_bg.as_ref().map(|(c, _)| c.as_str());
    let right_bg_hex = right_bg.as_ref().map(|(c, _)| c.as_str());

    let left_html = reflow_prose_region(
        left_spans,
        left_min_x,
        left_max_x.max(col_boundary),
        median_sz,
        left_bg_hex,
    );
    let right_html = reflow_prose_region(
        right_spans,
        right_min_x,
        right_max_x.max(page_right),
        median_sz,
        right_bg_hex,
    );

    let l_style = match left_bg_hex {
        Some(bg) => format!(r#" style="width:{lw_pct:.1}%; background-color:{bg}; vertical-align:top; padding:12pt;""#),
        None => format!(r#" style="width:{lw_pct:.1}%; vertical-align:top; padding-right:12pt;""#),
    };
    let r_style = match right_bg_hex {
        Some(bg) => format!(r#" style="width:{rw_pct:.1}%; background-color:{bg}; vertical-align:top; padding:12pt;""#),
        None => format!(r#" style="width:{rw_pct:.1}%; vertical-align:top; padding-left:12pt;""#),
    };

    for s in &mut geom.spans {
        if !s.consumed {
            s.consumed = true;
        }
    }

    let html = format!(
        r#"<table data-border-style="none" style="--tbl-border:transparent;"><colgroup><col style="width:{lw_pct:.1}%;" /><col style="width:{rw_pct:.1}%;" /></colgroup><tbody><tr><td{l_style}>{left_html}</td><td{r_style}>{right_html}</td></tr></tbody></table>
"#
    );
    Some(VerticalBlock {
        top_y: l_top.max(r_top),
        html,
    })
}

// ---------------------------------------------------------------------------
// Stage 4: Paragraph Reflow, Lists, Headings, Alignment & Spacing
// ---------------------------------------------------------------------------

fn bullet_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([•●○▪▫‣◦\u{F0B7}\u{2022}\u{25CF}\u{25AA}\u{2013}\-\*])\s+(.*)$").unwrap()
    })
}

fn ordered_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+[\.\)]|[a-zA-Z]\))\s+(.*)$").unwrap())
}

fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:Tabla|Table|Figura|Figure|\d+\.\s+[A-ZÁÉÍÓÚÑ])").unwrap())
}

fn exercise_prompt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:\d+\s+[A-Z(●•_\u{00A0}]|[a-d]\s+[A-Z]|\d+[\.\)]\s+|\([a-zA-Z0-9]+\)$)").unwrap()
    })
}

fn is_bullet_prefix(text: &str) -> Option<String> {
    let t = text.trim();
    if matches!(
        t,
        "•" | "●" | "○" | "▪" | "▫" | "‣" | "◦" | "\u{F0B7}" | "–" | "-"
    ) {
        return Some(String::new());
    }
    bullet_re().captures(t).map(|c| c[2].to_string())
}

fn is_ordered_prefix(text: &str) -> Option<String> {
    ordered_re().captures(text.trim()).map(|c| c[2].to_string())
}

fn standalone_ordered_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\d+[\.\)]|[a-zA-Z]\))$").unwrap())
}

fn strip_leading_marker_from_spans(spans: &[PdfTextSpan], is_bullet: bool) -> Vec<PdfTextSpan> {
    let mut out = spans.to_vec();
    if out.is_empty() {
        return out;
    }
    let first_trim = out[0].text.trim().to_string();
    if is_bullet
        && matches!(
            first_trim.as_str(),
            "•" | "●" | "○" | "▪" | "▫" | "‣" | "◦" | "\u{F0B7}" | "–" | "-" | "*"
        )
    {
        out.remove(0);
        return out;
    }
    if !is_bullet && standalone_ordered_re().is_match(&first_trim) {
        out.remove(0);
        return out;
    }
    let re = if is_bullet { bullet_re() } else { ordered_re() };
    if let Some(caps) = re.captures(&out[0].text) {
        let rest = caps[2].to_string();
        if rest.trim().is_empty() {
            out.remove(0);
        } else {
            out[0].text = rest;
        }
    }
    out
}

fn reflow_prose_region(
    spans: Vec<PdfTextSpan>,
    region_left: f32,
    region_right: f32,
    median_sz: f32,
    container_bg: Option<&str>,
) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let lines = group_spans_into_lines(spans);
    if lines.is_empty() {
        return String::new();
    }

    let block_min_left = lines.iter().map(|l| l.left).fold(f32::INFINITY, f32::min);
    let block_max_right = lines.iter().map(|l| l.right).fold(f32::NEG_INFINITY, f32::max);
    let has_narrow_centered_container = lines.len() >= 2
        && block_min_left > region_left + 32.0
        && block_max_right < region_right - 32.0
        && (block_max_right - block_min_left) >= 120.0
        && ((block_min_left - region_left) - (region_right - block_max_right)).abs() <= 36.0;
    let eff_left = if has_narrow_centered_container {
        block_min_left
    } else {
        region_left
    };
    let eff_right = if has_narrow_centered_container {
        block_max_right
    } else {
        region_right
    };
    let eff_w = (eff_right - eff_left).max(40.0);
    let mut steps = Vec::new();
    for pair in lines.windows(2) {
        let d = (pair[0].cy - pair[1].cy).abs();
        if d > 6.0 && d < median_sz * 2.5 {
            steps.push(d);
        }
    }
    steps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med_step = steps
        .get(steps.len() / 2)
        .copied()
        .unwrap_or(median_sz * 1.25);

    let mut html = String::new();
    let mut in_list: Option<bool> = None; // Some(false) = ul, Some(true) = ol

    let flush_list = |in_list: &mut Option<bool>, html: &mut String| {
        if let Some(is_ord) = in_list.take() {
            html.push_str(if is_ord { "</ol>\n" } else { "</ul>\n" });
        }
    };

    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        let txt = plain_text_of_spans(&line.spans);
        let is_heading = line.max_font_size >= median_sz * 1.15
            && txt.chars().count() <= 140
            && is_bullet_prefix(&txt).is_none();

        let bullet_hit = is_bullet_prefix(&txt).is_some();
        let ordered_hit = !bullet_hit
            && !is_heading
            && is_ordered_prefix(&txt).is_some()
            && !label_re().is_match(&txt);

        if bullet_hit || ordered_hit {
            let is_ord = ordered_hit;
            if in_list != Some(is_ord) {
                flush_list(&mut in_list, &mut html);
                html.push_str(if is_ord { "<ol>\n" } else { "<ul>\n" });
                in_list = Some(is_ord);
            }
            let mut item_spans = strip_leading_marker_from_spans(&line.spans, !is_ord);
            let item_left = item_spans
                .first()
                .map(|s| s.bbox.left)
                .unwrap_or(line.left);
            let mut j = i + 1;
            while j < lines.len() {
                let next = &lines[j];
                let next_txt = plain_text_of_spans(&next.spans);
                let vgap = lines[j - 1].cy - next.cy;
                if vgap > med_step * 1.32
                    || is_bullet_prefix(&next_txt).is_some()
                    || is_ordered_prefix(&next_txt).is_some()
                    || next.max_font_size >= median_sz * 1.15
                {
                    break;
                }
                if (next.left - item_left).abs() <= 24.0 || next.left >= line.left - 4.0 {
                    item_spans.extend(next.spans.iter().cloned());
                    j += 1;
                } else {
                    break;
                }
            }
            html.push_str(&format!(
                "<li>{}</li>\n",
                render_span_sequence_html(&item_spans, container_bg)
            ));
            i = j;
            continue;
        }

        flush_list(&mut in_list, &mut html);

        if is_heading {
            let tag = if line.max_font_size >= median_sz * 1.55 {
                "h1"
            } else if line.max_font_size >= median_sz * 1.30 {
                "h2"
            } else {
                "h3"
            };
            let align = detect_align_in_bounds(&line.spans, eff_left, eff_right);
            let mut styles = Vec::new();
            if align != "left" {
                styles.push(format!("text-align:{align}"));
            }
            let indent = (line.left - eff_left).max(0.0);
            if align == "left" && indent >= 12.0 && indent <= eff_w * 0.35 {
                styles.push(format!("margin-left:{}pt", format_pt_num(indent)));
            }
            let style_attr = if styles.is_empty() {
                String::new()
            } else {
                format!(r#" style="{};""#, styles.join("; "))
            };
            html.push_str(&format!(
                "<{tag}{style_attr}>{}</{tag}>\n",
                render_span_sequence_html(&line.spans, container_bg)
            ));
            i += 1;
            continue;
        }

        // Paragraph reflow: merge wrapped continuation lines
        let mut p_lines = vec![line];
        let mut j = i + 1;
        let max_right_in_block = if lines.len() >= 2 && block_max_right > line.left + 60.0 {
            block_max_right.min(eff_right + 12.0)
        } else {
            eff_right
        };
        let block_w = (max_right_in_block - line.left).max(60.0);

        while j < lines.len() {
            let prev = lines[j - 1].clone();
            let next = &lines[j];
            let next_txt = plain_text_of_spans(&next.spans);
            let vgap = prev.cy - next.cy;
            let prev_fill = ((prev.right - prev.left) / block_w).clamp(0.0, 1.5);
            let prev_soft_hyphen = prev
                .spans
                .last()
                .map(|s| s.ends_with_soft_hyphen)
                .unwrap_or(false);
            let next_is_break = is_bullet_prefix(&next_txt).is_some()
                || is_ordered_prefix(&next_txt).is_some()
                || next.max_font_size >= median_sz * 1.15
                || exercise_prompt_re().is_match(next_txt.trim())
                || next.max_font_size < prev.max_font_size * 0.88
                || (label_re().is_match(&next_txt) && next.spans.first().map(|s| s.bold).unwrap_or(false));
            let prev_txt_trimmed = plain_text_of_spans(&prev.spans).trim().to_string();
            let prev_is_bold_instruction = prev.spans.iter().all(|s| s.bold)
                && (prev_txt_trimmed.ends_with('.')
                    || prev_txt_trimmed.ends_with(':')
                    || prev_txt_trimmed.ends_with('?')
                    || prev_txt_trimmed.ends_with('!'));
            let prev_is_caption = prev.max_font_size < next.max_font_size * 0.88;
            let prev_is_standalone_bold_label = prev.spans.iter().all(|s| s.bold)
                && prev_fill < 0.72
                && !next.spans.iter().all(|s| s.bold);
            let indent_ok = (next.left - line.left).abs() <= 36.0;

            if !next_is_break
                && !prev_is_bold_instruction
                && !prev_is_caption
                && !prev_is_standalone_bold_label
                && vgap <= med_step * 1.32
                && indent_ok
                && (prev_fill >= 0.68 || prev_soft_hyphen)
            {
                p_lines.push(next);
                j += 1;
            } else {
                break;
            }
        }

        let mut p_spans: Vec<PdfTextSpan> = Vec::new();
        for pl in &p_lines {
            p_spans.extend(pl.spans.iter().cloned());
        }

        let mut align = detect_align_in_bounds(&p_lines[0].spans, eff_left, eff_right);
        if p_lines.len() >= 2 && align == "center" {
            let first_l = p_lines[0].left;
            let flush_left = p_lines.iter().all(|l| (l.left - first_l).abs() <= 4.5);
            let min_w = p_lines
                .iter()
                .map(|l| l.right - l.left)
                .fold(f32::INFINITY, f32::min);
            let max_w = p_lines
                .iter()
                .map(|l| l.right - l.left)
                .fold(0.0_f32, f32::max);
            if flush_left && (max_w - min_w) > 10.0 {
                align = "left";
            }
        }
        if p_lines.len() >= 3 && align == "left" {
            let non_last = &p_lines[..p_lines.len() - 1];
            let target_r = non_last
                .iter()
                .map(|l| l.right)
                .fold(0.0_f32, f32::max);
            let target_l = non_last
                .iter()
                .map(|l| l.left)
                .fold(f32::INFINITY, f32::min);
            let flush_both = non_last.iter().all(|l| {
                let wc = plain_text_of_spans(&l.spans).split_whitespace().count();
                wc >= 6 && (l.left - target_l).abs() <= 5.0 && (target_r - l.right).abs() <= 5.0
            });
            if flush_both && (target_r - target_l) >= eff_w * 0.85 {
                align = "justify";
            }
        }

        let mut styles = Vec::new();
        if align != "left" {
            styles.push(format!("text-align:{align}"));
        }
        let indent = (p_lines[0].left - eff_left).max(0.0);
        if (align == "left" || align == "justify") && indent >= 12.0 && indent <= eff_w * 0.35 {
            styles.push(format!("margin-left:{}pt", format_pt_num(indent)));
        }
        if j < lines.len() {
            let next_gap = (p_lines.last().unwrap().cy - lines[j].cy - med_step).max(0.0);
            if next_gap >= 4.0 && next_gap <= 36.0 {
                styles.push(format!("margin-bottom:{}pt", format_pt_num(next_gap)));
            } else if next_gap <= 2.5 {
                styles.push("margin-bottom:0pt".to_string());
            }
        } else {
            styles.push("margin-bottom:0pt".to_string());
        }
        let style_attr = if styles.is_empty() {
            String::new()
        } else {
            format!(r#" style="{};""#, styles.join("; "))
        };
        html.push_str(&format!(
            "<p{style_attr}>{}</p>\n",
            render_span_sequence_html(&p_spans, container_bg)
        ));
        i = j;
    }

    flush_list(&mut in_list, &mut html);
    html
}

fn compute_page_meta(geom: &PageGeometry) -> PageLayoutMeta {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut top = f32::NEG_INFINITY;
    let mut bottom = f32::INFINITY;

    for s in &geom.spans {
        left = left.min(s.bbox.left);
        right = right.max(s.bbox.right);
        top = top.max(s.bbox.top);
        bottom = bottom.min(s.bbox.bottom);
    }
    for im in &geom.images {
        left = left.min(im.bbox.left);
        right = right.max(im.bbox.right);
        top = top.max(im.bbox.top);
        bottom = bottom.min(im.bbox.bottom);
    }
    for h in &geom.h_lines {
        left = left.min(h.x0);
        right = right.max(h.x1);
        top = top.max(h.y);
        bottom = bottom.min(h.y);
    }

    if !left.is_finite() || !right.is_finite() || !top.is_finite() || !bottom.is_finite() {
        return PageLayoutMeta {
            width_pt: geom.width_pt,
            height_pt: geom.height_pt,
            ..Default::default()
        };
    }

    PageLayoutMeta {
        width_pt: geom.width_pt,
        height_pt: geom.height_pt,
        margin_top_pt: (geom.height_pt - top).clamp(24.0, 96.0),
        margin_right_pt: (geom.width_pt - right).clamp(24.0, 96.0),
        margin_bottom_pt: bottom.clamp(24.0, 96.0),
        margin_left_pt: left.clamp(24.0, 96.0),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtractTarget {
    Visual,
    XlsxOnly,
    PptxOnly,
}

fn should_skip_full_page_overlay(
    visible_chars: usize,
    img_w: f32,
    img_h: f32,
    page_w: f32,
    page_h: f32,
) -> bool {
    visible_chars >= 30 && img_w >= page_w * 0.75 && img_h >= page_h * 0.75
}

fn process_page(
    doc: &PdfDocument<'_>,
    page: &pdfium_render::prelude::PdfPage<'_>,
    page_index: usize,
    target: ExtractTarget,
) -> (ExtractedPageModel, PageLayoutMeta, PptxPageSlide, XlsxPageTables) {
    let page_w = page.width().value.max(1.0);
    let page_h = page.height().value.max(1.0);
    let page_text = page.text().ok();

    let mut geom = PageGeometry {
        width_pt: page_w,
        height_pt: page_h,
        page_bg_hex: None,
        h_lines: Vec::new(),
        v_lines: Vec::new(),
        fills: Vec::new(),
        white_fills: Vec::new(),
        strokes: Vec::new(),
        spans: Vec::new(),
        images: Vec::new(),
        complex_vectors: Vec::new(),
    };

    for obj in page.objects().iter() {
        collect_page_geometry(doc, page_text.as_ref(), &obj, PdfMatrix::IDENTITY, &mut geom, 0);
    }

    normalize_geom_to_visible_crop(page, &mut geom);
    deduplicate_lines(&mut geom);
    attach_decorations_and_fills(&mut geom);
    if target != ExtractTarget::XlsxOnly {
        rasterize_complex_vector_clusters(page, &mut geom);
    }

    // Snapshot raw PPTX visual elements before consumption
    let pptx_slide = if target == ExtractTarget::PptxOnly {
        build_pptx_slide_from_geometry(page_index, &geom)
    } else {
        PptxPageSlide {
            page_index,
            width_pt: geom.width_pt,
            height_pt: geom.height_pt,
            elements: Vec::new(),
        }
    };

    let meta = compute_page_meta(&geom);
    let median_sz = compute_median_font_size(&geom.spans);

    if target == ExtractTarget::PptxOnly {
        return (
            ExtractedPageModel {
                page_index,
                width_pt: geom.width_pt,
                height_pt: geom.height_pt,
                html: String::new(),
                tables: Vec::new(),
            },
            meta,
            pptx_slide,
            XlsxPageTables {
                page_index,
                tables: Vec::new(),
                fallback_rows: Vec::new(),
            },
        );
    }

    let mut blocks: Vec<VerticalBlock> = Vec::new();
    let mut tables: Vec<ExtractedTable> = Vec::new();

    // Stage 2: Priority table detection
    for (blk, tbl) in detect_grid_tables(&mut geom) {
        blocks.push(blk);
        tables.push(tbl);
    }
    for (blk, tbl) in detect_horizontal_rule_tables(&mut geom) {
        blocks.push(blk);
        tables.push(tbl);
    }
    for (blk, tbl) in detect_shaded_cell_tables(&mut geom) {
        blocks.push(blk);
        tables.push(tbl);
    }
    for (blk, tbl) in detect_borderless_tables(&mut geom) {
        blocks.push(blk);
        tables.push(tbl);
    }

    // Recover inline fill-in-the-blank lines AFTER table detection so table borders are never consumed.
    recover_inline_blanks(&mut geom);

    // Stage 3: Callout boxes & 2-column prose
    blocks.extend(detect_callout_boxes(&mut geom, median_sz));
    if let Some(two_col) = detect_two_column_prose(&mut geom, median_sz) {
        blocks.push(two_col);
    }

    // Check if an image sits side-by-side with a top header/footer text span (e.g. "10C" chevron + "Grammar 2"):
    // Pair them in a clean borderless 2-cell table so the heading stays RIGHT next to the ribbon!
    let mut paired_img_idxs: HashSet<usize> = HashSet::new();
    for (img_i, im) in geom.images.iter().enumerate() {
        let same_row_idxs: Vec<usize> = geom
            .spans
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                let is_dingbat_icon = s.text.chars().count() <= 2
                    && s.text.chars().all(|c| !c.is_alphanumeric());
                !s.consumed
                    && !is_dingbat_icon
                    && s.bbox.left >= im.bbox.right - 2.0
                    && s.bbox.cy() >= im.bbox.bottom
                    && s.bbox.cy() <= im.bbox.top
                    && s.font_size >= 14.0
            })
            .map(|(si, _)| si)
            .collect();
        if !same_row_idxs.is_empty() {
            let hdr_spans: Vec<PdfTextSpan> = same_row_idxs
                .iter()
                .map(|&si| {
                    geom.spans[si].consumed = true;
                    geom.spans[si].clone()
                })
                .collect();
            let hdr_html = render_span_sequence_html(&hdr_spans, None);
            let iw = format_pt_num(im.bbox.width());
            let ih = format_pt_num(im.bbox.height());
            let total_w = (page_w - meta.margin_left_pt - meta.margin_right_pt).max(180.0);
            let img_pct = ((im.bbox.width() / total_w) * 100.0).clamp(10.0, 42.0);
            let txt_pct = 100.0 - img_pct;
            blocks.push(VerticalBlock {
                top_y: im.bbox.top,
                html: format!(
                    r#"<table data-border-style="none" style="--tbl-border:transparent;"><colgroup><col style="width:{img_pct:.1}%;" /><col style="width:{txt_pct:.1}%;" /></colgroup><tbody><tr><td style="width:{img_pct:.1}%; vertical-align:middle;"><img src="{}" style="width:{iw}pt; max-width:100%; height:auto;" data-pdf-w-pt="{iw}" data-pdf-h-pt="{ih}" /></td><td style="width:{txt_pct:.1}%; vertical-align:middle; padding-left:8pt;"><p style="margin:0;">{hdr_html}</p></td></tr></tbody></table>"#,
                    escape_html(&im.data_url)
                ) + "\n",
            });
            paired_img_idxs.insert(img_i);
        }
    }

    // Stage 4: Standalone remaining spans grouped into continuous vertical bands split by images/dividers
    let content_left = meta.margin_left_pt;
    let content_right = (page_w - meta.margin_right_pt).max(content_left + 80.0);

    // Collect standalone horizontal dividers
    let dividers: Vec<HLine> = geom
        .h_lines
        .iter()
        .filter(|h| !h.consumed && !h.from_rect && h.width() >= page_w * 0.25)
        .cloned()
        .collect();

    // Split remaining spans into vertical chunks separated by images & dividers
    let mut rem_spans: Vec<PdfTextSpan> = geom
        .spans
        .iter()
        .filter(|s| !s.consumed)
        .cloned()
        .collect();
    rem_spans.sort_by(|a, b| {
        b.bbox
            .top
            .partial_cmp(&a.bbox.top)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Build break Y positions from ALL structured blocks (tables, callouts, images, dividers)
    // so prose above and below tables/callouts NEVER merges into a single misordered block!
    let mut breaks: Vec<f32> = Vec::new();
    for blk in &blocks {
        breaks.push(blk.top_y - 1.0);
    }
    for im in &geom.images {
        breaks.push(im.bbox.cy());
    }
    for d in &dividers {
        breaks.push(d.y);
    }
    breaks.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));

    // Compute page-wide prose container so single-line section headings between tables don't falsely center.
    let (prose_left, prose_right) = if rem_spans.len() >= 4 {
        let p_min_l = rem_spans
            .iter()
            .map(|s| s.bbox.left)
            .fold(f32::INFINITY, f32::min);
        let p_max_r = rem_spans
            .iter()
            .map(|s| s.bbox.right)
            .fold(f32::NEG_INFINITY, f32::max);
        if p_min_l > content_left + 32.0
            && p_max_r < content_right - 32.0
            && (p_max_r - p_min_l) >= 120.0
            && ((p_min_l - content_left) - (content_right - p_max_r)).abs() <= 36.0
        {
            (p_min_l, p_max_r)
        } else {
            (content_left, content_right)
        }
    } else {
        (content_left, content_right)
    };

    if breaks.is_empty() {
        if !rem_spans.is_empty() {
            let top_y = rem_spans.first().unwrap().bbox.top;
            let html = reflow_prose_region(rem_spans, prose_left, prose_right, median_sz, None);
            blocks.push(VerticalBlock { top_y, html });
        }
    } else {
        let mut cursor_top = f32::INFINITY;
        for brk_y in breaks {
            let chunk: Vec<PdfTextSpan> = rem_spans
                .iter()
                .filter(|s| s.bbox.cy() <= cursor_top && s.bbox.cy() > brk_y)
                .cloned()
                .collect();
            if !chunk.is_empty() {
                let top_y = chunk.iter().map(|s| s.bbox.top).fold(f32::NEG_INFINITY, f32::max);
                let html = reflow_prose_region(chunk, prose_left, prose_right, median_sz, None);
                blocks.push(VerticalBlock { top_y, html });
            }
            cursor_top = brk_y;
        }
        let tail: Vec<PdfTextSpan> = rem_spans
            .iter()
            .filter(|s| s.bbox.cy() <= cursor_top)
            .cloned()
            .collect();
        if !tail.is_empty() {
            let top_y = tail.iter().map(|s| s.bbox.top).fold(f32::NEG_INFINITY, f32::max);
            let html = reflow_prose_region(tail, prose_left, prose_right, median_sz, None);
            blocks.push(VerticalBlock { top_y, html });
        }
    }

    // Add standalone horizontal dividers
    for d in dividers {
        blocks.push(VerticalBlock {
            top_y: d.y,
            html: format!(
                r#"<hr style="border:none; border-top:{}pt solid {}; margin:8pt 0;" />"#,
                format_pt_num(d.thickness.clamp(0.5, 2.5)),
                d.color_hex
            ) + "\n",
        });
    }

    // Add remaining standalone embedded & rasterized images with exact PDF dimensions
    let visible_chars: usize = geom
        .spans
        .iter()
        .map(|s| s.text.chars().filter(|c| !c.is_whitespace()).count())
        .sum();
    for (img_i, im) in geom.images.iter().enumerate() {
        if paired_img_idxs.contains(&img_i) {
            continue;
        }
        // Skip full-page overlay/annotation images on pages that already carry real vector text.
        if should_skip_full_page_overlay(
            visible_chars,
            im.bbox.width(),
            im.bbox.height(),
            geom.width_pt,
            geom.height_pt,
        ) {
            continue;
        }
        let align = detect_align_in_bounds(
            &[PdfTextSpan {
                text: String::new(),
                bbox: im.bbox,
                baseline_y: im.bbox.bottom,
                font_size: 10.0,
                font_family: String::new(),
                color_hex: String::new(),
                bg_color_hex: None,
                bg_rect_idx: None,
                stroke_rect_idx: None,
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                sup: false,
                sub: false,
                ends_with_soft_hyphen: false,
                consumed: false,
            }],
            content_left,
            content_right,
        );
        let style_p = if align != "left" {
            format!(r#" style="text-align:{align};""#)
        } else {
            String::new()
        };
        let w_pt = format_pt_num(im.bbox.width());
        let h_pt = format_pt_num(im.bbox.height());
        blocks.push(VerticalBlock {
            top_y: im.bbox.top,
            html: format!(
                r#"<p{style_p}><img src="{}" style="width:{w_pt}pt; max-width:100%; height:auto;" data-pdf-w-pt="{w_pt}" data-pdf-h-pt="{h_pt}" /></p>"#,
                escape_html(&im.data_url)
            ) + "\n",
        });
    }

    blocks.sort_by(|a, b| {
        b.top_y
            .partial_cmp(&a.top_y)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut html = String::new();
    for blk in blocks {
        html.push_str(&blk.html);
    }

    let fallback_rows: Vec<Vec<String>> = if tables.is_empty() {
        let lines = group_spans_into_lines(geom.spans.clone());
        lines
            .into_iter()
            .map(|l| {
                split_line_into_chunks(&l)
                    .into_iter()
                    .map(|(_, _, cs)| plain_text_of_spans(&cs))
                    .collect()
            })
            .collect()
    } else {
        Vec::new()
    };

    if html.trim().is_empty() {
        if let Some(pt) = page_text {
            let txt = pt.all().replace("\r\n", "\n");
            if !txt.trim().is_empty() {
                for para in txt.split("\n\n") {
                    let tr = para.trim();
                    if !tr.is_empty() {
                        html.push_str(&format!("<p>{}</p>\n", escape_html(tr).replace('\n', "<br/>")));
                    }
                }
            }
        }
    }

    let page_model = ExtractedPageModel {
        page_index,
        width_pt: geom.width_pt,
        height_pt: geom.height_pt,
        html,
        tables: tables.clone(),
    };
    let xlsx_page = XlsxPageTables {
        page_index,
        tables,
        fallback_rows,
    };

    (page_model, meta, pptx_slide, xlsx_page)
}

fn build_pptx_slide_from_geometry(page_index: usize, geom: &PageGeometry) -> PptxPageSlide {
    let mut elements = Vec::new();
    let pw = geom.width_pt;
    let ph = geom.height_pt;

    let clamp_rect = |b: &PdfBox| -> Option<(f32, f32, f32, f32)> {
        let x0 = b.left.clamp(0.0, pw);
        let x1 = b.right.clamp(0.0, pw);
        let y0 = (ph - b.top).clamp(0.0, ph);
        let y1 = (ph - b.bottom).clamp(0.0, ph);
        let w = x1 - x0;
        let h = y1 - y0;
        if w < 6.0 || h < 6.0 {
            None
        } else {
            Some((x0, y0, w, h))
        }
    };

    // 0. Full-slide colored background (z-order bottom)
    if let Some(ref bg) = geom.page_bg_hex {
        elements.push(PptxElement::Rect {
            x_pt: 0.0,
            y_top_pt: 0.0,
            w_pt: pw,
            h_pt: ph,
            fill_hex: Some(bg.clone()),
            stroke_hex: None,
            stroke_pt: 0.0,
        });
    }

    // 1. Colored background rectangles/banners
    for f in &geom.fills {
        if let Some((x_pt, y_top_pt, w_pt, h_pt)) = clamp_rect(&f.bbox) {
            elements.push(PptxElement::Rect {
                x_pt,
                y_top_pt,
                w_pt,
                h_pt,
                fill_hex: Some(f.color_hex.clone()),
                stroke_hex: None,
                stroke_pt: 0.0,
            });
        }
    }

    // 1b. White foreground cards drawn on top of a dark slide background or colored container
    for wf in &geom.white_fills {
        let on_colored_backdrop = geom.page_bg_hex.is_some()
            || geom.fills.iter().any(|f| {
                f.bbox.contains_point(wf.bbox.cx(), wf.bbox.cy(), 2.0)
                    && f.bbox.area() > wf.bbox.area() * 1.15
            });
        if !on_colored_backdrop {
            continue;
        }
        if let Some((x_pt, y_top_pt, w_pt, h_pt)) = clamp_rect(&wf.bbox) {
            elements.push(PptxElement::Rect {
                x_pt,
                y_top_pt,
                w_pt,
                h_pt,
                fill_hex: Some(wf.color_hex.clone()),
                stroke_hex: None,
                stroke_pt: 0.0,
            });
        }
    }

    for st in &geom.strokes {
        if let Some((x_pt, y_top_pt, w_pt, h_pt)) = clamp_rect(&st.bbox) {
            elements.push(PptxElement::Rect {
                x_pt,
                y_top_pt,
                w_pt,
                h_pt,
                fill_hex: None,
                stroke_hex: Some(st.color_hex.clone()),
                stroke_pt: st.thickness,
            });
        }
    }

    // 2. Embedded & rasterized vector images
    for im in &geom.images {
        elements.push(PptxElement::Image {
            x_pt: im.bbox.left,
            y_top_pt: (ph - im.bbox.top).max(0.0),
            w_pt: im.bbox.width(),
            h_pt: im.bbox.height(),
            png_bytes: im.png_bytes.clone(),
        });
    }

    // 3. Positioned text boxes grouped per line, split across card boundaries and wide horizontal gaps
    let mut card_rects: Vec<PdfBox> = Vec::new();
    for f in &geom.fills {
        if f.bbox.width() >= 30.0 && f.bbox.height() >= 14.0 && f.bbox.width() < pw * 0.94 {
            card_rects.push(f.bbox);
        }
    }
    for wf in &geom.white_fills {
        let on_colored_backdrop = geom.page_bg_hex.is_some()
            || geom.fills.iter().any(|f| {
                f.bbox.contains_point(wf.bbox.cx(), wf.bbox.cy(), 2.0)
                    && f.bbox.area() > wf.bbox.area() * 1.15
            });
        if on_colored_backdrop
            && wf.bbox.width() >= 30.0
            && wf.bbox.height() >= 14.0
            && wf.bbox.width() < pw * 0.94
        {
            card_rects.push(wf.bbox);
        }
    }
    for st in &geom.strokes {
        if st.bbox.width() >= 30.0 && st.bbox.height() >= 14.0 && st.bbox.width() < pw * 0.94 {
            card_rects.push(st.bbox);
        }
    }
    let enclosing_card = |span: &PdfTextSpan| -> Option<usize> {
        card_rects
            .iter()
            .enumerate()
            .filter(|(_, bb)| bb.contains_point(span.bbox.cx(), span.bbox.cy(), 2.0))
            .min_by(|(_, a), (_, b)| {
                a.area()
                    .partial_cmp(&b.area())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
    };

    let lines = group_spans_into_lines(geom.spans.clone());
    for line in lines {
        let gap_split = (line.max_font_size * 2.0).max(24.0);
        let mut chunks: Vec<Vec<&PdfTextSpan>> = Vec::new();
        for span in &line.spans {
            let split = match chunks.last().and_then(|c| c.last()) {
                None => true,
                Some(prev) => {
                    span.bbox.left - prev.bbox.right > gap_split
                        || enclosing_card(span) != enclosing_card(prev)
                }
            };
            if split {
                chunks.push(vec![span]);
            } else if let Some(c) = chunks.last_mut() {
                c.push(span);
            }
        }
        for chunk in chunks {
            let owned: Vec<PdfTextSpan> = chunk.iter().map(|s| (*s).clone()).collect();
            let txt = plain_text_of_spans(&owned);
            if txt.is_empty() {
                continue;
            }
            let c_left = owned.iter().map(|s| s.bbox.left).fold(f32::INFINITY, f32::min);
            let c_right = owned.iter().map(|s| s.bbox.right).fold(f32::NEG_INFINITY, f32::max);
            let c_top = owned.iter().map(|s| s.bbox.top).fold(f32::NEG_INFINITY, f32::max);
            let c_bottom = owned.iter().map(|s| s.bbox.bottom).fold(f32::INFINITY, f32::min);
            let c_max_sz = owned.iter().map(|s| s.font_size).fold(6.0f32, f32::max);
            let card_idx = enclosing_card(&owned[0]);
            let (bound_l, bound_r) = match card_idx {
                Some(idx) => (card_rects[idx].left, card_rects[idx].right),
                None => (0.0, geom.width_pt),
            };
            let first = &owned[0];
            let align = detect_align_in_bounds(&owned, bound_l, bound_r);
            let x_pt = c_left.max(0.0);
            let raw_w = (c_right - c_left + 8.0).max(24.0);
            let w_pt = if card_idx.is_some() {
                raw_w
                    .min((bound_r - x_pt + 8.0).max(24.0))
                    .min((pw - x_pt).max(24.0))
            } else {
                raw_w
            };
            elements.push(PptxElement::TextBox {
                x_pt,
                y_top_pt: (ph - c_top).max(0.0),
                w_pt,
                h_pt: (c_top - c_bottom + 4.0).max(c_max_sz * 1.25),
                text: txt,
                font_size_pt: c_max_sz,
                font_family: first.font_family.clone(),
                color_hex: first.color_hex.clone(),
                bold: owned.iter().all(|s| s.bold),
                italic: owned.iter().all(|s| s.italic),
                align: align.to_string(),
            });
        }
    }

    PptxPageSlide {
        page_index,
        width_pt: geom.width_pt,
        height_pt: geom.height_pt,
        elements,
    }
}

// ---------------------------------------------------------------------------
// Public Entry Points
// ---------------------------------------------------------------------------

fn extract_visual_from_doc(doc: &PdfDocument<'_>) -> PdfResult<PdfVisualDocument> {
    let count = doc.pages().len();

    let mut pages = Vec::with_capacity(count as usize);
    let mut page_htmls = Vec::with_capacity(count as usize);
    let mut first_meta: Option<PageLayoutMeta> = None;

    for idx in 0..count {
        let page = doc
            .pages()
            .get(idx)
            .map_err(|e| PdfError::Pdfium(format!("Failed to read page {}: {e}", idx + 1)))?;
        let (model, meta, _, _) = process_page(doc, &page, idx as usize, ExtractTarget::Visual);
        if first_meta.is_none() {
            first_meta = Some(meta);
        }
        page_htmls.push(model.html.clone());
        pages.push(model);
    }

    let joined = page_htmls.join("<hr data-page-break=\"true\" />\n");
    Ok(PdfVisualDocument {
        html: if joined.trim().is_empty() {
            "<p></p>".to_string()
        } else {
            joined
        },
        page_meta: first_meta.unwrap_or_default(),
        pages,
    })
}

pub fn extract_pdf_visual_document(pdf_path: impl AsRef<Path>) -> PdfResult<PdfVisualDocument> {
    let pdf_path = pdf_path.as_ref();
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF '{}': {e}", pdf_path.display())))?;
    extract_visual_from_doc(&doc)
}

/// Reconstruct visual layout directly from an in-memory PDF byte slice.
pub fn extract_pdf_visual_document_bytes(bytes: &[u8]) -> PdfResult<PdfVisualDocument> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF bytes: {e}")))?;
    extract_visual_from_doc(&doc)
}

fn extract_xlsx_tables_from_doc(doc: &PdfDocument<'_>) -> PdfResult<Vec<XlsxPageTables>> {
    let count = doc.pages().len();
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let page = doc
            .pages()
            .get(idx)
            .map_err(|e| PdfError::Pdfium(format!("Failed to read page {}: {e}", idx + 1)))?;
        let (_, _, _, xlsx_page) = process_page(doc, &page, idx as usize, ExtractTarget::XlsxOnly);
        out.push(xlsx_page);
    }
    Ok(out)
}

pub fn extract_pdf_tables_for_xlsx(pdf_path: impl AsRef<Path>) -> PdfResult<Vec<XlsxPageTables>> {
    let pdf_path = pdf_path.as_ref();
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF '{}': {e}", pdf_path.display())))?;
    extract_xlsx_tables_from_doc(&doc)
}

/// Extract PDF tables for XLSX directly from an in-memory PDF byte slice.
pub fn extract_pdf_tables_for_xlsx_bytes(bytes: &[u8]) -> PdfResult<Vec<XlsxPageTables>> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF bytes: {e}")))?;
    extract_xlsx_tables_from_doc(&doc)
}

fn extract_pptx_slides_from_doc(doc: &PdfDocument<'_>) -> PdfResult<Vec<PptxPageSlide>> {
    let count = doc.pages().len();
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let page = doc
            .pages()
            .get(idx)
            .map_err(|e| PdfError::Pdfium(format!("Failed to read page {}: {e}", idx + 1)))?;
        let (_, _, slide, _) = process_page(doc, &page, idx as usize, ExtractTarget::PptxOnly);
        out.push(slide);
    }
    Ok(out)
}

pub fn extract_pdf_slides_for_pptx(pdf_path: impl AsRef<Path>) -> PdfResult<Vec<PptxPageSlide>> {
    let pdf_path = pdf_path.as_ref();
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF '{}': {e}", pdf_path.display())))?;
    extract_pptx_slides_from_doc(&doc)
}

/// Extract PDF slides for PPTX directly from an in-memory PDF byte slice.
pub fn extract_pdf_slides_for_pptx_bytes(bytes: &[u8]) -> PdfResult<Vec<PptxPageSlide>> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|e| PdfError::Pdfium(format!("Failed to open PDF bytes: {e}")))?;
    extract_pptx_slides_from_doc(&doc)
}

#[cfg(test)]
#[doc(hidden)]
pub fn debug_dump_page_geometry(pdf_path: &str) -> String {
    let pdfium = bind_pdfium().unwrap();
    let doc = pdfium.load_pdf_from_file(pdf_path, None).unwrap();
    let page = doc.pages().get(0).unwrap();
    let page_w = page.width().value.max(1.0);
    let page_h = page.height().value.max(1.0);
    let page_text = page.text().ok();
    let mut geom = PageGeometry {
        width_pt: page_w,
        height_pt: page_h,
        page_bg_hex: None,
        h_lines: Vec::new(),
        v_lines: Vec::new(),
        fills: Vec::new(),
        white_fills: Vec::new(),
        strokes: Vec::new(),
        spans: Vec::new(),
        images: Vec::new(),
        complex_vectors: Vec::new(),
    };
    for obj in page.objects().iter() {
        collect_page_geometry(&doc, page_text.as_ref(), &obj, PdfMatrix::IDENTITY, &mut geom, 0);
    }
    normalize_geom_to_visible_crop(&page, &mut geom);
    deduplicate_lines(&mut geom);
    attach_decorations_and_fills(&mut geom);
    let mut s = format!(
        "PAGE={:.1}x{:.1} h_lines={} v_lines={} fills={} strokes={} complex={} images={} spans={}\n",
        geom.width_pt,
        geom.height_pt,
        geom.h_lines.len(),
        geom.v_lines.len(),
        geom.fills.len(),
        geom.strokes.len(),
        geom.complex_vectors.len(),
        geom.images.len(),
        geom.spans.len()
    );
    s.push_str("SAMPLE_HLINES:\n");
    for h in geom.h_lines.iter().take(20) {
        s.push_str(&format!("  y={:.1} x=[{:.1},{:.1}] w={:.1} t={:.2} c={} from_rect={} cons={}\n", h.y, h.x0, h.x1, h.width(), h.thickness, h.color_hex, h.from_rect, h.consumed));
    }
    s.push_str("SAMPLE_VLINES:\n");
    for v in geom.v_lines.iter().take(15) {
        s.push_str(&format!("  x={:.1} y=[{:.1},{:.1}] h={:.1} t={:.2} from_rect={}\n", v.x, v.y0, v.y1, v.height(), v.thickness, v.from_rect));
    }
    s.push_str("SAMPLE_FILLS:\n");
    for f in geom.fills.iter().take(15) {
        s.push_str(&format!("  box=[{:.1},{:.1},{:.1},{:.1}] w={:.1} h={:.1} c={}\n", f.bbox.left, f.bbox.bottom, f.bbox.right, f.bbox.top, f.bbox.width(), f.bbox.height(), f.color_hex));
    }
    s.push_str("SAMPLE_STROKES:\n");
    for st in geom.strokes.iter().take(15) {
        s.push_str(&format!("  box=[{:.1},{:.1},{:.1},{:.1}] w={:.1} h={:.1} t={:.2} c={}\n", st.bbox.left, st.bbox.bottom, st.bbox.right, st.bbox.top, st.bbox.width(), st.bbox.height(), st.thickness, st.color_hex));
    }
    s.push_str("SAMPLE_COMPLEX:\n");
    for c in geom.complex_vectors.iter().take(15) {
        s.push_str(&format!("  box=[{:.1},{:.1},{:.1},{:.1}] w={:.1} h={:.1}\n", c.left, c.bottom, c.right, c.top, c.width(), c.height()));
    }
    s.push_str("SAMPLE_SPANS (first 25):\n");
    for sp in geom.spans.iter().take(25) {
        s.push_str(&format!("  y={:.1} x=[{:.1},{:.1}] sz={:.1} b={} c={} bg={:?} st={:?} txt={:?}\n", sp.bbox.cy(), sp.bbox.left, sp.bbox.right, sp.font_size, sp.bold, sp.color_hex, sp.bg_color_hex, sp.stroke_rect_idx, sp.text));
    }
    s
}

// ---------------------------------------------------------------------------
// Synthetic Benchmark Tests (Benchmarks 1, 2, 3, 4)
// ---------------------------------------------------------------------------

#[doc(hidden)]
pub mod test_helpers {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    use std::path::Path;

    fn add_base_fonts(doc: &mut Document) -> (lopdf::ObjectId, lopdf::ObjectId, lopdf::ObjectId) {
        let f_reg = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let f_ital = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Oblique",
        });
        (f_reg, f_bold, f_ital)
    }

    fn text_op(font: &str, size: f32, x: f32, y: f32, rgb: (f32, f32, f32), text: &str) -> Vec<Operation> {
        vec![
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![rgb.0.into(), rgb.1.into(), rgb.2.into()]),
            Operation::new("Tf", vec![font.into(), size.into()]),
            Operation::new("Td", vec![x.into(), y.into()]),
            Operation::new("Tj", vec![Object::string_literal(text)]),
            Operation::new("ET", vec![]),
        ]
    }

    fn hrule_op(x0: f32, x1: f32, y: f32, w: f32, rgb: (f32, f32, f32)) -> Vec<Operation> {
        vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![rgb.0.into(), rgb.1.into(), rgb.2.into()]),
            Operation::new("w", vec![w.into()]),
            Operation::new("m", vec![x0.into(), y.into()]),
            Operation::new("l", vec![x1.into(), y.into()]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
        ]
    }

    fn vrule_op(x: f32, y0: f32, y1: f32, w: f32, rgb: (f32, f32, f32)) -> Vec<Operation> {
        vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![rgb.0.into(), rgb.1.into(), rgb.2.into()]),
            Operation::new("w", vec![w.into()]),
            Operation::new("m", vec![x.into(), y0.into()]),
            Operation::new("l", vec![x.into(), y1.into()]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
        ]
    }

    fn fill_rect_op(x: f32, y: f32, w: f32, h: f32, rgb: (f32, f32, f32)) -> Vec<Operation> {
        vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![rgb.0.into(), rgb.1.into(), rgb.2.into()]),
            Operation::new("re", vec![x.into(), y.into(), w.into(), h.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ]
    }

    fn stroke_rect_op(x: f32, y: f32, w: f32, h: f32, lw: f32, rgb: (f32, f32, f32)) -> Vec<Operation> {
        vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![rgb.0.into(), rgb.1.into(), rgb.2.into()]),
            Operation::new("w", vec![lw.into()]),
            Operation::new("re", vec![x.into(), y.into(), w.into(), h.into()]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
        ]
    }

    /// Benchmark 1: Horizontal-rule-only 5-col table with multi-line wrapped cells (like EXAMEN FINAL.pdf)
    pub fn build_benchmark1_exam_pdf(path: &Path) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let (f_reg, f_bold, f_ital) = add_base_fonts(&mut doc);
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold, "F3" => f_ital },
        });

        let mut ops = Vec::new();
        let black = (0.07, 0.09, 0.14);
        let gray_rule = (0.72, 0.76, 0.82);

        ops.extend(text_op("F2", 14.0, 56.0, 748.0, black, "EXAMEN FINAL - CURSO DE NUTRICION"));
        ops.extend(text_op("F3", 10.0, 56.0, 730.0, (0.3, 0.35, 0.42), "Alumno de prueba"));
        ops.extend(text_op("F1", 10.0, 56.0, 704.0, black, "Inicia a los 6 meses de edad cumplidos, cuando la leche materna por si sola ya no cubre"));
        ops.extend(text_op("F1", 10.0, 56.0, 690.0, black, "todas las necesidades de energia, hierro y micronutrientes recomendados por la OMS."));

        ops.extend(text_op("F2", 10.0, 56.0, 662.0, black, "Tabla 1. Progresion de alimentacion complementaria"));

        // Horizontal rules only (NO vertical lines!)
        ops.extend(hrule_op(56.0, 556.0, 650.0, 1.0, gray_rule));
        // Header row
        ops.extend(text_op("F2", 8.5, 58.0, 636.0, black, "Grupo"));
        ops.extend(text_op("F2", 8.5, 134.0, 636.0, black, "Consistencia"));
        ops.extend(text_op("F2", 8.5, 240.0, 636.0, black, "Cantidad"));
        ops.extend(text_op("F2", 8.5, 342.0, 636.0, black, "Frecuencia"));
        ops.extend(text_op("F2", 8.5, 444.0, 636.0, black, "Ejemplos"));
        ops.extend(hrule_op(56.0, 556.0, 626.0, 0.8, gray_rule));

        // Data row 1 (4 wrapped lines, col 0 only on top line!)
        ops.extend(text_op("F1", 8.5, 58.0, 612.0, black, "6 a 8 meses"));
        ops.extend(text_op("F1", 8.5, 134.0, 612.0, black, "Pures o mazamorras"));
        ops.extend(text_op("F1", 8.5, 134.0, 600.0, black, "espesas, no caldos"));
        ops.extend(text_op("F1", 8.5, 134.0, 588.0, black, "aguados. Anadir 1"));
        ops.extend(text_op("F1", 8.5, 134.0, 576.0, black, "cdta. de aceite."));
        ops.extend(text_op("F1", 8.5, 240.0, 612.0, black, "Inicio: 2-3 cdas."));
        ops.extend(text_op("F1", 8.5, 240.0, 600.0, black, "Progreso: 3-5 cdas."));
        ops.extend(text_op("F1", 8.5, 342.0, 612.0, black, "2 a 3 comidas"));
        ops.extend(text_op("F1", 8.5, 342.0, 600.0, black, "principales al dia."));
        ops.extend(text_op("F1", 8.5, 444.0, 612.0, black, "Pure de camote y"));
        ops.extend(text_op("F1", 8.5, 444.0, 600.0, black, "zapallo loche con"));
        ops.extend(text_op("F1", 8.5, 444.0, 588.0, black, "sangrecita aplastada."));
        ops.extend(hrule_op(56.0, 556.0, 566.0, 0.8, gray_rule));

        // Data row 2 (3 wrapped lines)
        ops.extend(text_op("F1", 8.5, 58.0, 552.0, black, "9 a 11 meses"));
        ops.extend(text_op("F1", 8.5, 134.0, 552.0, black, "Alimentos picados"));
        ops.extend(text_op("F1", 8.5, 134.0, 540.0, black, "finamente blandos."));
        ops.extend(text_op("F1", 8.5, 240.0, 552.0, black, "5 a 7 cdas."));
        ops.extend(text_op("F1", 8.5, 342.0, 552.0, black, "3 comidas + 1"));
        ops.extend(text_op("F1", 8.5, 342.0, 540.0, black, "refrigerio diario."));
        ops.extend(text_op("F1", 8.5, 444.0, 552.0, black, "Arroz suave con"));
        ops.extend(text_op("F1", 8.5, 444.0, 540.0, black, "cabrilla y zapallo."));
        ops.extend(hrule_op(56.0, 556.0, 526.0, 1.0, gray_rule));

        // Bullet list below table
        ops.extend(text_op("F2", 9.5, 72.0, 496.0, black, "- Prevencion de anemia:"));
        ops.extend(text_op("F1", 9.5, 186.0, 496.0, black, "Incluir a diario alimentos ricos en hierro heminico."));
        ops.extend(text_op("F2", 9.5, 72.0, 478.0, black, "- Vitamina C:"));
        ops.extend(text_op("F1", 9.5, 138.0, 478.0, black, "Acompanar con limon, papaya o naranja fresca."));

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(path).unwrap();
    }

    /// Benchmark 2: Executive Invoice / Report (banner, grid table w/ colspan + zebra, underline, strike, callout, image)
    pub fn build_benchmark2_invoice_pdf(path: &Path) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let (f_reg, f_bold, f_ital) = add_base_fonts(&mut doc);

        // 48x30 RGB logo
        let (w, h) = (48u32, 30u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 220) / w + 20) as u8);
                rgb.push(((y * 180) / h + 40) as u8);
                rgb.push(210u8);
            }
        }
        let img_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => w as i64, "Height" => h as i64,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            rgb,
        ));
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold, "F3" => f_ital },
            "XObject" => dictionary! { "Im1" => img_id },
        });

        let mut ops = Vec::new();
        // Dark blue banner
        ops.extend(fill_rect_op(54.0, 710.0, 504.0, 42.0, (0.06, 0.20, 0.45)));
        ops.extend(text_op("F2", 18.0, 68.0, 725.0, (1.0, 1.0, 1.0), "INVOICE #2026-0042"));
        // Embedded image on right inside header area below banner
        ops.extend(vec![
            Operation::new("q", vec![]),
            Operation::new("cm", vec![96.into(), 0.into(), 0.into(), 60.into(), 462.into(), 638.into()]),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
        ]);
        // Underlined & struck text
        ops.extend(text_op("F1", 10.5, 54.0, 676.0, (0.1, 0.14, 0.22), "Subtotal Before Discount"));
        ops.extend(hrule_op(54.0, 174.0, 674.0, 0.8, (0.1, 0.14, 0.22)));
        ops.extend(text_op("F1", 10.5, 54.0, 654.0, (0.7, 0.1, 0.1), "Old Price $500"));
        ops.extend(hrule_op(54.0, 128.0, 657.8, 0.8, (0.7, 0.1, 0.1)));

        // Grid-bordered table (3 cols, 4 rows; bottom row has colspan=2)
        let gx = [54.0, 290.0, 420.0, 558.0];
        let gy = [608.0, 582.0, 558.0, 534.0, 508.0];
        ops.extend(fill_rect_op(54.0, 582.0, 504.0, 26.0, (0.11, 0.26, 0.56)));
        ops.extend(fill_rect_op(54.0, 534.0, 504.0, 24.0, (0.93, 0.95, 0.98)));
        for &y in &gy {
            ops.extend(hrule_op(gx[0], gx[3], y, 0.8, (0.55, 0.62, 0.72)));
        }
        ops.extend(vrule_op(gx[0], gy[4], gy[0], 0.8, (0.55, 0.62, 0.72)));
        ops.extend(vrule_op(gx[3], gy[4], gy[0], 0.8, (0.55, 0.62, 0.72)));
        // Interior vertical dividers stop above total row (creating colspan=2!)
        ops.extend(vrule_op(gx[1], gy[3], gy[0], 0.8, (0.55, 0.62, 0.72)));
        ops.extend(vrule_op(gx[2], gy[4], gy[0], 0.8, (0.55, 0.62, 0.72)));

        ops.extend(text_op("F2", 10.0, 62.0, 592.0, (1.0, 1.0, 1.0), "Description"));
        ops.extend(text_op("F2", 10.0, 300.0, 592.0, (1.0, 1.0, 1.0), "Qty"));
        ops.extend(text_op("F2", 10.0, 495.0, 592.0, (1.0, 1.0, 1.0), "Amount"));
        ops.extend(text_op("F1", 10.0, 62.0, 567.0, (0.1, 0.12, 0.18), "Cloud Storage Pro"));
        ops.extend(text_op("F1", 10.0, 300.0, 567.0, (0.1, 0.12, 0.18), "2"));
        ops.extend(text_op("F1", 10.0, 510.0, 567.0, (0.1, 0.12, 0.18), "$200"));
        ops.extend(text_op("F1", 10.0, 62.0, 543.0, (0.1, 0.12, 0.18), "Support Package"));
        ops.extend(text_op("F1", 10.0, 300.0, 543.0, (0.1, 0.12, 0.18), "1"));
        ops.extend(text_op("F1", 10.0, 510.0, 543.0, (0.1, 0.12, 0.18), "$150"));
        ops.extend(text_op("F2", 10.0, 62.0, 517.0, (0.06, 0.20, 0.45), "TOTAL DUE"));
        ops.extend(text_op("F2", 10.0, 510.0, 517.0, (0.06, 0.20, 0.45), "$350"));

        // Multi-line Callout Box ("Recuadro")
        ops.extend(fill_rect_op(54.0, 420.0, 504.0, 56.0, (0.91, 0.96, 1.0)));
        ops.extend(stroke_rect_op(54.0, 420.0, 504.0, 56.0, 1.0, (0.20, 0.45, 0.85)));
        ops.extend(text_op("F2", 10.0, 68.0, 456.0, (0.08, 0.25, 0.60), "Payment Terms"));
        ops.extend(text_op("F1", 9.5, 68.0, 438.0, (0.15, 0.20, 0.30), "Please settle within 15 business days via bank transfer referencing #2026-0042."));

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(path).unwrap();
    }

    /// Benchmark 3: 2-Column Modern Resume
    pub fn build_benchmark3_resume_pdf(path: &Path) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let (f_reg, f_bold, _) = add_base_fonts(&mut doc);
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        // Left shaded sidebar (x: 36..206)
        ops.extend(fill_rect_op(36.0, 60.0, 170.0, 690.0, (0.11, 0.16, 0.28)));
        let white = (0.96, 0.97, 0.99);
        let dark = (0.10, 0.13, 0.20);
        ops.extend(text_op("F2", 14.0, 50.0, 710.0, white, "ANA TORRES"));
        ops.extend(text_op("F1", 9.5, 50.0, 686.0, white, "Software Architect"));
        ops.extend(text_op("F2", 10.0, 50.0, 646.0, white, "SKILLS"));
        ops.extend(text_op("F1", 9.0, 50.0, 626.0, white, "Rust & Tauri v2"));
        ops.extend(text_op("F1", 9.0, 50.0, 610.0, white, "TypeScript / React"));
        ops.extend(text_op("F1", 9.0, 50.0, 594.0, white, "PDFium & ONNX"));

        // Right main column (x: 236..560)
        ops.extend(text_op("F2", 12.0, 236.0, 710.0, dark, "EXPERIENCE"));
        ops.extend(text_op("F2", 10.0, 236.0, 686.0, dark, "Lead Engineer - RAlvah"));
        ops.extend(text_op("F1", 9.5, 236.0, 668.0, dark, "Built a native Rust PDF processing and"));
        ops.extend(text_op("F1", 9.5, 236.0, 654.0, dark, "document editing engine achieving 19x"));
        ops.extend(text_op("F1", 9.5, 236.0, 640.0, dark, "faster cold startup and 8x lower RAM."));
        ops.extend(text_op("F2", 12.0, 236.0, 608.0, dark, "EDUCATION"));
        ops.extend(text_op("F1", 9.5, 236.0, 588.0, dark, "B.Sc. Computer Science - 2021"));

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(path).unwrap();
    }

    /// Benchmark 4: Complex vector diagram (diagonal/bezier) for rasterization
    pub fn build_benchmark4_vector_pdf(path: &Path) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let (f_reg, f_bold, _) = add_base_fonts(&mut doc);
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        ops.extend(text_op("F2", 14.0, 54.0, 740.0, (0.08, 0.14, 0.28), "Quarterly Growth Diagram"));
        // Draw diagonal triangle + bezier curve (complex vector cluster)
        ops.extend(vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.18.into(), 0.45.into(), 0.90.into()]),
            Operation::new("m", vec![80.into(), 560.into()]),
            Operation::new("l", vec![180.into(), 660.into()]),
            Operation::new("l", vec![280.into(), 560.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
            Operation::new("q", vec![]),
            Operation::new("RG", vec![0.92.into(), 0.30.into(), 0.20.into()]),
            Operation::new("w", vec![3.0.into()]),
            Operation::new("m", vec![80.into(), 580.into()]),
            Operation::new("c", vec![140.into(), 680.into(), 220.into(), 520.into(), 280.into(), 650.into()]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
        ]);
        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(path).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ralvah_layout_test_{}", Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_benchmark1_horizontal_table_no_shattered_rows() {
        let d = temp_dir();
        let pdf = d.join("bench1_exam.pdf");
        build_benchmark1_exam_pdf(&pdf);

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert_eq!(vis.pages.len(), 1);
        assert_eq!(vis.pages[0].tables.len(), 1, "expected 1 table, got html: {}", vis.html);
        let tbl = &vis.pages[0].tables[0];
        assert_eq!(tbl.border_style, TableBorderStyle::HorizontalOnly);
        assert_eq!(tbl.rows.len(), 3, "expected 3 logical rows (header + 2 data rows), got {}", tbl.rows.len());
        for (ri, r) in tbl.rows.iter().enumerate() {
            assert_eq!(r.len(), 5, "row {ri} expected 5 columns, got {}", r.len());
        }
        assert!(tbl.rows[1][1].text.contains("Pures o mazamorras") && tbl.rows[1][1].text.contains("aceite"), "row 1 col 1 should merge all 4 lines: {}", tbl.rows[1][1].text);
        assert!(vis.html.contains(r#"data-border-style="horizontal""#));
        assert!(vis.html.contains("<ul>") && vis.html.contains("<li>"), "expected real bullet list: {}", vis.html);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_benchmark2_invoice_grid_colspan_callout_and_decorations() {
        let d = temp_dir();
        let pdf = d.join("bench2_invoice.pdf");
        build_benchmark2_invoice_pdf(&pdf);

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert!(vis.html.contains("INVOICE #2026-0042"));
        assert!(vis.html.contains(r#"data-border-style="grid""#), "expected grid table: {}", vis.html);
        assert!(vis.html.contains(r#"colspan="2""#), "expected colspan=2 total row: {}", vis.html);
        assert!(vis.html.contains(r#"data-callout="true""#), "expected callout box: {}", vis.html);
        assert!(vis.html.contains("<u>"), "expected underline recovery: {}", vis.html);
        assert!(vis.html.contains("<s>"), "expected strikethrough recovery: {}", vis.html);
        assert!(vis.html.contains("data-pdf-w-pt=\"96\""), "expected exact PDF image width: {}", vis.html);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_benchmark3_two_column_resume_borderless() {
        let d = temp_dir();
        let pdf = d.join("bench3_resume.pdf");
        build_benchmark3_resume_pdf(&pdf);

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert!(vis.html.contains("ANA TORRES"));
        assert!(vis.html.contains("EXPERIENCE"));
        assert!(vis.html.contains(r#"data-border-style="none""#), "expected borderless 2-col layout: {}", vis.html);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_benchmark4_vector_diagram_rasterized() {
        let d = temp_dir();
        let pdf = d.join("bench4_vector.pdf");
        build_benchmark4_vector_pdf(&pdf);

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert!(vis.html.contains(r#"<img src="data:image/png;base64,"#), "expected rasterized vector PNG: {}", vis.html);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_clean_pdf_font_family_unicode_safe() {
        // Kelvin sign '\u{212A}' is 3 bytes in UTF-8 but lowercases to 1-byte 'k'
        let out = clean_pdf_font_family("\u{212A}elvinFont-Bold");
        assert!(!out.is_empty());
        assert_eq!(clean_pdf_font_family("ABCDEF+Helvetica-Bold"), "Arial");
    }

    #[test]
    fn test_open_sided_grid_table_preserves_outer_columns() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let d = temp_dir();
        let pdf = d.join("open_grid.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let f_reg = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        let h = |x0: f32, x1: f32, y: f32| -> Vec<Operation> {
            vec![
                Operation::new("q", vec![]),
                Operation::new("RG", vec![0.7.into(), 0.7.into(), 0.7.into()]),
                Operation::new("w", vec![0.8.into()]),
                Operation::new("m", vec![x0.into(), y.into()]),
                Operation::new("l", vec![x1.into(), y.into()]),
                Operation::new("S", vec![]),
                Operation::new("Q", vec![]),
            ]
        };
        let v = |x: f32, y0: f32, y1: f32| -> Vec<Operation> {
            vec![
                Operation::new("q", vec![]),
                Operation::new("RG", vec![0.7.into(), 0.7.into(), 0.7.into()]),
                Operation::new("w", vec![0.8.into()]),
                Operation::new("m", vec![x.into(), y0.into()]),
                Operation::new("l", vec![x.into(), y1.into()]),
                Operation::new("S", vec![]),
                Operation::new("Q", vec![]),
            ]
        };
        let txt = |font: &str, x: f32, y: f32, s: &str| -> Vec<Operation> {
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![font.into(), 9.0.into()]),
                Operation::new("Td", vec![x.into(), y.into()]),
                Operation::new("Tj", vec![Object::string_literal(s)]),
                Operation::new("ET", vec![]),
            ]
        };

        // 5 columns with ONLY interior vertical lines (no outer left/right border!)
        for &y in &[700.0, 675.0, 645.0, 615.0] {
            ops.extend(h(50.0, 560.0, y));
        }
        for &x in &[150.0, 255.0, 360.0, 460.0] {
            ops.extend(v(x, 615.0, 700.0));
        }
        ops.extend(txt("F2", 56.0, 684.0, "PATRONES"));
        ops.extend(txt("F2", 156.0, 684.0, "SUBJETIVOS"));
        ops.extend(txt("F2", 261.0, 684.0, "OBJETIVOS"));
        ops.extend(txt("F2", 366.0, 684.0, "DOMINIO"));
        ops.extend(txt("F2", 466.0, 684.0, "CLASE"));
        ops.extend(txt("F1", 56.0, 656.0, "Patron 1"));
        ops.extend(txt("F1", 156.0, 656.0, "Malestar"));
        ops.extend(txt("F1", 261.0, 656.0, "Fiebre 39C"));
        ops.extend(txt("F1", 366.0, 656.0, "Dominio 1"));
        ops.extend(txt("F1", 466.0, 656.0, "Clase 2"));
        ops.extend(txt("F1", 56.0, 626.0, "Patron 2"));
        ops.extend(txt("F1", 156.0, 626.0, "Escalofrios"));
        ops.extend(txt("F1", 261.0, 626.0, "Diaforesis"));
        ops.extend(txt("F1", 366.0, 626.0, "Dominio 11"));
        ops.extend(txt("F1", 466.0, 626.0, "Clase 6"));

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(&pdf).unwrap();

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert_eq!(vis.pages[0].tables.len(), 1, "expected 1 table, got html: {}", vis.html);
        let tbl = &vis.pages[0].tables[0];
        assert_eq!(tbl.rows.len(), 3);
        assert_eq!(tbl.rows[0].len(), 5, "expected 5 columns, got html: {}", vis.html);
        assert!(tbl.rows[0][0].text.contains("PATRONES"));
        assert!(tbl.rows[0][4].text.contains("CLASE"));
        assert!(tbl.rows[2][0].text.contains("Patron 2"));
        assert!(tbl.rows[2][4].text.contains("Clase 6"));

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_pptx_dark_slide_background_and_white_card() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let d = temp_dir();
        let pdf = d.join("dark_slide.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F2" => f_bold },
        });
        let ops = vec![
            // Full-slide dark navy background (#143C63 approx)
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.0784.into(), 0.235.into(), 0.388.into()]),
            Operation::new("re", vec![0.into(), 0.into(), 960.into(), 540.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
            // White card on top of dark background
            Operation::new("q", vec![]),
            Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]),
            Operation::new("re", vec![70.into(), 295.into(), 200.into(), 55.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
            // Black text on white card
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![0.into(), 0.into(), 0.into()]),
            Operation::new("Tf", vec!["F2".into(), 18.0.into()]),
            Operation::new("Td", vec![90.into(), 316.into()]),
            Operation::new("Tj", vec![Object::string_literal("INTRODUCCION")]),
            Operation::new("ET", vec![]),
            // White text on dark background
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]),
            Operation::new("Tf", vec!["F2".into(), 20.0.into()]),
            Operation::new("Td", vec![90.into(), 180.into()]),
            Operation::new("Tj", vec![Object::string_literal("Sesion 14")]),
            Operation::new("ET", vec![]),
        ];

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 960.into(), 540.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(&pdf).unwrap();

        let slides = extract_pdf_slides_for_pptx(&pdf).unwrap();
        assert_eq!(slides.len(), 1);
        let els = &slides[0].elements;
        match &els[0] {
            PptxElement::Rect { fill_hex: Some(hex), w_pt, h_pt, .. } => {
                assert_eq!(hex, "#143C63");
                assert!(*w_pt >= 959.0 && *h_pt >= 539.0);
            }
            other => panic!("expected full-slide dark background rect at index 0, got {other:?}"),
        }
        let has_white_card = els.iter().any(|e| matches!(
            e,
            PptxElement::Rect { fill_hex: Some(hex), w_pt, .. } if hex == "#FFFFFF" && (*w_pt - 200.0).abs() < 2.0
        ));
        assert!(has_white_card, "expected white foreground card rect in slide elements");

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_narrow_prose_reflow_and_span_coalescing() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let d = temp_dir();
        let pdf = d.join("narrow_prose.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let f_reg = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        // Centered heading above narrow column [160..452]
        ops.extend(vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F2".into(), 12.0.into()]),
            Operation::new("Td", vec![230.0.into(), 730.0.into()]),
            Operation::new("Tj", vec![Object::string_literal("PROCESO CLINICO")]),
            Operation::new("ET", vec![]),
        ]);
        // Per-character text objects on a 3-line paragraph spanning x=[160..452]
        let lines = [
            (700.0_f32, "Paciente varon ingresa con cuadro clinico de cuatro dias"),
            (686.0_f32, "de evolucion caracterizado por fiebre, disnea y tos con"),
            (672.0_f32, "expectoracion mucopurulenta espesa."),
        ];
        for (y, line) in lines {
            let mut x = 160.0_f32;
            for ch in line.chars() {
                ops.extend(vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 10.0.into()]),
                    Operation::new("Td", vec![x.into(), y.into()]),
                    Operation::new("Tj", vec![Object::string_literal(ch.to_string())]),
                    Operation::new("ET", vec![]),
                ]);
                x += 5.2;
            }
        }
        // Wide horizontal rule below to force page margins [36..576] while prose stays narrow [160..452]
        ops.extend(vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![0.7.into(), 0.7.into(), 0.7.into()]),
            Operation::new("w", vec![0.8.into()]),
            Operation::new("m", vec![36.0.into(), 640.0.into()]),
            Operation::new("l", vec![576.0.into(), 640.0.into()]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
        ]);

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(&pdf).unwrap();

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        let p_count = vis.html.matches("<p").count();
        assert_eq!(p_count, 1, "expected 3 lines merged into 1 <p>, got html: {}", vis.html);
        assert!(
            !vis.html.contains(r#"<p style="text-align:center"#),
            "expected non-centered body paragraph, got html: {}",
            vis.html
        );
        let span_count = vis.html.matches("<span").count();
        assert!(
            span_count <= 4,
            "expected coalesced spans (<= 4), got {span_count} in html: {}",
            vis.html
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_table_border_not_eaten_as_inline_blank() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let d = temp_dir();
        let pdf = d.join("grid_thin_borders.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let f_reg = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        let hline = |x0: f32, x1: f32, y: f32| -> Vec<Operation> {
            vec![
                Operation::new("q", vec![]),
                Operation::new("RG", vec![0.85.into(), 0.86.into(), 0.88.into()]),
                Operation::new("w", vec![0.5.into()]),
                Operation::new("m", vec![x0.into(), y.into()]),
                Operation::new("l", vec![x1.into(), y.into()]),
                Operation::new("S", vec![]),
                Operation::new("Q", vec![]),
            ]
        };
        let vline = |x: f32, y0: f32, y1: f32| -> Vec<Operation> {
            vec![
                Operation::new("q", vec![]),
                Operation::new("RG", vec![0.85.into(), 0.86.into(), 0.88.into()]),
                Operation::new("w", vec![0.5.into()]),
                Operation::new("m", vec![x.into(), y0.into()]),
                Operation::new("l", vec![x.into(), y1.into()]),
                Operation::new("S", vec![]),
                Operation::new("Q", vec![]),
            ]
        };
        let txt = |font: &str, x: f32, y: f32, s: &str| -> Vec<Operation> {
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![font.into(), 9.0.into()]),
                Operation::new("Td", vec![x.into(), y.into()]),
                Operation::new("Tj", vec![Object::string_literal(s)]),
                Operation::new("ET", vec![]),
            ]
        };

        // 402pt wide open-sided grid table with 4 rows (like PAE page 2)
        for &y in &[740.0, 718.0, 690.0, 662.0, 634.0] {
            ops.extend(hline(105.0, 507.0, y));
        }
        for &x in &[205.0, 305.0, 405.0] {
            ops.extend(vline(x, 634.0, 740.0));
        }
        ops.extend(txt("F2", 110.0, 726.0, "PATRONES"));
        ops.extend(txt("F2", 210.0, 726.0, "SUBJ"));
        ops.extend(txt("F2", 310.0, 726.0, "OBJ"));
        ops.extend(txt("F2", 410.0, 726.0, "CLASE"));
        for (idx, &y) in [700.0, 672.0, 644.0].iter().enumerate() {
            ops.extend(txt("F1", 110.0, y, &format!("Patron {}", idx + 8)));
            ops.extend(txt("F1", 210.0, y, "Sin cambios"));
            ops.extend(txt("F1", 310.0, y, "Observado"));
            ops.extend(txt("F1", 410.0, y, "Clase 2"));
        }

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(&pdf).unwrap();

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert_eq!(vis.pages[0].tables.len(), 1, "expected 1 table, got html: {}", vis.html);
        assert_eq!(vis.pages[0].tables[0].rows.len(), 4, "expected 4 distinct rows (no merged rows), got html: {}", vis.html);
        assert!(!vis.html.contains("\u{00A0}\u{00A0}\u{00A0}\u{00A0}"), "table border must not become NBSP blank run");

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_horizontal_table_does_not_absorb_caption_and_strips_standalone_ordered_marker() {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let d = temp_dir();
        let pdf = d.join("exam_caption.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let f_reg = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let f_bold = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f_reg, "F2" => f_bold },
        });
        let mut ops = Vec::new();
        let hline = |x0: f32, x1: f32, y: f32| -> Vec<Operation> {
            vec![
                Operation::new("q", vec![]),
                Operation::new("RG", vec![0.75.into(), 0.78.into(), 0.82.into()]),
                Operation::new("w", vec![0.8.into()]),
                Operation::new("m", vec![x0.into(), y.into()]),
                Operation::new("l", vec![x1.into(), y.into()]),
                Operation::new("S", vec![]),
                Operation::new("Q", vec![]),
            ]
        };
        let txt = |font: &str, sz: f32, x: f32, y: f32, s: &str| -> Vec<Operation> {
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![font.into(), sz.into()]),
                Operation::new("Td", vec![x.into(), y.into()]),
                Operation::new("Tj", vec![Object::string_literal(s)]),
                Operation::new("ET", vec![]),
            ]
        };

        // Standalone ordered list marker ("1." separated from question text starting with '¿', matching EXAMEN FINAL.pdf)
        ops.extend(txt("F2", 10.0, 56.0, 740.0, "1."));
        ops.extend(txt("F2", 10.0, 70.0, 740.0, "¿Pregunta uno sobre alimentacion?"));

        // Caption immediately above top_rule
        ops.extend(txt("F2", 9.0, 120.0, 696.0, "Tabla 1. Progresion de alimentacion complementaria con alimentos"));
        ops.extend(hline(56.0, 556.0, 686.0));
        ops.extend(txt("F2", 8.5, 58.0, 672.0, "Grupo"));
        ops.extend(txt("F2", 8.5, 140.0, 672.0, "Consistencia"));
        ops.extend(txt("F2", 8.5, 248.0, 672.0, "Cantidad"));
        ops.extend(txt("F2", 8.5, 348.0, 672.0, "Frecuencia"));
        ops.extend(txt("F2", 8.5, 448.0, 672.0, "Ejemplos"));
        ops.extend(hline(56.0, 556.0, 662.0));
        ops.extend(txt("F1", 8.5, 58.0, 646.0, "6-8 m"));
        ops.extend(txt("F1", 8.5, 140.0, 646.0, "Pures"));
        ops.extend(txt("F1", 8.5, 248.0, 646.0, "2-3 cdas"));
        ops.extend(txt("F1", 8.5, 348.0, 646.0, "2 comidas"));
        ops.extend(txt("F1", 8.5, 448.0, 646.0, "Camote"));
        ops.extend(hline(56.0, 556.0, 634.0));

        let content_id = doc.add_object(Stream::new(dictionary! {}, Content { operations: ops }.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.compress();
        doc.save(&pdf).unwrap();

        let vis = extract_pdf_visual_document(&pdf).unwrap();
        assert_eq!(vis.pages[0].tables.len(), 1);
        let tbl = &vis.pages[0].tables[0];
        assert_eq!(tbl.rows.len(), 2, "caption must NOT be absorbed as row 0; got html: {}", vis.html);
        assert_eq!(tbl.rows[0].len(), 5, "expected 5 columns preserved, got html: {}", vis.html);
        assert!(tbl.rows[0][0].text.contains("Grupo"));
        assert!(vis.html.contains("<ol>"), "expected ordered list, got html: {}", vis.html);
        assert!(
            !vis.html.contains(">1.</span>") && !vis.html.contains(">1. Pregunta"),
            "standalone ordered marker must be stripped inside <li>, got html: {}",
            vis.html
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_narrow_inter_space_gap_preserved() {
        let mk = |txt: &str, left: f32, right: f32| PdfTextSpan {
            text: txt.to_string(),
            bbox: PdfBox::from_pts(left, 100.0, right, 112.0),
            baseline_y: 100.0,
            font_size: 12.0,
            font_family: "Inter".to_string(),
            color_hex: "#000000".to_string(),
            bg_color_hex: None,
            bg_rect_idx: None,
            stroke_rect_idx: None,
            bold: true,
            italic: false,
            underline: false,
            strikethrough: false,
            sup: false,
            sub: false,
            ends_with_soft_hyphen: false,
            consumed: false,
        };
        // Gap = 2.64pt = 0.22 * 12pt (typical Inter space width, < 0.26 old threshold)
        let spans = vec![mk("PATRONES", 10.0, 70.0), mk("FUNCIONALES", 72.64, 150.0)];
        let html = render_span_sequence_html(&spans, None);
        assert!(html.contains("PATRONES FUNCIONALES"), "expected space preserved, got: {html}");
        assert_eq!(plain_text_of_spans(&spans), "PATRONES FUNCIONALES");
    }

    #[test]
    fn test_multilingual_inter_span_spacing_and_rtl_order() {
        let mk = |txt: &str, left: f32, right: f32| PdfTextSpan {
            text: txt.to_string(),
            bbox: PdfBox::from_pts(left, 100.0, right, 112.0),
            baseline_y: 100.0,
            font_size: 12.0,
            font_family: "Arial".to_string(),
            color_hex: "#000000".to_string(),
            bg_color_hex: None,
            bg_rect_idx: None,
            stroke_rect_idx: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            sup: false,
            sub: false,
            ends_with_soft_hyphen: false,
            consumed: false,
        };
        // CJK gap = 4.0pt = 0.33 * 12pt (< 0.55) -> no spurious space
        let cjk = vec![mk("添", 10.0, 22.0), mk("加", 26.0, 38.0)];
        assert_eq!(plain_text_of_spans(&cjk), "添加");
        assert!(!render_span_sequence_html(&cjk, None).contains("添 加"));

        // Hangul & Arabic gap = 3.0pt = 0.25 * 12pt (< 0.32) -> no spurious space
        let hangul = vec![mk("입", 10.0, 20.0), mk("니", 23.0, 33.0)];
        assert_eq!(plain_text_of_spans(&hangul), "입니");
        let ar_word = vec![mk("المري", 10.0, 35.0), mk("ضة", 38.0, 50.0)];
        assert_eq!(plain_text_of_spans(&ar_word), "ضةالمري");

        // RTL visual line with embedded LTR measurement ("118/74 mmHg")
        let rtl_line = vec![
            mk("ضغط", 260.0, 290.0),
            mk("118/74", 160.0, 200.0),
            mk("mmHg", 205.0, 245.0),
            mk("المريض", 80.0, 140.0),
        ];
        assert_eq!(plain_text_of_spans(&rtl_line), "ضغط 118/74 mmHg المريض");
    }

    #[test]
    fn test_subpath_is_rounded_rect_vs_complex_curve() {
        let mut rounded = SubPath::new(14.0, 100.0);
        rounded.closed = true;
        rounded.has_curve = true;
        rounded.pts.extend([
            (206.0, 100.0),
            (210.0, 98.0),
            (210.0, 94.0),
            (210.0, 46.0),
            (208.0, 42.0),
            (206.0, 40.0),
            (14.0, 40.0),
            (10.0, 42.0),
            (10.0, 46.0),
            (10.0, 94.0),
            (12.0, 98.0),
            (14.0, 100.0),
        ]);
        assert!(rounded.is_rounded_rect(), "rounded callout box must be recognized");

        let mut open_wave = SubPath::new(10.0, 50.0);
        open_wave.closed = false;
        open_wave.has_curve = true;
        open_wave.pts.extend([(50.0, 80.0), (100.0, 20.0), (150.0, 60.0)]);
        assert!(!open_wave.is_rounded_rect(), "open curve must remain complex vector");

        let mut triangle = SubPath::new(10.0, 10.0);
        triangle.closed = true;
        triangle.has_diagonal = true;
        triangle.has_curve = true;
        triangle.pts.extend([(110.0, 10.0), (60.0, 80.0), (10.0, 10.0)]);
        assert!(!triangle.is_rounded_rect(), "diagonal shape must remain complex vector");
    }

    #[test]
    fn test_pptx_splits_side_by_side_card_lines() {
        let mk_span = |txt: &str, left: f32, right: f32, card_idx: usize| PdfTextSpan {
            text: txt.to_string(),
            bbox: PdfBox::from_pts(left, 300.0, right, 314.0),
            baseline_y: 300.0,
            font_size: 14.0,
            font_family: "Arial".to_string(),
            color_hex: "#111827".to_string(),
            bg_color_hex: None,
            bg_rect_idx: Some(card_idx),
            stroke_rect_idx: None,
            bold: true,
            italic: false,
            underline: false,
            strikethrough: false,
            sup: false,
            sub: false,
            ends_with_soft_hyphen: false,
            consumed: false,
        };
        let geom = PageGeometry {
            width_pt: 960.0,
            height_pt: 540.0,
            page_bg_hex: Some("#0F172A".to_string()),
            fills: Vec::new(),
            white_fills: vec![
                PdfRectFill {
                    bbox: PdfBox::from_pts(40.0, 120.0, 460.0, 380.0),
                    color_hex: "#FFFFFF".to_string(),
                    consumed: false,
                },
                PdfRectFill {
                    bbox: PdfBox::from_pts(500.0, 120.0, 920.0, 380.0),
                    color_hex: "#FFFFFF".to_string(),
                    consumed: false,
                },
            ],
            strokes: Vec::new(),
            h_lines: Vec::new(),
            v_lines: Vec::new(),
            images: Vec::new(),
            spans: vec![
                mk_span("Русский", 70.0, 140.0, 0),
                mk_span("Українська", 530.0, 620.0, 1),
            ],
            complex_vectors: Vec::new(),
        };
        let slide = build_pptx_slide_from_geometry(1, &geom);
        let boxes: Vec<&str> = slide
            .elements
            .iter()
            .filter_map(|e| match e {
                PptxElement::TextBox { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(boxes, vec!["Русский", "Українська"]);
    }

    #[test]
    fn test_full_page_overlay_guard_and_bytes_extractors() {
        // Hybrid/annotated page with real vector text skips full-page overlay image.
        assert!(should_skip_full_page_overlay(120, 560.0, 760.0, 612.0, 792.0));
        // Scanned page with little/no vector text keeps its full-page image.
        assert!(!should_skip_full_page_overlay(5, 580.0, 780.0, 612.0, 792.0));
        // Small embedded photo on a text-rich page is kept.
        assert!(!should_skip_full_page_overlay(200, 180.0, 120.0, 612.0, 792.0));

        let d = temp_dir();
        let pdf = d.join("sample.pdf");
        crate::ops::create_sample_pdf(&pdf, &["Header Row\nData Value 42"]);
        let bytes = fs::read(&pdf).unwrap();

        let xlsx = extract_pdf_tables_for_xlsx_bytes(&bytes).unwrap();
        assert_eq!(xlsx.len(), 1);
        let pptx = extract_pdf_slides_for_pptx_bytes(&bytes).unwrap();
        assert_eq!(pptx.len(), 1);
        assert!(
            pptx[0].elements.iter().any(|e| matches!(e, PptxElement::TextBox { .. })),
            "expected extracted PPTX text box from bytes"
        );

        let _ = fs::remove_dir_all(&d);
    }
}
