#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use image::imageops::FilterType;
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
use image::{DynamicImage, ImageFormat};
use image::{GenericImageView, RgbImage};
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use ndarray::Array4;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
#[cfg(feature = "pdf")]
use pdfium_render::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::OcrError;
use crate::hardware::detect_hardware;
use crate::layout_neural::{
    apply_neural_layout_to_page, load_dict_auto, DocLayoutSession, OcrLayoutMode, OcrLayoutRegion,
    OcrTable, TableStructureSession,
};
pub use crate::platform::GpuMode;
use crate::platform::try_build_gpu_session;

const DET_MODEL_FILE: &str = "ch_PP-OCRv5_mobile_det.onnx";
const CLS_MODEL_FILE: &str = "ch_ppocr_mobile_v2.0_cls_infer.onnx";

const REC_LATIN_FILE: &str = "latin_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_LATIN_FILE: &str = "ppocrv5_latin_dict.txt";

const REC_MULTI_FILE: &str = "ch_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_MULTI_FILE: &str = "ppocrv5_dict.txt";

const REC_CYRILLIC_FILE: &str = "eslav_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_CYRILLIC_FILE: &str = "ppocrv5_eslav_dict.txt";

const REC_KOREAN_FILE: &str = "korean_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_KOREAN_FILE: &str = "ppocrv5_korean_dict.txt";

const REC_ARABIC_FILE: &str = "arabic_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_ARABIC_FILE: &str = "ppocrv5_arabic_dict.txt";

const REC_DEVANAGARI_FILE: &str = "devanagari_PP-OCRv5_rec_mobile_infer.onnx";
const KEYS_DEVANAGARI_FILE: &str = "ppocrv5_devanagari_dict.txt";

const DET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const DET_STD: [f32; 3] = [0.229, 0.224, 0.225];
const DET_THRESH: f32 = 0.30;
const DET_BOX_THRESH: f32 = 0.45;
const DET_UNCLIP_RATIO: f32 = 1.5;

const CLS_THRESH: f32 = 0.90;
const REC_DEFAULT_HEIGHT: u32 = 48;
const REC_MIN_WIDTH: u32 = 32;
const REC_MAX_WIDTH: u32 = 2048;
const REC_CONF_THRESH: f32 = 0.35;

/// Model generation selector for `ralvah-ocr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OcrModelVersion {
    /// Prefer unified PP-OCRv6 for `Auto` language mode when installed; keep PP-OCRv5 for explicit v5 packs.
    #[default]
    Auto,
    /// Require PP-OCRv5 models.
    V5,
    /// Require unified multilingual PP-OCRv6 models (`small`, `medium`, or `tiny`).
    V6,
}

impl FromStr for OcrModelVersion {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "v5" | "ppocrv5" | "pp-ocrv5" => Ok(Self::V5),
            "v6" | "ppocrv6" | "pp-ocrv6" => Ok(Self::V6),
            other => Err(OcrError::InvalidArgument(format!(
                "Invalid OCR model version '{other}': expected 'auto', 'v5', or 'v6'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DetParams {
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
}

impl DetParams {
    const V5: Self = Self {
        thresh: DET_THRESH,
        box_thresh: DET_BOX_THRESH,
        unclip_ratio: DET_UNCLIP_RATIO,
    };
}

struct V6ModelSpec {
    tier: &'static str,
    det_file: &'static str,
    rec_file: &'static str,
    dict_files: &'static [&'static str],
    det_params: DetParams,
}

const V6_MODEL_SPECS: &[V6ModelSpec] = &[
    V6ModelSpec {
        tier: "small",
        det_file: "PP-OCRv6_small_det.onnx",
        rec_file: "PP-OCRv6_small_rec.onnx",
        dict_files: &[
            "PP-OCRv6_small_rec.yml",
            "ppocrv6_small_dict.txt",
            "ppocrv6_dict.txt",
        ],
        det_params: DetParams {
            thresh: 0.20,
            box_thresh: 0.45,
            unclip_ratio: 1.4,
        },
    },
    V6ModelSpec {
        tier: "medium",
        det_file: "PP-OCRv6_medium_det.onnx",
        rec_file: "PP-OCRv6_medium_rec.onnx",
        dict_files: &[
            "PP-OCRv6_medium_rec.yml",
            "ppocrv6_medium_dict.txt",
            "ppocrv6_dict.txt",
        ],
        det_params: DetParams {
            thresh: 0.20,
            box_thresh: 0.45,
            unclip_ratio: 1.4,
        },
    },
    V6ModelSpec {
        tier: "tiny",
        det_file: "PP-OCRv6_tiny_det.onnx",
        rec_file: "PP-OCRv6_tiny_rec.onnx",
        dict_files: &[
            "PP-OCRv6_tiny_rec.yml",
            "ppocrv6_tiny_dict.txt",
            "ppocrv6_dict.txt",
        ],
        det_params: DetParams {
            thresh: 0.20,
            box_thresh: 0.40,
            unclip_ratio: 1.4,
        },
    },
];

fn find_v6_models(models_dir: &Path) -> Option<(&'static V6ModelSpec, PathBuf)> {
    for spec in V6_MODEL_SPECS {
        if models_dir.join(spec.det_file).is_file() && models_dir.join(spec.rec_file).is_file() {
            for dict_file in spec.dict_files {
                let p = models_dir.join(dict_file);
                if p.is_file() {
                    return Some((spec, p));
                }
            }
        }
    }
    None
}

fn has_v5_models(models_dir: &Path) -> bool {
    let has_det = models_dir.join(DET_MODEL_FILE).is_file();
    let has_any_rec = (models_dir.join(REC_LATIN_FILE).is_file()
        && models_dir.join(KEYS_LATIN_FILE).is_file())
        || (models_dir.join(REC_MULTI_FILE).is_file() && models_dir.join(KEYS_MULTI_FILE).is_file())
        || (models_dir.join(REC_CYRILLIC_FILE).is_file()
            && models_dir.join(KEYS_CYRILLIC_FILE).is_file());
    has_det && has_any_rec
}

/// Speed vs. accuracy preset for OCR detection and PDF rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OcrMode {
    /// Faster rendering (150 DPI PDF) and smaller detection limit (960 px).
    Flash,
    /// Higher accuracy rendering (220 DPI PDF) and larger detection limit (1536 px).
    #[default]
    Precise,
}

impl OcrMode {
    fn limit_side(self) -> u32 {
        match self {
            Self::Precise => 1536,
            Self::Flash => 960,
        }
    }

    #[cfg(any(feature = "pdf", feature = "pdf-pure"))]
    fn pdf_dpi(self) -> f32 {
        match self {
            Self::Precise => 220.0,
            Self::Flash => 150.0,
        }
    }
}

impl FromStr for OcrMode {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "flash" => Ok(Self::Flash),
            "precise" => Ok(Self::Precise),
            other => Err(OcrError::InvalidArgument(format!(
                "Invalid OCR mode '{other}': expected 'flash' or 'precise'"
            ))),
        }
    }
}

/// PP-OCRv5 recognition language pack selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OcrLangProfile {
    /// Latin script (32 languages including Spanish, French, German, Portuguese).
    #[default]
    Latin,
    /// Multilingual CJK + Japanese + Latin pack.
    Multi,
    /// East Slavic / Cyrillic pack.
    Cyrillic,
    /// Optional Korean Hangul pack (`korean_PP-OCRv5_rec_mobile_infer.onnx`).
    Korean,
    /// Optional Arabic / Persian script pack (`arabic_PP-OCRv5_rec_mobile_infer.onnx`).
    Arabic,
    /// Optional Devanagari / Hindi script pack (`devanagari_PP-OCRv5_rec_mobile_infer.onnx`).
    Devanagari,
    /// Automatic selection: runs Latin first and reuses detections across installed packs.
    Auto,
}

impl FromStr for OcrLangProfile {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "latin" => Ok(Self::Latin),
            "multi" | "cjk" | "zh" | "ja" | "ch" => Ok(Self::Multi),
            "cyrillic" | "eslav" | "ru" | "uk" | "bg" => Ok(Self::Cyrillic),
            "korean" | "ko" | "kr" => Ok(Self::Korean),
            "arabic" | "ar" | "fa" | "persian" => Ok(Self::Arabic),
            "devanagari" | "hi" | "hindi" => Ok(Self::Devanagari),
            "auto" => Ok(Self::Auto),
            other => Err(OcrError::InvalidArgument(format!(
                "Invalid OCR language profile '{other}': expected 'latin', 'multi', 'cyrillic', 'korean', 'arabic', 'devanagari', or 'auto'"
            ))),
        }
    }
}

impl OcrLangProfile {
    fn concrete_profile(self) -> Self {
        match self {
            Self::Auto => Self::Latin,
            other => other,
        }
    }

    fn concrete_key(self) -> &'static str {
        match self {
            Self::Multi => "multi",
            Self::Cyrillic => "cyrillic",
            Self::Korean => "korean",
            Self::Arabic => "arabic",
            Self::Devanagari => "devanagari",
            Self::Latin | Self::Auto => "latin",
        }
    }

    fn profile_id(self) -> &'static str {
        match self {
            Self::Multi => "ppocrv5-multi",
            Self::Cyrillic => "ppocrv5-cyrillic",
            Self::Korean => "ppocrv5-korean",
            Self::Arabic => "ppocrv5-arabic",
            Self::Devanagari => "ppocrv5-devanagari",
            Self::Latin | Self::Auto => "ppocrv5-latin",
        }
    }

    fn rec_and_keys(self) -> (&'static str, &'static str) {
        match self {
            Self::Multi => (REC_MULTI_FILE, KEYS_MULTI_FILE),
            Self::Cyrillic => (REC_CYRILLIC_FILE, KEYS_CYRILLIC_FILE),
            Self::Korean => (REC_KOREAN_FILE, KEYS_KOREAN_FILE),
            Self::Arabic => (REC_ARABIC_FILE, KEYS_ARABIC_FILE),
            Self::Devanagari => (REC_DEVANAGARI_FILE, KEYS_DEVANAGARI_FILE),
            Self::Latin | Self::Auto => (REC_LATIN_FILE, KEYS_LATIN_FILE),
        }
    }
}

/// Configuration options for headless [`OcrEngine`] and byte-based OCR APIs.
#[derive(Debug, Clone, Default)]
pub struct OcrOptions {
    /// Speed vs. accuracy preset.
    pub mode: OcrMode,
    /// Execution provider selection (`Auto`, `Gpu`, or `Cpu`).
    pub gpu_mode: GpuMode,
    /// Language profile to use.
    pub lang: OcrLangProfile,
    /// Optional override for ONNX Runtime CPU intra-op threads (defaults to `available_parallelism().clamp(1, 8)`).
    pub intra_threads: Option<usize>,
    /// Model generation (`Auto`, `V5`, or `V6`).
    pub model_version: OcrModelVersion,
    /// Document layout strategy (`Auto`, `Geometric`, or `Neural`).
    pub layout_mode: OcrLayoutMode,
}

impl OcrOptions {
    /// Sets the preferred OCR model generation (`Auto`, `V5`, or `V6`).
    pub fn with_model_version(mut self, model_version: OcrModelVersion) -> Self {
        self.model_version = model_version;
        self
    }

    /// Sets the document layout analysis mode (`Auto`, `Geometric`, or `Neural`).
    pub fn with_layout_mode(mut self, layout_mode: OcrLayoutMode) -> Self {
        self.layout_mode = layout_mode;
        self
    }
}

/// Structured result returned by OCR operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrResult {
    pub text: String,
    pub pages: u32,
    pub backend: String,
    pub profile: String,
    pub duration_ms: u64,
}

/// Recognized text box with image-space bounding coordinates and confidence score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub text: String,
    pub confidence: f32,
}

/// Structured OCR output for a single page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrPage {
    pub page_index: usize,
    pub width: u32,
    pub height: u32,
    pub text: String,
    pub mean_confidence: f32,
    pub boxes: Vec<OcrBox>,
    /// Semantic layout regions emitted when neural layout (`PP-DocLayout`) is active.
    #[serde(default)]
    pub regions: Vec<OcrLayoutRegion>,
    /// Structured tables extracted by `SLANet_plus` (or geometric fallback inside detected table regions).
    #[serde(default)]
    pub tables: Vec<OcrTable>,
}

/// Additive structured OCR output containing both [`OcrResult`] summary and per-page box coordinates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrStructuredResult {
    pub summary: OcrResult,
    pub pages: Vec<OcrPage>,
}

#[derive(Debug, Clone)]
struct DetectedBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    angle_rad: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct TextBox {
    pub(crate) x0: f32,
    pub(crate) y0: f32,
    pub(crate) x1: f32,
    pub(crate) y1: f32,
    pub(crate) text: String,
    pub(crate) confidence: f32,
}

struct PageOcrData {
    width: u32,
    height: u32,
    boxes: Vec<TextBox>,
    full_text: String,
    raw_box_count: usize,
    mean_confidence: f32,
    regions: Vec<OcrLayoutRegion>,
    tables: Vec<OcrTable>,
}

/// Reusable, headless PP-OCRv5 / PP-OCRv6 engine instance holding ONNX Runtime sessions
/// for text detection, optional orientation classification, recognition, and optional
/// neural layout (`PP-DocLayout`) / table structure (`SLANet_plus`).
pub struct OcrEngine {
    det: Session,
    det_gpu: bool,
    det_model_file: &'static str,
    det_params: DetParams,
    cls: Option<Session>,
    cls_gpu: bool,
    rec: Session,
    rec_gpu: bool,
    rec_model_file: &'static str,
    rec_height: u32,
    keys: Vec<String>,
    models_dir: PathBuf,
    profile: OcrLangProfile,
    profile_id: String,
    model_version: OcrModelVersion,
    layout_mode: OcrLayoutMode,
    doc_layout: Option<DocLayoutSession>,
    table_struct: Option<TableStructureSession>,
    intra_threads: Option<usize>,
    gpu_backend: &'static str,
    backend: String,
}

impl OcrEngine {
    /// Creates a new engine resolving models via [`resolve_models_dir`].
    pub fn new(options: &OcrOptions) -> Result<Self, OcrError> {
        let models_dir = resolve_models_dir()?;
        Self::with_models_dir(models_dir, options)
    }

    /// Creates a new engine loading ONNX models and dictionaries from `models_dir`.
    pub fn with_models_dir(
        models_dir: impl AsRef<Path>,
        options: &OcrOptions,
    ) -> Result<Self, OcrError> {
        let hw = detect_hardware(options.gpu_mode);
        let want_gpu = hw.active_backend != "cpu";
        create_engine_in_dir(
            models_dir.as_ref(),
            want_gpu,
            options.lang,
            options.intra_threads,
            options.model_version,
            options.layout_mode,
        )
    }

    /// Returns the active inference backend (`"cpu"`, `"directml"`, `"cuda"`, `"openvino"`, or `"coreml"`).
    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Returns the concrete recognition language profile loaded by this engine.
    pub fn profile(&self) -> OcrLangProfile {
        self.profile
    }

    /// Returns the active model generation (`V5` or `V6`).
    pub fn model_version(&self) -> OcrModelVersion {
        self.model_version
    }

    /// Returns the active profile identifier (e.g. `"ppocrv5-latin"` or `"ppocrv6-small"`).
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    /// Returns `true` when a neural `PP-DocLayout` session is loaded.
    pub fn has_neural_layout(&self) -> bool {
        self.doc_layout.is_some()
    }

    /// Returns `true` when a neural `SLANet_plus` table structure session is loaded.
    pub fn has_table_structure(&self) -> bool {
        self.table_struct.is_some()
    }

    /// Runs OCR on an in-memory RGB image and returns structured page/box/region/table output.
    pub fn ocr_image_structured(
        &mut self,
        img: &RgbImage,
        mode: OcrMode,
    ) -> Result<OcrStructuredResult, OcrError> {
        let start = Instant::now();
        let prep = preprocess_image_for_ocr(img);
        let page_data = ocr_preprocessed_image(self, &prep, mode)?;
        let profile_id = self.profile_id.clone();
        let backend = self.backend.clone();
        Ok(pages_to_structured_result(
            vec![page_data],
            backend,
            profile_id,
            start.elapsed().as_millis() as u64,
        ))
    }

    /// Runs OCR on an in-memory RGB image.
    pub fn ocr_image(&mut self, img: &RgbImage, mode: OcrMode) -> Result<OcrResult, OcrError> {
        Ok(self.ocr_image_structured(img, mode)?.summary)
    }

    /// Decodes image bytes (PNG/JPEG/WebP/BMP/TIFF) and runs OCR.
    pub fn ocr_image_bytes(&mut self, bytes: &[u8], mode: OcrMode) -> Result<OcrResult, OcrError> {
        let img = image::load_from_memory(bytes)
            .map_err(|e| OcrError::Image(format!("Failed to decode image bytes: {e}")))?
            .to_rgb8();
        self.ocr_image(&img, mode)
    }

    /// Renders PDF bytes (via PDFium or pure-Rust `hayro` with `pdf-pure`) and runs OCR across all pages.
    #[cfg(any(feature = "pdf", feature = "pdf-pure"))]
    pub fn ocr_pdf_bytes(&mut self, pdf_bytes: &[u8], mode: OcrMode) -> Result<OcrResult, OcrError> {
        let start = Instant::now();
        let rendered = render_pdf_bytes_with_regions(pdf_bytes, mode.pdf_dpi())?;
        let prepared: Vec<PreparedPage> = rendered.iter().map(prepare_page).collect();
        let page_count = prepared.len() as u32;
        let mut texts = Vec::with_capacity(prepared.len());
        for page in &prepared {
            texts.push(ocr_prepared_page(self, page, mode)?.full_text);
        }
        Ok(OcrResult {
            text: format_multipage_text(texts),
            pages: page_count,
            backend: self.backend.clone(),
            profile: self.profile_id.clone(),
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }
}

type EngineCacheKey = (bool, &'static str, Option<usize>, OcrModelVersion, u8);

fn layout_mode_key(mode: OcrLayoutMode) -> u8 {
    match mode {
        OcrLayoutMode::Auto => 0,
        OcrLayoutMode::Geometric => 1,
        OcrLayoutMode::Neural => 2,
    }
}

static ORT_ENV: OnceLock<Result<Environment, OcrError>> = OnceLock::new();
static CUSTOM_MODELS_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static ENGINE_CACHE: OnceLock<Mutex<HashMap<EngineCacheKey, OcrEngine>>> = OnceLock::new();

/// Override the directory containing the PP-OCRv5 ONNX models and dictionaries.
/// Clears any cached OCR sessions so the next call loads models from the new path.
pub fn set_models_dir<P: AsRef<Path>>(dir: P) {
    let slot = CUSTOM_MODELS_DIR.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(dir.as_ref().to_path_buf());
    }
    if let Some(cache) = ENGINE_CACHE.get() {
        if let Ok(mut g) = cache.lock() {
            g.clear();
        }
    }
}

fn get_ort_env() -> Result<&'static Environment, OcrError> {
    let res = ORT_ENV.get_or_init(|| {
        ort::init().with_name("ralvah-ocr").build().map_err(|e| {
            OcrError::Inference(format!("Failed to initialize ONNX Runtime environment: {e}"))
        })
    });
    res.as_ref().map_err(Clone::clone)
}

/// Locates the directory containing PP-OCRv5 ONNX weights and dictionaries.
pub fn resolve_models_dir() -> Result<PathBuf, OcrError> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(slot) = CUSTOM_MODELS_DIR.get() {
        if let Ok(g) = slot.lock() {
            if let Some(ref custom) = *g {
                candidates.push(custom.clone());
            }
        }
    }
    if let Ok(env_dir) = std::env::var("RALVAH_MODELS_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("resources").join("models"));
            candidates.push(dir.join("models"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("models"));
        candidates.push(cwd.join("models"));
    }

    for dir in &candidates {
        if has_v5_models(dir) || find_v6_models(dir).is_some() {
            return Ok(dir.clone());
        }
    }

    Err(OcrError::ModelNotFound(format!(
        "Could not locate PP-OCRv5/v6 models directory (set RALVAH_MODELS_DIR or call ralvah_ocr::set_models_dir). Needs PP-OCRv5 ({DET_MODEL_FILE} + at least one language pack) or PP-OCRv6 (PP-OCRv6_small_det.onnx + PP-OCRv6_small_rec.onnx + dict/yml). Searched: {:?}",
        candidates
    )))
}

fn load_keys(path: &Path) -> Result<Vec<String>, OcrError> {
    load_dict_auto(path)
}

pub(crate) fn build_session(
    env: &Environment,
    model_path: &Path,
    want_gpu: bool,
    intra_threads: Option<usize>,
) -> Result<(Session, bool, &'static str), OcrError> {
    if want_gpu {
        if let Some((session, ep_name)) = try_build_gpu_session(env, model_path) {
            return Ok((session, true, ep_name));
        }
    }

    let threads = intra_threads
        .map(|n| n.max(1))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(1, 8))
                .unwrap_or(4)
        });

    let session = (|| -> ort::Result<Session> {
        let mut builder = Session::builder(env)?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_intra_threads(threads)?;
        builder.commit_from_file(model_path)
    })()
    .map_err(|e| {
        OcrError::Inference(format!(
            "Failed to load ONNX model {}: {e}",
            model_path.display()
        ))
    })?;

    Ok((session, false, "cpu"))
}

