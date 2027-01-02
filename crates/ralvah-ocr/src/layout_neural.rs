use std::path::{Path, PathBuf};
use std::str::FromStr;

use image::imageops::FilterType;
use image::RgbImage;
use ndarray::Array4;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use serde::{Deserialize, Serialize};

use crate::engine::{build_session, TextBox};
use crate::error::OcrError;

const LAYOUT_SCORE_THRESH: f32 = 0.45;
const LAYOUT_NMS_IOU: f32 = 0.50;
const LAYOUT_CROSS_CLASS_NMS_IOU: f32 = 0.85;
const LAYOUT_INPUT_SIZE: u32 = 800;

const SLANET_MAX_LEN: u32 = 488;
const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

const LAYOUT_MODEL_CANDIDATES: &[&str] = &[
    "PP-DocLayoutV4.onnx",
    "PP-DocLayoutV3.onnx",
    "PP-DocLayoutV2.onnx",
    "PP-DocLayout_plus-L.onnx",
    "PP-DocLayout-L.onnx",
    "PP-DocLayout-M.onnx",
    "PP-DocLayout-S.onnx",
];

const SLANET_MODEL_CANDIDATES: &[&str] = &[
    "SLANet_plus.onnx",
    "slanet_plus.onnx",
    "slanet.onnx",
];

const DOCLAYOUT_V234_LABELS: &[&str] = &[
    "abstract",
    "algorithm",
    "aside_text",
    "chart",
    "content",
    "display_formula",
    "doc_title",
    "figure_title",
    "footer",
    "footer_image",
    "footnote",
    "formula_number",
    "header",
    "header_image",
    "image",
    "inline_formula",
    "number",
    "paragraph_title",
    "reference",
    "reference_content",
    "seal",
    "table",
    "text",
    "vertical_text",
    "vision_footnote",
];

const DOCLAYOUT_PLUS_L_LABELS: &[&str] = &[
    "paragraph_title",
    "image",
    "text",
    "number",
    "abstract",
    "content",
    "figure_title",
    "formula",
    "table",
    "reference",
    "doc_title",
    "footnote",
    "header",
    "algorithm",
    "footer",
    "seal",
    "chart",
    "formula_number",
    "aside_text",
    "reference_content",
];

const SLANET_DEFAULT_DICT: &[&str] = &[
    "<thead>",
    "</thead>",
    "<tbody>",
    "</tbody>",
    "<tr>",
    "</tr>",
    "<td>",
    "<td",
    ">",
    "</td>",
    " colspan=\"2\"",
    " colspan=\"3\"",
    " colspan=\"4\"",
    " colspan=\"5\"",
    " colspan=\"6\"",
    " colspan=\"7\"",
    " colspan=\"8\"",
    " colspan=\"9\"",
    " colspan=\"10\"",
    " colspan=\"11\"",
    " colspan=\"12\"",
    " colspan=\"13\"",
    " colspan=\"14\"",
    " colspan=\"15\"",
    " colspan=\"16\"",
    " colspan=\"17\"",
    " colspan=\"18\"",
    " colspan=\"19\"",
    " colspan=\"20\"",
    " rowspan=\"2\"",
    " rowspan=\"3\"",
    " rowspan=\"4\"",
    " rowspan=\"5\"",
    " rowspan=\"6\"",
    " rowspan=\"7\"",
    " rowspan=\"8\"",
    " rowspan=\"9\"",
    " rowspan=\"10\"",
    " rowspan=\"11\"",
    " rowspan=\"12\"",
    " rowspan=\"13\"",
    " rowspan=\"14\"",
    " rowspan=\"15\"",
    " rowspan=\"16\"",
    " rowspan=\"17\"",
    " rowspan=\"18\"",
    " rowspan=\"19\"",
    " rowspan=\"20\"",
];

/// Controls whether OCR uses neural document layout analysis (`PP-DocLayout` / `SLANet_plus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OcrLayoutMode {
    /// Use neural layout/table models when present in `models_dir`, else geometric XY-Cut.
    #[default]
    Auto,
    /// Always use fast pure-Rust geometric XY-Cut reading order.
    Geometric,
    /// Require a `PP-DocLayout*.onnx` model in `models_dir`.
    Neural,
}

impl FromStr for OcrLayoutMode {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "geometric" | "xycut" | "xy-cut" => Ok(Self::Geometric),
            "neural" | "doclayout" => Ok(Self::Neural),
            other => Err(OcrError::InvalidArgument(format!(
                "Invalid OCR layout mode '{other}': expected 'auto', 'geometric', or 'neural'"
            ))),
        }
    }
}

/// High-level semantic region kind emitted by neural document layout detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrRegionKind {
    Title,
    Text,
    Table,
    Figure,
    Header,
    Footer,
    Formula,
    Caption,
    Footnote,
    Reference,
    Seal,
    Other,
}

impl OcrRegionKind {
    pub fn from_label(label: &str) -> Self {
        match label {
            "doc_title" | "paragraph_title" | "title" => Self::Title,
            "text" | "content" | "abstract" | "aside_text" | "algorithm" | "vertical_text"
            | "number" => Self::Text,
            "table" => Self::Table,
            "image" | "chart" | "header_image" | "footer_image" | "figure" => Self::Figure,
            "header" => Self::Header,
            "footer" => Self::Footer,
            "formula" | "display_formula" | "inline_formula" | "formula_number" => Self::Formula,
            "figure_title" | "table_title" | "caption" => Self::Caption,
            "footnote" | "vision_footnote" => Self::Footnote,
            "reference" | "reference_content" => Self::Reference,
            "seal" => Self::Seal,
            _ => Self::Other,
        }
    }
}

/// Detected layout region on an OCR page in image pixel coordinates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrLayoutRegion {
    pub kind: OcrRegionKind,
    pub label: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub score: f32,
    pub reading_order: usize,
    pub text: String,
}

/// Single cell in a reconstructed OCR table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrTableCell {
    pub text: String,
    pub row_span: usize,
    pub col_span: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// Reconstructed table emitted by `SLANet_plus` or geometric fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrTable {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub rows: Vec<Vec<OcrTableCell>>,
    pub html: String,
    pub markdown: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RawLayoutBox {
    pub label: String,
    pub kind: OcrRegionKind,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub score: f32,
    pub order_hint: Option<f32>,
}

#[derive(Debug, Clone)]
pub(crate) struct DecodedTableCell {
    pub row: usize,
    pub row_span: usize,
    pub col_span: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub text: String,
}