fn create_engine_in_dir(
    models_dir: &Path,
    want_gpu: bool,
    profile: OcrLangProfile,
    intra_threads: Option<usize>,
    requested_version: OcrModelVersion,
    layout_mode: OcrLayoutMode,
) -> Result<OcrEngine, OcrError> {
    let env = get_ort_env()?;
    let concrete = profile.concrete_profile();
    let v6_available = find_v6_models(models_dir);
    let (v5_rec_file, v5_keys_file) = concrete.rec_and_keys();
    let v5_exact_available = models_dir.join(DET_MODEL_FILE).is_file()
        && models_dir.join(v5_rec_file).is_file()
        && models_dir.join(v5_keys_file).is_file();

    let use_v6 = match requested_version {
        OcrModelVersion::V6 => true,
        OcrModelVersion::V5 => false,
        OcrModelVersion::Auto => {
            if profile == OcrLangProfile::Auto && v6_available.is_some() {
                true
            } else if v5_exact_available {
                false
            } else {
                v6_available.is_some()
            }
        }
    };

    let (
        det_model_file,
        rec_model_file,
        keys_path,
        det_params,
        model_version,
        profile_id,
    ) = if use_v6 {
        let (spec, dict_path) = v6_available.ok_or_else(|| {
            OcrError::ModelNotFound(format!(
                "Missing PP-OCRv6 models (PP-OCRv6_<tier>_det.onnx / _rec.onnx / .yml) in {}",
                models_dir.display()
            ))
        })?;
        (
            spec.det_file,
            spec.rec_file,
            dict_path,
            spec.det_params,
            OcrModelVersion::V6,
            format!("ppocrv6-{}", spec.tier),
        )
    } else {
        if !models_dir.join(DET_MODEL_FILE).is_file() {
            return Err(OcrError::ModelNotFound(format!(
                "Missing core PP-OCRv5 detector ({DET_MODEL_FILE}) in {}",
                models_dir.display()
            )));
        }
        let rec_path = models_dir.join(v5_rec_file);
        let kp = models_dir.join(v5_keys_file);
        if !rec_path.is_file() || !kp.is_file() {
            return Err(OcrError::ModelNotFound(format!(
                "Missing PP-OCRv5 language pack '{}' ({} / {}) in {}",
                concrete.concrete_key(),
                v5_rec_file,
                v5_keys_file,
                models_dir.display()
            )));
        }
        (
            DET_MODEL_FILE,
            v5_rec_file,
            kp,
            DetParams::V5,
            OcrModelVersion::V5,
            concrete.profile_id().to_string(),
        )
    };

    let det_path = models_dir.join(det_model_file);
    let rec_path = models_dir.join(rec_model_file);
    let cls_path = models_dir.join(CLS_MODEL_FILE);

    let keys = load_keys(&keys_path)?;
    let (det, det_gpu, det_ep) = build_session(env, &det_path, want_gpu, intra_threads)?;
    let (cls, cls_gpu, cls_ep) = if cls_path.is_file() {
        let (s, g, ep) = build_session(env, &cls_path, want_gpu, intra_threads)?;
        (Some(s), g, ep)
    } else {
        (None, false, "cpu")
    };
    let (rec, rec_gpu, rec_ep) = build_session(env, &rec_path, want_gpu, intra_threads)?;

    // Detect static recognition height (32 or 48) if specified by the ONNX input tensor.
    let mut rec_height = REC_DEFAULT_HEIGHT;
    if let Some(first_input) = rec.inputs().first() {
        if let Some(shape) = first_input.dtype().tensor_shape() {
            if shape.len() == 4 && (shape[2] == 32 || shape[2] == 48) {
                rec_height = shape[2] as u32;
            }
        }
    }

    let doc_layout =
        DocLayoutSession::load_optional(env, models_dir, want_gpu, intra_threads, layout_mode)?;
    let table_struct = if doc_layout.is_some() {
        TableStructureSession::load_optional(env, models_dir, want_gpu, intra_threads)?
    } else {
        None
    };

    let gpu_backend = if det_gpu {
        det_ep
    } else if rec_gpu {
        rec_ep
    } else if cls_gpu {
        cls_ep
    } else {
        "cpu"
    };
    let backend = if want_gpu && (det_gpu || rec_gpu || cls_gpu) {
        gpu_backend.to_string()
    } else {
        "cpu".to_string()
    };

    Ok(OcrEngine {
        det,
        det_gpu,
        det_model_file,
        det_params,
        cls,
        cls_gpu,
        rec,
        rec_gpu,
        rec_model_file,
        rec_height,
        keys,
        models_dir: models_dir.to_path_buf(),
        profile: concrete,
        profile_id,
        model_version,
        layout_mode,
        doc_layout,
        table_struct,
        intra_threads,
        gpu_backend,
        backend,
    })
}

fn create_engine(
    want_gpu: bool,
    profile: OcrLangProfile,
    intra_threads: Option<usize>,
    model_version: OcrModelVersion,
    layout_mode: OcrLayoutMode,
) -> Result<OcrEngine, OcrError> {
    let models_dir = resolve_models_dir()?;
    create_engine_in_dir(
        &models_dir,
        want_gpu,
        profile,
        intra_threads,
        model_version,
        layout_mode,
    )
}

fn refresh_engine_backend(engine: &mut OcrEngine) {
    engine.backend = if engine.det_gpu || engine.rec_gpu || engine.cls_gpu {
        engine.gpu_backend.to_string()
    } else {
        "cpu".to_string()
    };
}

fn fallback_session_to_cpu(
    models_dir: &Path,
    model_file: &str,
    intra_threads: Option<usize>,
) -> Result<Session, OcrError> {
    let env = get_ort_env()?;
    let (session, _, _) =
        build_session(env, &models_dir.join(model_file), false, intra_threads)?;
    Ok(session)
}

fn with_engine<F, R>(
    gpu_mode: GpuMode,
    profile: OcrLangProfile,
    intra_threads: Option<usize>,
    model_version: OcrModelVersion,
    layout_mode: OcrLayoutMode,
    f: F,
) -> Result<(R, String), OcrError>
where
    F: FnOnce(&mut OcrEngine) -> Result<R, OcrError>,
{
    let hw = detect_hardware(gpu_mode);
    let want_gpu = hw.active_backend != "cpu";
    let key = (
        want_gpu,
        profile.concrete_key(),
        intra_threads,
        model_version,
        layout_mode_key(layout_mode),
    );
    let cache = ENGINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let mut guard = cache
        .lock()
        .map_err(|_| OcrError::Inference("OCR engine mutex poisoned".to_string()))?;

    let engine = match guard.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(create_engine(
            want_gpu,
            profile,
            intra_threads,
            model_version,
            layout_mode,
        )?),
    };
    let result = f(engine)?;
    let backend = engine.backend.clone();
    Ok((result, backend))
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
}

fn is_supported_image_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff")
    )
}

struct RenderedPdfPage {
    image: RgbImage,
    image_regions: Vec<(u32, u32, u32, u32)>,
}

struct PreparedPage {
    width: u32,
    height: u32,
    full_image: Option<RgbImage>,
    residual_image: Option<RgbImage>,
    region_crops: Vec<(u32, u32, RgbImage)>,
}

fn prepare_page(page: &RenderedPdfPage) -> PreparedPage {
    let img = &page.image;
    let img_w = img.width();
    let img_h = img.height();

    if page.image_regions.len() < 2 {
        return PreparedPage {
            width: img_w,
            height: img_h,
            full_image: Some(preprocess_image_for_ocr(img)),
            residual_image: None,
            region_crops: Vec::new(),
        };
    }

    let mut residual = img.clone();
    let white = image::Rgb([255u8, 255u8, 255u8]);
    let mut region_crops = Vec::with_capacity(page.image_regions.len());

    for &(rx0, ry0, rx1, ry1) in &page.image_regions {
        let x0 = rx0.min(img_w);
        let y0 = ry0.min(img_h);
        let x1 = rx1.min(img_w);
        let y1 = ry1.min(img_h);
        let cw = x1.saturating_sub(x0);
        let ch = y1.saturating_sub(y0);
        if cw < 8 || ch < 8 {
            continue;
        }
        for py in y0..y1 {
            for px in x0..x1 {
                residual.put_pixel(px, py, white);
            }
        }
        let crop = img.view(x0, y0, cw, ch).to_image();
        region_crops.push((x0, y0, preprocess_image_for_ocr(&crop)));
    }

    PreparedPage {
        width: img_w,
        height: img_h,
        full_image: None,
        residual_image: Some(preprocess_image_for_ocr(&residual)),
        region_crops,
    }
}

#[cfg(feature = "pdf")]
fn box_iou(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> f32 {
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

#[cfg(feature = "pdf")]
fn collect_pdf_image_boxes(
    obj: &PdfPageObject<'_>,
    parent_matrix: PdfMatrix,
    out: &mut Vec<(f32, f32, f32, f32)>,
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
                collect_pdf_image_boxes(&child, child_matrix, out, depth + 1);
            }
        }
        PdfPageObject::Image(_) => {
            let Ok(quad) = obj.bounds() else {
                return;
            };
            let rect = quad.transform(parent_matrix).to_rect();
            let left = rect.left().value;
            let bottom = rect.bottom().value;
            let right = rect.right().value;
            let top = rect.top().value;
            if left.is_finite() && bottom.is_finite() && right.is_finite() && top.is_finite() {
                let x0 = left.min(right);
                let x1 = left.max(right);
                let y0 = bottom.min(top);
                let y1 = bottom.max(top);
                if x1 - x0 >= 1.0 && y1 - y0 >= 1.0 {
                    out.push((x0, y0, x1, y1));
                }
            }
        }
        _ => {}
    }
}