/// Parses a YAML list under `key:` from PaddleX `inference.yml`, preserving spaces inside quotes
/// and unicode whitespace (such as `\u{3000}`) that `.trim()` would destroy.
pub(crate) fn parse_paddlex_yaml_list(content: &str, key: &str) -> Vec<String> {
    let target = format!("{key}:");
    let mut in_list = false;
    let mut key_indent: usize = 0;
    let mut items = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let leading = line.len() - line.trim_start_matches(' ').len();
        let trimmed = line.trim_start_matches(' ');

        if !in_list {
            if trimmed == target || trimmed.starts_with(&format!("{target} ")) {
                in_list = true;
                key_indent = leading;
            }
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(after_dash) = trimmed.strip_prefix("- ") {
            items.push(unquote_yaml_scalar(after_dash));
        } else if leading <= key_indent {
            break;
        }
    }
    items
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        raw.to_string()
    }
}

/// Loads a dictionary from either PaddleX `inference.yml` (`character_dict:`) or plain `.txt`.
pub(crate) fn load_dict_auto(path: &Path) -> Result<Vec<String>, OcrError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| OcrError::Io(format!("Failed to read dict file {}: {e}", path.display())))?;
    let is_yaml = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("yml") || e.eq_ignore_ascii_case("yaml"))
        .unwrap_or(false);
    let keys = if is_yaml {
        parse_paddlex_yaml_list(&raw, "character_dict")
    } else {
        raw.lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };
    if keys.is_empty() {
        return Err(OcrError::ModelNotFound(format!(
            "Dictionary file {} is empty or missing character_dict",
            path.display()
        )));
    }
    Ok(keys)
}

pub(crate) fn find_layout_model(models_dir: &Path) -> Option<PathBuf> {
    LAYOUT_MODEL_CANDIDATES
        .iter()
        .map(|f| models_dir.join(f))
        .find(|p| p.is_file())
}

fn find_slanet_model(models_dir: &Path) -> Option<PathBuf> {
    SLANET_MODEL_CANDIDATES
        .iter()
        .map(|f| models_dir.join(f))
        .find(|p| p.is_file())
}

fn sidecar_yaml_path(model_path: &Path) -> PathBuf {
    model_path.with_extension("yml")
}

pub(crate) struct DocLayoutSession {
    session: Session,
    model_path: PathBuf,
    on_gpu: bool,
    labels: Vec<String>,
    input_size: u32,
}

impl DocLayoutSession {
    pub(crate) fn load_optional(
        env: &Environment,
        models_dir: &Path,
        want_gpu: bool,
        intra_threads: Option<usize>,
        layout_mode: OcrLayoutMode,
    ) -> Result<Option<Self>, OcrError> {
        if layout_mode == OcrLayoutMode::Geometric {
            return Ok(None);
        }
        let Some(model_path) = find_layout_model(models_dir) else {
            if layout_mode == OcrLayoutMode::Neural {
                return Err(OcrError::ModelNotFound(format!(
                    "OcrLayoutMode::Neural requested, but no PP-DocLayout*.onnx found in {}",
                    models_dir.display()
                )));
            }
            return Ok(None);
        };

        let yml_path = sidecar_yaml_path(&model_path);
        let mut labels = if yml_path.is_file() {
            std::fs::read_to_string(&yml_path)
                .map(|raw| parse_paddlex_yaml_list(&raw, "label_list"))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if labels.is_empty() {
            let name = model_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let defaults = if name.contains("plus") || name.contains("-l") || name.contains("-m") || name.contains("-s") {
                DOCLAYOUT_PLUS_L_LABELS
            } else {
                DOCLAYOUT_V234_LABELS
            };
            labels = defaults.iter().map(|s| s.to_string()).collect();
        }

        let (session, on_gpu, _) = build_session(env, &model_path, want_gpu, intra_threads)?;
        Ok(Some(Self {
            session,
            model_path,
            on_gpu,
            labels,
            input_size: LAYOUT_INPUT_SIZE,
        }))
    }

    pub(crate) fn detect(
        &mut self,
        env: &Environment,
        img: &RgbImage,
        intra_threads: Option<usize>,
    ) -> Result<Vec<RawLayoutBox>, OcrError> {
        match self.detect_inner(img) {
            Ok(boxes) => Ok(boxes),
            Err(_) if self.on_gpu => {
                let (cpu_sess, _, _) = build_session(env, &self.model_path, false, intra_threads)?;
                self.session = cpu_sess;
                self.on_gpu = false;
                self.detect_inner(img)
            }
            Err(e) => Err(e),
        }
    }

    fn detect_inner(&mut self, img: &RgbImage) -> Result<Vec<RawLayoutBox>, OcrError> {
        let orig_w = img.width();
        let orig_h = img.height();
        if orig_w == 0 || orig_h == 0 {
            return Ok(Vec::new());
        }

        let size = self.input_size;
        let resized = image::imageops::resize(img, size, size, FilterType::Triangle);
        let mut image_arr = Array4::<f32>::zeros((1, 3, size as usize, size as usize));
        for y in 0..size as usize {
            for x in 0..size as usize {
                let p = resized.get_pixel(x as u32, y as u32);
                image_arr[[0, 0, y, x]] = p[0] as f32 / 255.0;
                image_arr[[0, 1, y, x]] = p[1] as f32 / 255.0;
                image_arr[[0, 2, y, x]] = p[2] as f32 / 255.0;
            }
        }

        let input_names: Vec<String> = self
            .session
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();

        let im_shape = ndarray::Array2::from_shape_vec((1, 2), vec![size as f32, size as f32])
            .map_err(|e| OcrError::Inference(format!("Invalid im_shape tensor: {e}")))?;
        let scale_factor = ndarray::Array2::from_shape_vec(
            (1, 2),
            vec![size as f32 / orig_h as f32, size as f32 / orig_w as f32],
        )
        .map_err(|e| OcrError::Inference(format!("Invalid scale_factor tensor: {e}")))?;

        let mut named_inputs: Vec<(String, ort::session::SessionInputValue<'_>)> =
            Vec::with_capacity(input_names.len());
        for name in &input_names {
            if name == "im_shape" {
                let t = Tensor::from_array(im_shape.clone()).map_err(|e| {
                    OcrError::Inference(format!("Failed to create im_shape tensor: {e}"))
                })?;
                named_inputs.push((name.clone(), t.into()));
            } else if name == "scale_factor" {
                let t = Tensor::from_array(scale_factor.clone()).map_err(|e| {
                    OcrError::Inference(format!("Failed to create scale_factor tensor: {e}"))
                })?;
                named_inputs.push((name.clone(), t.into()));
            } else {
                let t = Tensor::from_array(image_arr.clone()).map_err(|e| {
                    OcrError::Inference(format!("Failed to create layout image tensor: {e}"))
                })?;
                named_inputs.push((name.clone(), t.into()));
            }
        }

        let outputs = self
            .session
            .run(named_inputs)
            .map_err(|e| OcrError::Inference(format!("PP-DocLayout inference failed: {e}")))?;

        let first = outputs
            .values()
            .next()
            .ok_or_else(|| OcrError::Inference("PP-DocLayout returned no outputs".to_string()))?;
        let (shape, data) = first
            .try_extract_tensor::<f32>()
            .map_err(|e| OcrError::Inference(format!("Failed to extract layout boxes: {e}")))?;
        let dims: &[i64] = shape;
        if dims.len() != 2 || dims[1] < 6 {
            return Err(OcrError::Inference(format!(
                "Unexpected PP-DocLayout boxes shape: {dims:?}"
            )));
        }

        let rows = dims[0].max(0) as usize;
        let cols = dims[1] as usize;
        let mut raw = Vec::new();
        for r in 0..rows {
            let off = r * cols;
            if off + cols > data.len() {
                break;
            }
            let row = &data[off..off + cols];
            let score = row[1];
            if !score.is_finite() || score < LAYOUT_SCORE_THRESH {
                continue;
            }
            let class_id = row[0].round() as isize;
            let label = if class_id >= 0 && (class_id as usize) < self.labels.len() {
                self.labels[class_id as usize].clone()
            } else {
                format!("cls_{class_id}")
            };
            let x0 = row[2].clamp(0.0, orig_w as f32);
            let y0 = row[3].clamp(0.0, orig_h as f32);
            let x1 = row[4].clamp(0.0, orig_w as f32);
            let y1 = row[5].clamp(0.0, orig_h as f32);
            if x1 - x0 < 4.0 || y1 - y0 < 4.0 {
                continue;
            }
            let order_hint = if cols >= 7 && row[6].is_finite() {
                Some(row[6])
            } else {
                None
            };
            raw.push(RawLayoutBox {
                kind: OcrRegionKind::from_label(&label),
                label,
                x0,
                y0,
                x1,
                y1,
                score,
                order_hint,
            });
        }

        Ok(nms_layout_boxes(raw))
    }
}

fn rect_iou(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> f32 {
    let ix0 = a.0.max(b.0);
    let iy0 = a.1.max(b.1);
    let ix1 = a.2.min(b.2);
    let iy1 = a.3.min(b.3);
    if ix1 <= ix0 || iy1 <= iy0 {
        return 0.0;
    }
    let inter = (ix1 - ix0) * (iy1 - iy0);
    let area_a = (a.2 - a.0).max(0.0) * (a.3 - a.1).max(0.0);
    let area_b = (b.2 - b.0).max(0.0) * (b.3 - b.1).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn nms_layout_boxes(mut boxes: Vec<RawLayoutBox>) -> Vec<RawLayoutBox> {
    boxes.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<RawLayoutBox> = Vec::with_capacity(boxes.len());
    for cand in boxes {
        let cb = (cand.x0, cand.y0, cand.x1, cand.y1);
        let suppressed = kept.iter().any(|k| {
            let iou = rect_iou((k.x0, k.y0, k.x1, k.y1), cb);
            if k.label == cand.label {
                iou > LAYOUT_NMS_IOU
            } else {
                iou > LAYOUT_CROSS_CLASS_NMS_IOU
            }
        });
        if !suppressed {
            kept.push(cand);
        }
    }
    kept
}

/// Builds the exact PaddleX `TableLabelDecode` vocabulary for `merge_no_span_structure: true`.
pub(crate) fn build_slanet_vocab(dict: &[String]) -> Vec<String> {
    let mut vocab = Vec::with_capacity(dict.len() + 2);
    vocab.push("sos".to_string());
    let mut has_merged_td = false;
    for tok in dict {
        if tok == "<td>" {
            continue;
        }
        if tok == "<td></td>" {
            has_merged_td = true;
        }
        vocab.push(tok.clone());
    }
    if !has_merged_td {
        vocab.push("<td></td>".to_string());
    }
    vocab.push("eos".to_string());
    vocab
}

pub(crate) struct TableStructureSession {
    session: Session,
    model_path: PathBuf,
    on_gpu: bool,
    vocab: Vec<String>,
}

impl TableStructureSession {
    pub(crate) fn load_optional(
        env: &Environment,
        models_dir: &Path,
        want_gpu: bool,
        intra_threads: Option<usize>,
    ) -> Result<Option<Self>, OcrError> {
        let Some(model_path) = find_slanet_model(models_dir) else {
            return Ok(None);
        };
        let yml_path = sidecar_yaml_path(&model_path);
        let txt_path = models_dir.join("table_structure_dict.txt");
        let raw_dict = if yml_path.is_file() {
            load_dict_auto(&yml_path).unwrap_or_default()
        } else if txt_path.is_file() {
            load_dict_auto(&txt_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let dict = if raw_dict.is_empty() {
            SLANET_DEFAULT_DICT.iter().map(|s| s.to_string()).collect()
        } else {
            raw_dict
        };
        let vocab = build_slanet_vocab(&dict);
        let (session, on_gpu, _) = build_session(env, &model_path, want_gpu, intra_threads)?;
        Ok(Some(Self {
            session,
            model_path,
            on_gpu,
            vocab,
        }))
    }

    pub(crate) fn recognize_table(
        &mut self,
        env: &Environment,
        crop: &RgbImage,
        offset_x: f32,
        offset_y: f32,
        intra_threads: Option<usize>,
    ) -> Result<(Vec<String>, Vec<[f32; 4]>), OcrError> {
        match self.recognize_inner(crop, offset_x, offset_y) {
            Ok(res) => Ok(res),
            Err(_) if self.on_gpu => {
                let (cpu_sess, _, _) = build_session(env, &self.model_path, false, intra_threads)?;
                self.session = cpu_sess;
                self.on_gpu = false;
                self.recognize_inner(crop, offset_x, offset_y)
            }
            Err(e) => Err(e),
        }
    }

    fn recognize_inner(
        &mut self,
        crop: &RgbImage,
        offset_x: f32,
        offset_y: f32,
    ) -> Result<(Vec<String>, Vec<[f32; 4]>), OcrError> {
        let cw = crop.width();
        let ch = crop.height();
        if cw < 8 || ch < 8 {
            return Ok((Vec::new(), Vec::new()));
        }

        let max_side = cw.max(ch) as f32;
        let scale = SLANET_MAX_LEN as f32 / max_side;
        let rw = ((cw as f32 * scale).round() as u32).clamp(1, SLANET_MAX_LEN);
        let rh = ((ch as f32 * scale).round() as u32).clamp(1, SLANET_MAX_LEN);
        let resized = image::imageops::resize(crop, rw, rh, FilterType::Triangle);

        let size = SLANET_MAX_LEN as usize;
        let mut input = Array4::<f32>::zeros((1, 3, size, size));
        for y in 0..rh as usize {
            for x in 0..rw as usize {
                let p = resized.get_pixel(x as u32, y as u32);
                let b = p[2] as f32 / 255.0;
                let g = p[1] as f32 / 255.0;
                let r = p[0] as f32 / 255.0;
                input[[0, 0, y, x]] = (b - IMAGENET_MEAN[0]) / IMAGENET_STD[0];
                input[[0, 1, y, x]] = (g - IMAGENET_MEAN[1]) / IMAGENET_STD[1];
                input[[0, 2, y, x]] = (r - IMAGENET_MEAN[2]) / IMAGENET_STD[2];
            }
        }

        let tensor = Tensor::from_array(input).map_err(|e| {
            OcrError::Inference(format!("Failed to create SLANet_plus input tensor: {e}"))
        })?;
        let outputs = self
            .session
            .run(ort::inputs![tensor])
            .map_err(|e| OcrError::Inference(format!("SLANet_plus inference failed: {e}")))?;

        let mut loc_data: Option<(usize, usize, Vec<f32>)> = None;
        let mut prob_data: Option<(usize, usize, Vec<f32>)> = None;
        for val in outputs.values() {
            let (shape, data) = val.try_extract_tensor::<f32>().map_err(|e| {
                OcrError::Inference(format!("Failed to extract SLANet_plus output: {e}"))
            })?;
            let dims: &[i64] = shape;
            if dims.len() == 3 && dims[0] >= 1 {
                let steps = dims[1].max(0) as usize;
                let last = dims[2].max(0) as usize;
                if last == 4 || last == 8 {
                    loc_data = Some((steps, last, data.to_vec()));
                } else if last > 8 {
                    prob_data = Some((steps, last, data.to_vec()));
                }
            }
        }

        let (loc_steps, loc_dim, locs) = loc_data
            .ok_or_else(|| OcrError::Inference("SLANet_plus missing loc_preds output".to_string()))?;
        let (prob_steps, vocab_size, probs) = prob_data.ok_or_else(|| {
            OcrError::Inference("SLANet_plus missing structure_probs output".to_string())
        })?;

        let steps = loc_steps.min(prob_steps);
        let mut tokens = Vec::with_capacity(steps);
        let mut boxes = Vec::with_capacity(steps);
        let coord_scale = max_side;

        for t in 0..steps {
            let row = &probs[t * vocab_size..(t + 1) * vocab_size];
            let mut best_id = 0usize;
            let mut best_val = f32::NEG_INFINITY;
            for (c, &v) in row.iter().enumerate() {
                if v > best_val {
                    best_val = v;
                    best_id = c;
                }
            }
            let tok = self
                .vocab
                .get(best_id)
                .map(String::as_str)
                .unwrap_or("");
            if tok == "eos" {
                break;
            }
            if tok.is_empty() || tok == "sos" {
                continue;
            }

            let lo = &locs[t * loc_dim..(t + 1) * loc_dim];
            let (bx0, by0, bx1, by1) = if loc_dim == 8 {
                let xs = [lo[0], lo[2], lo[4], lo[6]];
                let ys = [lo[1], lo[3], lo[5], lo[7]];
                (
                    xs.into_iter().fold(f32::INFINITY, f32::min),
                    ys.into_iter().fold(f32::INFINITY, f32::min),
                    xs.into_iter().fold(f32::NEG_INFINITY, f32::max),
                    ys.into_iter().fold(f32::NEG_INFINITY, f32::max),
                )
            } else {
                (lo[0], lo[1], lo[2], lo[3])
            };

            tokens.push(tok.to_string());
            boxes.push([
                offset_x + (bx0 * coord_scale).clamp(0.0, cw as f32),
                offset_y + (by0 * coord_scale).clamp(0.0, ch as f32),
                offset_x + (bx1 * coord_scale).clamp(0.0, cw as f32),
                offset_y + (by1 * coord_scale).clamp(0.0, ch as f32),
            ]);
        }

        Ok((tokens, boxes))
    }
}

fn parse_span_attr(token: &str, attr: &str) -> Option<usize> {
    let prefix = format!("{attr}=\"");
    let start = token.find(&prefix)? + prefix.len();
    let end = token[start..].find('"')? + start;
    token[start..end].parse::<usize>().ok().filter(|&n| n >= 1)
}

/// Decodes `SLANet_plus` HTML structure tokens and per-token boxes into cell records,
/// attaches OCR text boxes, and produces structured `OcrTable` (rows, HTML, Markdown).
pub(crate) fn decode_slanet_table(
    region_box: [f32; 4],
    tokens: &[String],
    token_boxes: &[[f32; 4]],
    table_ocr_boxes: &[TextBox],
) -> OcrTable {
    let mut cells: Vec<DecodedTableCell> = Vec::new();
    let mut current_row: usize = 0;
    let mut seen_tr = false;
    let mut in_open_td = false;
    let mut pending_col_span = 1usize;
    let mut pending_row_span = 1usize;
    let mut pending_box = [0.0_f32; 4];

    for (idx, tok) in tokens.iter().enumerate() {
        let bx = token_boxes.get(idx).copied().unwrap_or(region_box);
        match tok.as_str() {
            "<tr>" => {
                if seen_tr {
                    current_row += 1;
                }
                seen_tr = true;
                in_open_td = false;
            }
            "<td></td>" => {
                cells.push(DecodedTableCell {
                    row: current_row,
                    row_span: 1,
                    col_span: 1,
                    x0: bx[0],
                    y0: bx[1],
                    x1: bx[2],
                    y1: bx[3],
                    text: String::new(),
                });
            }
            "<td" => {
                in_open_td = true;
                pending_col_span = 1;
                pending_row_span = 1;
                pending_box = bx;
            }
            ">" if in_open_td => {
                cells.push(DecodedTableCell {
                    row: current_row,
                    row_span: pending_row_span,
                    col_span: pending_col_span,
                    x0: pending_box[0],
                    y0: pending_box[1],
                    x1: pending_box[2],
                    y1: pending_box[3],
                    text: String::new(),
                });
                in_open_td = false;
            }
            other if in_open_td => {
                if let Some(cs) = parse_span_attr(other, "colspan") {
                    pending_col_span = cs;
                }
                if let Some(rs) = parse_span_attr(other, "rowspan") {
                    pending_row_span = rs;
                }
            }
            _ => {}
        }
    }

    if cells.is_empty() {
        return build_geometric_table(region_box, table_ocr_boxes);
    }

    // Assign each OCR box to the best-overlapping cell (fallback to nearest cell center).
    let mut cell_buckets: Vec<Vec<&TextBox>> = vec![Vec::new(); cells.len()];
    for tb in table_ocr_boxes {
        let tb_area = ((tb.x1 - tb.x0).max(1.0)) * ((tb.y1 - tb.y0).max(1.0));
        let mut best_idx = None;
        let mut best_overlap = 0.0_f32;
        for (ci, cell) in cells.iter().enumerate() {
            let ix0 = tb.x0.max(cell.x0);
            let iy0 = tb.y0.max(cell.y0);
            let ix1 = tb.x1.min(cell.x1);
            let iy1 = tb.y1.min(cell.y1);
            if ix1 > ix0 && iy1 > iy0 {
                let ratio = ((ix1 - ix0) * (iy1 - iy0)) / tb_area;
                if ratio > best_overlap {
                    best_overlap = ratio;
                    best_idx = Some(ci);
                }
            }
        }
        let target = if let Some(idx) = best_idx {
            if best_overlap >= 0.20 {
                Some(idx)
            } else {
                nearest_cell_index(&cells, tb)
            }
        } else {
            nearest_cell_index(&cells, tb)
        };
        if let Some(ci) = target {
            cell_buckets[ci].push(tb);
        }
    }

    for (ci, mut bucket) in cell_buckets.into_iter().enumerate() {
        bucket.sort_by(|a, b| a.y0.total_cmp(&b.y0).then_with(|| a.x0.total_cmp(&b.x0)));
        cells[ci].text = bucket
            .iter()
            .map(|b| b.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }

    let row_count = cells.iter().map(|c| c.row).max().unwrap_or(0) + 1;
    let mut rows: Vec<Vec<OcrTableCell>> = vec![Vec::new(); row_count];
    for c in cells {
        rows[c.row].push(OcrTableCell {
            text: c.text,
            row_span: c.row_span,
            col_span: c.col_span,
            x0: c.x0,
            y0: c.y0,
            x1: c.x1,
            y1: c.y1,
        });
    }
    rows.retain(|r| !r.is_empty());

    let (html, markdown) = render_table_html_and_markdown(&rows);
    OcrTable {
        x0: region_box[0],
        y0: region_box[1],
        x1: region_box[2],
        y1: region_box[3],
        rows,
        html,
        markdown,
    }
}

fn nearest_cell_index(cells: &[DecodedTableCell], tb: &TextBox) -> Option<usize> {
    let cx = 0.5 * (tb.x0 + tb.x1);
    let cy = 0.5 * (tb.y0 + tb.y1);
    cells
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let rect_dist = |c: &DecodedTableCell| {
                let dx = if cx < c.x0 {
                    c.x0 - cx
                } else if cx > c.x1 {
                    cx - c.x1
                } else {
                    0.0
                };
                let dy = if cy < c.y0 {
                    c.y0 - cy
                } else if cy > c.y1 {
                    cy - c.y1
                } else {
                    0.0
                };
                // Heavily penalize jumping across table rows when a cell sits in the same band.
                let weighted = dx * dx + (dy * 4.0).powi(2);
                let center_d2 =
                    (0.5 * (c.x0 + c.x1) - cx).powi(2) + (0.5 * (c.y0 + c.y1) - cy).powi(2);
                (weighted, center_d2)
            };
            let (wa, ca) = rect_dist(a);
            let (wb, cb) = rect_dist(b);
            wa.total_cmp(&wb).then_with(|| ca.total_cmp(&cb))
        })
        .map(|(i, _)| i)
}

/// Pure-Rust geometric fallback table builder when `SLANet_plus` is unavailable or yields no cells.
pub(crate) fn build_geometric_table(region_box: [f32; 4], boxes: &[TextBox]) -> OcrTable {
    if boxes.is_empty() {
        return OcrTable {
            x0: region_box[0],
            y0: region_box[1],
            x1: region_box[2],
            y1: region_box[3],
            rows: Vec::new(),
            html: "<table></table>".to_string(),
            markdown: String::new(),
        };
    }

    let mut sorted = boxes.to_vec();
    sorted.sort_by(|a, b| a.y0.total_cmp(&b.y0).then_with(|| a.x0.total_cmp(&b.x0)));

    let mut row_groups: Vec<Vec<TextBox>> = Vec::new();
    for tb in sorted {
        let cy = 0.5 * (tb.y0 + tb.y1);
        let bh = (tb.y1 - tb.y0).max(1.0);
        if let Some(last) = row_groups.last_mut() {
            let rcy = last.iter().map(|b| 0.5 * (b.y0 + b.y1)).sum::<f32>() / last.len() as f32;
            let rh = last.iter().map(|b| (b.y1 - b.y0).max(1.0)).sum::<f32>() / last.len() as f32;
            if (cy - rcy).abs() <= bh.max(rh) * 0.55 {
                last.push(tb);
                continue;
            }
        }
        row_groups.push(vec![tb]);
    }

    let mut heights: Vec<f32> = boxes.iter().map(|b| (b.y1 - b.y0).max(1.0)).collect();
    heights.sort_by(|a, b| a.total_cmp(b));
    let median_h = heights[heights.len() / 2];

    // Cluster left-edge x0 positions across all rows to infer columns cleanly for borderless tables.
    let mut xs: Vec<f32> = boxes.iter().map(|b| b.x0).collect();
    xs.sort_by(|a, b| a.total_cmp(b));
    let col_tol = (median_h * 1.8).max(28.0);
    let mut col_anchors: Vec<f32> = Vec::new();
    for x in xs {
        if let Some(last) = col_anchors.last_mut() {
            if (x - *last).abs() <= col_tol {
                *last = 0.5 * (*last + x);
                continue;
            }
        }
        col_anchors.push(x);
    }

    let num_cols = col_anchors.len().max(1);
    let mut rows: Vec<Vec<OcrTableCell>> = Vec::with_capacity(row_groups.len());
    for mut rg in row_groups {
        rg.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut cells: Vec<Vec<TextBox>> = vec![Vec::new(); num_cols];
        for tb in rg {
            let ci = col_anchors
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| (**a - tb.x0).abs().total_cmp(&(**b - tb.x0).abs()))
                .map(|(i, _)| i)
                .unwrap_or(0);
            cells[ci].push(tb);
        }
        let row_cells = cells
            .into_iter()
            .map(|bucket| {
                let text = bucket
                    .iter()
                    .map(|b| b.text.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let (x0, y0, x1, y1) = if bucket.is_empty() {
                    (0.0, 0.0, 0.0, 0.0)
                } else {
                    (
                        bucket.iter().map(|b| b.x0).fold(f32::INFINITY, f32::min),
                        bucket.iter().map(|b| b.y0).fold(f32::INFINITY, f32::min),
                        bucket.iter().map(|b| b.x1).fold(f32::NEG_INFINITY, f32::max),
                        bucket.iter().map(|b| b.y1).fold(f32::NEG_INFINITY, f32::max),
                    )
                };
                OcrTableCell {
                    text,
                    row_span: 1,
                    col_span: 1,
                    x0,
                    y0,
                    x1,
                    y1,
                }
            })
            .collect();
        rows.push(row_cells);
    }

    let (html, markdown) = render_table_html_and_markdown(&rows);
    OcrTable {
        x0: region_box[0],
        y0: region_box[1],
        x1: region_box[2],
        y1: region_box[3],
        rows,
        html,
        markdown,
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render_table_html_and_markdown(rows: &[Vec<OcrTableCell>]) -> (String, String) {
    let mut html = String::from("<table>");
    for row in rows {
        html.push_str("<tr>");
        for cell in row {
            html.push_str("<td");
            if cell.col_span > 1 {
                html.push_str(&format!(" colspan=\"{}\"", cell.col_span));
            }
            if cell.row_span > 1 {
                html.push_str(&format!(" rowspan=\"{}\"", cell.row_span));
            }
            html.push('>');
            html.push_str(&escape_html(&cell.text));
            html.push_str("</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");

    let mut md_lines = Vec::with_capacity(rows.len() + 1);
    let max_cols = rows
        .iter()
        .map(|r| r.iter().map(|c| c.col_span.max(1)).sum::<usize>())
        .max()
        .unwrap_or(0);
    if max_cols > 0 {
        // Expand spans into an occupancy grid so Markdown columns stay aligned.
        let mut grid: Vec<Vec<Option<String>>> = vec![vec![None; max_cols]; rows.len()];
        for (ri, row) in rows.iter().enumerate() {
            let mut ci = 0usize;
            for cell in row {
                while ci < max_cols && grid[ri][ci].is_some() {
                    ci += 1;
                }
                let cs = cell.col_span.max(1);
                let rs = cell.row_span.max(1);
                let escaped = cell.text.replace('|', "\\|").replace('\n', " ");
                for dr in 0..rs {
                    if ri + dr >= rows.len() {
                        break;
                    }
                    for dc in 0..cs {
                        if ci + dc >= max_cols {
                            break;
                        }
                        grid[ri + dr][ci + dc] = Some(if dr == 0 && dc == 0 {
                            escaped.clone()
                        } else {
                            String::new()
                        });
                    }
                }
                ci += cs;
            }
        }
        for (ri, row) in grid.iter().enumerate() {
            let line = row
                .iter()
                .map(|c| c.as_deref().unwrap_or(""))
                .collect::<Vec<_>>()
                .join(" | ");
            md_lines.push(format!("| {line} |"));
            if ri == 0 {
                let sep = vec!["---"; max_cols].join(" | ");
                md_lines.push(format!("| {sep} |"));
            }
        }
    }

    (html, md_lines.join("\n"))
}

pub(crate) fn sort_raw_layout_boxes(mut boxes: Vec<RawLayoutBox>) -> Vec<RawLayoutBox> {
    if boxes.len() <= 1 {
        return boxes;
    }
    let all_ordered = boxes.iter().all(|b| b.order_hint.is_some());
    if all_ordered {
        boxes.sort_by(|a, b| {
            a.order_hint
                .unwrap_or(f32::INFINITY)
                .total_cmp(&b.order_hint.unwrap_or(f32::INFINITY))
                .then_with(|| a.y0.total_cmp(&b.y0))
                .then_with(|| a.x0.total_cmp(&b.x0))
        });
        return boxes;
    }

    // Fallback reading order: headers -> body (column-aware) -> footers.
    boxes.sort_by(|a, b| {
        let rank = |k: OcrRegionKind| match k {
            OcrRegionKind::Header => 0u8,
            OcrRegionKind::Footer => 2u8,
            _ => 1u8,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.y0.total_cmp(&b.y0))
            .then_with(|| a.x0.total_cmp(&b.x0))
    });
    boxes
}

pub(crate) fn format_region_boxes_lines(boxes: &[TextBox]) -> (Vec<TextBox>, String) {
    if boxes.is_empty() {
        return (Vec::new(), String::new());
    }
    let mut sorted = boxes.to_vec();
    sorted.sort_by(|a, b| a.y0.total_cmp(&b.y0).then_with(|| a.x0.total_cmp(&b.x0)));
    let mut rows: Vec<Vec<TextBox>> = Vec::new();
    for tb in sorted {
        let cy = 0.5 * (tb.y0 + tb.y1);
        let bh = (tb.y1 - tb.y0).max(1.0);
        if let Some(last) = rows.last_mut() {
            let rcy = last.iter().map(|b| 0.5 * (b.y0 + b.y1)).sum::<f32>() / last.len() as f32;
            let rh = last.iter().map(|b| (b.y1 - b.y0).max(1.0)).sum::<f32>() / last.len() as f32;
            if (cy - rcy).abs() <= bh.max(rh) * 0.55 {
                last.push(tb);
                continue;
            }
        }
        rows.push(vec![tb]);
    }
    let mut ordered = Vec::new();
    let mut lines = Vec::new();
    for mut row in rows {
        row.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let line = row
            .iter()
            .map(|b| b.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !line.is_empty() {
            lines.push(line);
        }
        ordered.extend(row);
    }
    (ordered, lines.join("\n"))
}

/// Assigns OCR boxes into neural layout regions, extracts tables (via `SLANet_plus` when available
/// or geometric fallback), preserves unassigned OCR boxes so zero text is dropped, and builds
/// ordered text + structured regions/tables.
pub(crate) fn apply_neural_layout_to_page(
    page_img: Option<&RgbImage>,
    raw_regions: Vec<RawLayoutBox>,
    ocr_boxes: Vec<TextBox>,
    mut table_sess: Option<&mut TableStructureSession>,
    env: Option<&Environment>,
    intra_threads: Option<usize>,
) -> (Vec<OcrLayoutRegion>, Vec<OcrTable>, Vec<TextBox>, String) {
    let ordered_raw = sort_raw_layout_boxes(raw_regions);
    let mut assigned_buckets: Vec<Vec<TextBox>> = vec![Vec::new(); ordered_raw.len()];
    let mut unassigned: Vec<TextBox> = Vec::new();

    for tb in ocr_boxes {
        let tb_area = ((tb.x1 - tb.x0).max(1.0)) * ((tb.y1 - tb.y0).max(1.0));
        let mut best_ri = None;
        let mut best_ratio = 0.0_f32;
        for (ri, reg) in ordered_raw.iter().enumerate() {
            if matches!(reg.kind, OcrRegionKind::Figure) {
                continue;
            }
            let ix0 = tb.x0.max(reg.x0);
            let iy0 = tb.y0.max(reg.y0);
            let ix1 = tb.x1.min(reg.x1);
            let iy1 = tb.y1.min(reg.y1);
            if ix1 > ix0 && iy1 > iy0 {
                let ratio = ((ix1 - ix0) * (iy1 - iy0)) / tb_area;
                if ratio > best_ratio {
                    best_ratio = ratio;
                    best_ri = Some(ri);
                }
            }
        }
        if let Some(ri) = best_ri.filter(|_| best_ratio >= 0.35) {
            assigned_buckets[ri].push(tb);
        } else {
            unassigned.push(tb);
        }
    }

    let mut out_regions = Vec::with_capacity(ordered_raw.len());
    let mut out_tables = Vec::new();
    let mut ordered_boxes = Vec::new();
    let mut blocks = Vec::new();

    for (ri, (reg, bucket)) in ordered_raw.into_iter().zip(assigned_buckets).enumerate() {
        let rbox = [reg.x0, reg.y0, reg.x1, reg.y1];
        let region_text = if reg.kind == OcrRegionKind::Table {
            let table = if let (Some(ts), Some(img), Some(e)) =
                (table_sess.as_deref_mut(), page_img, env)
            {
                let x0 = (reg.x0.floor().max(0.0) as u32).min(img.width().saturating_sub(1));
                let y0 = (reg.y0.floor().max(0.0) as u32).min(img.height().saturating_sub(1));
                let cw = (reg.x1.ceil().min(img.width() as f32) as u32)
                    .saturating_sub(x0)
                    .max(1);
                let ch = (reg.y1.ceil().min(img.height() as f32) as u32)
                    .saturating_sub(y0)
                    .max(1);
                let crop = image::GenericImageView::view(img, x0, y0, cw, ch).to_image();
                match ts.recognize_table(e, &crop, x0 as f32, y0 as f32, intra_threads) {
                    Ok((toks, tboxes)) if !toks.is_empty() => {
                        decode_slanet_table(rbox, &toks, &tboxes, &bucket)
                    }
                    _ => build_geometric_table(rbox, &bucket),
                }
            } else {
                build_geometric_table(rbox, &bucket)
            };
            let text = table.markdown.clone();
            ordered_boxes.extend(bucket);
            out_tables.push(table);
            text
        } else {
            let (b_ordered, text) = format_region_boxes_lines(&bucket);
            ordered_boxes.extend(b_ordered);
            text
        };

        if !region_text.trim().is_empty() {
            blocks.push(region_text.clone());
        }
        out_regions.push(OcrLayoutRegion {
            kind: reg.kind,
            label: reg.label,
            x0: reg.x0,
            y0: reg.y0,
            x1: reg.x1,
            y1: reg.y1,
            score: reg.score,
            reading_order: ri,
            text: region_text,
        });
    }

    if !unassigned.is_empty() {
        let first_reg_y0 = out_regions
            .iter()
            .filter(|r| !r.text.trim().is_empty())
            .map(|r| r.y0)
            .fold(f32::INFINITY, f32::min);
        let (above, below): (Vec<TextBox>, Vec<TextBox>) = unassigned
            .into_iter()
            .partition(|b| 0.5 * (b.y0 + b.y1) < first_reg_y0);
        if !above.is_empty() {
            let (top_boxes, top_text) = format_region_boxes_lines(&above);
            if !top_text.trim().is_empty() {
                blocks.insert(0, top_text);
            }
            let mut merged = top_boxes;
            merged.extend(ordered_boxes);
            ordered_boxes = merged;
        }
        if !below.is_empty() {
            let (extra_boxes, extra_text) = format_region_boxes_lines(&below);
            if !extra_text.trim().is_empty() {
                blocks.push(extra_text);
            }
            ordered_boxes.extend(extra_boxes);
        }
    }

    (out_regions, out_tables, ordered_boxes, blocks.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(x0: f32, y0: f32, x1: f32, y1: f32, text: &str) -> TextBox {
        TextBox {
            x0,
            y0,
            x1,
            y1,
            text: text.to_string(),
            confidence: 0.96,
        }
    }

    #[test]
    fn test_parse_paddlex_yaml_character_dict_and_labels() {
        let yml = "\
PostProcess:
  name: CTCLabelDecode
  character_dict:
  - '!'
  - ''''
  - ' '
  - ' colspan=\"2\"'
  - \u{3000}
  - a
label_list:
- doc_title
- table
- footer
";
        let dict = parse_paddlex_yaml_list(yml, "character_dict");
        assert_eq!(dict, vec!["!", "'", " ", " colspan=\"2\"", "\u{3000}", "a"]);
        let labels = parse_paddlex_yaml_list(yml, "label_list");
        assert_eq!(labels, vec!["doc_title", "table", "footer"]);

        let slanet_vocab = build_slanet_vocab(
            &SLANET_DEFAULT_DICT
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        );
        assert_eq!(slanet_vocab.len(), 50);
        assert_eq!(slanet_vocab[0], "sos");
        assert_eq!(slanet_vocab[3], "<tbody>");
        assert_eq!(slanet_vocab[5], "<tr>");
        assert_eq!(slanet_vocab[6], "</tr>");
        assert_eq!(slanet_vocab[48], "<td></td>");
        assert_eq!(slanet_vocab[49], "eos");
    }

    #[test]
    fn test_slanet_html_decode_with_colspan_rowspan_and_markdown() {
        let tokens: Vec<String> = vec![
            "<tbody>",
            "<tr>",
            "<td",
            " colspan=\"2\"",
            ">",
            "<td></td>",
            "</tr>",
            "<tr>",
            "<td",
            " rowspan=\"2\"",
            ">",
            "<td></td>",
            "<td></td>",
            "</tr>",
            "<tr>",
            "<td></td>",
            "<td></td>",
            "</tr>",
            "</tbody>",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let tboxes = vec![
            [0.0; 4],
            [0.0; 4],
            [0.0, 0.0, 200.0, 40.0], // colspan=2 header
            [0.0, 0.0, 200.0, 40.0],
            [0.0, 0.0, 200.0, 40.0],
            [200.0, 0.0, 300.0, 40.0], // col 3 header
            [0.0; 4],
            [0.0; 4],
            [0.0, 40.0, 100.0, 120.0], // rowspan=2 cell
            [0.0, 40.0, 100.0, 120.0],
            [0.0, 40.0, 100.0, 120.0],
            [100.0, 40.0, 200.0, 80.0],
            [200.0, 40.0, 300.0, 80.0],
            [0.0; 4],
            [0.0; 4],
            [100.0, 80.0, 200.0, 120.0],
            [200.0, 80.0, 300.0, 120.0],
            [0.0; 4],
            [0.0; 4],
        ];

        let ocr_boxes = vec![
            mk_box(20.0, 10.0, 160.0, 30.0, "Group A & B"),
            mk_box(215.0, 10.0, 285.0, 30.0, "Total"),
            mk_box(15.0, 65.0, 85.0, 88.0, "RowGrp"),
            mk_box(115.0, 50.0, 185.0, 70.0, "X1"),
            mk_box(215.0, 50.0, 285.0, 70.0, "10"),
            mk_box(115.0, 90.0, 185.0, 110.0, "X2"),
            mk_box(215.0, 90.0, 285.0, 110.0, "20"),
        ];

        let tbl = decode_slanet_table([0.0, 0.0, 300.0, 120.0], &tokens, &tboxes, &ocr_boxes);
        assert_eq!(tbl.rows.len(), 3);
        assert_eq!(tbl.rows[0][0].col_span, 2);
        assert_eq!(tbl.rows[1][0].row_span, 2);
        assert!(tbl.html.contains("<td colspan=\"2\">Group A &amp; B</td>"), "{}", tbl.html);
        assert!(tbl.html.contains("<td rowspan=\"2\">RowGrp</td>"), "{}", tbl.html);
        assert!(tbl.markdown.contains("| Group A & B |  | Total |"), "{}", tbl.markdown);
        assert!(tbl.markdown.contains("|  | X2 | 20 |"), "{}", tbl.markdown);
    }

    #[test]
    fn test_neural_layout_reading_order_two_column_and_table_region() {
        let raw_regions = vec![
            RawLayoutBox {
                label: "footer".into(),
                kind: OcrRegionKind::Footer,
                x0: 40.0,
                y0: 700.0,
                x1: 600.0,
                y1: 740.0,
                score: 0.9,
                order_hint: Some(50.0),
            },
            RawLayoutBox {
                label: "text".into(),
                kind: OcrRegionKind::Text,
                x0: 340.0,
                y0: 120.0,
                x1: 600.0,
                y1: 300.0,
                score: 0.88,
                order_hint: Some(20.0),
            },
            RawLayoutBox {
                label: "doc_title".into(),
                kind: OcrRegionKind::Title,
                x0: 40.0,
                y0: 20.0,
                x1: 600.0,
                y1: 80.0,
                score: 0.95,
                order_hint: Some(1.0),
            },
            RawLayoutBox {
                label: "text".into(),
                kind: OcrRegionKind::Text,
                x0: 40.0,
                y0: 120.0,
                x1: 300.0,
                y1: 300.0,
                score: 0.91,
                order_hint: Some(10.0),
            },
            RawLayoutBox {
                label: "table".into(),
                kind: OcrRegionKind::Table,
                x0: 40.0,
                y0: 340.0,
                x1: 600.0,
                y1: 520.0,
                score: 0.94,
                order_hint: Some(30.0),
            },
        ];

        let ocr_boxes = vec![
            mk_box(50.0, 30.0, 260.0, 60.0, "SPANNING TITLE"),
            mk_box(50.0, 140.0, 200.0, 160.0, "COL1 LINE1"),
            mk_box(360.0, 140.0, 520.0, 160.0, "COL2 LINE1"),
            mk_box(50.0, 360.0, 140.0, 380.0, "Item"),
            mk_box(320.0, 360.0, 410.0, 380.0, "Price"),
            mk_box(50.0, 410.0, 140.0, 430.0, "Book"),
            mk_box(320.0, 410.0, 410.0, 430.0, "15.00"),
            mk_box(50.0, 710.0, 180.0, 730.0, "Page 1"),
            mk_box(50.0, 600.0, 220.0, 620.0, "ORPHAN NOTE"),
        ];

        let (regions, tables, ordered, text) =
            apply_neural_layout_to_page(None, raw_regions, ocr_boxes, None, None, None);
        assert_eq!(regions.len(), 5);
        assert_eq!(tables.len(), 1);
        assert_eq!(ordered.len(), 9, "must not drop unassigned OCR boxes");

        let pos_title = text.find("SPANNING TITLE").unwrap();
        let pos_c1 = text.find("COL1 LINE1").unwrap();
        let pos_c2 = text.find("COL2 LINE1").unwrap();
        let pos_tbl = text.find("| Item | Price |").unwrap();
        let pos_footer = text.find("Page 1").unwrap();
        let pos_orphan = text.find("ORPHAN NOTE").unwrap();
        assert!(pos_title < pos_c1 && pos_c1 < pos_c2 && pos_c2 < pos_tbl && pos_tbl < pos_footer);
        assert!(pos_orphan > 0);
    }

    #[test]
    fn test_geometric_table_fallback_borderless() {
        let boxes = vec![
            mk_box(40.0, 40.0, 160.0, 60.0, "Area"),
            mk_box(240.0, 40.0, 330.0, 60.0, "Count"),
            mk_box(420.0, 40.0, 500.0, 60.0, "Unit"),
            mk_box(600.0, 40.0, 690.0, 60.0, "Total"),
            mk_box(40.0, 85.0, 190.0, 105.0, "ICU"),
            mk_box(240.0, 85.0, 290.0, 105.0, "12"),
            mk_box(420.0, 85.0, 490.0, 105.0, "400"),
            mk_box(600.0, 85.0, 690.0, 105.0, "4800"),
        ];
        let tbl = build_geometric_table([30.0, 30.0, 720.0, 120.0], &boxes);
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0].len(), 4);
        assert!(tbl.markdown.contains("| Area | Count | Unit | Total |"));
        assert!(tbl.markdown.contains("| ICU | 12 | 400 | 4800 |"));
    }

    #[test]
    fn test_slanet_nearest_cell_prefers_same_row_wide_cell_over_upper_narrow_cell() {
        let tokens = vec![
            "<tr>".into(),
            "<td></td>".into(),
            "</tr>".into(),
            "<tr>".into(),
            "<td></td>".into(),
            "</tr>".into(),
        ];
        let boxes = vec![
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 100.0, 40.0],   // row 0: narrow upper-left cell
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 50.0, 600.0, 90.0],  // row 1: wide lower summary cell
            [0.0, 0.0, 0.0, 0.0],
        ];
        let ocr_boxes = vec![
            mk_box(5.0, 10.0, 95.0, 30.0, "CS / RO: Dýchání"),
            mk_box(10.0, 60.0, 450.0, 80.0, "SUMMARY"),
            mk_box(10.0, 92.0, 90.0, 108.0, "+2,935 cc"),
        ];
        let tbl = decode_slanet_table([0.0, 0.0, 600.0, 120.0], &tokens, &boxes, &ocr_boxes);
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0][0].text, "CS / RO: Dýchání");
        assert!(
            tbl.rows[1][0].text.contains("SUMMARY") && tbl.rows[1][0].text.contains("+2,935 cc"),
            "expected +2,935 cc in row 1, got row0={:?}, row1={:?}",
            tbl.rows[0][0].text,
            tbl.rows[1][0].text
        );
    }

    #[test]
    fn test_layout_mode_from_str() {
        assert_eq!(OcrLayoutMode::from_str("auto"), Ok(OcrLayoutMode::Auto));
        assert_eq!(
            OcrLayoutMode::from_str("XY-Cut"),
            Ok(OcrLayoutMode::Geometric)
        );
        assert_eq!(
            OcrLayoutMode::from_str("doclayout"),
            Ok(OcrLayoutMode::Neural)
        );
        assert!(matches!(
            OcrLayoutMode::from_str("magic"),
            Err(OcrError::InvalidArgument(_))
        ));
    }
}