#[cfg(feature = "pdf")]
fn extract_page_image_regions_px(
    page: &PdfPage<'_>,
    img_w: u32,
    img_h: u32,
) -> Vec<(u32, u32, u32, u32)> {
    let crop_rect = page
        .boundaries()
        .crop()
        .or_else(|_| page.boundaries().media())
        .ok()
        .map(|b| b.bounds);
    let (ox, oy, crop_w, crop_h) = match crop_rect {
        Some(cr) => (
            cr.left().value,
            cr.bottom().value,
            (cr.right().value - cr.left().value).max(1.0),
            (cr.top().value - cr.bottom().value).max(1.0),
        ),
        None => (0.0, 0.0, page.width().value.max(1.0), page.height().value.max(1.0)),
    };

    let mut raw_pt = Vec::new();
    for obj in page.objects().iter() {
        collect_pdf_image_boxes(&obj, PdfMatrix::identity(), &mut raw_pt, 0);
    }

    let page_area = crop_w * crop_h;
    let mut filtered: Vec<(f32, f32, f32, f32)> = raw_pt
        .into_iter()
        .filter_map(|(l, b, r, t)| {
            let nl = (l - ox).clamp(0.0, crop_w);
            let nr = (r - ox).clamp(0.0, crop_w);
            let nb = (b - oy).clamp(0.0, crop_h);
            let nt = (t - oy).clamp(0.0, crop_h);
            let w = nr - nl;
            let h = nt - nb;
            if w < 48.0 || h < 48.0 || (w * h) < page_area * 0.015 {
                None
            } else {
                Some((nl, nb, nr, nt))
            }
        })
        .collect();

    // Deduplicate overlapping images (IoU > 0.70, keep larger)
    filtered.sort_by(|a, b| {
        let area_a = (a.2 - a.0) * (a.3 - a.1);
        let area_b = (b.2 - b.0) * (b.3 - b.1);
        area_b
            .partial_cmp(&area_a)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut deduped: Vec<(f32, f32, f32, f32)> = Vec::new();
    for cand in filtered {
        if deduped.iter().any(|existing| box_iou(*existing, cand) > 0.70) {
            continue;
        }
        deduped.push(cand);
    }

    if deduped.is_empty() {
        return Vec::new();
    }

    // Sort in reading order: group into horizontal bands (vertical overlap > 30%),
    // top-to-bottom bands (higher PDF Y first), left-to-right within each band.
    deduped.sort_by(|a, b| {
        let cy_a = 0.5 * (a.1 + a.3);
        let cy_b = 0.5 * (b.1 + b.3);
        cy_b.partial_cmp(&cy_a).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut bands: Vec<Vec<(f32, f32, f32, f32)>> = Vec::new();
    for bx in deduped {
        let bh = (bx.3 - bx.1).max(1.0);
        let mut placed = false;
        for band in &mut bands {
            let ref_y0 = band.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
            let ref_y1 = band.iter().map(|r| r.3).fold(f32::NEG_INFINITY, f32::max);
            let band_h = (ref_y1 - ref_y0).max(1.0);
            let overlap = (bx.3.min(ref_y1) - bx.1.max(ref_y0)).max(0.0);
            if overlap / bh.min(band_h) > 0.30 {
                band.push(bx);
                placed = true;
                break;
            }
        }
        if !placed {
            bands.push(vec![bx]);
        }
    }

    bands.sort_by(|a, b| {
        let top_a = a.iter().map(|r| r.3).fold(f32::NEG_INFINITY, f32::max);
        let top_b = b.iter().map(|r| r.3).fold(f32::NEG_INFINITY, f32::max);
        top_b
            .partial_cmp(&top_a)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let sx = img_w as f32 / crop_w;
    let sy = img_h as f32 / crop_h;
    let mut regions_px = Vec::new();
    for mut band in bands {
        band.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for (l, b, r, t) in band {
            let x0 = (l * sx).floor().clamp(0.0, img_w as f32) as u32;
            let x1 = (r * sx).ceil().clamp(0.0, img_w as f32) as u32;
            let y0 = ((crop_h - t) * sy).floor().clamp(0.0, img_h as f32) as u32;
            let y1 = ((crop_h - b) * sy).ceil().clamp(0.0, img_h as f32) as u32;
            if x1 > x0 + 8 && y1 > y0 + 8 {
                regions_px.push((x0, y0, x1, y1));
            }
        }
    }

    regions_px
}

#[cfg(feature = "pdf")]
fn render_pdf_doc_with_regions(
    document: &PdfDocument<'_>,
    dpi: f32,
) -> Result<Vec<RenderedPdfPage>, OcrError> {
    let mut pages = Vec::new();
    for page in document.pages().iter() {
        let width_pt = page.width().value;
        let target_w = ((width_pt * dpi / 72.0).round() as i32).clamp(64, 6000);
        let config = PdfRenderConfig::new()
            .set_target_width(target_w)
            .set_maximum_height(6000);
        let bitmap = page
            .render_with_config(&config)
            .map_err(|e| OcrError::Pdf(format!("Failed to render PDF page: {e}")))?;
        let dyn_img: DynamicImage = bitmap.as_image().map_err(|e| {
            OcrError::Image(format!("Failed to convert rendered PDF page to image: {e}"))
        })?;
        let rgb = dyn_img.to_rgb8();
        let image_regions = extract_page_image_regions_px(&page, rgb.width(), rgb.height());
        pages.push(RenderedPdfPage {
            image: rgb,
            image_regions,
        });
    }

    Ok(pages)
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn render_pdf_pages_with_regions(path: &Path, dpi: f32) -> Result<Vec<RenderedPdfPage>, OcrError> {
    #[cfg(feature = "pdf")]
    match ralvah_pdf::bind_pdfium() {
        Ok(pdfium) => {
            let document = pdfium.load_pdf_from_file(path, None).map_err(|e| {
                OcrError::Pdf(format!("Failed to open PDF {}: {e}", path.display()))
            })?;
            return render_pdf_doc_with_regions(&document, dpi);
        }
        Err(err) => {
            #[cfg(feature = "pdf-pure")]
            {
                let _ = err;
                let rendered = ralvah_pdf::render_pdf_pages_to_rgb(path, dpi.round().max(36.0) as u32)?;
                return Ok(rendered
                    .into_iter()
                    .map(|(image, _, _)| RenderedPdfPage {
                        image,
                        image_regions: Vec::new(),
                    })
                    .collect());
            }
            #[cfg(not(feature = "pdf-pure"))]
            return Err(err.into());
        }
    }
    #[cfg(all(feature = "pdf-pure", not(feature = "pdf")))]
    {
        let rendered = ralvah_pdf::render_pdf_pages_to_rgb(path, dpi.round().max(36.0) as u32)?;
        Ok(rendered
            .into_iter()
            .map(|(image, _, _)| RenderedPdfPage {
                image,
                image_regions: Vec::new(),
            })
            .collect())
    }
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn render_pdf_bytes_with_regions(
    pdf_bytes: &[u8],
    dpi: f32,
) -> Result<Vec<RenderedPdfPage>, OcrError> {
    #[cfg(feature = "pdf")]
    match ralvah_pdf::bind_pdfium() {
        Ok(pdfium) => {
            let document = pdfium
                .load_pdf_from_byte_slice(pdf_bytes, None)
                .map_err(|e| OcrError::Pdf(format!("Failed to open PDF bytes: {e}")))?;
            return render_pdf_doc_with_regions(&document, dpi);
        }
        Err(err) => {
            #[cfg(feature = "pdf-pure")]
            {
                let _ = err;
                let rendered =
                    ralvah_pdf::render_pdf_bytes_to_rgb(pdf_bytes, dpi.round().max(36.0) as u32)?;
                return Ok(rendered
                    .into_iter()
                    .map(|(image, _, _)| RenderedPdfPage {
                        image,
                        image_regions: Vec::new(),
                    })
                    .collect());
            }
            #[cfg(not(feature = "pdf-pure"))]
            return Err(err.into());
        }
    }
    #[cfg(all(feature = "pdf-pure", not(feature = "pdf")))]
    {
        let rendered = ralvah_pdf::render_pdf_bytes_to_rgb(pdf_bytes, dpi.round().max(36.0) as u32)?;
        Ok(rendered
            .into_iter()
            .map(|(image, _, _)| RenderedPdfPage {
                image,
                image_regions: Vec::new(),
            })
            .collect())
    }
}

fn load_input_pages(path: &Path, mode: OcrMode) -> Result<Vec<RenderedPdfPage>, OcrError> {
    if !path.is_file() {
        return Err(OcrError::Io(format!(
            "Input file does not exist: {}",
            path.display()
        )));
    }
    if is_pdf_path(path) {
        #[cfg(any(feature = "pdf", feature = "pdf-pure"))]
        {
            render_pdf_pages_with_regions(path, mode.pdf_dpi())
        }
        #[cfg(not(any(feature = "pdf", feature = "pdf-pure")))]
        {
            let _ = mode;
            Err(OcrError::FeatureDisabled("pdf"))
        }
    } else if is_supported_image_ext(path) {
        let img = image::open(path)
            .map_err(|e| OcrError::Image(format!("Failed to open image {}: {e}", path.display())))?;
        Ok(vec![RenderedPdfPage {
            image: img.to_rgb8(),
            image_regions: Vec::new(),
        }])
    } else {
        Err(OcrError::InvalidArgument(format!(
            "Unsupported file format: {}",
            path.display()
        )))
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Image Preprocessing: Shadow Removal, Auto-Deskew, Oriented Crops
// ---------------------------------------------------------------------------

fn pixel_luma(p: &image::Rgb<u8>) -> f32 {
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

fn normalize_uneven_lighting(img: &RgbImage) -> RgbImage {
    let (w, h) = (img.width(), img.height());
    if w < 32 || h < 32 {
        return img.clone();
    }

    // Measure 85th-percentile luma across a 4x4 grid to detect shadows / dark photos
    let mut cell_bgs = Vec::with_capacity(16);
    for gy in 0..4u32 {
        for gx in 0..4u32 {
            let x0 = (gx * w) / 4;
            let x1 = ((gx + 1) * w) / 4;
            let y0 = (gy * h) / 4;
            let y1 = ((gy + 1) * h) / 4;
            let step_x = ((x1 - x0) / 16).max(1);
            let step_y = ((y1 - y0) / 16).max(1);
            let mut vals = Vec::new();
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    vals.push(pixel_luma(img.get_pixel(x, y)));
                    x += step_x;
                }
                y += step_y;
            }
            if !vals.is_empty() {
                vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let idx = ((vals.len() - 1) as f32 * 0.85).round() as usize;
                cell_bgs.push(vals[idx.min(vals.len() - 1)]);
            }
        }
    }

    let min_bg = cell_bgs.iter().copied().fold(f32::INFINITY, f32::min);
    let max_bg = cell_bgs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    // Clean digital PDF renders have bright uniform background -> leave untouched
    if (max_bg - min_bg) <= 22.0 && min_bg >= 195.0 {
        return img.clone();
    }

    let sw = (w / 10).max(16);
    let sh = (h / 10).max(16);
    let small = image::imageops::resize(img, sw, sh, FilterType::Triangle);
    let blurred = image::imageops::blur(&small, 2.5);
    let bg_img = image::imageops::resize(&blurred, w, h, FilterType::Triangle);

    let mut out = RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            let bg = bg_img.get_pixel(x, y);
            let nr = ((p[0] as f32 * 255.0) / (bg[0] as f32).max(36.0)).clamp(0.0, 255.0);
            let ng = ((p[1] as f32 * 255.0) / (bg[1] as f32).max(36.0)).clamp(0.0, 255.0);
            let nb = ((p[2] as f32 * 255.0) / (bg[2] as f32).max(36.0)).clamp(0.0, 255.0);
            // Gentle contrast pull so faded ink stays crisp after shadow division
            let pull = |v: f32| -> u8 {
                if v < 215.0 {
                    ((v - 18.0) * 1.06).clamp(0.0, 255.0) as u8
                } else {
                    (v * 1.03).clamp(0.0, 255.0) as u8
                }
            };
            out.put_pixel(x, y, image::Rgb([pull(nr), pull(ng), pull(nb)]));
        }
    }
    out
}

fn projection_variance(ink: &[u8], w: usize, h: usize, angle_deg: f32) -> f32 {
    let rad = angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let max_rows = h + (w as f32 * sin_a.abs()).ceil() as usize + 2;
    let mut row_sums = vec![0u32; max_rows];
    let offset = max_rows as f32 * 0.5;

    for y in (0..h).step_by(2) {
        let dy = y as f32 - cy;
        let row_off = y * w;
        for x in (0..w).step_by(2) {
            if ink[row_off + x] == 0 {
                continue;
            }
            let dx = x as f32 - cx;
            let ry = (-dx * sin_a + dy * cos_a + offset).round() as isize;
            if ry >= 0 && (ry as usize) < max_rows {
                row_sums[ry as usize] += 1;
            }
        }
    }

    let n = row_sums.len() as f32;
    let mean = row_sums.iter().map(|&v| v as f32).sum::<f32>() / n.max(1.0);
    row_sums
        .iter()
        .map(|&v| {
            let d = v as f32 - mean;
            d * d
        })
        .sum::<f32>()
        / n.max(1.0)
}

fn rotate_rgb_bilinear(img: &RgbImage, angle_deg: f32) -> RgbImage {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let rad = angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;

    let mut out = RgbImage::from_pixel(w as u32, h as u32, image::Rgb([255, 255, 255]));
    for y in 0..h {
        let dy = y as f32 - cy;
        for x in 0..w {
            let dx = x as f32 - cx;
            // Inverse mapping to keep lines clean with zero holes
            let sx = dx * cos_a + dy * sin_a + cx;
            let sy = -dx * sin_a + dy * cos_a + cy;
            if sx < 0.0 || sy < 0.0 || sx >= (w - 1) as f32 || sy >= (h - 1) as f32 {
                continue;
            }
            let x0 = sx.floor() as u32;
            let y0 = sy.floor() as u32;
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;
            let p00 = img.get_pixel(x0, y0);
            let p10 = img.get_pixel(x0 + 1, y0);
            let p01 = img.get_pixel(x0, y0 + 1);
            let p11 = img.get_pixel(x0 + 1, y0 + 1);
            let interp = |c: usize| -> u8 {
                let top = p00[c] as f32 * (1.0 - fx) + p10[c] as f32 * fx;
                let bot = p01[c] as f32 * (1.0 - fx) + p11[c] as f32 * fx;
                (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8
            };
            out.put_pixel(x as u32, y as u32, image::Rgb([interp(0), interp(1), interp(2)]));
        }
    }
    out
}

fn auto_deskew_image(img: &RgbImage) -> (RgbImage, f32) {
    let (orig_w, orig_h) = (img.width(), img.height());
    if orig_w < 80 || orig_h < 80 {
        return (img.clone(), 0.0);
    }

    let scale = if orig_w > 600 { 600.0 / orig_w as f32 } else { 1.0 };
    let sw = ((orig_w as f32 * scale).round() as u32).max(32);
    let sh = ((orig_h as f32 * scale).round() as u32).max(32);
    let small = if sw == orig_w && sh == orig_h {
        img.clone()
    } else {
        image::imageops::resize(img, sw, sh, FilterType::Triangle)
    };

    let mut lumas = Vec::with_capacity((sw * sh) as usize);
    for p in small.pixels() {
        lumas.push(pixel_luma(p));
    }
    let avg = lumas.iter().sum::<f32>() / lumas.len().max(1) as f32;
    let thresh = (avg * 0.78).clamp(60.0, 190.0);
    let ink: Vec<u8> = lumas.iter().map(|&l| if l < thresh { 1 } else { 0 }).collect();
    let ink_count = ink.iter().filter(|&&v| v == 1).count();
    if ink_count < 40 || ink_count > (sw * sh) as usize / 2 {
        return (img.clone(), 0.0);
    }

    let zero_var = projection_variance(&ink, sw as usize, sh as usize, 0.0);
    let mut best_angle = 0.0_f32;
    let mut best_var = zero_var;

    let mut a = -12.0_f32;
    while a <= 12.01 {
        let v = projection_variance(&ink, sw as usize, sh as usize, a);
        if v > best_var {
            best_var = v;
            best_angle = a;
        }
        a += 1.5;
    }

    let center = best_angle;
    let mut ra = (center - 1.5).max(-12.0);
    let ra_end = (center + 1.5).min(12.0);
    while ra <= ra_end + 0.01 {
        let v = projection_variance(&ink, sw as usize, sh as usize, ra);
        if v > best_var {
            best_var = v;
            best_angle = ra;
        }
        ra += 0.3;
    }

    if best_angle.abs() >= 0.7 && best_var > zero_var * 1.12 {
        (rotate_rgb_bilinear(img, -best_angle), -best_angle)
    } else {
        (img.clone(), 0.0)
    }
}

fn preprocess_image_for_ocr(img: &RgbImage) -> RgbImage {
    let lit = normalize_uneven_lighting(img);
    let (deskewed, _angle) = auto_deskew_image(&lit);
    deskewed
}

fn extract_oriented_crop(img: &RgbImage, dbox: &DetectedBox) -> RgbImage {
    let img_w = img.width();
    let img_h = img.height();
    let bw = (dbox.x1 - dbox.x0).max(1.0);
    let bh = (dbox.y1 - dbox.y0).max(1.0);
    let angle_deg = dbox.angle_rad.to_degrees();

    if angle_deg.abs() >= 2.5 && angle_deg.abs() <= 35.0 && (bw / bh) >= 2.2 {
        let cx = 0.5 * (dbox.x0 + dbox.x1);
        let cy = 0.5 * (dbox.y0 + dbox.y1);
        let cos_a = dbox.angle_rad.cos();
        let sin_a = dbox.angle_rad.sin();
        let out_w = (bw / cos_a.abs().max(0.6)).round().clamp(8.0, img_w as f32) as u32;
        let out_h = (bh * 0.85).round().clamp(8.0, (bh * 1.35).min(img_h as f32)) as u32;
        let ocx = out_w as f32 * 0.5;
        let ocy = out_h as f32 * 0.5;

        let mut crop = RgbImage::from_pixel(out_w, out_h, image::Rgb([255, 255, 255]));
        for y in 0..out_h {
            let dy = y as f32 - ocy;
            for x in 0..out_w {
                let dx = x as f32 - ocx;
                let sx = cx + dx * cos_a - dy * sin_a;
                let sy = cy + dx * sin_a + dy * cos_a;
                if sx < 0.0 || sy < 0.0 || sx >= (img_w - 1) as f32 || sy >= (img_h - 1) as f32 {
                    continue;
                }
                let x0 = sx.floor() as u32;
                let y0 = sy.floor() as u32;
                let fx = sx - x0 as f32;
                let fy = sy - y0 as f32;
                let p00 = img.get_pixel(x0, y0);
                let p10 = img.get_pixel(x0 + 1, y0);
                let p01 = img.get_pixel(x0, y0 + 1);
                let p11 = img.get_pixel(x0 + 1, y0 + 1);
                let interp = |c: usize| -> u8 {
                    let top = p00[c] as f32 * (1.0 - fx) + p10[c] as f32 * fx;
                    let bot = p01[c] as f32 * (1.0 - fx) + p11[c] as f32 * fx;
                    (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8
                };
                crop.put_pixel(x, y, image::Rgb([interp(0), interp(1), interp(2)]));
            }
        }
        return crop;
    }

    if img_w == 0 || img_h == 0 {
        return RgbImage::new(1, 1);
    }
    let cx = (dbox.x0.floor().max(0.0) as u32).min(img_w - 1);
    let cy = (dbox.y0.floor().max(0.0) as u32).min(img_h - 1);
    let cw = (dbox.x1.ceil().min(img_w as f32) as u32)
        .saturating_sub(cx)
        .max(1)
        .min(img_w - cx);
    let ch = (dbox.y1.ceil().min(img_h as f32) as u32)
        .saturating_sub(cy)
        .max(1)
        .min(img_h - cy);
    img.view(cx, cy, cw, ch).to_image()
}

// ---------------------------------------------------------------------------
// Intelligent Multilingual Post-Processing
// ---------------------------------------------------------------------------

fn is_section_marker_line(line: &str) -> bool {
    let t = line.trim();
    (t.starts_with("=== ") && t.ends_with(" ===")) || (t.starts_with("--- ") && t.ends_with(" ---"))
}

fn clean_inline_punctuation_and_spaces(line: &str) -> String {
    let mut collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || is_section_marker_line(&collapsed) {
        return collapsed;
    }

    // Insert space after leading numbered-list markers like "1.La" or "10.Enfermería"
    // without touching decimals ("3.14") or lowercase domains ("1.example.com").
    if let Some(dot_pos) = collapsed.find('.') {
        if (1..=3).contains(&dot_pos) && collapsed[..dot_pos].bytes().all(|b| b.is_ascii_digit()) {
            if let Some(next_ch) = collapsed[dot_pos + 1..].chars().next() {
                if next_ch.is_uppercase() {
                    collapsed.insert(dot_pos + 1, ' ');
                }
            }
        }
    }

    // Process token-by-token so URLs (http://, https://) and emails are left intact.
    let cleaned_tokens: Vec<String> = collapsed
        .split(' ')
        .map(|tok| {
            let lower = tok.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") || tok.contains("://") {
                return tok.to_string();
            }
            let chars: Vec<char> = tok.chars().collect();
            let mut out = String::with_capacity(tok.len());
            for (i, &ch) in chars.iter().enumerate() {
                if matches!(ch, '¿' | '¡') && i > 0 && chars[i - 1].is_alphabetic() {
                    out.push(' ');
                }
                out.push(ch);
                if matches!(ch, ',' | ';' | '!' | '?' | ':')
                    && i + 1 < chars.len()
                    && chars[i + 1].is_alphabetic()
                {
                    out.push(' ');
                }
            }
            out
        })
        .collect();

    let joined = cleaned_tokens.join(" ");
    let chars: Vec<char> = joined.chars().collect();
    let mut out = String::with_capacity(joined.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        // Skip stray space before closing punctuation
        if ch == ' '
            && i + 1 < chars.len()
            && matches!(chars[i + 1], ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '%')
        {
            i += 1;
            continue;
        }
        out.push(ch);
        // Skip stray space right after opening Spanish/parenthetical punctuation
        if matches!(ch, '¿' | '¡' | '(' | '[') && i + 1 < chars.len() && chars[i + 1] == ' ' {
            i += 2;
            continue;
        }
        i += 1;
    }
    out.trim().to_string()
}

pub fn postprocess_ocr_text(raw: &str) -> String {
    let blocks: Vec<String> = raw
        .split("\n\n")
        .map(|block| {
            let trimmed_block = block.trim();
            if trimmed_block.is_empty() {
                return String::new();
            }
            let raw_lines: Vec<&str> = trimmed_block.lines().collect();
            let mut merged: Vec<String> = Vec::with_capacity(raw_lines.len());

            for raw_line in raw_lines {
                let line = clean_inline_punctuation_and_spaces(raw_line);
                if line.is_empty() {
                    continue;
                }
                if is_section_marker_line(&line) {
                    merged.push(line);
                    continue;
                }
                // Smart de-hyphenation across wrapped lines when next line starts lowercase
                if let Some(prev) = merged.last_mut() {
                    if !is_section_marker_line(prev) && prev.ends_with('-') {
                        let before_hyphen = prev.trim_end_matches('-');
                        let prev_alpha = before_hyphen
                            .chars()
                            .last()
                            .map(|c| c.is_alphabetic())
                            .unwrap_or(false);
                        let next_lower = line
                            .chars()
                            .next()
                            .map(|c| c.is_lowercase())
                            .unwrap_or(false);
                        if prev_alpha && next_lower {
                            prev.pop();
                            prev.push_str(&line);
                            continue;
                        }
                    }
                }
                merged.push(line);
            }
            merged.join("\n")
        })
        .filter(|b| !b.is_empty())
        .collect();

    blocks.join("\n\n")
}

fn detect_boxes(
    det_session: &mut Session,
    img: &RgbImage,
    limit_side: u32,
    params: DetParams,
) -> Result<Vec<DetectedBox>, OcrError> {
    let orig_w = img.width();
    let orig_h = img.height();
    if orig_w == 0 || orig_h == 0 {
        return Ok(Vec::new());
    }

    let max_side = orig_w.max(orig_h);
    let ratio = if max_side > limit_side {
        limit_side as f32 / max_side as f32
    } else {
        1.0
    };

    let resize_w = (((orig_w as f32 * ratio) / 32.0).round().max(1.0) as u32) * 32;
    let resize_h = (((orig_h as f32 * ratio) / 32.0).round().max(1.0) as u32) * 32;

    let resized = if resize_w == orig_w && resize_h == orig_h {
        img.clone()
    } else {
        image::imageops::resize(img, resize_w, resize_h, FilterType::Triangle)
    };

    let w = resize_w as usize;
    let h = resize_h as usize;
    let mut input = Array4::<f32>::zeros((1, 3, h, w));

    for y in 0..h {
        for x in 0..w {
            let p = resized.get_pixel(x as u32, y as u32);
            // PaddleOCR models expect BGR order with ImageNet normalization.
            let b = p[2] as f32 / 255.0;
            let g = p[1] as f32 / 255.0;
            let r = p[0] as f32 / 255.0;
            input[[0, 0, y, x]] = (b - DET_MEAN[0]) / DET_STD[0];
            input[[0, 1, y, x]] = (g - DET_MEAN[1]) / DET_STD[1];
            input[[0, 2, y, x]] = (r - DET_MEAN[2]) / DET_STD[2];
        }
    }

    let input_tensor = Tensor::from_array(input)
        .map_err(|e| OcrError::Inference(format!("Failed to create detection input tensor: {e}")))?;
    let outputs = det_session
        .run(ort::inputs![input_tensor])
        .map_err(|e| OcrError::Inference(format!("DBNet detection inference failed: {e}")))?;

    let first_output = outputs
        .values()
        .next()
        .ok_or_else(|| OcrError::Inference("DBNet detection returned no output tensors".to_string()))?;
    let (shape, data) = first_output
        .try_extract_tensor::<f32>()
        .map_err(|e| OcrError::Inference(format!("Failed to extract DBNet output tensor: {e}")))?;

    let dims: &[i64] = shape;
    if dims.len() < 2 {
        return Err(OcrError::Inference(format!(
            "Unexpected DBNet output rank: {dims:?}"
        )));
    }
    let raw_h = dims[dims.len() - 2];
    let raw_w = dims[dims.len() - 1];
    if raw_h <= 0 || raw_w <= 0 {
        return Ok(Vec::new());
    }
    let out_h = raw_h as usize;
    let out_w = raw_w as usize;
    let Some(pixel_count) = out_h.checked_mul(out_w) else {
        return Err(OcrError::Inference(format!(
            "DBNet output dimensions overflow: {out_h}x{out_w}"
        )));
    };
    if pixel_count == 0 || data.len() < pixel_count {
        return Ok(Vec::new());
    }

    let mut mask = vec![false; pixel_count];
    for i in 0..pixel_count {
        if data[i] > params.thresh {
            mask[i] = true;
        }
    }

    let scale_x = orig_w as f32 / out_w as f32;
    let scale_y = orig_h as f32 / out_h as f32;

    let mut visited = vec![false; out_h * out_w];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut boxes: Vec<DetectedBox> = Vec::new();

    for sy in 0..out_h {
        for sx in 0..out_w {
            let idx = sy * out_w + sx;
            if !mask[idx] || visited[idx] {
                continue;
            }

            visited[idx] = true;
            stack.push((sx, sy));

            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            let mut count: usize = 0;
            let mut prob_sum: f32 = 0.0;
            let mut sum_x: f64 = 0.0;
            let mut sum_y: f64 = 0.0;
            let mut sum_xx: f64 = 0.0;
            let mut sum_yy: f64 = 0.0;
            let mut sum_xy: f64 = 0.0;

            while let Some((cx, cy)) = stack.pop() {
                let cidx = cy * out_w + cx;
                count += 1;
                prob_sum += data[cidx];
                let fx = cx as f64;
                let fy = cy as f64;
                sum_x += fx;
                sum_y += fy;
                sum_xx += fx * fx;
                sum_yy += fy * fy;
                sum_xy += fx * fy;

                if cx < min_x {
                    min_x = cx;
                }
                if cx > max_x {
                    max_x = cx;
                }
                if cy < min_y {
                    min_y = cy;
                }
                if cy > max_y {
                    max_y = cy;
                }

                if cx > 0 && mask[cidx - 1] && !visited[cidx - 1] {
                    visited[cidx - 1] = true;
                    stack.push((cx - 1, cy));
                }
                if cx + 1 < out_w && mask[cidx + 1] && !visited[cidx + 1] {
                    visited[cidx + 1] = true;
                    stack.push((cx + 1, cy));
                }
                if cy > 0 && mask[cidx - out_w] && !visited[cidx - out_w] {
                    visited[cidx - out_w] = true;
                    stack.push((cx, cy - 1));
                }
                if cy + 1 < out_h && mask[cidx + out_w] && !visited[cidx + out_w] {
                    visited[cidx + out_w] = true;
                    stack.push((cx, cy + 1));
                }
            }

            let bw = (max_x - min_x + 1) as f32;
            let bh = (max_y - min_y + 1) as f32;
            if bw < 3.0 || bh < 3.0 || count < 8 {
                continue;
            }

            let mean_score = prob_sum / count as f32;
            if mean_score < params.box_thresh {
                continue;
            }

            // DBNet unclip expansion: distance = area * unclip_ratio / perimeter
            let area = bw * bh;
            let perimeter = 2.0 * (bw + bh);
            let pad = (area * params.unclip_ratio / perimeter).min(bh * 0.9);
            let pad_x = pad * 1.1;
            let pad_y = pad;

            let x0 = ((min_x as f32 - pad_x) * scale_x).clamp(0.0, orig_w as f32);
            let y0 = ((min_y as f32 - pad_y) * scale_y).clamp(0.0, orig_h as f32);
            let x1 = ((max_x as f32 + 1.0 + pad_x) * scale_x).clamp(0.0, orig_w as f32);
            let y1 = ((max_y as f32 + 1.0 + pad_y) * scale_y).clamp(0.0, orig_h as f32);

            if x1 - x0 >= 5.0 && y1 - y0 >= 5.0 {
                let n = count as f64;
                let mx = sum_x / n;
                let my = sum_y / n;
                let mu20 = (sum_xx / n) - mx * mx;
                let mu02 = (sum_yy / n) - my * my;
                let mu11 = (sum_xy / n) - mx * my;
                let angle_rad = if (mu20 - mu02).abs() > 1e-3 || mu11.abs() > 1e-3 {
                    (0.5 * (2.0 * mu11).atan2(mu20 - mu02)) as f32
                } else {
                    0.0
                };
                boxes.push(DetectedBox {
                    x0,
                    y0,
                    x1,
                    y1,
                    angle_rad,
                });
            }
        }
    }

    Ok(boxes)
}

fn classify_and_rotate(cls_session: &mut Session, crop: &RgbImage) -> Result<RgbImage, OcrError> {
    let cw = crop.width();
    let ch = crop.height();
    if cw < 8 || ch < 8 || cw < ch {
        return Ok(crop.clone());
    }

    let cls_h: u32 = 48;
    let cls_w: u32 = 192;
    let resized_w = ((cls_h as f32 * cw as f32 / ch as f32).ceil() as u32).clamp(1, cls_w);
    let resized = image::imageops::resize(crop, resized_w, cls_h, FilterType::Triangle);

    let mut input = Array4::<f32>::zeros((1, 3, cls_h as usize, cls_w as usize));
    for y in 0..cls_h as usize {
        for x in 0..resized_w as usize {
            let p = resized.get_pixel(x as u32, y as u32);
            input[[0, 0, y, x]] = (p[2] as f32 / 255.0 - 0.5) / 0.5;
            input[[0, 1, y, x]] = (p[1] as f32 / 255.0 - 0.5) / 0.5;
            input[[0, 2, y, x]] = (p[0] as f32 / 255.0 - 0.5) / 0.5;
        }
    }

    let tensor = Tensor::from_array(input)
        .map_err(|e| OcrError::Inference(format!("Failed to create CLS input tensor: {e}")))?;
    let outputs = cls_session
        .run(ort::inputs![tensor])
        .map_err(|e| OcrError::Inference(format!("CLS orientation inference failed: {e}")))?;
    let first_output = outputs
        .values()
        .next()
        .ok_or_else(|| OcrError::Inference("CLS classifier returned no output tensors".to_string()))?;
    let (_shape, data) = first_output
        .try_extract_tensor::<f32>()
        .map_err(|e| OcrError::Inference(format!("Failed to extract CLS output tensor: {e}")))?;

    if data.len() >= 2 && data[1] > data[0] && data[1] > CLS_THRESH {
        Ok(image::imageops::rotate180(crop))
    } else {
        Ok(crop.clone())
    }
}

fn decode_ctc_sequence(
    data: &[f32],
    time_steps: usize,
    num_classes: usize,
    keys: &[String],
) -> (String, f32) {
    let mut text = String::new();
    let mut prev_idx: usize = 0;
    let mut score_sum: f32 = 0.0;
    let mut score_count: usize = 0;

    for t in 0..time_steps {
        let row = &data[t * num_classes..(t + 1) * num_classes];
        let mut best_idx = 0usize;
        let mut best_val = f32::NEG_INFINITY;
        for (c, &v) in row.iter().enumerate() {
            if v > best_val {
                best_val = v;
                best_idx = c;
            }
        }

        if best_idx != 0 && best_idx != prev_idx {
            // Convert raw logits to softmax probability if output is outside [0, 1].
            let prob = if (-0.001..=1.001).contains(&best_val) {
                best_val.clamp(0.0, 1.0)
            } else {
                let denom: f32 = row.iter().map(|&v| (v - best_val).exp()).sum();
                if denom > 0.0 {
                    1.0 / denom
                } else {
                    0.0
                }
            };
            if best_idx <= keys.len() {
                text.push_str(&keys[best_idx - 1]);
                score_sum += prob;
                score_count += 1;
            } else if best_idx == keys.len() + 1 {
                text.push(' ');
                score_sum += prob;
                score_count += 1;
            }
        }
        prev_idx = best_idx;
    }

    let confidence = if score_count > 0 {
        score_sum / score_count as f32
    } else {
        0.0
    };
    (text, confidence)
}

fn recognize_crop(
    rec_session: &mut Session,
    rec_height: u32,
    keys: &[String],
    crop: &RgbImage,
) -> Result<(String, f32), OcrError> {
    let cw = crop.width();
    let ch = crop.height();
    if cw < 2 || ch < 2 {
        return Ok((String::new(), 0.0));
    }

    let target_w = ((rec_height as f32 * cw as f32 / ch as f32).ceil() as u32)
        .clamp(REC_MIN_WIDTH, REC_MAX_WIDTH);
    let resized = image::imageops::resize(crop, target_w, rec_height, FilterType::Triangle);

    let w = target_w as usize;
    let h = rec_height as usize;
    let mut input = Array4::<f32>::zeros((1, 3, h, w));
    for y in 0..h {
        for x in 0..w {
            let p = resized.get_pixel(x as u32, y as u32);
            input[[0, 0, y, x]] = (p[2] as f32 / 255.0 - 0.5) / 0.5;
            input[[0, 1, y, x]] = (p[1] as f32 / 255.0 - 0.5) / 0.5;
            input[[0, 2, y, x]] = (p[0] as f32 / 255.0 - 0.5) / 0.5;
        }
    }

    let input_tensor = Tensor::from_array(input)
        .map_err(|e| OcrError::Inference(format!("Failed to create recognition input tensor: {e}")))?;
    let outputs = rec_session
        .run(ort::inputs![input_tensor])
        .map_err(|e| OcrError::Inference(format!("CRNN recognition inference failed: {e}")))?;

    let first_output = outputs
        .values()
        .next()
        .ok_or_else(|| OcrError::Inference("CRNN recognition returned no output tensors".to_string()))?;
    let (shape, data) = first_output
        .try_extract_tensor::<f32>()
        .map_err(|e| OcrError::Inference(format!("Failed to extract CRNN output tensor: {e}")))?;

    let dims: &[i64] = shape;
    if dims.len() < 2 {
        return Err(OcrError::Inference(format!(
            "Unexpected CRNN output rank: {dims:?}"
        )));
    }
    let raw_t = dims[dims.len() - 2];
    let raw_c = dims[dims.len() - 1];
    if raw_t <= 0 || raw_c <= 0 {
        return Ok((String::new(), 0.0));
    }
    let time_steps = raw_t as usize;
    let num_classes = raw_c as usize;
    let Some(total_elems) = time_steps.checked_mul(num_classes) else {
        return Err(OcrError::Inference(format!(
            "CRNN output dimensions overflow: {time_steps}x{num_classes}"
        )));
    };
    if total_elems == 0 || data.len() < total_elems {
        return Ok((String::new(), 0.0));
    }

    Ok(decode_ctc_sequence(data, time_steps, num_classes, keys))
}

fn format_single_region_boxes(mut boxes: Vec<TextBox>) -> (Vec<TextBox>, String) {
    if boxes.is_empty() {
        return (boxes, String::new());
    }

    boxes.sort_by(|a, b| {
        a.y0.partial_cmp(&b.y0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut rows: Vec<Vec<TextBox>> = Vec::new();
    for tb in boxes {
        let cy = 0.5 * (tb.y0 + tb.y1);
        let bh = (tb.y1 - tb.y0).max(1.0);

        let mut placed = false;
        if let Some(row) = rows.last_mut() {
            let row_cy =
                row.iter().map(|b| 0.5 * (b.y0 + b.y1)).sum::<f32>() / row.len() as f32;
            let row_h =
                row.iter().map(|b| (b.y1 - b.y0).max(1.0)).sum::<f32>() / row.len() as f32;
            if (cy - row_cy).abs() <= bh.max(row_h) * 0.55 {
                row.push(tb.clone());
                placed = true;
            }
        }

        if !placed {
            rows.push(vec![tb]);
        }
    }

    let mut ordered = Vec::new();
    let mut lines = Vec::new();
    for mut row in rows {
        row.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal));
        let line_text = row
            .iter()
            .map(|b| b.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !line_text.is_empty() {
            lines.push(line_text);
        }
        ordered.extend(row);
    }

    (ordered, lines.join("\n"))
}

fn find_clean_split(
    boxes: &[TextBox],
    horizontal_axis: bool,
    min_gap: f32,
) -> Option<(Vec<TextBox>, Vec<TextBox>)> {
    if boxes.len() < 2 {
        return None;
    }

    let mut intervals: Vec<(f32, f32)> = boxes
        .iter()
        .map(|b| {
            if horizontal_axis {
                (b.x0, b.x1)
            } else {
                (b.y0, b.y1)
            }
        })
        .collect();
    intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut best_gap = 0.0_f32;
    let mut best_cut = None;
    let mut cur_max = intervals[0].1;

    for &(start, end) in intervals.iter().skip(1) {
        if start > cur_max {
            let gap = start - cur_max;
            if gap >= min_gap && gap > best_gap {
                best_gap = gap;
                best_cut = Some(0.5 * (cur_max + start));
            }
        }
        if end > cur_max {
            cur_max = end;
        }
    }

    let cut = best_cut?;
    let mut first = Vec::new();
    let mut second = Vec::new();
    for tb in boxes {
        let center = if horizontal_axis {
            0.5 * (tb.x0 + tb.x1)
        } else {
            0.5 * (tb.y0 + tb.y1)
        };
        if center < cut {
            first.push(tb.clone());
        } else {
            second.push(tb.clone());
        }
    }
    if first.is_empty() || second.is_empty() {
        return None;
    }
    Some((first, second))
}

fn xy_cut_regions(boxes: Vec<TextBox>, min_x_gap: f32, min_y_gap: f32, depth: usize) -> Vec<Vec<TextBox>> {
    if boxes.len() < 2 || depth >= 6 {
        return if boxes.is_empty() { Vec::new() } else { vec![boxes] };
    }

    // Prefer splitting cleanly on wide vertical gutters first so side-by-side images/cards stay separated.
    if let Some((left, right)) = find_clean_split(&boxes, true, min_x_gap) {
        let mut out = xy_cut_regions(left, min_x_gap, min_y_gap, depth + 1);
        out.extend(xy_cut_regions(right, min_x_gap, min_y_gap, depth + 1));
        return out;
    }

    if let Some((top, bottom)) = find_clean_split(&boxes, false, min_y_gap) {
        let mut out = xy_cut_regions(top, min_x_gap, min_y_gap, depth + 1);
        out.extend(xy_cut_regions(bottom, min_x_gap, min_y_gap, depth + 1));
        return out;
    }

    vec![boxes]
}

fn sort_regions_in_reading_order(mut regions: Vec<Vec<TextBox>>) -> Vec<Vec<TextBox>> {
    if regions.len() <= 1 {
        return regions;
    }

    let mut bounded: Vec<(f32, f32, f32, Vec<TextBox>)> = regions
        .drain(..)
        .map(|reg| {
            let min_x = reg.iter().map(|b| b.x0).fold(f32::INFINITY, f32::min);
            let min_y = reg.iter().map(|b| b.y0).fold(f32::INFINITY, f32::min);
            let max_y = reg.iter().map(|b| b.y1).fold(f32::NEG_INFINITY, f32::max);
            (min_x, min_y, max_y, reg)
        })
        .collect();

    bounded.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.total_cmp(&b.0)));

    // Group into horizontal bands deterministically (avoids non-transitive pairwise sort_by panics).
    let mut bands: Vec<Vec<(f32, f32, f32, Vec<TextBox>)>> = Vec::new();
    for item in bounded {
        let (_x, y0, y1, _) = &item;
        let h = (*y1 - *y0).max(1.0);
        let target_band = bands.iter().position(|band| {
            let band_y0 = band.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
            let band_y1 = band.iter().map(|r| r.2).fold(f32::NEG_INFINITY, f32::max);
            let band_h = (band_y1 - band_y0).max(1.0);
            let overlap = (y1.min(band_y1) - y0.max(band_y0)).max(0.0);
            overlap / h.min(band_h) > 0.35
        });
        if let Some(idx) = target_band {
            bands[idx].push(item);
        } else {
            bands.push(vec![item]);
        }
    }

    bands.sort_by(|a, b| {
        let top_a = a.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
        let top_b = b.iter().map(|r| r.1).fold(f32::INFINITY, f32::min);
        top_a.total_cmp(&top_b)
    });

    let mut ordered_regions = Vec::with_capacity(bands.iter().map(Vec::len).sum());
    for mut band in bands {
        band.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        for (_, _, _, reg) in band {
            ordered_regions.push(reg);
        }
    }
    ordered_regions
}

fn sort_and_format_boxes(boxes: Vec<TextBox>) -> (Vec<TextBox>, String) {
    if boxes.is_empty() {
        return (boxes, String::new());
    }

    let mut heights: Vec<f32> = boxes.iter().map(|b| (b.y1 - b.y0).max(1.0)).collect();
    heights.sort_by(|a, b| a.total_cmp(b));
    let median_h = heights[heights.len() / 2];
    let min_x_gap = (median_h * 2.6).max(36.0);
    let min_y_gap = (median_h * 1.85).max(28.0);

    let mut regions = xy_cut_regions(boxes, min_x_gap, min_y_gap, 0);
    if regions.len() <= 1 {
        return format_single_region_boxes(regions.pop().unwrap_or_default());
    }

    let regions = sort_regions_in_reading_order(regions);

    let mut ordered = Vec::new();
    let mut blocks = Vec::new();
    for reg in regions {
        let (reg_boxes, reg_text) = format_single_region_boxes(reg);
        if !reg_text.trim().is_empty() {
            blocks.push(reg_text);
        }
        ordered.extend(reg_boxes);
    }

    (ordered, blocks.join("\n\n"))
}

struct DetectedCrops {
    width: u32,
    height: u32,
    raw_box_count: usize,
    crops: Vec<(DetectedBox, RgbImage)>,
    page_img: Option<RgbImage>,
}

struct PreparedPageCrops {
    width: u32,
    height: u32,
    full: Option<DetectedCrops>,
    regions: Vec<(u32, u32, DetectedCrops)>,
    residual: Option<DetectedCrops>,
}

fn detect_and_orient_crops(
    engine: &mut OcrEngine,
    img: &RgbImage,
    mode: OcrMode,
    keep_page_img: bool,
) -> Result<DetectedCrops, OcrError> {
    let limit_side = mode.limit_side();
    let raw_boxes = match detect_boxes(&mut engine.det, img, limit_side, engine.det_params) {
        Ok(b) => b,
        Err(_dml_err) if engine.det_gpu => {
            engine.det = fallback_session_to_cpu(
                &engine.models_dir,
                engine.det_model_file,
                engine.intra_threads,
            )?;
            engine.det_gpu = false;
            refresh_engine_backend(engine);
            detect_boxes(&mut engine.det, img, limit_side, engine.det_params)?
        }
        Err(e) => return Err(e),
    };

    let raw_box_count = raw_boxes.len();
    let img_w = img.width();
    let img_h = img.height();
    let mut crops = Vec::with_capacity(raw_box_count);

    for dbox in raw_boxes {
        let cw = (dbox.x1.ceil().min(img_w as f32) - dbox.x0.floor().max(0.0)).max(0.0);
        let ch = (dbox.y1.ceil().min(img_h as f32) - dbox.y0.floor().max(0.0)).max(0.0);
        if cw < 4.0 || ch < 4.0 {
            continue;
        }
        let crop = extract_oriented_crop(img, &dbox);
        let oriented = if let Some(ref mut cls_session) = engine.cls {
            match classify_and_rotate(cls_session, &crop) {
                Ok(o) => o,
                Err(_gpu_err) if engine.cls_gpu => {
                    let cpu_cls = fallback_session_to_cpu(
                        &engine.models_dir,
                        CLS_MODEL_FILE,
                        engine.intra_threads,
                    )?;
                    engine.cls = Some(cpu_cls);
                    engine.cls_gpu = false;
                    refresh_engine_backend(engine);
                    if let Some(ref mut cls_cpu) = engine.cls {
                        classify_and_rotate(cls_cpu, &crop).unwrap_or_else(|_| crop.clone())
                    } else {
                        crop.clone()
                    }
                }
                Err(_) => crop.clone(),
            }
        } else {
            crop
        };
        crops.push((dbox, oriented));
    }

    Ok(DetectedCrops {
        width: img_w,
        height: img_h,
        raw_box_count,
        crops,
        page_img: if keep_page_img {
            Some(img.clone())
        } else {
            None
        },
    })
}

const V5_EXTRA_FALLBACK_PROFILES: &[OcrLangProfile] = &[
    OcrLangProfile::Cyrillic,
    OcrLangProfile::Korean,
    OcrLangProfile::Arabic,
    OcrLangProfile::Devanagari,
];

fn is_weak_v6_box(text: &str, confidence: f32) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || confidence < 0.72 {
        return true;
    }
    if trimmed.contains('\u{FFFD}') || trimmed.contains('□') {
        return true;
    }
    trimmed.chars().filter(|c| c.is_alphanumeric()).count() == 0
}

fn is_cjk_han(ch: char) -> bool {
    matches!(ch, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
}

fn is_latin_or_cyrillic_alpha(ch: char) -> bool {
    matches!(
        ch,
        'A'..='Z'
            | 'a'..='z'
            | '\u{00C0}'..='\u{024F}'
            | '\u{0400}'..='\u{052F}'
    )
}

fn is_clock_hhmm(s: &str) -> bool {
    let Some((hh, mm)) = s.split_once(':') else {
        return false;
    };
    (1..=2).contains(&hh.len())
        && hh.bytes().all(|b| b.is_ascii_digit())
        && mm.len() == 2
        && mm.bytes().all(|b| b.is_ascii_digit())
}

fn strip_isolated_statusbar_cjk(boxes: &mut [TextBox]) {
    let mut latin_cyr_count = 0usize;
    let mut total_han_count = 0usize;
    for tb in boxes.iter() {
        for ch in tb.text.chars() {
            if is_cjk_han(ch) {
                total_han_count += 1;
            } else if is_latin_or_cyrillic_alpha(ch) {
                latin_cyr_count += 1;
            }
        }
    }
    if latin_cyr_count < 40 || total_han_count == 0 || total_han_count > 4 {
        return;
    }

    // Collect clock box positions so adjacent pure-Han icon boxes on the same line are also stripped.
    let clock_anchors: Vec<(f32, f32, f32)> = boxes
        .iter()
        .filter_map(|tb| {
            let trimmed = tb.text.trim();
            let first = trimmed.split_whitespace().next()?;
            is_clock_hhmm(first).then_some((0.5 * (tb.y0 + tb.y1), (tb.y1 - tb.y0).max(1.0), tb.x1))
        })
        .collect();

    for tb in boxes.iter_mut() {
        let trimmed = tb.text.trim();
        if let Some((head, tail)) = trimmed.split_once(char::is_whitespace) {
            if is_clock_hhmm(head) {
                let tail_trimmed = tail.trim();
                let tail_count = tail_trimmed.chars().count();
                if (1..=4).contains(&tail_count) && tail_trimmed.chars().all(is_cjk_han) {
                    tb.text = head.to_string();
                }
            }
            continue;
        }
        let char_count = trimmed.chars().count();
        if (1..=4).contains(&char_count) && trimmed.chars().all(is_cjk_han) {
            let cy = 0.5 * (tb.y0 + tb.y1);
            let bh = (tb.y1 - tb.y0).max(1.0);
            let beside_clock = clock_anchors.iter().any(|&(acy, ah, ax1)| {
                (cy - acy).abs() <= bh.max(ah) * 0.65 && tb.x0 >= ax1 - 8.0
            });
            if beside_clock {
                tb.text.clear();
            }
        }
    }
}

fn profile_matches_script(profile: OcrLangProfile, text: &str) -> bool {
    let count_matching = |pred: fn(char) -> bool| text.chars().filter(|&c| pred(c)).count();
    match profile {
        OcrLangProfile::Cyrillic => count_matching(|c| matches!(c, '\u{0400}'..='\u{052F}')) >= 2,
        OcrLangProfile::Korean => {
            count_matching(|c| {
                matches!(
                    c,
                    '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}'
                )
            }) >= 2
        }
        OcrLangProfile::Arabic => {
            count_matching(|c| {
                matches!(
                    c,
                    '\u{0600}'..='\u{06FF}' | '\u{0750}'..='\u{077F}' | '\u{08A0}'..='\u{08FF}'
                )
            }) >= 2
        }
        OcrLangProfile::Devanagari => count_matching(|c| matches!(c, '\u{0900}'..='\u{097F}')) >= 2,
        _ => true,
    }
}

fn is_meaningful_v5_rescue(text: &str, confidence: f32) -> bool {
    confidence >= 0.70 && text.chars().filter(|c| c.is_alphanumeric()).count() >= 2
}

fn is_valid_v5_script_rescue(
    profile: OcrLangProfile,
    v5_text: &str,
    v5_conf: f32,
    v6_text: &str,
    v6_conf: f32,
) -> bool {
    if !is_meaningful_v5_rescue(v5_text, v5_conf) || !profile_matches_script(profile, v5_text) {
        return false;
    }
    let v5_alnum = v5_text.chars().filter(|c| c.is_alphanumeric()).count();
    let v5_score = v5_alnum as f32 * v5_conf;
    let v6_corrupted = v6_text.contains('□') || v6_text.contains('\u{FFFD}');
    let v6_score = if v6_corrupted {
        0.0
    } else {
        v6_text.chars().filter(|c| c.is_alphanumeric()).count() as f32 * v6_conf
    };
    v5_score > v6_score * 1.05
}

fn page_crops_has_any_crop(page_crops: &[PreparedPageCrops]) -> bool {
    page_crops.iter().any(|pc| {
        pc.full
            .as_ref()
            .map(|dc| !dc.crops.is_empty())
            .unwrap_or(false)
            || pc.regions.iter().any(|(_, _, dc)| !dc.crops.is_empty())
            || pc
                .residual
                .as_ref()
                .map(|dc| !dc.crops.is_empty())
                .unwrap_or(false)
    })
}

fn recognize_crops_raw(
    engine: &mut OcrEngine,
    dc: &DetectedCrops,
) -> Result<Vec<(usize, String, f32)>, OcrError> {
    let mut out = Vec::with_capacity(dc.crops.len());
    for (idx, (_dbox, oriented)) in dc.crops.iter().enumerate() {
        let (text, confidence) =
            match recognize_crop(&mut engine.rec, engine.rec_height, &engine.keys, oriented) {
                Ok(r) => r,
                Err(_dml_err) if engine.rec_gpu => {
                    engine.rec = fallback_session_to_cpu(
                        &engine.models_dir,
                        engine.rec_model_file,
                        engine.intra_threads,
                    )?;
                    engine.rec_gpu = false;
                    refresh_engine_backend(engine);
                    recognize_crop(&mut engine.rec, engine.rec_height, &engine.keys, oriented)?
                }
                Err(e) => return Err(e),
            };
        out.push((idx, text.trim().to_string(), confidence));
    }
    Ok(out)
}

fn raw_recs_to_text_boxes(dc: &DetectedCrops, raw: &[(usize, String, f32)]) -> (Vec<TextBox>, f32) {
    let mut recognized = Vec::new();
    for (idx, text, confidence) in raw {
        if !text.is_empty() && *confidence >= REC_CONF_THRESH {
            let dbox = &dc.crops[*idx].0;
            recognized.push(TextBox {
                x0: dbox.x0,
                y0: dbox.y0,
                x1: dbox.x1,
                y1: dbox.y1,
                text: text.clone(),
                confidence: *confidence,
            });
        }
    }
    strip_isolated_statusbar_cjk(&mut recognized);
    recognized.retain(|tb| !tb.text.is_empty());
    let mean_confidence = if recognized.is_empty() {
        0.0
    } else {
        recognized.iter().map(|tb| tb.confidence).sum::<f32>() / recognized.len() as f32
    };
    (recognized, mean_confidence)
}

fn finalize_detected_crops(
    engine: &mut OcrEngine,
    dc: &DetectedCrops,
    recognized: Vec<TextBox>,
    mean_confidence: f32,
) -> PageOcrData {
    let skip_layout = recognized.is_empty()
        || (engine.layout_mode == OcrLayoutMode::Auto && recognized.len() < 4);
    if !skip_layout {
        if let (Some(ref mut layout_sess), Some(ref page_img)) =
            (&mut engine.doc_layout, &dc.page_img)
        {
            if let Ok(env) = get_ort_env() {
                if let Ok(raw_regions) = layout_sess.detect(env, page_img, engine.intra_threads) {
                    if !raw_regions.is_empty() {
                        let (regions, tables, ordered, raw_text) = apply_neural_layout_to_page(
                            Some(page_img),
                            raw_regions,
                            recognized,
                            engine.table_struct.as_mut(),
                            Some(env),
                            engine.intra_threads,
                        );
                        return PageOcrData {
                            width: dc.width,
                            height: dc.height,
                            boxes: ordered,
                            full_text: raw_text,
                            raw_box_count: dc.raw_box_count,
                            mean_confidence,
                            regions,
                            tables,
                        };
                    }
                }
            }
        }
    }

    let (ordered, raw_text) = sort_and_format_boxes(recognized);
    PageOcrData {
        width: dc.width,
        height: dc.height,
        boxes: ordered,
        full_text: raw_text,
        raw_box_count: dc.raw_box_count,
        mean_confidence,
        regions: Vec::new(),
        tables: Vec::new(),
    }
}

fn recognize_detected_crops(
    engine: &mut OcrEngine,
    dc: &DetectedCrops,
) -> Result<PageOcrData, OcrError> {
    let raw = recognize_crops_raw(engine, dc)?;
    let (recognized, mean_confidence) = raw_recs_to_text_boxes(dc, &raw);
    Ok(finalize_detected_crops(engine, dc, recognized, mean_confidence))
}

fn prepare_page_crops(
    engine: &mut OcrEngine,
    page: &PreparedPage,
    mode: OcrMode,
) -> Result<PreparedPageCrops, OcrError> {
    let keep_img = engine.doc_layout.is_some();
    if let Some(ref full_img) = page.full_image {
        let dc = detect_and_orient_crops(engine, full_img, mode, keep_img)?;
        return Ok(PreparedPageCrops {
            width: page.width,
            height: page.height,
            full: Some(dc),
            regions: Vec::new(),
            residual: None,
        });
    }
    let mut regions = Vec::with_capacity(page.region_crops.len());
    for (x0, y0, crop) in &page.region_crops {
        let dc = detect_and_orient_crops(engine, crop, mode, false)?;
        regions.push((*x0, *y0, dc));
    }
    let residual = match page.residual_image {
        Some(ref img) => Some(detect_and_orient_crops(engine, img, mode, false)?),
        None => None,
    };
    Ok(PreparedPageCrops {
        width: page.width,
        height: page.height,
        full: None,
        regions,
        residual,
    })
}

fn recognize_prepared_page_crops(
    engine: &mut OcrEngine,
    pc: &PreparedPageCrops,
) -> Result<PageOcrData, OcrError> {
    if let Some(ref dc) = pc.full {
        return recognize_detected_crops(engine, dc);
    }

    let mut all_boxes = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    let mut region_blocks: Vec<String> = Vec::new();
    let mut total_raw = 0usize;
    let mut conf_sum = 0.0_f32;

    for (idx, (x0, y0, dc)) in pc.regions.iter().enumerate() {
        let crop_data = recognize_detected_crops(engine, dc)?;
        total_raw += crop_data.raw_box_count;
        let ox = *x0 as f32;
        let oy = *y0 as f32;
        for tb in crop_data.boxes {
            conf_sum += tb.confidence;
            all_boxes.push(TextBox {
                x0: tb.x0 + ox,
                y0: tb.y0 + oy,
                x1: tb.x1 + ox,
                y1: tb.y1 + oy,
                text: tb.text,
                confidence: tb.confidence,
            });
        }
        let trimmed = crop_data.full_text.trim();
        if !trimmed.is_empty() {
            region_blocks.push(format!("--- Imagen {} ---\n{trimmed}", idx + 1));
        }
    }

    if let Some(ref dc) = pc.residual {
        let residual_data = recognize_detected_crops(engine, dc)?;
        total_raw += residual_data.raw_box_count;
        if !residual_data.full_text.trim().is_empty() {
            sections.push(residual_data.full_text.trim().to_string());
        }
        for tb in residual_data.boxes {
            conf_sum += tb.confidence;
            all_boxes.push(tb);
        }
    }
    sections.extend(region_blocks);

    let mean_confidence = if all_boxes.is_empty() {
        0.0
    } else {
        conf_sum / all_boxes.len() as f32
    };

    Ok(PageOcrData {
        width: pc.width,
        height: pc.height,
        boxes: all_boxes,
        full_text: sections.join("\n\n"),
        raw_box_count: total_raw,
        mean_confidence,
        regions: Vec::new(),
        tables: Vec::new(),
    })
}

fn ocr_preprocessed_image(
    engine: &mut OcrEngine,
    img: &RgbImage,
    mode: OcrMode,
) -> Result<PageOcrData, OcrError> {
    let dc = detect_and_orient_crops(engine, img, mode, engine.doc_layout.is_some())?;
    recognize_detected_crops(engine, &dc)
}

fn ocr_prepared_page(
    engine: &mut OcrEngine,
    page: &PreparedPage,
    mode: OcrMode,
) -> Result<PageOcrData, OcrError> {
    let pc = prepare_page_crops(engine, page, mode)?;
    recognize_prepared_page_crops(engine, &pc)
}

fn format_multipage_text(page_texts: Vec<String>) -> String {
    let joined = if page_texts.len() == 1 {
        page_texts.into_iter().next().unwrap_or_default()
    } else {
        page_texts
            .into_iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(format!("=== Página {} ===\n{t}", idx + 1))
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    postprocess_ocr_text(&joined)
}

fn score_pages_quality(pages: &[PageOcrData]) -> (f32, usize, usize) {
    let total_raw: usize = pages.iter().map(|p| p.raw_box_count).sum();
    let total_kept: usize = pages.iter().map(|p| p.boxes.len()).sum();
    let total_conf: f32 = pages
        .iter()
        .map(|p| p.mean_confidence * p.boxes.len() as f32)
        .sum();
    let mean_conf = if total_kept > 0 {
        total_conf / total_kept as f32
    } else {
        0.0
    };
    (mean_conf, total_kept, total_raw)
}

fn run_pages_with_profile(
    pages: &[PreparedPage],
    mode: OcrMode,
    gpu_mode: GpuMode,
    profile: OcrLangProfile,
    intra_threads: Option<usize>,
    model_version: OcrModelVersion,
    layout_mode: OcrLayoutMode,
) -> Result<(Vec<PageOcrData>, String, String), OcrError> {
    let mut used_profile = profile.profile_id().to_string();
    let (data, backend) = with_engine(
        gpu_mode,
        profile,
        intra_threads,
        model_version,
        layout_mode,
        |engine| {
            used_profile = engine.profile_id.clone();
            let mut results = Vec::with_capacity(pages.len());
            for page in pages {
                results.push(ocr_prepared_page(engine, page, mode)?);
            }
            Ok(results)
        },
    )?;
    Ok((data, backend, used_profile))
}

fn auto_latin_needs_fallback(
    pages: &[PageOcrData],
    latin_conf: f32,
    latin_kept: usize,
    latin_raw: usize,
) -> bool {
    if latin_raw == 0 {
        return false;
    }
    let mut non_ws = 0usize;
    let mut alpha = 0usize;
    for p in pages {
        for c in p.full_text.chars() {
            if !c.is_whitespace() {
                non_ws += 1;
                if c.is_alphabetic() {
                    alpha += 1;
                }
            }
        }
    }
    let alpha_ratio = if non_ws > 0 {
        alpha as f32 / non_ws as f32
    } else {
        0.0
    };
    let avg_chars_per_box = non_ws as f32 / latin_raw.max(1) as f32;

    latin_conf < 0.76
        || (latin_kept * 10) < (latin_raw * 7)
        || (latin_raw >= 4 && (alpha_ratio < 0.55 || avg_chars_per_box < 6.0))
}

fn auto_candidate_score(pages: &[PageOcrData], mean_conf: f32) -> f32 {
    let meaningful: usize = pages
        .iter()
        .flat_map(|p| p.full_text.chars())
        .filter(|c| c.is_alphabetic() || c.is_numeric())
        .count();
    meaningful as f32 * mean_conf
}

fn run_pages_auto_fallback(
    pages: &[PreparedPage],
    options: &OcrOptions,
) -> Result<(Vec<PageOcrData>, String, String), OcrError> {
    if options.lang != OcrLangProfile::Auto || options.model_version == OcrModelVersion::V6 {
        return run_pages_with_profile(
            pages,
            options.mode,
            options.gpu_mode,
            options.lang,
            options.intra_threads,
            options.model_version,
            options.layout_mode,
        );
    }

    // If unified PP-OCRv6 is installed in Auto mode, run a single unified pass with optional
    // fallback/rescue from installed PP-OCRv5 extra script packs (Cyrillic/Korean/Arabic/Devanagari).
    if options.model_version == OcrModelVersion::Auto {
        if let Ok(dir) = resolve_models_dir() {
            if find_v6_models(&dir).is_some() {
                let (
                    (mut v6_pages, page_crops, mut raw_per_page, models_dir, v6_profile_id),
                    v6_backend,
                ) = with_engine(
                    options.gpu_mode,
                    OcrLangProfile::Auto,
                    options.intra_threads,
                    OcrModelVersion::V6,
                    options.layout_mode,
                    |engine| {
                        let mut results = Vec::with_capacity(pages.len());
                        let mut crops_all = Vec::with_capacity(pages.len());
                        let mut raw_all: Vec<Option<Vec<(usize, String, f32)>>> =
                            Vec::with_capacity(pages.len());
                        for page in pages {
                            let pc = prepare_page_crops(engine, page, options.mode)?;
                            if let Some(ref dc) = pc.full {
                                let raw = recognize_crops_raw(engine, dc)?;
                                let (recognized, mean_conf) = raw_recs_to_text_boxes(dc, &raw);
                                results.push(finalize_detected_crops(
                                    engine, dc, recognized, mean_conf,
                                ));
                                raw_all.push(Some(raw));
                            } else {
                                results.push(recognize_prepared_page_crops(engine, &pc)?);
                                raw_all.push(None);
                            }
                            crops_all.push(pc);
                        }
                        Ok((
                            results,
                            crops_all,
                            raw_all,
                            engine.models_dir.clone(),
                            engine.profile_id.clone(),
                        ))
                    },
                )?;

                let extra_v5_packs: Vec<OcrLangProfile> = if models_dir.join(DET_MODEL_FILE).is_file()
                {
                    V5_EXTRA_FALLBACK_PROFILES
                        .iter()
                        .copied()
                        .filter(|p| {
                            let (rec_file, keys_file) = p.rec_and_keys();
                            models_dir.join(rec_file).is_file()
                                && models_dir.join(keys_file).is_file()
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                if extra_v5_packs.is_empty() || !page_crops_has_any_crop(&page_crops) {
                    return Ok((v6_pages, v6_backend, v6_profile_id));
                }

                let (v6_conf, v6_kept, v6_raw) = score_pages_quality(&v6_pages);
                if auto_latin_needs_fallback(&v6_pages, v6_conf, v6_kept, v6_raw) {
                    let mut best_score = auto_candidate_score(&v6_pages, v6_conf);
                    let mut best = (v6_pages, v6_backend, v6_profile_id);
                    let mut best_is_v5_override = false;
                    for profile in extra_v5_packs {
                        if let Ok((cand_pages, cand_backend)) = with_engine(
                            options.gpu_mode,
                            profile,
                            options.intra_threads,
                            OcrModelVersion::V5,
                            OcrLayoutMode::Geometric,
                            |engine| {
                                let mut results = Vec::with_capacity(page_crops.len());
                                for pc in &page_crops {
                                    results.push(recognize_prepared_page_crops(engine, pc)?);
                                }
                                Ok(results)
                            },
                        ) {
                            let (cand_conf, _, _) = score_pages_quality(&cand_pages);
                            let cand_score = auto_candidate_score(&cand_pages, cand_conf);
                            if cand_score > best_score {
                                best = (cand_pages, cand_backend, profile.profile_id().to_string());
                                best_score = cand_score;
                                best_is_v5_override = true;
                            }
                        }
                    }
                    if best_is_v5_override && options.layout_mode != OcrLayoutMode::Geometric {
                        let _ = with_engine(
                            options.gpu_mode,
                            OcrLangProfile::Auto,
                            options.intra_threads,
                            OcrModelVersion::V6,
                            options.layout_mode,
                            |engine| {
                                for (pi, page) in best.0.iter_mut().enumerate() {
                                    if let Some(ref dc) = page_crops[pi].full {
                                        let boxes = std::mem::take(&mut page.boxes);
                                        let mc = page.mean_confidence;
                                        *page = finalize_detected_crops(engine, dc, boxes, mc);
                                    }
                                }
                                Ok(())
                            },
                        );
                    }
                    return Ok(best);
                }

                // Mixed-page per-crop rescue: only re-run weak v6 boxes through installed v5 script packs.
                let mut weak_targets: Vec<(usize, usize)> = Vec::new();
                for (pi, raw_opt) in raw_per_page.iter().enumerate() {
                    if let Some(raw) = raw_opt {
                        for (ci, text, conf) in raw {
                            if is_weak_v6_box(text, *conf) {
                                weak_targets.push((pi, *ci));
                            }
                        }
                    }
                }
                if weak_targets.is_empty() {
                    return Ok((v6_pages, v6_backend, v6_profile_id));
                }

                let mut best_rescues: HashMap<(usize, usize), (String, f32, f32)> = HashMap::new();
                for profile in extra_v5_packs {
                    let _ = with_engine(
                        options.gpu_mode,
                        profile,
                        options.intra_threads,
                        OcrModelVersion::V5,
                        OcrLayoutMode::Geometric,
                        |engine| {
                            for &(pi, ci) in &weak_targets {
                                let (v6_text, v6_conf) = raw_per_page[pi]
                                    .as_ref()
                                    .and_then(|raw| {
                                        raw.iter()
                                            .find(|(idx, _, _)| *idx == ci)
                                            .map(|(_, t, c)| (t.as_str(), *c))
                                    })
                                    .unwrap_or(("", 0.0));
                                if let Some(ref dc) = page_crops[pi].full {
                                    let oriented = &dc.crops[ci].1;
                                    if let Ok((txt, conf)) = recognize_crop(
                                        &mut engine.rec,
                                        engine.rec_height,
                                        &engine.keys,
                                        oriented,
                                    ) {
                                        let trimmed = txt.trim();
                                        if is_valid_v5_script_rescue(
                                            profile, trimmed, conf, v6_text, v6_conf,
                                        ) {
                                            let alnum = trimmed
                                                .chars()
                                                .filter(|c| c.is_alphanumeric())
                                                .count();
                                            let score = alnum as f32 * conf;
                                            let replace = best_rescues
                                                .get(&(pi, ci))
                                                .map(|(_, _, prev)| score > *prev)
                                                .unwrap_or(true);
                                            if replace {
                                                best_rescues.insert(
                                                    (pi, ci),
                                                    (trimmed.to_string(), conf, score),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(())
                        },
                    );
                }

                if !best_rescues.is_empty() {
                    let mut touched_pages = vec![false; v6_pages.len()];
                    for ((pi, ci), (txt, conf, _)) in best_rescues {
                        if let Some(Some(raw)) = raw_per_page.get_mut(pi) {
                            if let Some(entry) = raw.iter_mut().find(|(idx, _, _)| *idx == ci) {
                                entry.1 = txt;
                                entry.2 = conf;
                                touched_pages[pi] = true;
                            }
                        }
                    }
                    let _ = with_engine(
                        options.gpu_mode,
                        OcrLangProfile::Auto,
                        options.intra_threads,
                        OcrModelVersion::V6,
                        options.layout_mode,
                        |engine| {
                            for (pi, touched) in touched_pages.into_iter().enumerate() {
                                if !touched {
                                    continue;
                                }
                                if let (Some(ref dc), Some(ref raw)) =
                                    (&page_crops[pi].full, &raw_per_page[pi])
                                {
                                    let (recognized, mean_conf) = raw_recs_to_text_boxes(dc, raw);
                                    v6_pages[pi] = finalize_detected_crops(
                                        engine, dc, recognized, mean_conf,
                                    );
                                }
                            }
                            Ok(())
                        },
                    );
                }

                return Ok((v6_pages, v6_backend, v6_profile_id));
            }
        }
    }

    // Run det + cls + Latin rec in one pass and reuse the oriented crops across any fallback packs.
    let ((latin_pages, page_crops, models_dir), latin_backend) = with_engine(
        options.gpu_mode,
        OcrLangProfile::Latin,
        options.intra_threads,
        OcrModelVersion::V5,
        options.layout_mode,
        |engine| {
            let mut results = Vec::with_capacity(pages.len());
            let mut crops_all = Vec::with_capacity(pages.len());
            for page in pages {
                let pc = prepare_page_crops(engine, page, options.mode)?;
                results.push(recognize_prepared_page_crops(engine, &pc)?);
                crops_all.push(pc);
            }
            Ok((results, crops_all, engine.models_dir.clone()))
        },
    )?;
    let (latin_conf, latin_kept, latin_raw) = score_pages_quality(&latin_pages);

    let mut best = (
        latin_pages,
        latin_backend,
        OcrLangProfile::Latin.profile_id().to_string(),
    );
    if !auto_latin_needs_fallback(&best.0, latin_conf, latin_kept, latin_raw) {
        return Ok(best);
    }

    let mut best_score = auto_candidate_score(&best.0, latin_conf);
    for profile in [
        OcrLangProfile::Multi,
        OcrLangProfile::Cyrillic,
        OcrLangProfile::Korean,
        OcrLangProfile::Arabic,
        OcrLangProfile::Devanagari,
    ] {
        let (rec_file, _) = profile.rec_and_keys();
        if !models_dir.join(rec_file).is_file() {
            continue;
        }
        if let Ok((cand_pages, cand_backend)) = with_engine(
            options.gpu_mode,
            profile,
            options.intra_threads,
            OcrModelVersion::V5,
            options.layout_mode,
            |engine| {
                let mut results = Vec::with_capacity(page_crops.len());
                for pc in &page_crops {
                    results.push(recognize_prepared_page_crops(engine, pc)?);
                }
                Ok(results)
            },
        ) {
            let (cand_conf, _, _) = score_pages_quality(&cand_pages);
            let cand_score = auto_candidate_score(&cand_pages, cand_conf);
            if cand_score > best_score {
                best = (cand_pages, cand_backend, profile.profile_id().to_string());
                best_score = cand_score;
            }
        }
    }

    Ok(best)
}

/// Runs OCR on an image or PDF file using the Latin language pack.
pub fn run_ocr(
    path: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
) -> Result<OcrResult, OcrError> {
    run_ocr_with_lang(path, mode, gpu_mode, OcrLangProfile::Latin)
}

/// Runs OCR on an image or PDF file with the specified language profile.
pub fn run_ocr_with_lang(
    path: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
    lang: OcrLangProfile,
) -> Result<OcrResult, OcrError> {
    let options = OcrOptions {
        mode,
        gpu_mode,
        lang,
        ..Default::default()
    };
    Ok(ocr_file_structured(path, &options)?.summary)
}

/// Runs OCR on an image or PDF file and returns full structured output (boxes, regions, tables).
pub fn ocr_file_structured(
    path: impl AsRef<Path>,
    options: &OcrOptions,
) -> Result<OcrStructuredResult, OcrError> {
    let start = Instant::now();
    let input_path = path.as_ref();
    let pages = load_input_pages(input_path, options.mode)?;
    // Preprocess outside the global ENGINE_CACHE mutex to avoid blocking concurrent inference.
    let prepared: Vec<PreparedPage> = pages.iter().map(prepare_page).collect();
    let (pages_ocr, backend, used_profile) = run_pages_auto_fallback(&prepared, options)?;
    Ok(pages_to_structured_result(
        pages_ocr,
        backend,
        used_profile,
        start.elapsed().as_millis() as u64,
    ))
}

fn pages_to_structured_result(
    pages_ocr: Vec<PageOcrData>,
    backend: String,
    profile: String,
    duration_ms: u64,
) -> OcrStructuredResult {
    let page_count = pages_ocr.len() as u32;
    let text = format_multipage_text(pages_ocr.iter().map(|p| p.full_text.clone()).collect());
    let pages = pages_ocr
        .into_iter()
        .enumerate()
        .map(|(page_index, p)| OcrPage {
            page_index,
            width: p.width,
            height: p.height,
            text: postprocess_ocr_text(&p.full_text),
            mean_confidence: p.mean_confidence,
            boxes: p
                .boxes
                .into_iter()
                .map(|tb| OcrBox {
                    x0: tb.x0,
                    y0: tb.y0,
                    x1: tb.x1,
                    y1: tb.y1,
                    text: tb.text,
                    confidence: tb.confidence,
                })
                .collect(),
            regions: p.regions,
            tables: p.tables,
        })
        .collect();
    OcrStructuredResult {
        summary: OcrResult {
            text,
            pages: page_count,
            backend,
            profile,
            duration_ms,
        },
        pages,
    }
}

/// Decodes image bytes and returns structured per-page/per-box OCR output.
pub fn ocr_image_bytes_structured(
    bytes: &[u8],
    options: &OcrOptions,
) -> Result<OcrStructuredResult, OcrError> {
    let start = Instant::now();
    let rgb = image::load_from_memory(bytes)
        .map_err(|e| OcrError::Image(format!("Failed to decode image bytes: {e}")))?
        .to_rgb8();
    let page = RenderedPdfPage {
        image: rgb,
        image_regions: Vec::new(),
    };
    let prepared = vec![prepare_page(&page)];
    let (pages_ocr, backend, used_profile) = run_pages_auto_fallback(&prepared, options)?;
    Ok(pages_to_structured_result(
        pages_ocr,
        backend,
        used_profile,
        start.elapsed().as_millis() as u64,
    ))
}

/// Renders PDF bytes and returns structured per-page/per-box OCR output.
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
pub fn ocr_pdf_bytes_structured(
    pdf_bytes: &[u8],
    options: &OcrOptions,
) -> Result<OcrStructuredResult, OcrError> {
    let start = Instant::now();
    let rendered = render_pdf_bytes_with_regions(pdf_bytes, options.mode.pdf_dpi())?;
    let prepared: Vec<PreparedPage> = rendered.iter().map(prepare_page).collect();
    let (pages_ocr, backend, used_profile) = run_pages_auto_fallback(&prepared, options)?;
    Ok(pages_to_structured_result(
        pages_ocr,
        backend,
        used_profile,
        start.elapsed().as_millis() as u64,
    ))
}

/// Decodes image bytes and runs OCR using the cached engine pool.
pub fn ocr_image_bytes(bytes: &[u8], options: &OcrOptions) -> Result<OcrResult, OcrError> {
    Ok(ocr_image_bytes_structured(bytes, options)?.summary)
}

/// Renders PDF bytes and runs OCR across all pages using the cached engine pool.
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
pub fn ocr_pdf_bytes(pdf_bytes: &[u8], options: &OcrOptions) -> Result<OcrResult, OcrError> {
    Ok(ocr_pdf_bytes_structured(pdf_bytes, options)?.summary)
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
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

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn needs_unicode_actual_text(s: &str) -> bool {
    s.chars().any(|ch| !is_win_ansi_char(ch))
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn encode_utf16be_hex_with_bom(s: &str) -> String {
    let mut out = String::with_capacity(4 + s.len() * 4);
    out.push_str("FEFF");
    for u in s.encode_utf16() {
        out.push_str(&format!("{u:04X}"));
    }
    out
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn pdf_escape_winansi(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.extend_from_slice(b"\\\\"),
            '(' => out.extend_from_slice(b"\\("),
            ')' => out.extend_from_slice(b"\\)"),
            c if (0x20..=0x7E).contains(&(c as u32)) => out.push(c as u8),
            c if (0xA0..=0xFF).contains(&(c as u32)) => out.push(c as u8),
            _ => out.push(b'?'),
        }
    }
    out
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn build_invisible_text_stream(
    boxes: &[TextBox],
    img_w: u32,
    img_h: u32,
    llx: f32,
    lly: f32,
    page_w: f32,
    page_h: f32,
    font_name: &str,
) -> Vec<u8> {
    if img_w == 0 || img_h == 0 || boxes.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"q\nBT\n3 Tr\n");

    let iw = img_w as f32;
    let ih = img_h as f32;

    for tb in boxes {
        let escaped = pdf_escape_winansi(&tb.text);
        if escaped.is_empty() {
            continue;
        }
        let px = llx + (tb.x0 / iw) * page_w;
        let box_h_pt = ((tb.y1 - tb.y0) / ih) * page_h;
        let box_w_pt = ((tb.x1 - tb.x0) / iw) * page_w;
        let py = lly + ((ih - tb.y1) / ih) * page_h + box_h_pt * 0.12;
        let font_size = (box_h_pt * 0.82).clamp(4.0, 200.0);

        let est_w = (tb.text.chars().count().max(1) as f32) * font_size * 0.52;
        let tz = if est_w > 0.1 && box_w_pt > 1.0 {
            ((box_w_pt / est_w) * 100.0).clamp(40.0, 250.0)
        } else {
            100.0
        };

        let header = format!(
            "/{font_name} {font_size:.2} Tf\n{tz:.1} Tz\n1 0 0 1 {px:.2} {py:.2} Tm\n"
        );
        out.extend_from_slice(header.as_bytes());
        if needs_unicode_actual_text(&tb.text) {
            let hex = encode_utf16be_hex_with_bom(&tb.text);
            out.extend_from_slice(
                format!("/Span <</ActualText <{hex}>>> BDC\n(X) Tj\nEMC\n").as_bytes(),
            );
        } else {
            out.push(b'(');
            out.extend_from_slice(&escaped);
            out.extend_from_slice(b") Tj\n");
        }
    }

    out.extend_from_slice(b"ET\nQ\n");
    out
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn ensure_helvetica_font(doc: &mut Document, page_id: ObjectId) -> Result<String, OcrError> {
    let font_name = "RalvahOcrF1";
    let mut font_dict = Dictionary::new();
    font_dict.set("Type", "Font");
    font_dict.set("Subtype", "Type1");
    font_dict.set("BaseFont", "Helvetica");
    font_dict.set("Encoding", "WinAnsiEncoding");
    let font_id = doc.add_object(font_dict);

    let res_obj = {
        let page_dict = doc
            .get_object(page_id)
            .and_then(Object::as_dict)
            .map_err(|e| OcrError::Pdf(format!("Failed to access PDF page dictionary: {e}")))?;
        page_dict.get(b"Resources").ok().cloned()
    };

    match res_obj {
        None => {
            let mut resources = Dictionary::new();
            let mut fonts = Dictionary::new();
            fonts.set(font_name, font_id);
            resources.set("Font", fonts);
            let page_dict = doc
                .get_object_mut(page_id)
                .and_then(Object::as_dict_mut)
                .map_err(|e| OcrError::Pdf(format!("Failed to access PDF page dictionary: {e}")))?;
            page_dict.set("Resources", resources);
        }
        Some(Object::Reference(res_id)) => {
            let font_entry = doc
                .get_object(res_id)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|d| d.get(b"Font").ok().cloned());
            match font_entry {
                Some(Object::Reference(font_dict_id)) => {
                    let fonts = doc
                        .get_object_mut(font_dict_id)
                        .and_then(Object::as_dict_mut)
                        .map_err(|e| {
                            OcrError::Pdf(format!("Failed to access indirect Font dict: {e}"))
                        })?;
                    fonts.set(font_name, font_id);
                }
                Some(Object::Dictionary(mut fonts)) => {
                    fonts.set(font_name, font_id);
                    let res_dict = doc
                        .get_object_mut(res_id)
                        .and_then(Object::as_dict_mut)
                        .map_err(|e| {
                            OcrError::Pdf(format!("Failed to access indirect Resources dict: {e}"))
                        })?;
                    res_dict.set("Font", fonts);
                }
                _ => {
                    let mut fonts = Dictionary::new();
                    fonts.set(font_name, font_id);
                    let res_dict = doc
                        .get_object_mut(res_id)
                        .and_then(Object::as_dict_mut)
                        .map_err(|e| {
                            OcrError::Pdf(format!("Failed to access indirect Resources dict: {e}"))
                        })?;
                    res_dict.set("Font", fonts);
                }
            }
        }
        Some(Object::Dictionary(mut res_dict)) => {
            insert_font_into_resources(doc, &mut res_dict, font_name, font_id)?;
            let page_dict = doc
                .get_object_mut(page_id)
                .and_then(Object::as_dict_mut)
                .map_err(|e| OcrError::Pdf(format!("Failed to update page dictionary: {e}")))?;
            page_dict.set("Resources", res_dict);
        }
        Some(_) => {
            let mut resources = Dictionary::new();
            let mut fonts = Dictionary::new();
            fonts.set(font_name, font_id);
            resources.set("Font", fonts);
            let page_dict = doc
                .get_object_mut(page_id)
                .and_then(Object::as_dict_mut)
                .map_err(|e| OcrError::Pdf(format!("Failed to replace page Resources: {e}")))?;
            page_dict.set("Resources", resources);
        }
    }

    Ok(font_name.to_string())
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn insert_font_into_resources(
    doc: &mut Document,
    res_dict: &mut Dictionary,
    font_name: &str,
    font_id: ObjectId,
) -> Result<(), OcrError> {
    match res_dict.get(b"Font").ok().cloned() {
        Some(Object::Reference(font_dict_id)) => {
            let fonts = doc
                .get_object_mut(font_dict_id)
                .and_then(Object::as_dict_mut)
                .map_err(|e| OcrError::Pdf(format!("Failed to access indirect Font dict: {e}")))?;
            fonts.set(font_name, font_id);
        }
        Some(Object::Dictionary(mut fonts)) => {
            fonts.set(font_name, font_id);
            res_dict.set("Font", fonts);
        }
        _ => {
            let mut fonts = Dictionary::new();
            fonts.set(font_name, font_id);
            res_dict.set("Font", fonts);
        }
    }
    Ok(())
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn parse_pdf_rect(arr: &[Object]) -> Option<[f32; 4]> {
    if arr.len() < 4 {
        return None;
    }
    let num = |o: &Object| -> f32 {
        match o {
            Object::Integer(i) => *i as f32,
            Object::Real(f) => *f as f32,
            _ => 0.0,
        }
    };
    Some([num(&arr[0]), num(&arr[1]), num(&arr[2]), num(&arr[3])])
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn find_inherited_box(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<[f32; 4]> {
    let mut current = Some(page_id);
    while let Some(id) = current {
        if let Ok(dict) = doc.get_dictionary(id) {
            if let Ok(obj) = dict.get(key) {
                let rect = match obj {
                    Object::Array(arr) => parse_pdf_rect(arr),
                    Object::Reference(r) => doc
                        .get_object(*r)
                        .ok()
                        .and_then(|o| o.as_array().ok())
                        .and_then(|arr| parse_pdf_rect(arr)),
                    _ => None,
                };
                if rect.is_some() {
                    return rect;
                }
            }
            current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
        } else {
            break;
        }
    }
    None
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn get_page_crop_or_mediabox(doc: &Document, page_id: ObjectId) -> [f32; 4] {
    find_inherited_box(doc, page_id, b"CropBox")
        .or_else(|| find_inherited_box(doc, page_id, b"MediaBox"))
        .unwrap_or([0.0, 0.0, 612.0, 792.0])
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn save_image_as_searchable_pdf(
    img: &RgbImage,
    page_data: &PageOcrData,
    output_path: &Path,
) -> Result<(), OcrError> {
    let mut jpeg_bytes = Vec::new();
    DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut Cursor::new(&mut jpeg_bytes), ImageFormat::Jpeg)
        .map_err(|e| OcrError::Image(format!("Failed to encode image as JPEG: {e}")))?;

    let w_px = img.width();
    let h_px = img.height();
    let page_w = (w_px as f32 * 0.75).max(72.0);
    let page_h = (h_px as f32 * 0.75).max(72.0);

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();

    let mut img_dict = Dictionary::new();
    img_dict.set("Type", "XObject");
    img_dict.set("Subtype", "Image");
    img_dict.set("Width", w_px as i64);
    img_dict.set("Height", h_px as i64);
    img_dict.set("ColorSpace", "DeviceRGB");
    img_dict.set("BitsPerComponent", 8i64);
    img_dict.set("Filter", "DCTDecode");
    let img_id = doc.add_object(Stream::new(img_dict, jpeg_bytes));

    let mut font_dict = Dictionary::new();
    font_dict.set("Type", "Font");
    font_dict.set("Subtype", "Type1");
    font_dict.set("BaseFont", "Helvetica");
    font_dict.set("Encoding", "WinAnsiEncoding");
    let font_id = doc.add_object(font_dict);

    let mut content_bytes =
        format!("q\n{page_w:.2} 0 0 {page_h:.2} 0 0 cm\n/Im1 Do\nQ\n").into_bytes();
    let text_bytes = build_invisible_text_stream(
        &page_data.boxes,
        page_data.width,
        page_data.height,
        0.0,
        0.0,
        page_w,
        page_h,
        "F1",
    );
    content_bytes.extend_from_slice(&text_bytes);
    let content_id = doc.add_object(Stream::new(Dictionary::new(), content_bytes));

    let mut xobjects = Dictionary::new();
    xobjects.set("Im1", img_id);
    let mut fonts = Dictionary::new();
    fonts.set("F1", font_id);
    let mut resources = Dictionary::new();
    resources.set("XObject", xobjects);
    resources.set("Font", fonts);

    let mut page_dict = Dictionary::new();
    page_dict.set("Type", "Page");
    page_dict.set("Parent", pages_id);
    page_dict.set(
        "MediaBox",
        vec![0.into(), 0.into(), page_w.into(), page_h.into()],
    );
    page_dict.set("Resources", resources);
    page_dict.set("Contents", content_id);
    let page_id = doc.add_object(page_dict);

    let mut pages_dict = Dictionary::new();
    pages_dict.set("Type", "Pages");
    pages_dict.set("Kids", vec![page_id.into()]);
    pages_dict.set("Count", 1i64);
    doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

    let mut catalog = Dictionary::new();
    catalog.set("Type", "Catalog");
    catalog.set("Pages", pages_id);
    let catalog_id = doc.add_object(catalog);
    doc.trailer.set("Root", catalog_id);

    doc.save(output_path).map_err(|e| {
        OcrError::Pdf(format!(
            "Failed to save searchable PDF {}: {e}",
            output_path.display()
        ))
    })?;
    Ok(())
}

#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
fn apply_searchable_text_layers(
    doc: &mut Document,
    pages_ocr: &[PageOcrData],
) -> Result<(), OcrError> {
    let pages: BTreeMap<u32, ObjectId> = doc.get_pages();
    for ((_page_num, page_id), page_data) in pages.into_iter().zip(pages_ocr.iter()) {
        if page_data.boxes.is_empty() {
            continue;
        }
        let font_name = ensure_helvetica_font(doc, page_id)?;
        let [llx, lly, urx, ury] = get_page_crop_or_mediabox(doc, page_id);
        let page_w = (urx - llx).abs().max(1.0);
        let page_h = (ury - lly).abs().max(1.0);
        let stream_bytes = build_invisible_text_stream(
            &page_data.boxes,
            page_data.width,
            page_data.height,
            llx.min(urx),
            lly.min(ury),
            page_w,
            page_h,
            &font_name,
        );
        if !stream_bytes.is_empty() {
            doc.add_page_contents(page_id, stream_bytes)
                .map_err(|e| OcrError::Pdf(format!("Failed to add OCR text layer to page: {e}")))?;
        }
    }
    Ok(())
}

/// Generates a searchable PDF (invisible WinAnsi text layer) from an image or PDF using Latin OCR.
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
pub fn save_searchable_pdf(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
) -> Result<PathBuf, OcrError> {
    save_searchable_pdf_with_lang(path, output_path, mode, gpu_mode, OcrLangProfile::Latin)
}

/// Generates a searchable PDF (invisible WinAnsi text layer) from an image or PDF.
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
pub fn save_searchable_pdf_with_lang(
    path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
    lang: OcrLangProfile,
) -> Result<PathBuf, OcrError> {
    let input_path = path.as_ref();
    let out_path = output_path.as_ref();
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let pages_input = load_input_pages(input_path, mode)?;
    let prepared: Vec<PreparedPage> = pages_input.iter().map(prepare_page).collect();
    let options = OcrOptions {
        mode,
        gpu_mode,
        lang,
        ..Default::default()
    };
    let (pages_ocr, _backend, _used_profile) = run_pages_auto_fallback(&prepared, &options)?;

    if is_pdf_path(input_path) {
        let mut doc = Document::load(input_path)
            .map_err(|e| OcrError::Pdf(format!("Failed to load PDF {}: {e}", input_path.display())))?;
        apply_searchable_text_layers(&mut doc, &pages_ocr)?;
        doc.save(out_path).map_err(|e| {
            OcrError::Pdf(format!(
                "Failed to save searchable PDF {}: {e}",
                out_path.display()
            ))
        })?;
    } else if let (Some(first_page), Some(page_data)) = (pages_input.first(), pages_ocr.first()) {
        save_image_as_searchable_pdf(&first_page.image, page_data, out_path)?;
    } else {
        return Err(OcrError::Image(
            "No pages or image content found for OCR".to_string(),
        ));
    }

    Ok(out_path.to_path_buf())
}

/// Adds an invisible searchable WinAnsi OCR text layer to PDF bytes in memory.
#[cfg(any(feature = "pdf", feature = "pdf-pure"))]
pub fn searchable_pdf_bytes(pdf_bytes: &[u8], options: &OcrOptions) -> Result<Vec<u8>, OcrError> {
    let rendered = render_pdf_bytes_with_regions(pdf_bytes, options.mode.pdf_dpi())?;
    let prepared: Vec<PreparedPage> = rendered.iter().map(prepare_page).collect();
    let (pages_ocr, _backend, _used_profile) = run_pages_auto_fallback(&prepared, options)?;

    let mut doc = Document::load_mem(pdf_bytes)
        .map_err(|e| OcrError::Pdf(format!("Failed to load PDF bytes: {e}")))?;
    apply_searchable_text_layers(&mut doc, &pages_ocr)?;

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| OcrError::Pdf(format!("Failed to serialize searchable PDF bytes: {e}")))?;
    Ok(out)
}

/// Runs OCR on every supported file in `input_dir` and writes `<stem>.txt` outputs into `output_dir`.
pub fn batch_ocr_folder(
    input_dir: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
) -> Result<Vec<PathBuf>, OcrError> {
    batch_ocr_folder_with_lang(input_dir, output_dir, mode, gpu_mode, OcrLangProfile::Latin)
}

/// Runs OCR with the given language profile on every supported file in `input_dir`.
pub fn batch_ocr_folder_with_lang(
    input_dir: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    mode: OcrMode,
    gpu_mode: GpuMode,
    lang: OcrLangProfile,
) -> Result<Vec<PathBuf>, OcrError> {
    let in_dir = input_dir.as_ref();
    if !in_dir.is_dir() {
        return Err(OcrError::Io(format!(
            "Input directory does not exist: {}",
            in_dir.display()
        )));
    }

    let out_dir = output_dir.as_ref();
    std::fs::create_dir_all(out_dir)?;

    let mut files: Vec<PathBuf> = std::fs::read_dir(in_dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            if !p.is_file() {
                return false;
            }
            #[cfg(any(feature = "pdf", feature = "pdf-pure"))]
            if is_pdf_path(p) {
                return true;
            }
            is_supported_image_ext(p)
        })
        .collect();
    files.sort();

    let mut output_paths = Vec::new();
    for file in files {
        let stem = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let out_file = out_dir.join(format!("{stem}.txt"));
        let res = run_ocr_with_lang(&file, mode, gpu_mode, lang)?;
        std::fs::write(&out_file, &res.text)?;
        output_paths.push(out_file);
    }

    Ok(output_paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_models_dir() {
        let dir = resolve_models_dir().expect("models directory should resolve");
        assert!(dir.join(DET_MODEL_FILE).is_file());
        assert!(dir.join(CLS_MODEL_FILE).is_file());
        assert!(dir.join(REC_LATIN_FILE).is_file());
        assert!(dir.join(KEYS_LATIN_FILE).is_file());
        assert!(dir.join(REC_MULTI_FILE).is_file());
        assert!(dir.join(KEYS_MULTI_FILE).is_file());
        assert!(dir.join(REC_CYRILLIC_FILE).is_file());
        assert!(dir.join(KEYS_CYRILLIC_FILE).is_file());
        println!("Resolved PP-OCRv5 models dir: {}", dir.display());
    }

    #[test]
    fn test_postprocess_dehyphenation_and_punctuation() {
        let raw = "=== Página 1 ===\n--- Imagen 1 ---\nHola ,  ¿ cómo estás ?\nEsta es una pala-\nbra dividida en v3.2.0 con pi 3.14 .\n¡ Bienvenido !Visita https://example.com/a:b\n1.La farmacología es clave.\n10.Enfermería clínica.\nTemperatura 38.7 °C y v0.2.1 con https://1.example.com";
        let out = postprocess_ocr_text(raw);
        assert!(out.contains("=== Página 1 ==="));
        assert!(out.contains("--- Imagen 1 ---"));
        assert!(out.contains("Hola, ¿cómo estás?"), "got: {out:?}");
        assert!(out.contains("palabra dividida"), "got: {out:?}");
        assert!(out.contains("v3.2.0") && out.contains("3.14."), "got: {out:?}");
        assert!(out.contains("¡Bienvenido! Visita"), "got: {out:?}");
        assert!(out.contains("https://example.com/a:b"), "got: {out:?}");
        assert!(out.contains("1. La farmacología es clave."), "got: {out:?}");
        assert!(out.contains("10. Enfermería clínica."), "got: {out:?}");
        assert!(
            out.contains("38.7 °C") && out.contains("v0.2.1") && out.contains("https://1.example.com"),
            "got: {out:?}"
        );
    }

    #[test]
    fn test_preprocess_deskew_and_shadow_cleanup() {
        // Create a shadowed synthetic page with horizontal dark text bars
        let mut base = RgbImage::from_pixel(480, 260, image::Rgb([245, 245, 245]));
        for row in [55u32, 105, 155, 205] {
            for y in row..(row + 12) {
                for x in 40..440 {
                    base.put_pixel(x, y, image::Rgb([20, 20, 20]));
                }
            }
        }
        // Apply strong left-to-right shadow gradient
        for y in 0..260u32 {
            for x in 0..480u32 {
                let factor = 0.48 + 0.52 * (x as f32 / 480.0);
                let p = base.get_pixel(x, y);
                base.put_pixel(
                    x,
                    y,
                    image::Rgb([
                        (p[0] as f32 * factor) as u8,
                        (p[1] as f32 * factor) as u8,
                        (p[2] as f32 * factor) as u8,
                    ]),
                );
            }
        }
        let cleaned = normalize_uneven_lighting(&base);
        let left_bg = pixel_luma(cleaned.get_pixel(10, 10));
        let right_bg = pixel_luma(cleaned.get_pixel(465, 10));
        assert!(
            left_bg > 220.0 && right_bg > 220.0,
            "Shadow removal failed: left={left_bg}, right={right_bg}"
        );

        // Rotate clean bars by +5 deg and confirm auto_deskew detects & rotates back
        let mut clean_bars = RgbImage::from_pixel(480, 260, image::Rgb([255, 255, 255]));
        for row in [55u32, 105, 155, 205] {
            for y in row..(row + 10) {
                for x in 60..420 {
                    clean_bars.put_pixel(x, y, image::Rgb([10, 10, 10]));
                }
            }
        }
        let skewed = rotate_rgb_bilinear(&clean_bars, 5.0);
        let (_deskewed, applied_deg) = auto_deskew_image(&skewed);
        assert!(
            applied_deg.abs() >= 2.0 && applied_deg.abs() <= 8.0,
            "Expected deskew around 5 deg, got applied_deg={applied_deg}"
        );
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn test_ppocrv5_spanish_accents_and_enye() {
        // Render Spanish text using PDFium Helvetica WinAnsiEncoding (supports Ñ, ¿, É, Ó natively)
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let mut font_dict = Dictionary::new();
        font_dict.set("Type", "Font");
        font_dict.set("Subtype", "Type1");
        font_dict.set("BaseFont", "Helvetica-Bold");
        font_dict.set("Encoding", "WinAnsiEncoding");
        let font_id = doc.add_object(font_dict);

        // WinAnsi bytes for: "ESPAÑA ¿QUIÉN? CAMIÓN 2026"
        let winansi_text: Vec<u8> = vec![
            b'E', b'S', b'P', b'A', 0xD1, b'A', b' ',
            0xBF, b'Q', b'U', b'I', 0xC9, b'N', b'?', b' ',
            b'C', b'A', b'M', b'I', 0xD3, b'N', b' ',
            b'2', b'0', b'2', b'6',
        ];
        let mut content = Vec::new();
        content.extend_from_slice(b"BT\n/F1 36 Tf\n40 120 Td\n(");
        content.extend_from_slice(&winansi_text);
        content.extend_from_slice(b") Tj\nET\n");
        let content_id = doc.add_object(Stream::new(Dictionary::new(), content));

        let mut fonts = Dictionary::new();
        fonts.set("F1", font_id);
        let mut resources = Dictionary::new();
        resources.set("Font", fonts);

        let mut page_dict = Dictionary::new();
        page_dict.set("Type", "Page");
        page_dict.set("Parent", pages_id);
        page_dict.set("MediaBox", vec![0.into(), 0.into(), 720.into(), 260.into()]);
        page_dict.set("Resources", resources);
        page_dict.set("Contents", content_id);
        let page_id = doc.add_object(page_dict);

        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", "Pages");
        pages_dict.set("Kids", vec![page_id.into()]);
        pages_dict.set("Count", 1i64);
        doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

        let mut catalog = Dictionary::new();
        catalog.set("Type", "Catalog");
        catalog.set("Pages", pages_id);
        let catalog_id = doc.add_object(catalog);
        doc.trailer.set("Root", catalog_id);

        let tmp = std::env::temp_dir().join(format!("ralvah_es_ocr_{}.pdf", uuid::Uuid::new_v4()));
        doc.save(&tmp).unwrap();

        let res = run_ocr_with_lang(
            &tmp,
            OcrMode::Precise,
            GpuMode::Auto,
            OcrLangProfile::Latin,
        )
        .expect("Spanish PP-OCRv5 latin OCR should succeed");
        let _ = std::fs::remove_file(&tmp);
        println!("ES_OCR_RESULT={res:#?}");
        assert_eq!(res.profile, "ppocrv5-latin");
        assert!(
            res.text.contains('Ñ') || res.text.contains('ñ'),
            "Expected Ñ/ñ in Spanish OCR output, got: {:?}",
            res.text
        );
        assert!(
            res.text.contains('¿'),
            "Expected ¿ in Spanish OCR output, got: {:?}",
            res.text
        );
    }

    #[test]
    fn test_ocr_runs_on_synthetic_image() {
        let tmp_dir = std::env::temp_dir().join("ralvah_ocr_test");
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let png_path = tmp_dir.join("synthetic.png");
        #[cfg(feature = "pdf")]
        let searchable_pdf_path = tmp_dir.join("synthetic_searchable.pdf");

        // Render clean high-contrast text "RALVAH TEST 2026" using a built-in 5x7 bitmap font.
        fn glyph_5x7(ch: char) -> [u8; 7] {
            match ch {
                'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
                'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
                'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
                'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
                'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
                'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
                'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
                'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
                '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
                '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
                '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
                _ => [0; 7],
            }
        }

        let text = "RALVAH TEST 2026";
        let scale: u32 = 8;
        let pad_x: u32 = 64;
        let pad_y: u32 = 80;
        let char_w: u32 = 6 * scale;
        let img_w = pad_x * 2 + (text.len() as u32) * char_w;
        let img_h = pad_y * 2 + 7 * scale;

        let mut img = RgbImage::from_pixel(img_w, img_h, image::Rgb([255, 255, 255]));
        for (idx, ch) in text.chars().enumerate() {
            let rows = glyph_5x7(ch);
            let ox = pad_x + (idx as u32) * char_w;
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..5u32 {
                    if (bits >> (4 - rx)) & 1 == 1 {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                img.put_pixel(
                                    ox + rx * scale + dx,
                                    pad_y + (ry as u32) * scale + dy,
                                    image::Rgb([15, 15, 15]),
                                );
                            }
                        }
                    }
                }
            }
        }
        let smoothed = image::imageops::blur(&img, 1.0);
        smoothed.save(&png_path).unwrap();

        // Run OCR on the rendered PNG image
        let result = run_ocr(&png_path, OcrMode::Flash, GpuMode::Auto)
            .expect("OCR should succeed on synthetic image");
        println!("OCR Result: {result:#?}");

        assert_eq!(result.pages, 1);
        assert!(!result.text.trim().is_empty(), "OCR text should be non-empty");
        let upper = result.text.to_uppercase();
        assert!(
            upper.contains("RALVAH") || upper.contains("TEST") || upper.contains("2026"),
            "Expected OCR text to contain RALVAH/TEST/2026, got: {:?}",
            result.text
        );

        // Verify byte API + headless OcrEngine API
        let png_bytes = std::fs::read(&png_path).unwrap();
        let bytes_res = ocr_image_bytes(
            &png_bytes,
            &OcrOptions {
                mode: OcrMode::Flash,
                gpu_mode: GpuMode::Auto,
                lang: OcrLangProfile::Latin,
                intra_threads: Some(2),
                ..Default::default()
            },
        )
        .expect("ocr_image_bytes should succeed");
        assert_eq!(bytes_res.pages, 1);
        assert!(!bytes_res.text.trim().is_empty());

        let mut engine = OcrEngine::new(&OcrOptions {
            mode: OcrMode::Flash,
            gpu_mode: GpuMode::Cpu,
            lang: OcrLangProfile::Latin,
            intra_threads: Some(2),
            ..Default::default()
        })
        .expect("OcrEngine::new should succeed");
        assert_eq!(engine.backend(), "cpu");
        assert_eq!(engine.profile(), OcrLangProfile::Latin);
        let engine_res = engine
            .ocr_image_bytes(&png_bytes, OcrMode::Flash)
            .expect("OcrEngine::ocr_image_bytes should succeed");
        assert_eq!(engine_res.pages, 1);
        assert!(!engine_res.text.trim().is_empty());

        // Also verify searchable PDF generation works cleanly
        #[cfg(feature = "pdf")]
        {
            let out_pdf = save_searchable_pdf(
                &png_path,
                &searchable_pdf_path,
                OcrMode::Flash,
                GpuMode::Auto,
            )
            .expect("save_searchable_pdf should succeed");
            assert!(out_pdf.is_file());
            println!("Saved searchable PDF: {}", out_pdf.display());
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn test_all_tools_end_to_end_after_pdfium_init() {
        use std::collections::HashMap;

        let tmp = std::env::temp_dir().join(format!("ralvah_e2e_audit_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let src_pdf = tmp.join("source.pdf");
        let second_pdf = tmp.join("second.pdf");
        ralvah_pdf::ops::create_sample_pdf(&src_pdf, &["RALVAH AUDIT 2026", "SECOND PAGE TEST"]);
        ralvah_pdf::ops::create_sample_pdf(&second_pdf, &["EXTRA DOC PAGE"]);
        let src_str = src_pdf.to_string_lossy().to_string();
        let second_str = second_pdf.to_string_lossy().to_string();

        // 1. Initialize global PDFium first via ralvah-pdf
        let info = ralvah_pdf::pdf_info(&src_pdf).expect("pdf_info failed");
        assert_eq!(info.page_count, 2);

        // 2. OCR on PDF (must NOT fail with PdfiumLibraryBindingsAlreadyInitialized!)
        let ocr_pdf = run_ocr(&src_pdf, OcrMode::Flash, GpuMode::Auto).expect("OCR on PDF failed");
        assert_eq!(ocr_pdf.pages, 2);
        assert!(!ocr_pdf.text.trim().is_empty(), "OCR text on PDF should be non-empty");

        // 2b. Byte-based PDF OCR and searchable PDF bytes
        let pdf_bytes = std::fs::read(&src_pdf).unwrap();
        let ocr_bytes_res = ocr_pdf_bytes(
            &pdf_bytes,
            &OcrOptions {
                mode: OcrMode::Flash,
                gpu_mode: GpuMode::Auto,
                lang: OcrLangProfile::Latin,
                ..Default::default()
            },
        )
        .expect("ocr_pdf_bytes failed");
        assert_eq!(ocr_bytes_res.pages, 2);
        let spdf_bytes = searchable_pdf_bytes(
            &pdf_bytes,
            &OcrOptions {
                mode: OcrMode::Flash,
                gpu_mode: GpuMode::Auto,
                lang: OcrLangProfile::Latin,
                ..Default::default()
            },
        )
        .expect("searchable_pdf_bytes failed");
        assert!(spdf_bytes.starts_with(b"%PDF-"));

        // 3. Searchable PDF from PDF
        let spdf_out = tmp.join("searchable_from_pdf.pdf");
        save_searchable_pdf(&src_pdf, &spdf_out, OcrMode::Flash, GpuMode::Auto)
            .expect("save_searchable_pdf on PDF failed");
        assert!(spdf_out.is_file());

        // 4. Batch OCR folder (1 PDF + 1 PNG)
        let batch_in = tmp.join("batch_in");
        let batch_out = tmp.join("batch_out");
        std::fs::create_dir_all(&batch_in).unwrap();
        std::fs::copy(&src_pdf, batch_in.join("doc.pdf")).unwrap();
        let png_img = batch_in.join("pic.png");
        let img = RgbImage::from_pixel(240, 120, image::Rgb([255, 255, 255]));
        img.save(&png_img).unwrap();
        let batch_files = batch_ocr_folder(&batch_in, &batch_out, OcrMode::Flash, GpuMode::Auto)
            .expect("batch_ocr_folder failed");
        assert_eq!(batch_files.len(), 2);

        // 5. Verify interoperability with ralvah-pdf operations
        let merged = tmp.join("merged.pdf");
        ralvah_pdf::merge_pdfs(&[src_pdf.as_path(), second_pdf.as_path()], &merged)
            .expect("merge_pdfs failed");
        assert_eq!(ralvah_pdf::pdf_info(&merged).unwrap().page_count, 3);

        let split_dir = tmp.join("split");
        let split_files = ralvah_pdf::split_pdf(
            &merged,
            &split_dir,
            ralvah_pdf::SplitMode::Ranges("1-2,3"),
        )
        .expect("split_pdf failed");
        assert_eq!(split_files.len(), 2);

        let rotated = tmp.join("rotated.pdf");
        ralvah_pdf::rotate_pdf(&src_pdf, &rotated, 90, Some("1")).expect("rotate_pdf failed");

        let organized = tmp.join("organized.pdf");
        let mut rots: HashMap<usize, i64> = HashMap::new();
        rots.insert(2, 90);
        rots.insert(3, 180);
        ralvah_pdf::organize_pdf(&src_pdf, &organized, &[2, 1, 1], Some(&rots))
            .expect("organize_pdf failed");

        let _ = src_str;
        let _ = second_str;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_xy_cut_separates_side_by_side_blocks() {
        let boxes = vec![
            TextBox { x0: 40.0, y0: 40.0, x1: 180.0, y1: 60.0, text: "LEFT ONE".into(), confidence: 0.99 },
            TextBox { x0: 40.0, y0: 66.0, x1: 180.0, y1: 86.0, text: "LEFT TWO".into(), confidence: 0.99 },
            TextBox { x0: 360.0, y0: 40.0, x1: 520.0, y1: 60.0, text: "RIGHT ONE".into(), confidence: 0.99 },
            TextBox { x0: 360.0, y0: 66.0, x1: 520.0, y1: 86.0, text: "RIGHT TWO".into(), confidence: 0.99 },
        ];
        let (_ordered, text) = sort_and_format_boxes(boxes);
        let blocks: Vec<&str> = text.split("\n\n").collect();
        assert_eq!(blocks.len(), 2, "Expected 2 separated blocks, got: {text:?}");
        assert_eq!(blocks[0], "LEFT ONE\nLEFT TWO");
        assert_eq!(blocks[1], "RIGHT ONE\nRIGHT TWO");
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn test_ocr_separates_multiple_images_on_same_pdf_page() {
        fn glyph_5x7(ch: char) -> [u8; 7] {
            match ch {
                'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
                'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
                'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
                'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
                'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
                'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
                'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
                'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
                'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
                'M' => [0b10001, 0b11011, 0b10101, 0b10001, 0b10001, 0b10001, 0b10001],
                'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
                'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
                'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
                'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
                'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
                'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
                'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
                'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
                '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
                '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
                _ => [0; 7],
            }
        }

        fn make_card_jpeg(label: &str) -> (Vec<u8>, u32, u32) {
            let scale: u32 = 8;
            let pad_x: u32 = 48;
            let pad_y: u32 = 80;
            let char_w: u32 = 6 * scale;
            let img_w = pad_x * 2 + (label.len() as u32) * char_w;
            let img_h = pad_y * 2 + 7 * scale;
            let mut img = RgbImage::from_pixel(img_w, img_h, image::Rgb([255, 255, 255]));
            for (idx, ch) in label.chars().enumerate() {
                let rows = glyph_5x7(ch);
                let ox = pad_x + (idx as u32) * char_w;
                for (ry, bits) in rows.iter().enumerate() {
                    for rx in 0..5u32 {
                        if (bits >> (4 - rx)) & 1 == 1 {
                            for dy in 0..scale {
                                for dx in 0..scale {
                                    img.put_pixel(
                                        ox + rx * scale + dx,
                                        pad_y + (ry as u32) * scale + dy,
                                        image::Rgb([10, 10, 10]),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let smoothed = image::imageops::blur(&img, 1.0);
            let mut jpeg = Vec::new();
            DynamicImage::ImageRgb8(smoothed)
                .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
                .unwrap();
            (jpeg, img_w, img_h)
        }

        let (jpg1, w1, h1) = make_card_jpeg("CARD ONE");
        let (jpg2, w2, h2) = make_card_jpeg("CARD TWO");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let make_xobj = |doc: &mut Document, bytes: Vec<u8>, w: u32, h: u32| {
            let mut d = Dictionary::new();
            d.set("Type", "XObject");
            d.set("Subtype", "Image");
            d.set("Width", w as i64);
            d.set("Height", h as i64);
            d.set("ColorSpace", "DeviceRGB");
            d.set("BitsPerComponent", 8i64);
            d.set("Filter", "DCTDecode");
            doc.add_object(Stream::new(d, bytes))
        };

        let im1_id = make_xobj(&mut doc, jpg1, w1, h1);
        let im2_id = make_xobj(&mut doc, jpg2, w2, h2);

        // Two side-by-side images on a single 612x792 page
        let content = b"q\n240 0 0 110 36 520 cm\n/Im1 Do\nQ\nq\n240 0 0 110 336 520 cm\n/Im2 Do\nQ\n";
        let content_id = doc.add_object(Stream::new(Dictionary::new(), content.to_vec()));

        let mut xobjects = Dictionary::new();
        xobjects.set("Im1", im1_id);
        xobjects.set("Im2", im2_id);
        let mut resources = Dictionary::new();
        resources.set("XObject", xobjects);

        let mut page_dict = Dictionary::new();
        page_dict.set("Type", "Page");
        page_dict.set("Parent", pages_id);
        page_dict.set("MediaBox", vec![0.into(), 0.into(), 612.into(), 792.into()]);
        page_dict.set("Resources", resources);
        page_dict.set("Contents", content_id);
        let page_id = doc.add_object(page_dict);

        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", "Pages");
        pages_dict.set("Kids", vec![page_id.into()]);
        pages_dict.set("Count", 1i64);
        doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

        let mut catalog = Dictionary::new();
        catalog.set("Type", "Catalog");
        catalog.set("Pages", pages_id);
        let catalog_id = doc.add_object(catalog);
        doc.trailer.set("Root", catalog_id);

        let tmp = std::env::temp_dir().join(format!("ralvah_multi_img_ocr_{}.pdf", uuid::Uuid::new_v4()));
        doc.save(&tmp).unwrap();

        let result = run_ocr(&tmp, OcrMode::Flash, GpuMode::Auto)
            .expect("multi-image OCR should succeed");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(result.pages, 1);
        assert!(
            result.text.contains("--- Imagen 1 ---") && result.text.contains("--- Imagen 2 ---"),
            "Expected separated image markers, got: {:?}",
            result.text
        );
        let parts: Vec<&str> = result.text.split("--- Imagen 2 ---").collect();
        assert_eq!(parts.len(), 2);
        let p1 = parts[0].to_uppercase();
        let p2 = parts[1].to_uppercase();
        assert!(p1.contains("ONE") || p1.contains("CARD"), "Image 1 text missing: {p1:?}");
        assert!(p2.contains("TWO") || p2.contains("CARD"), "Image 2 text missing: {p2:?}");
    }

    #[cfg(not(any(feature = "pdf", feature = "pdf-pure")))]
    #[test]
    fn test_pdf_input_requires_pdf_feature() {
        let tmp = std::env::temp_dir().join(format!("ralvah_no_pdf_{}.pdf", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, b"%PDF-1.4\n").unwrap();
        let err = run_ocr(&tmp, OcrMode::Flash, GpuMode::Cpu).unwrap_err();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(err, OcrError::FeatureDisabled("pdf"));
    }

    #[test]
    fn test_enum_from_str() {
        assert_eq!(OcrMode::from_str("flash"), Ok(OcrMode::Flash));
        assert_eq!(OcrMode::from_str("PRECISE"), Ok(OcrMode::Precise));
        assert!(matches!(
            OcrMode::from_str("turbo"),
            Err(OcrError::InvalidArgument(_))
        ));

        assert_eq!(GpuMode::from_str("auto"), Ok(GpuMode::Auto));
        assert_eq!(GpuMode::from_str("GPU"), Ok(GpuMode::Gpu));
        assert_eq!(GpuMode::from_str(" cpu "), Ok(GpuMode::Cpu));
        assert!(matches!(
            GpuMode::from_str("tpu"),
            Err(OcrError::InvalidArgument(_))
        ));

        assert_eq!(OcrLangProfile::from_str("latin"), Ok(OcrLangProfile::Latin));
        assert_eq!(OcrLangProfile::from_str("CJK"), Ok(OcrLangProfile::Multi));
        assert_eq!(
            OcrLangProfile::from_str("ru"),
            Ok(OcrLangProfile::Cyrillic)
        );
        assert_eq!(OcrLangProfile::from_str("ko"), Ok(OcrLangProfile::Korean));
        assert_eq!(
            OcrLangProfile::from_str("arabic"),
            Ok(OcrLangProfile::Arabic)
        );
        assert_eq!(
            OcrLangProfile::from_str("hindi"),
            Ok(OcrLangProfile::Devanagari)
        );
        assert_eq!(OcrLangProfile::from_str("auto"), Ok(OcrLangProfile::Auto));
        assert!(matches!(
            OcrLangProfile::from_str("klingon"),
            Err(OcrError::InvalidArgument(_))
        ));
    }

    #[test]
    fn test_load_keys_ignores_trailing_newline() {
        let tmp = std::env::temp_dir().join(format!("ralvah_keys_{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, "a\r\nb\nc\n").unwrap();
        let keys = load_keys(&tmp).expect("load_keys should succeed");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(keys, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_sort_regions_non_transitive_sidebar_and_stacked_blocks() {
        let tb = |x0, y0, x1, y1, text: &str| TextBox {
            x0,
            y0,
            x1,
            y1,
            text: text.to_string(),
            confidence: 0.99,
        };
        // Classic non-transitive overlap pattern:
        // top block overlaps sidebar (>35% of top block height)
        // bottom block overlaps sidebar (>35% of bottom block height)
        // top block and bottom block do NOT overlap each other.
        let top_left = vec![tb(20.0, 10.0, 180.0, 80.0, "TOP")];
        let bottom_left = vec![tb(20.0, 140.0, 180.0, 210.0, "BOTTOM")];
        let sidebar = vec![tb(240.0, 10.0, 380.0, 210.0, "SIDEBAR")];

        let sorted = sort_regions_in_reading_order(vec![bottom_left, sidebar, top_left]);
        let labels: Vec<&str> = sorted
            .iter()
            .map(|r| r[0].text.as_str())
            .collect();
        assert_eq!(labels.len(), 3);
        assert!(labels.contains(&"TOP") && labels.contains(&"BOTTOM") && labels.contains(&"SIDEBAR"));
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn test_indirect_font_dict_and_cropbox_preference() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let mut existing_font = Dictionary::new();
        existing_font.set("Type", "Font");
        existing_font.set("Subtype", "Type1");
        existing_font.set("BaseFont", "Courier");
        let existing_font_id = doc.add_object(existing_font);

        let mut font_map = Dictionary::new();
        font_map.set("OrigF1", existing_font_id);
        let font_map_id = doc.add_object(font_map);

        let mut resources = Dictionary::new();
        resources.set("Font", font_map_id);

        let mut page_dict = Dictionary::new();
        page_dict.set("Type", "Page");
        page_dict.set("Parent", pages_id);
        page_dict.set("MediaBox", vec![0.into(), 0.into(), 612.into(), 792.into()]);
        page_dict.set("CropBox", vec![18.into(), 24.into(), 594.into(), 768.into()]);
        page_dict.set("Resources", resources);
        let page_id = doc.add_object(page_dict);

        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", "Pages");
        pages_dict.set("Kids", vec![page_id.into()]);
        pages_dict.set("Count", 1i64);
        doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

        let box_rect = get_page_crop_or_mediabox(&doc, page_id);
        assert_eq!(box_rect, [18.0, 24.0, 594.0, 768.0]);

        let added = ensure_helvetica_font(&mut doc, page_id).expect("ensure_helvetica_font failed");
        let updated_fonts = doc.get_dictionary(font_map_id).unwrap();
        assert!(
            updated_fonts.has(b"OrigF1"),
            "Indirect /Font dict must preserve existing fonts"
        );
        assert!(
            updated_fonts.has(added.as_bytes()),
            "Indirect /Font dict must contain newly inserted OCR font"
        );
    }

    fn dummy_page_data(text: &str) -> PageOcrData {
        PageOcrData {
            width: 1000,
            height: 1400,
            boxes: Vec::new(),
            full_text: text.to_string(),
            raw_box_count: 0,
            mean_confidence: 0.9,
            regions: Vec::new(),
            tables: Vec::new(),
        }
    }

    #[test]
    fn test_auto_latin_fallback_triggers_on_multilingual_scraps_only() {
        let clean_latin = vec![dummy_page_data(
            "Patient admitted with community acquired pneumonia and dyspnea on exertion.",
        )];
        assert!(
            !auto_latin_needs_fallback(&clean_latin, 0.94, 4, 4),
            "clean Latin prose must not trigger unnecessary fallback models"
        );

        let cjk_scraps = vec![dummy_page_data("24/// 6、 < 39.0 -")];
        assert!(
            auto_latin_needs_fallback(&cjk_scraps, 0.85, 5, 5),
            "high-conf digit/punctuation scraps must trigger multilingual fallback"
        );

        let cyrillic_scraps = vec![dummy_page_data("a b c d e")];
        assert!(
            auto_latin_needs_fallback(&cyrillic_scraps, 0.82, 5, 5),
            "tiny fragmented boxes must trigger multilingual fallback"
        );
    }

    #[test]
    fn test_auto_candidate_score_ignores_punctuation_noise() {
        let punct_noise = vec![dummy_page_data("///、、、<<<---:::;;;")];
        let real_cjk = vec![dummy_page_data("社区获得性肺炎患者营养护理评估")];
        assert!(
            auto_candidate_score(&real_cjk, 0.88) > auto_candidate_score(&punct_noise, 0.95),
            "meaningful CJK characters must outscore punctuation noise"
        );
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn test_ocr_searchable_pdf_unicode_layer_extracted_by_pdfium() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut page_dict = Dictionary::new();
        page_dict.set("Type", "Page");
        page_dict.set("Parent", pages_id);
        page_dict.set("MediaBox", vec![0.into(), 0.into(), 612.into(), 792.into()]);
        let page_id = doc.add_object(page_dict);
        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", "Pages");
        pages_dict.set("Kids", vec![page_id.into()]);
        pages_dict.set("Count", 1i64);
        doc.objects.insert(pages_id, Object::Dictionary(pages_dict));
        let mut cat = Dictionary::new();
        cat.set("Type", "Catalog");
        cat.set("Pages", pages_id);
        let cat_id = doc.add_object(cat);
        doc.trailer.set("Root", cat_id);

        let page_data = PageOcrData {
            width: 1000,
            height: 1400,
            boxes: vec![
                TextBox { x0: 40.0, y0: 100.0, x1: 300.0, y1: 140.0, text: "Niño español".into(), confidence: 0.99 },
                TextBox { x0: 40.0, y0: 180.0, x1: 420.0, y1: 220.0, text: "Пневмония Ґрунтовна".into(), confidence: 0.98 },
                TextBox { x0: 40.0, y0: 260.0, x1: 460.0, y1: 300.0, text: "营养平衡 補完食 폐렴".into(), confidence: 0.97 },
                TextBox { x0: 40.0, y0: 340.0, x1: 360.0, y1: 380.0, text: "التوازن المائي".into(), confidence: 0.96 },
            ],
            full_text: String::new(),
            raw_box_count: 4,
            mean_confidence: 0.975,
            regions: Vec::new(),
            tables: Vec::new(),
        };
        apply_searchable_text_layers(&mut doc, &[page_data]).expect("apply Unicode text layer");
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("save PDF bytes");

        let pdfium = ralvah_pdf::bind_pdfium().expect("bind pdfium");
        let loaded = pdfium.load_pdf_from_byte_slice(&buf, None).unwrap();
        let extracted = loaded.pages().get(0).unwrap().text().unwrap().all();
        for expected in ["Niño", "Пневмония", "Ґрунтовна", "营养平衡", "補完食", "폐렴", "التوازن", "المائي"] {
            let rev: String = expected.chars().rev().collect();
            assert!(
                extracted.contains(expected) || extracted.contains(&rev),
                "expected '{expected}' in OCR searchable PDF, got: {extracted:?}"
            );
        }
    }

    #[cfg(all(feature = "pdf-pure", not(feature = "pdf")))]
    #[test]
    fn test_pdf_pure_ocr_and_searchable_pdf_without_pdfium() {
        let tmp = std::env::temp_dir().join(format!("ralvah_ocr_pure_{}.pdf", uuid::Uuid::new_v4()));
        ralvah_pdf::ops::create_sample_pdf(&tmp, &["HOLA MUNDO PURE RUST 2026"]);
        let pdf_bytes = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        let rendered = render_pdf_bytes_with_regions(&pdf_bytes, 150.0).expect("render with hayro");
        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].image_regions.is_empty());
        assert!(rendered[0].image.width() > 500 && rendered[0].image.height() > 500);

        if resolve_models_dir().is_err() {
            return;
        }
        let opts = OcrOptions {
            mode: OcrMode::Flash,
            gpu_mode: GpuMode::Cpu,
            lang: OcrLangProfile::Latin,
            ..Default::default()
        };
        let res = ocr_pdf_bytes(&pdf_bytes, &opts).expect("ocr_pdf_bytes pure");
        let upper = res.text.to_uppercase();
        assert!(
            upper.contains("HOLA") || upper.contains("PURE"),
            "expected recognized text in pdf-pure mode, got: {:?}",
            res.text
        );
        let searchable = searchable_pdf_bytes(&pdf_bytes, &opts).expect("searchable_pdf_bytes pure");
        assert!(searchable.starts_with(b"%PDF-"));
    }

    #[test]
    fn test_ocr_image_bytes_structured_returns_boxes() {
        if resolve_models_dir().is_err() {
            return;
        }
        let img = RgbImage::from_pixel(320, 120, image::Rgb([255, 255, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let res = ocr_image_bytes_structured(&png, &OcrOptions::default()).unwrap();
        assert_eq!(res.summary.pages, 1);
        assert_eq!(res.pages.len(), 1);
        assert_eq!(res.pages[0].width, 320);
        assert_eq!(res.pages[0].height, 120);
    }

    #[test]
    fn test_model_version_from_str() {
        assert_eq!(OcrModelVersion::from_str("auto"), Ok(OcrModelVersion::Auto));
        assert_eq!(OcrModelVersion::from_str("PP-OCRv5"), Ok(OcrModelVersion::V5));
        assert_eq!(OcrModelVersion::from_str("v6"), Ok(OcrModelVersion::V6));
        assert!(matches!(
            OcrModelVersion::from_str("v99"),
            Err(OcrError::InvalidArgument(_))
        ));
    }

    #[test]
    fn test_v01x_api_compatibility() {
        // 0.1.x-style struct literal construction remains valid.
        let opts = OcrOptions {
            mode: OcrMode::Precise,
            gpu_mode: GpuMode::Cpu,
            lang: OcrLangProfile::Auto,
            intra_threads: Some(4),
            ..Default::default()
        };
        assert_eq!(opts.model_version, OcrModelVersion::Auto);
        assert_eq!(opts.layout_mode, OcrLayoutMode::Auto);

        // All 0.1.x language profile strings continue to parse.
        assert_eq!(OcrLangProfile::from_str("latin"), Ok(OcrLangProfile::Latin));
        assert_eq!(OcrLangProfile::from_str("multi"), Ok(OcrLangProfile::Multi));
        assert_eq!(
            OcrLangProfile::from_str("cyrillic"),
            Ok(OcrLangProfile::Cyrillic)
        );
        assert_eq!(OcrLangProfile::from_str("auto"), Ok(OcrLangProfile::Auto));

        // 0.1.x PP-OCRv5-only model directory resolves cleanly without v6/layout assets.
        let tmp = std::env::temp_dir().join(format!("ralvah_v01x_dir_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(DET_MODEL_FILE), b"stub").unwrap();
        std::fs::write(tmp.join(REC_LATIN_FILE), b"stub").unwrap();
        std::fs::write(tmp.join(KEYS_LATIN_FILE), b"A\nB\n").unwrap();
        assert!(has_v5_models(&tmp));
        assert!(find_v6_models(&tmp).is_none());
        let _ = std::fs::remove_dir_all(&tmp);

        // Additive OcrPage fields default to empty slices.
        let page = OcrPage {
            page_index: 0,
            width: 100,
            height: 50,
            text: "Hola".to_string(),
            mean_confidence: 0.99,
            boxes: Vec::new(),
            regions: Vec::new(),
            tables: Vec::new(),
        };
        assert!(page.regions.is_empty());
        assert!(page.tables.is_empty());
    }

    #[test]
    fn test_v6_weak_box_and_v5_rescue_predicates() {
        assert!(is_weak_v6_box("", 0.99));
        assert!(is_weak_v6_box(". ()", 0.95));
        assert!(is_weak_v6_box("4. □□", 0.92));
        assert!(is_weak_v6_box("text\u{FFFD}bad", 0.90));
        assert!(is_weak_v6_box("abc", 0.50));
        assert!(!is_weak_v6_box("Resumen Clínico Mensual", 0.98));
        assert!(!is_weak_v6_box("社区获得性肺炎", 0.96));

        assert!(is_meaningful_v5_rescue("Пневмония требует", 0.94));
        assert!(!is_meaningful_v5_rescue("a", 0.99));
        assert!(!is_meaningful_v5_rescue("...", 0.95));
        assert!(!is_meaningful_v5_rescue("Пневмония", 0.45));

        // Script-aware & score-compared rescue must reject Latin noise under Cyrillic pack.
        assert!(!is_valid_v5_script_rescue(
            OcrLangProfile::Cyrillic,
            "ys s lei li ze i p ye d snt",
            0.90,
            "CS / RO: Dýchání",
            0.65
        ));
        assert!(is_valid_v5_script_rescue(
            OcrLangProfile::Cyrillic,
            "Пневмония требует",
            0.94,
            "□□□□□□",
            0.90
        ));
        assert!(is_valid_v5_script_rescue(
            OcrLangProfile::Korean,
            "호흡곤란 체온측정",
            0.92,
            "abc",
            0.40
        ));
        assert!(is_valid_v5_script_rescue(
            OcrLangProfile::Arabic,
            "التوازن المائي",
            0.91,
            "?",
            0.30
        ));
        assert!(is_valid_v5_script_rescue(
            OcrLangProfile::Devanagari,
            "श्वसन परीक्षण",
            0.91,
            "..",
            0.30
        ));
    }

    #[test]
    fn test_strip_isolated_statusbar_cjk() {
        let mk = |t: &str| TextBox {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 20.0,
            text: t.to_string(),
            confidence: 0.95,
        };
        let mut latin_page = vec![
            mk("8:30 然箱三"),
            mk("Hola, Johan. No se pudo abrir la cámara y el micrófono."),
            mk("Revisa los permisos del navegador para capturar recuerdos."),
        ];
        strip_isolated_statusbar_cjk(&mut latin_page);
        assert_eq!(latin_page[0].text, "8:30");

        let mut latin_page_split_boxes = vec![
            TextBox { x0: 10.0, y0: 0.0, x1: 50.0, y1: 20.0, text: "8:30".into(), confidence: 0.96 },
            TextBox { x0: 60.0, y0: 0.0, x1: 110.0, y1: 20.0, text: "然箱三".into(), confidence: 0.85 },
            mk("Hola, Johan. No se pudo abrir la cámara y el micrófono."),
            mk("Revisa los permisos del navegador para capturar recuerdos."),
        ];
        strip_isolated_statusbar_cjk(&mut latin_page_split_boxes);
        assert_eq!(latin_page_split_boxes[0].text, "8:30");
        assert!(latin_page_split_boxes[1].text.is_empty());

        let mut mixed_cjk_page = vec![
            mk("8:30 然箱三"),
            mk("社区获得性肺炎患者体温血氧饱和度生命体征监测记录"),
            mk("Hola, Johan. No se pudo abrir la cámara y el micrófono."),
        ];
        strip_isolated_statusbar_cjk(&mut mixed_cjk_page);
        assert_eq!(
            mixed_cjk_page[0].text, "8:30 然箱三",
            "must not strip on CJK/mixed pages"
        );
    }

    #[test]
    fn test_v6_model_resolution_and_ctc_logit_softmax() {
        let tmp = std::env::temp_dir().join(format!("ralvah_v6_dir_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("PP-OCRv6_small_det.onnx"), b"stub").unwrap();
        std::fs::write(tmp.join("PP-OCRv6_small_rec.onnx"), b"stub").unwrap();
        std::fs::write(
            tmp.join("PP-OCRv6_small_rec.yml"),
            "PostProcess:\n  character_dict:\n  - A\n  - B\n",
        )
        .unwrap();
        let (spec, dict_path) = find_v6_models(&tmp).expect("v6 models should resolve without cls/v5");
        assert_eq!(spec.tier, "small");
        assert!(dict_path.ends_with("PP-OCRv6_small_rec.yml"));
        let _ = std::fs::remove_dir_all(&tmp);

        let keys = vec!["A".to_string(), "B".to_string()];
        // Raw logits (outside [0, 1]) over 4 classes: [blank, A, B, space]
        let logits = vec![
            -1.0, 5.0, -2.0, -2.0, // A
            5.0, -1.0, -2.0, -2.0, // blank
            -2.0, -2.0, -2.0, 4.0, // space (keys.len() + 1)
            -1.0, -1.0, 6.0, -2.0, // B
        ];
        let (txt, conf) = decode_ctc_sequence(&logits, 4, 4, &keys);
        assert_eq!(txt, "A B");
        assert!(conf > 0.90 && conf <= 1.0, "expected softmax prob in (0.9, 1.0], got {conf}");

        // Already softmax probabilities (inside [0, 1])
        let probs = vec![
            0.05, 0.92, 0.02, 0.01,
            0.90, 0.04, 0.03, 0.03,
            0.02, 0.03, 0.94, 0.01,
        ];
        let (ptxt, pconf) = decode_ctc_sequence(&probs, 3, 4, &keys);
        assert_eq!(ptxt, "AB");
        assert!((pconf - 0.93).abs() < 0.01, "got {pconf}");
    }

    #[test]
    #[ignore = "Requires RALVAH_MODELS_DIR and RALVAH_OCR_STRESS_DIR"]
    fn test_ocr_stress_benchmark_from_env() {
        let stress_dir = PathBuf::from(
            std::env::var("RALVAH_OCR_STRESS_DIR").expect("RALVAH_OCR_STRESS_DIR must be set"),
        );
        let model_ver = std::env::var("RALVAH_OCR_VERSION")
            .ok()
            .and_then(|v| OcrModelVersion::from_str(&v).ok())
            .unwrap_or(OcrModelVersion::Auto);
        let layout_mode = std::env::var("RALVAH_OCR_LAYOUT")
            .ok()
            .and_then(|v| OcrLayoutMode::from_str(&v).ok())
            .unwrap_or(OcrLayoutMode::Auto);
        let lang = std::env::var("RALVAH_OCR_LANG")
            .ok()
            .and_then(|v| OcrLangProfile::from_str(&v).ok())
            .unwrap_or(OcrLangProfile::Auto);

        let opts = OcrOptions {
            mode: OcrMode::Precise,
            gpu_mode: GpuMode::Cpu,
            lang,
            model_version: model_ver,
            layout_mode,
            ..Default::default()
        };

        let mut files: Vec<PathBuf> = std::fs::read_dir(&stress_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_file() && is_supported_image_ext(p))
            .collect();
        files.sort();

        for file in files {
            let res = ocr_file_structured(&file, &opts).expect("stress OCR should succeed");
            let p0 = &res.pages[0];
            println!(
                "\n=== {} | profile={} | backend={} | {} ms | boxes={} | regions={} | tables={} | conf={:.3} ===",
                file.file_name().unwrap().to_string_lossy(),
                res.summary.profile,
                res.summary.backend,
                res.summary.duration_ms,
                p0.boxes.len(),
                p0.regions.len(),
                p0.tables.len(),
                p0.mean_confidence,
            );
            for (ti, t) in p0.tables.iter().enumerate() {
                println!("--- TABLE {} ({} rows) ---\n{}", ti + 1, t.rows.len(), t.markdown);
            }
            println!("--- TEXT ---\n{}", p0.text);
        }
    }
}
