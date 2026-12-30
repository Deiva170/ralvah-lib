use ralvah_pdf::layout::{
    extract_pdf_slides_for_pptx, extract_pdf_tables_for_xlsx, extract_pdf_visual_document,
    PageLayoutMeta, PptxElement, PptxPageSlide, TableBorderStyle,
};
use ralvah_pdf::bind_pdfium;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use calamine::{open_workbook_auto, Data, Reader};
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use regex::Regex;
use rust_xlsxwriter::{Color as XlColor, Format as XlFormat, FormatAlign, FormatBorder, Workbook};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

// ---------------------------------------------------------------------------
// Public DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditableDocument {
    RichText {
        format: String,
        html: String,
        plain_text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_meta: Option<PageLayoutMeta>,
    },
    Spreadsheet {
        format: String,
        sheets: Vec<SheetData>,
    },
    Presentation {
        format: String,
        slides: Vec<SlideData>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SheetData {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlideData {
    pub index: usize,
    pub title: String,
    pub body: String,
}

// ---------------------------------------------------------------------------
// LibreOffice discovery & headless execution
// ---------------------------------------------------------------------------

use std::sync::{Mutex, OnceLock};

static CUSTOM_LIBREOFFICE_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

/// Override the path to the optional LibreOffice `soffice` executable.
pub fn set_libreoffice_path<P: AsRef<Path>>(path: P) {
    let slot = CUSTOM_LIBREOFFICE_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(path.as_ref().to_path_buf());
    }
}

pub fn find_libreoffice() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(slot) = CUSTOM_LIBREOFFICE_PATH.get() {
        if let Ok(g) = slot.lock() {
            if let Some(ref custom) = *g {
                candidates.push(custom.clone());
            }
        }
    }
    if let Ok(env_path) = std::env::var("RALVAH_LIBREOFFICE_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(r"LibreOfficePortable\App\libreoffice\program\soffice.exe"));
            candidates.push(
                dir.join(r"resources\LibreOfficePortable\App\libreoffice\program\soffice.exe"),
            );
        }
    }
    candidates.push(PathBuf::from(
        r"C:\Program Files\LibreOffice\program\soffice.exe",
    ));
    candidates.push(PathBuf::from(
        r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
    ));
    candidates.push(PathBuf::from(
        "/Applications/LibreOffice.app/Contents/MacOS/soffice",
    ));
    candidates.push(PathBuf::from("/usr/bin/soffice"));
    candidates.push(PathBuf::from("/usr/local/bin/soffice"));

    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for bin in ["soffice.exe", "soffice"] {
                let p = dir.join(bin);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn run_libreoffice(args: &[String]) -> Result<(), String> {
    let soffice = find_libreoffice()
        .ok_or_else(|| "LibreOffice was not found on this system".to_string())?;
    let profile_dir = std::env::temp_dir().join(format!("ralvah_lo_{}", Uuid::new_v4()));
    fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("Failed to create LibreOffice temp profile: {e}"))?;
    let profile_url = format!(
        "file:///{}",
        profile_dir.to_string_lossy().replace('\\', "/").trim_start_matches('/')
    );

    let output = Command::new(&soffice)
        .arg(format!("-env:UserInstallation={profile_url}"))
        .arg("--headless")
        .arg("--nologo")
        .arg("--nodefault")
        .arg("--nolockcheck")
        .arg("--nofirststartwizard")
        .args(args)
        .output()
        .map_err(|e| format!("Failed to execute LibreOffice ({}): {e}", soffice.display()))?;

    let _ = fs::remove_dir_all(&profile_dir);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "LibreOffice conversion failed (exit {}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic file helpers & XML/HTML utilities
// ---------------------------------------------------------------------------

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Failed to create directory {}: {e}", parent.display())
            })?;
        }
    }
    Ok(())
}

fn write_bytes_atomic(path: &str, bytes: &[u8]) -> Result<String, String> {
    let target = Path::new(path);
    ensure_parent_dir(target)?;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".ralvah_tmp_{}", Uuid::new_v4()));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("Failed to create temp file: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("Failed to write temp file: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("Failed to flush temp file: {e}"))?;
    }
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to rename temp file to {}: {e}", target.display()));
    }
    Ok(path.to_string())
}

fn file_ext_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn unescape_html(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn strip_html_tags(html: &str) -> String {
    let br_re = Regex::new(r"(?i)<br\s*/?>|</p>|</div>|</h[1-6]>|</li>|</tr>").unwrap();
    let tag_re = Regex::new(r"(?s)<[^>]*>").unwrap();
    let spaced = br_re.replace_all(html, "\n");
    let stripped = tag_re.replace_all(&spaced, "");
    let unescaped = unescape_html(&stripped);
    let multi_nl = Regex::new(r"\n{3,}").unwrap();
    multi_nl.replace_all(unescaped.trim(), "\n\n").to_string()
}

fn plain_text_to_html(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let mut sections = Vec::new();
    for page_chunk in normalized.split('\x0C') {
        let mut page_html = String::new();
        for para in page_chunk.split("\n\n") {
            let trimmed = para.trim();
            if trimmed.is_empty() {
                continue;
            }
            let body = trimmed
                .lines()
                .map(escape_html)
                .collect::<Vec<_>>()
                .join("<br/>");
            page_html.push_str("<p>");
            page_html.push_str(&body);
            page_html.push_str("</p>\n");
        }
        if !page_html.is_empty() {
            sections.push(page_html);
        }
    }
    if sections.is_empty() {
        "<p></p>".to_string()
    } else {
        sections.join("<hr data-page-break=\"true\" />\n")
    }
}

fn markdown_to_html(md: &str) -> String {
    let bold_re = Regex::new(r"\*\*([^*]+)\*\*").unwrap();
    let italic_re = Regex::new(r"\*([^*]+)\*").unwrap();
    let inline = |s: &str| -> String {
        let esc = escape_html(s);
        let b = bold_re.replace_all(&esc, "<strong>$1</strong>");
        italic_re.replace_all(&b, "<em>$1</em>").to_string()
    };

    let mut html = String::new();
    let mut in_ul = false;
    let mut in_ol = false;
    let mut has_emitted = false;
    let mut last_was_break = false;
    let ol_re = Regex::new(r"^\d+\.\s+(.*)$").unwrap();

    for raw_line in md.replace("\r\n", "\n").replace('\x0C', "\n\x0C\n").lines() {
        let line = raw_line.trim_end();
        let trimmed = line.trim();
        if trimmed == "\x0C" || trimmed.eq_ignore_ascii_case("<!-- pagebreak -->") || trimmed.eq_ignore_ascii_case("<!-- page-break -->") {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            if has_emitted && !last_was_break {
                html.push_str("<hr data-page-break=\"true\" />\n");
                last_was_break = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            if in_ul {
                html.push_str("</ul>\n");
                in_ul = false;
            }
            if in_ol {
                html.push_str("</ol>\n");
                in_ol = false;
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("### ") {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            html.push_str(&format!("<h3>{}</h3>\n", inline(rest)));
            has_emitted = true;
            last_was_break = false;
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            html.push_str(&format!("<h2>{}</h2>\n", inline(rest)));
            has_emitted = true;
            last_was_break = false;
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            html.push_str(&format!("<h1>{}</h1>\n", inline(rest)));
            has_emitted = true;
            last_was_break = false;
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            if !in_ul { html.push_str("<ul>\n"); in_ul = true; }
            html.push_str(&format!("<li>{}</li>\n", inline(rest)));
            has_emitted = true;
            last_was_break = false;
        } else if let Some(caps) = ol_re.captures(trimmed) {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if !in_ol { html.push_str("<ol>\n"); in_ol = true; }
            html.push_str(&format!("<li>{}</li>\n", inline(&caps[1])));
            has_emitted = true;
            last_was_break = false;
        } else {
            if in_ul { html.push_str("</ul>\n"); in_ul = false; }
            if in_ol { html.push_str("</ol>\n"); in_ol = false; }
            html.push_str(&format!("<p>{}</p>\n", inline(trimmed)));
            has_emitted = true;
            last_was_break = false;
        }
    }
    if in_ul { html.push_str("</ul>\n"); }
    if in_ol { html.push_str("</ol>\n"); }
    if html.is_empty() { "<p></p>".to_string() } else { html }
}

fn html_to_markdown(html: &str) -> String {
    let mut s = html.to_string();
    for (pat, rep) in [
        (r"(?is)<h1[^>]*>(.*?)</h1>", "# $1\n\n"),
        (r"(?is)<h2[^>]*>(.*?)</h2>", "## $1\n\n"),
        (r"(?is)<h3[^>]*>(.*?)</h3>", "### $1\n\n"),
        (r"(?is)<(strong|b)[^>]*>(.*?)</(strong|b)>", "**$2**"),
        (r"(?is)<(em|i)[^>]*>(.*?)</(em|i)>", "*$2*"),
        (r"(?is)<li[^>]*>(.*?)</li>", "- $1\n"),
        (r"(?is)<br\s*/?>", "\n"),
        (r"(?is)<p[^>]*>(.*?)</p>", "$1\n\n"),
        (r"(?is)</?(ul|ol|div|table|thead|tbody|tr|th|td|u)[^>]*>", "\n"),
    ] {
        let re = Regex::new(pat).unwrap();
        s = re.replace_all(&s, rep).to_string();
    }
    let tag_re = Regex::new(r"(?s)<[^>]*>").unwrap();
    let plain = unescape_html(&tag_re.replace_all(&s, ""));
    let multi_nl = Regex::new(r"\n{3,}").unwrap();
    multi_nl.replace_all(plain.trim(), "\n\n").to_string()
}

fn local_name(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(pos) => &raw[pos + 1..],
        None => raw,
    }
}

fn attr_value_by_local(e: &quick_xml::events::BytesStart<'_>, target: &[u8]) -> Option<String> {
    for a in e.attributes().flatten() {
        if local_name(a.key.as_ref()) == target {
            if let Ok(v) = a.unescape_value() {
                return Some(v.into_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Color, font & inline CSS style helpers
// ---------------------------------------------------------------------------

fn normalize_css_color_hex(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_lowercase();
    if matches!(
        lower.as_str(),
        "auto" | "none" | "transparent" | "inherit" | "initial" | "unset" | "clear"
    ) {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        let hex = hex.trim();
        if hex.len() == 3 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut out = String::with_capacity(6);
            for ch in hex.chars() {
                let u = ch.to_ascii_uppercase();
                out.push(u);
                out.push(u);
            }
            return Some(out);
        }
        if (hex.len() == 6 || hex.len() == 8) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hex[..6].to_ascii_uppercase());
        }
        return None;
    }
    if lower.starts_with("rgb(") || lower.starts_with("rgba(") {
        let start = s.find('(')?;
        let end = s.rfind(')')?;
        let inner = &s[start + 1..end];
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() >= 3 {
            let r = parts[0].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
            let g = parts[1].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
            let b = parts[2].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
            if parts.len() >= 4 {
                if let Ok(a) = parts[3].parse::<f32>() {
                    if a <= 0.05 {
                        return None;
                    }
                }
            }
            return Some(format!("{:02X}{:02X}{:02X}", r, g, b));
        }
        return None;
    }
    if s.len() == 6 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(s.to_ascii_uppercase());
    }
    match lower.as_str() {
        "black" => Some("000000".to_string()),
        "white" => Some("FFFFFF".to_string()),
        "red" => Some("FF0000".to_string()),
        "green" => Some("008000".to_string()),
        "blue" => Some("0000FF".to_string()),
        "yellow" => Some("FFFF00".to_string()),
        "gray" | "grey" => Some("808080".to_string()),
        "navy" => Some("000080".to_string()),
        "orange" => Some("FFA500".to_string()),
        "purple" => Some("800080".to_string()),
        "cyan" | "aqua" => Some("00FFFF".to_string()),
        "magenta" | "fuchsia" => Some("FF00FF".to_string()),
        _ => None,
    }
}

fn map_word_highlight_to_hex(name: &str) -> Option<&'static str> {
    match name.trim().to_lowercase().as_str() {
        "yellow" => Some("FFFF00"),
        "green" => Some("00FF00"),
        "cyan" => Some("00FFFF"),
        "magenta" => Some("FF00FF"),
        "blue" => Some("0000FF"),
        "red" => Some("FF0000"),
        "darkblue" => Some("00008B"),
        "darkcyan" => Some("008B8B"),
        "darkgreen" => Some("006400"),
        "darkmagenta" => Some("8B008B"),
        "darkred" => Some("8B0000"),
        "darkyellow" => Some("808000"),
        "darkgray" | "darkgrey" => Some("A9A9A9"),
        "lightgray" | "lightgrey" => Some("D3D3D3"),
        "black" => Some("000000"),
        "white" => Some("FFFFFF"),
        _ => None,
    }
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

fn clean_css_font_family(raw: &str) -> Option<String> {
    let first = raw.split(',').next()?.trim();
    let unquoted = first.trim_matches(|c| c == '"' || c == '\'').trim();
    if unquoted.is_empty() {
        None
    } else {
        Some(unquoted.to_string())
    }
}

#[derive(Default, Clone, Debug)]
struct InlineStyle {
    color: Option<String>,
    bg_color: Option<String>,
    font_size_pt: Option<f32>,
    font_family: Option<String>,
    text_align: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    width_pct: Option<f32>,
    width_pt: Option<f32>,
    margin_left_pt: Option<f32>,
    margin_top_pt: Option<f32>,
    margin_bottom_pt: Option<f32>,
    line_height: Option<f32>,
    border_color: Option<String>,
    border_width_pt: Option<f32>,
}

fn parse_len_pt(raw: &str) -> Option<f32> {
    let vl = raw.trim().to_lowercase();
    if let Some(num) = vl.strip_suffix("pt") {
        num.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
    } else if let Some(num) = vl.strip_suffix("px") {
        num.trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|px| px * 0.75)
    } else {
        vl.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
    }
}

fn parse_inline_style(style_attr: &str) -> InlineStyle {
    let mut out = InlineStyle::default();
    for decl in style_attr.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim().to_lowercase();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "color" => {
                out.color = normalize_css_color_hex(val);
            }
            "background-color" | "background" => {
                if let Some(hex) = normalize_css_color_hex(val) {
                    out.bg_color = Some(hex);
                } else {
                    for token in val.split_whitespace() {
                        if let Some(hex) = normalize_css_color_hex(token) {
                            out.bg_color = Some(hex);
                            break;
                        }
                    }
                }
            }
            "font-size" => {
                if let Some(pt) = parse_len_pt(val) {
                    if pt > 0.0 {
                        out.font_size_pt = Some(pt.clamp(6.0, 144.0));
                    }
                }
            }
            "width" => {
                let vl = val.to_lowercase();
                if let Some(num) = vl.strip_suffix('%') {
                    if let Ok(pct) = num.trim().parse::<f32>() {
                        if pct.is_finite() && pct > 0.0 && pct <= 100.0 {
                            out.width_pct = Some(pct);
                        }
                    }
                } else if let Some(pt) = parse_len_pt(val) {
                    if pt > 0.0 {
                        out.width_pt = Some(pt);
                    }
                }
            }
            "margin-left" => out.margin_left_pt = parse_len_pt(val),
            "margin-top" => out.margin_top_pt = parse_len_pt(val),
            "margin-bottom" => out.margin_bottom_pt = parse_len_pt(val),
            "line-height" => {
                let vl = val.to_lowercase();
                if let Some(pct) = vl.strip_suffix('%') {
                    if let Ok(n) = pct.trim().parse::<f32>() {
                        if n.is_finite() && n > 50.0 {
                            out.line_height = Some((n / 100.0).clamp(0.8, 3.0));
                        }
                    }
                } else if let Ok(n) = vl.parse::<f32>() {
                    if n.is_finite() && n >= 0.8 && n <= 3.0 {
                        out.line_height = Some(n);
                    }
                }
            }
            "border" => {
                let vl = val.to_lowercase();
                if vl != "none" && !vl.starts_with("0 ") && !vl.starts_with("0pt") && !vl.starts_with("0px") {
                    for tok in val.split_whitespace() {
                        if let Some(hex) = normalize_css_color_hex(tok) {
                            out.border_color = Some(hex);
                        } else if let Some(pt) = parse_len_pt(tok) {
                            if pt > 0.0 && pt <= 8.0 {
                                out.border_width_pt = Some(pt);
                            }
                        }
                    }
                }
            }
            "font-family" => {
                out.font_family = clean_css_font_family(val);
            }
            "text-align" => {
                let vl = val.to_lowercase();
                out.text_align = match vl.as_str() {
                    "left" | "start" => Some("left".to_string()),
                    "center" => Some("center".to_string()),
                    "right" | "end" => Some("right".to_string()),
                    "justify" | "both" => Some("justify".to_string()),
                    _ => None,
                };
            }
            "font-weight" => {
                let vl = val.to_lowercase();
                if vl == "bold" || vl == "bolder" {
                    out.bold = Some(true);
                } else if vl == "normal" || vl == "lighter" {
                    out.bold = Some(false);
                } else if let Ok(w) = vl.parse::<u32>() {
                    out.bold = Some(w >= 600);
                }
            }
            "font-style" => {
                let vl = val.to_lowercase();
                if vl == "italic" || vl == "oblique" {
                    out.italic = Some(true);
                } else if vl == "normal" {
                    out.italic = Some(false);
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_html_attr(attrs: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r#"(?is)(?:^|\s){}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))"#,
        regex::escape(name)
    );
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(attrs)?;
    let val = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))?
        .as_str();
    Some(unescape_html(val))
}

fn mime_from_media_path(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => "image/png",
    }
}

fn ext_and_mime_from_data_mime(mime: &str) -> (&'static str, &'static str) {
    match mime.trim().to_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => ("jpg", "image/jpeg"),
        "image/gif" => ("gif", "image/gif"),
        "image/webp" => ("webp", "image/webp"),
        "image/bmp" => ("bmp", "image/bmp"),
        _ => ("png", "image/png"),
    }
}

fn parse_data_image_url(url: &str) -> Option<(&'static str, &'static str, Vec<u8>)> {
    let rest = url.trim().strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.to_lowercase().contains(";base64") {
        return None;
    }
    let mime = meta.split(';').next()?.trim();
    if !mime.to_lowercase().starts_with("image/") {
        return None;
    }
    let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = BASE64.decode(&cleaned).ok()?;
    let (ext, canon_mime) = ext_and_mime_from_data_mime(mime);
    Some((ext, canon_mime, bytes))
}

// ---------------------------------------------------------------------------
// DOCX reader (Full-fidelity: styles, colors, shading, fonts, align, images)
// ---------------------------------------------------------------------------

fn format_pt_num_clean(v: f32) -> String {
    let r = (v * 10.0).round() / 10.0;
    if r.fract().abs() < 0.05 {
        format!("{:.0}", r)
    } else {
        format!("{:.1}", r)
    }
}

#[derive(Default, Clone, Debug)]
struct DocxRun {
    text: String,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    sup: bool,
    sub: bool,
    color: Option<String>,        // uppercase RRGGBB
    bg_color: Option<String>,     // uppercase RRGGBB
    font_size_pt: Option<f32>,    // points
    font_family: Option<String>,
    image_data_url: Option<String>,
    image_w_pt: Option<f32>,
    image_h_pt: Option<f32>,
}

#[derive(Default, Clone)]
struct DocxParagraph {
    heading_level: Option<u8>,
    is_list_item: bool,
    list_ordered: bool,
    align: Option<String>,
    bg_color: Option<String>,
    margin_left_pt: Option<f32>,
    margin_top_pt: Option<f32>,
    margin_bottom_pt: Option<f32>,
    line_height: Option<f32>,
    runs: Vec<DocxRun>,
    page_break_before: bool,
    page_break_after: bool,
    is_divider_rule: bool,
}

impl DocxParagraph {
    fn plain(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }

    fn is_empty(&self) -> bool {
        !self.is_divider_rule
            && self
                .runs
                .iter()
                .all(|r| r.text.is_empty() && r.image_data_url.is_none())
    }

    fn to_inner_html(&self) -> String {
        let mut out = String::new();
        for r in &self.runs {
            if let Some(ref url) = r.image_data_url {
                if let (Some(wpt), Some(hpt)) = (r.image_w_pt, r.image_h_pt) {
                    let ws = format_pt_num_clean(wpt);
                    let hs = format_pt_num_clean(hpt);
                    out.push_str(&format!(
                        r#"<img src="{}" style="width:{ws}pt; max-width:100%; height:auto;" data-pdf-w-pt="{ws}" data-pdf-h-pt="{hs}" />"#,
                        escape_html(url)
                    ));
                } else {
                    out.push_str(&format!(
                        r#"<img src="{}" style="max-width:100%; height:auto;" />"#,
                        escape_html(url)
                    ));
                }
            }
            if r.text.is_empty() {
                continue;
            }
            let mut chunk = escape_html(&r.text).replace('\n', "<br/>");
            let mut styles = Vec::new();
            if let Some(ref c) = r.color {
                styles.push(format!("color:#{c}"));
            }
            if let Some(sz) = r.font_size_pt {
                styles.push(format!("font-size:{}", format_pt(sz)));
            }
            if let Some(ref ff) = r.font_family {
                styles.push(format!("font-family:{}", escape_html(ff)));
            }
            if !styles.is_empty() {
                chunk = format!(r#"<span style="{};">{chunk}</span>"#, styles.join("; "));
            }
            if let Some(ref bg) = r.bg_color {
                chunk = format!(
                    r##"<mark data-color="#{bg}" style="background-color:#{bg};">{chunk}</mark>"##
                );
            }
            if r.sup {
                chunk = format!("<sup>{chunk}</sup>");
            } else if r.sub {
                chunk = format!("<sub>{chunk}</sub>");
            }
            if r.strike {
                chunk = format!("<s>{chunk}</s>");
            }
            if r.underline {
                chunk = format!("<u>{chunk}</u>");
            }
            if r.italic {
                chunk = format!("<em>{chunk}</em>");
            }
            if r.bold {
                chunk = format!("<strong>{chunk}</strong>");
            }
            out.push_str(&chunk);
        }
        out
    }

    fn block_style_attr(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ref al) = self.align {
            if al != "left" {
                parts.push(format!("text-align:{al}"));
            }
        }
        if let Some(ref bg) = self.bg_color {
            parts.push(format!("background-color:#{bg}"));
        }
        if let Some(ml) = self.margin_left_pt {
            if ml >= 1.0 {
                parts.push(format!("margin-left:{}pt", format_pt_num_clean(ml)));
            }
        }
        if let Some(mt) = self.margin_top_pt {
            if mt >= 1.0 {
                parts.push(format!("margin-top:{}pt", format_pt_num_clean(mt)));
            }
        }
        if let Some(mb) = self.margin_bottom_pt {
            if mb >= 1.0 {
                parts.push(format!("margin-bottom:{}pt", format_pt_num_clean(mb)));
            }
        }
        if let Some(lh) = self.line_height {
            if (lh - 1.15).abs() >= 0.08 {
                parts.push(format!("line-height:{lh:.2}"));
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(r#" style="{};""#, parts.join("; "))
        }
    }
}

#[derive(Default, Clone)]
struct ParsedDocxCell {
    paras: Vec<String>,
    bg_color: Option<String>,
    border_color: Option<String>,
    border_width_pt: Option<f32>,
    has_box_border: bool,
    colspan: usize,
    rowspan: usize,
    vmerge_restart: bool,
    vmerge_continue: bool,
    width_twips: Option<f32>,
    align: Option<String>,
}

#[derive(Default)]
struct DocxTableState {
    rows: Vec<Vec<ParsedDocxCell>>,
    cur_row: Vec<ParsedDocxCell>,
    in_cell: bool,
    cur_cell: ParsedDocxCell,
    in_tcpr: bool,
    in_tblpr: bool,
    in_tbl_borders: bool,
    in_tc_borders: bool,
    grid_cols_twips: Vec<f32>,
    border_top: bool,
    border_bottom: bool,
    border_inside_h: bool,
    border_left: bool,
    border_right: bool,
    border_inside_v: bool,
    borders_seen: bool,
    border_color: Option<String>,
}

fn parse_docx_rels(rels_xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut reader = XmlReader::from_str(rels_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                if local_name(e.name().as_ref()) == b"Relationship" {
                    let id = attr_value_by_local(&e, b"Id");
                    let target = attr_value_by_local(&e, b"Target");
                    let mode = attr_value_by_local(&e, b"TargetMode");
                    if let (Some(id), Some(target)) = (id, target) {
                        if mode
                            .as_deref()
                            .map(|m| m.eq_ignore_ascii_case("External"))
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let norm = if let Some(stripped) = target.strip_prefix('/') {
                            stripped.to_string()
                        } else if target.starts_with("word/") {
                            target
                        } else {
                            format!("word/{}", target.trim_start_matches("./"))
                        };
                        map.insert(id, norm);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

fn load_docx_media_data_url(
    zip: &mut ZipArchive<fs::File>,
    rels: &HashMap<String, String>,
    cache: &mut HashMap<String, String>,
    rid: &str,
) -> Option<String> {
    if let Some(cached) = cache.get(rid) {
        return Some(cached.clone());
    }
    let target = rels.get(rid)?.clone();
    let candidates = [
        target.clone(),
        target.trim_start_matches("word/").to_string(),
        format!("word/{}", target.trim_start_matches("word/")),
    ];
    for cand in candidates {
        if let Ok(mut entry) = zip.by_name(&cand) {
            let mut bytes = Vec::new();
            if entry.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                let mime = mime_from_media_path(&cand);
                let url = format!("data:{mime};base64,{}", BASE64.encode(&bytes));
                cache.insert(rid.to_string(), url.clone());
                return Some(url);
            }
        }
    }
    None
}

fn parse_numbering_ordered_map(numbering_xml: &str) -> HashMap<String, bool> {
    let mut abs_ordered: HashMap<String, bool> = HashMap::new();
    let mut num_to_abs: HashMap<String, String> = HashMap::new();
    let mut cur_abs_id: Option<String> = None;
    let mut cur_num_id: Option<String> = None;

    let mut reader = XmlReader::from_str(numbering_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"abstractNum" => cur_abs_id = attr_value_by_local(&e, b"abstractNumId"),
                b"num" => cur_num_id = attr_value_by_local(&e, b"numId"),
                b"numFmt" => {
                    if let (Some(ref aid), Some(val)) =
                        (cur_abs_id.clone(), attr_value_by_local(&e, b"val"))
                    {
                        let ordered = !val.eq_ignore_ascii_case("bullet");
                        abs_ordered.entry(aid.to_string()).or_insert(ordered);
                    }
                }
                b"abstractNumId" => {
                    if let (Some(ref nid), Some(val)) =
                        (cur_num_id.clone(), attr_value_by_local(&e, b"val"))
                    {
                        num_to_abs.insert(nid.clone(), val);
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"numFmt" => {
                    if let (Some(ref aid), Some(val)) =
                        (cur_abs_id.clone(), attr_value_by_local(&e, b"val"))
                    {
                        let ordered = !val.eq_ignore_ascii_case("bullet");
                        abs_ordered.entry(aid.to_string()).or_insert(ordered);
                    }
                }
                b"abstractNumId" => {
                    if let (Some(ref nid), Some(val)) =
                        (cur_num_id.clone(), attr_value_by_local(&e, b"val"))
                    {
                        num_to_abs.insert(nid.clone(), val);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"abstractNum" => cur_abs_id = None,
                b"num" => cur_num_id = None,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let mut out = HashMap::new();
    for (nid, aid) in num_to_abs {
        if let Some(&ord) = abs_ordered.get(&aid) {
            out.insert(nid, ord);
        }
    }
    out
}

fn parse_docx_bytes(path: &str) -> Result<(String, String, Option<PageLayoutMeta>), String> {
    let file = fs::File::open(path).map_err(|e| format!("Failed to open DOCX '{path}': {e}"))?;
    let mut zip = ZipArchive::new(file).map_err(|e| format!("Invalid DOCX archive '{path}': {e}"))?;

    let rels: HashMap<String, String> = match zip.by_name("word/_rels/document.xml.rels") {
        Ok(mut entry) => {
            let mut s = String::new();
            let _ = entry.read_to_string(&mut s);
            parse_docx_rels(&s)
        }
        Err(_) => HashMap::new(),
    };

    let num_ordered_map: HashMap<String, bool> = match zip.by_name("word/numbering.xml") {
        Ok(mut entry) => {
            let mut s = String::new();
            let _ = entry.read_to_string(&mut s);
            parse_numbering_ordered_map(&s)
        }
        Err(_) => HashMap::new(),
    };

    let mut doc_xml = String::new();
    zip.by_name("word/document.xml")
        .map_err(|e| format!("Missing word/document.xml in '{path}': {e}"))?
        .read_to_string(&mut doc_xml)
        .map_err(|e| format!("Failed reading word/document.xml: {e}"))?;

    let mut media_cache: HashMap<String, String> = HashMap::new();

    let mut reader = XmlReader::from_str(&doc_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut html = String::new();
    let mut plain = String::new();
    let mut page_meta: Option<PageLayoutMeta> = None;

    let mut tbl_stack: Vec<DocxTableState> = Vec::new();
    let mut p_stack: Vec<DocxParagraph> = Vec::new();

    let mut in_list: Option<bool> = None; // Some(false) = ul, Some(true) = ol
    let mut has_emitted_content = false;
    let mut last_was_page_break = false;
    let mut in_ppr_depth: usize = 0;
    let mut in_pbdr = false;
    let mut run_stack: Vec<DocxRun> = Vec::new();
    let mut in_rpr_depth: usize = 0;
    let mut in_t_depth: usize = 0;
    let mut pending_extent_pt: Option<(f32, f32)> = None;

    let flush_list = |in_list: &mut Option<bool>, html: &mut String| {
        if let Some(is_ord) = in_list.take() {
            html.push_str(if is_ord { "</ol>\n" } else { "</ul>\n" });
        }
    };

    let render_table_html = |mut tbl: DocxTableState| -> String {
        // Compute rowspan from vMerge flags
        let nrows = tbl.rows.len();
        for r in 0..nrows {
            let ncols = tbl.rows[r].len();
            for c in 0..ncols {
                if tbl.rows[r][c].vmerge_restart {
                    let mut span = 1usize;
                    let mut rr = r + 1;
                    while rr < nrows {
                        if let Some(cell_below) = tbl.rows[rr].get(c) {
                            if cell_below.vmerge_continue {
                                span += 1;
                                rr += 1;
                                continue;
                            }
                        }
                        break;
                    }
                    tbl.rows[r][c].rowspan = span;
                }
            }
        }

        // Lossless 1x1 callout box detection (shaded or boxed border single-cell table)
        if tbl.rows.len() == 1 && tbl.rows[0].len() == 1 {
            let cell = &tbl.rows[0][0];
            if cell.bg_color.is_some() || cell.has_box_border {
                let bg = cell
                    .bg_color
                    .as_deref()
                    .map(|c| format!("background-color:#{c}"))
                    .unwrap_or_else(|| "background-color:transparent".to_string());
                let border = if cell.has_box_border {
                    let bc = cell.border_color.as_deref().unwrap_or("94A3B8");
                    let bw = cell.border_width_pt.unwrap_or(1.0);
                    format!("border:{}pt solid #{bc}", format_pt_num_clean(bw))
                } else {
                    "border:none".to_string()
                };
                let inner: String = cell
                    .paras
                    .iter()
                    .map(|p| {
                        if p.starts_with("<p") || p.starts_with("<h") || p.starts_with("<ul") || p.starts_with("<ol") || p.starts_with("<table") {
                            p.clone()
                        } else {
                            format!("<p>{p}</p>")
                        }
                    })
                    .collect();
                return format!(
                    r#"<div data-callout="true" style="{bg}; {border}; padding:8pt 12pt; border-radius:4pt;">{inner}</div>"#
                ) + "\n";
            }
        }

        // Determine border style from parsed tblBorders
        let bstyle = if tbl.borders_seen {
            let has_h = tbl.border_top || tbl.border_bottom || tbl.border_inside_h;
            let has_v = tbl.border_left || tbl.border_right || tbl.border_inside_v;
            if has_h && has_v {
                "grid"
            } else if has_h {
                "horizontal"
            } else {
                "none"
            }
        } else {
            "grid"
        };
        let bcolor = tbl
            .border_color
            .as_deref()
            .map(|c| format!("#{c}"))
            .unwrap_or_else(|| "#CBD5E1".to_string());

        let total_grid_w: f32 = tbl.grid_cols_twips.iter().sum();
        let col_widths_pct: Vec<f32> = if total_grid_w > 10.0 {
            tbl.grid_cols_twips
                .iter()
                .map(|w| ((w / total_grid_w) * 1000.0).round() / 10.0)
                .collect()
        } else {
            Vec::new()
        };

        let mut out = format!(
            r#"<table data-border-style="{bstyle}" data-border-color="{bcolor}" style="--tbl-border:{bcolor};">"#
        );
        if !col_widths_pct.is_empty() {
            out.push_str("<colgroup>");
            for wp in &col_widths_pct {
                out.push_str(&format!(r#"<col style="width:{wp:.1}%;" />"#));
            }
            out.push_str("</colgroup>");
        }
        out.push_str("<tbody>\n");

        let first_row_has_bg = tbl
            .rows
            .first()
            .map(|r| r.iter().any(|c| c.bg_color.is_some()))
            .unwrap_or(false);
        for (ri, row) in tbl.rows.into_iter().enumerate() {
            out.push_str("<tr>");
            let tag = if ri == 0 && first_row_has_bg { "th" } else { "td" };
            let mut col_cursor = 0usize;
            for cell in row {
                if cell.vmerge_continue {
                    col_cursor += cell.colspan.max(1);
                    continue;
                }
                let cs = cell.colspan.max(1);
                let rs = cell.rowspan.max(1);
                let mut attrs = String::new();
                if cs > 1 {
                    attrs.push_str(&format!(r#" colspan="{cs}""#));
                }
                if rs > 1 {
                    attrs.push_str(&format!(r#" rowspan="{rs}""#));
                }
                let mut styles = Vec::new();
                if !col_widths_pct.is_empty() {
                    let wp: f32 = col_widths_pct.iter().skip(col_cursor).take(cs).sum();
                    if wp > 0.0 {
                        styles.push(format!("width:{wp:.1}%"));
                    }
                } else if let Some(wt) = cell.width_twips {
                    if total_grid_w > 10.0 {
                        styles.push(format!("width:{:.1}%", (wt / total_grid_w) * 100.0));
                    }
                }
                col_cursor += cs;
                if let Some(ref bg) = cell.bg_color {
                    styles.push(format!("background-color:#{bg}"));
                }
                if let Some(ref al) = cell.align {
                    if al != "left" {
                        styles.push(format!("text-align:{al}"));
                    }
                }
                if !styles.is_empty() {
                    attrs.push_str(&format!(r#" style="{};""#, styles.join("; ")));
                }
                let inner = cell.paras.join("<br/>");
                out.push_str(&format!("<{tag}{attrs}>{inner}</{tag}>"));
            }
            out.push_str("</tr>\n");
        }
        out.push_str("</tbody></table>\n");
        out
    };

    let apply_rpr_elem = |ln: &[u8],
                          e: &quick_xml::events::BytesStart<'_>,
                          run: &mut DocxRun| match ln {
        b"b" => {
            let off = attr_value_by_local(e, b"val")
                .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
                .unwrap_or(false);
            run.bold = !off;
        }
        b"i" => {
            let off = attr_value_by_local(e, b"val")
                .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
                .unwrap_or(false);
            run.italic = !off;
        }
        b"u" => {
            let off = attr_value_by_local(e, b"val")
                .map(|v| v.eq_ignore_ascii_case("none") || v == "0")
                .unwrap_or(false);
            run.underline = !off;
        }
        b"strike" => {
            let off = attr_value_by_local(e, b"val")
                .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
                .unwrap_or(false);
            run.strike = !off;
        }
        b"vertAlign" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                match val.trim().to_lowercase().as_str() {
                    "superscript" => {
                        run.sup = true;
                        run.sub = false;
                    }
                    "subscript" => {
                        run.sub = true;
                        run.sup = false;
                    }
                    _ => {}
                }
            }
        }
        b"color" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                run.color = normalize_css_color_hex(&val);
            }
        }
        b"shd" => {
            if let Some(val) = attr_value_by_local(e, b"fill") {
                if let Some(hex) = normalize_css_color_hex(&val) {
                    run.bg_color = Some(hex);
                }
            }
        }
        b"highlight" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                if let Some(hex) = map_word_highlight_to_hex(&val) {
                    run.bg_color = Some(hex.to_string());
                }
            }
        }
        b"sz" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                if let Ok(halfpts) = val.trim().parse::<f32>() {
                    if halfpts > 0.0 {
                        run.font_size_pt = Some((halfpts / 2.0).clamp(6.0, 144.0));
                    }
                }
            }
        }
        b"rFonts" => {
            let family = attr_value_by_local(e, b"ascii")
                .or_else(|| attr_value_by_local(e, b"hAnsi"))
                .or_else(|| attr_value_by_local(e, b"cs"));
            if let Some(ff) = family {
                if !ff.trim().is_empty() {
                    run.font_family = Some(ff.trim().to_string());
                }
            }
        }
        _ => {}
    };

    let apply_ppr_elem = |ln: &[u8],
                          e: &quick_xml::events::BytesStart<'_>,
                          p: &mut DocxParagraph,
                          in_pbdr: bool| match ln {
        b"pStyle" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                p.heading_level = map_heading_style(&val);
            }
        }
        b"numPr" => {
            p.is_list_item = true;
        }
        b"numId" if p.is_list_item => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                if let Some(&ord) = num_ordered_map.get(&val) {
                    p.list_ordered = ord;
                }
            }
        }
        b"jc" => {
            if let Some(val) = attr_value_by_local(e, b"val") {
                p.align = match val.trim().to_lowercase().as_str() {
                    "center" => Some("center".to_string()),
                    "right" | "end" => Some("right".to_string()),
                    "both" | "distribute" | "justify" => Some("justify".to_string()),
                    "left" | "start" => Some("left".to_string()),
                    _ => None,
                };
            }
        }
        b"shd" => {
            if let Some(val) = attr_value_by_local(e, b"fill") {
                if let Some(hex) = normalize_css_color_hex(&val) {
                    p.bg_color = Some(hex);
                }
            }
        }
        b"ind" => {
            if let Some(val) = attr_value_by_local(e, b"left").or_else(|| attr_value_by_local(e, b"start")) {
                if let Ok(tw) = val.trim().parse::<f32>() {
                    if tw > 0.0 {
                        p.margin_left_pt = Some(tw / 20.0);
                    }
                }
            }
        }
        b"spacing" => {
            if let Some(val) = attr_value_by_local(e, b"before") {
                if let Ok(tw) = val.trim().parse::<f32>() {
                    if tw > 0.0 {
                        p.margin_top_pt = Some(tw / 20.0);
                    }
                }
            }
            if let Some(val) = attr_value_by_local(e, b"after") {
                if let Ok(tw) = val.trim().parse::<f32>() {
                    if tw > 0.0 {
                        p.margin_bottom_pt = Some(tw / 20.0);
                    }
                }
            }
            if let Some(val) = attr_value_by_local(e, b"line") {
                if let Ok(l) = val.trim().parse::<f32>() {
                    if l >= 180.0 && l <= 720.0 {
                        p.line_height = Some((l / 240.0).clamp(0.8, 3.0));
                    }
                }
            }
        }
        b"pageBreakBefore" => {
            let val = attr_value_by_local(e, b"val").unwrap_or_default();
            if !val.eq_ignore_ascii_case("0") && !val.eq_ignore_ascii_case("false") {
                p.page_break_before = true;
            }
        }
        b"sectPr" => {
            p.page_break_after = true;
        }
        b"bottom" if in_pbdr => {
            let val = attr_value_by_local(e, b"val").unwrap_or_default();
            if !val.eq_ignore_ascii_case("none") && !val.is_empty() {
                p.is_divider_rule = true;
            }
        }
        _ => {}
    };

    let apply_border_flag = |ln: &[u8],
                             e: &quick_xml::events::BytesStart<'_>,
                             t: &mut DocxTableState| {
        let val = attr_value_by_local(e, b"val").unwrap_or_default();
        let active = !val.eq_ignore_ascii_case("none") && !val.is_empty();
        if active {
            if t.border_color.is_none() {
                if let Some(c) = attr_value_by_local(e, b"color").and_then(|v| normalize_css_color_hex(&v)) {
                    t.border_color = Some(c);
                }
            }
        }
        match ln {
            b"top" => { t.border_top = active; t.borders_seen = true; }
            b"bottom" => { t.border_bottom = active; t.borders_seen = true; }
            b"insideH" => { t.border_inside_h = active; t.borders_seen = true; }
            b"left" | b"start" => { t.border_left = active; t.borders_seen = true; }
            b"right" | b"end" => { t.border_right = active; t.borders_seen = true; }
            b"insideV" => { t.border_inside_v = active; t.borders_seen = true; }
            _ => {}
        }
    };

    let apply_tcpr_elem = |ln: &[u8],
                           e: &quick_xml::events::BytesStart<'_>,
                           cell: &mut ParsedDocxCell,
                           in_tc_borders: bool| {
        if in_tc_borders {
            if matches!(ln, b"top" | b"bottom" | b"left" | b"right" | b"start" | b"end") {
                let val = attr_value_by_local(e, b"val").unwrap_or_default();
                if !val.eq_ignore_ascii_case("none") && !val.is_empty() {
                    cell.has_box_border = true;
                    if let Some(c) = attr_value_by_local(e, b"color").and_then(|v| normalize_css_color_hex(&v)) {
                        cell.border_color = Some(c);
                    }
                    if let Some(sz) = attr_value_by_local(e, b"sz").and_then(|v| v.parse::<f32>().ok()) {
                        cell.border_width_pt = Some((sz / 8.0).clamp(0.5, 4.0));
                    }
                }
            }
            return;
        }
        match ln {
            b"shd" => {
                if let Some(val) = attr_value_by_local(e, b"fill") {
                    if let Some(hex) = normalize_css_color_hex(&val) {
                        cell.bg_color = Some(hex);
                    }
                }
            }
            b"gridSpan" => {
                if let Some(val) = attr_value_by_local(e, b"val") {
                    if let Ok(n) = val.trim().parse::<usize>() {
                        if n >= 1 {
                            cell.colspan = n;
                        }
                    }
                }
            }
            b"vMerge" => {
                match attr_value_by_local(e, b"val").as_deref() {
                    Some(v) if v.eq_ignore_ascii_case("restart") => cell.vmerge_restart = true,
                    _ => cell.vmerge_continue = true,
                }
            }
            b"tcW" => {
                let ttype = attr_value_by_local(e, b"type").unwrap_or_default();
                if ttype.eq_ignore_ascii_case("dxa") || ttype.is_empty() {
                    if let Some(val) = attr_value_by_local(e, b"w").and_then(|v| v.parse::<f32>().ok()) {
                        cell.width_twips = Some(val);
                    }
                }
            }
            _ => {}
        }
    };

    let apply_sect_elem = |ln: &[u8],
                           e: &quick_xml::events::BytesStart<'_>,
                           page_meta: &mut Option<PageLayoutMeta>| {
        let meta = page_meta.get_or_insert_with(PageLayoutMeta::default);
        match ln {
            b"pgSz" => {
                if let Some(w) = attr_value_by_local(e, b"w").and_then(|v| v.parse::<f32>().ok()) {
                    meta.width_pt = (w / 20.0).clamp(200.0, 1800.0);
                }
                if let Some(h) = attr_value_by_local(e, b"h").and_then(|v| v.parse::<f32>().ok()) {
                    meta.height_pt = (h / 20.0).clamp(200.0, 2400.0);
                }
                if let Some(orient) = attr_value_by_local(e, b"orient") {
                    if orient.eq_ignore_ascii_case("landscape") && meta.width_pt < meta.height_pt {
                        std::mem::swap(&mut meta.width_pt, &mut meta.height_pt);
                    } else if orient.eq_ignore_ascii_case("portrait") && meta.width_pt > meta.height_pt {
                        std::mem::swap(&mut meta.width_pt, &mut meta.height_pt);
                    }
                }
            }
            b"pgMar" => {
                if let Some(v) = attr_value_by_local(e, b"top").and_then(|v| v.parse::<f32>().ok()) {
                    meta.margin_top_pt = (v / 20.0).clamp(0.0, 144.0);
                }
                if let Some(v) = attr_value_by_local(e, b"right").and_then(|v| v.parse::<f32>().ok()) {
                    meta.margin_right_pt = (v / 20.0).clamp(0.0, 144.0);
                }
                if let Some(v) = attr_value_by_local(e, b"bottom").and_then(|v| v.parse::<f32>().ok()) {
                    meta.margin_bottom_pt = (v / 20.0).clamp(0.0, 144.0);
                }
                if let Some(v) = attr_value_by_local(e, b"left").and_then(|v| v.parse::<f32>().ok()) {
                    meta.margin_left_pt = (v / 20.0).clamp(0.0, 144.0);
                }
            }
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let qn = e.name();
                let ln = local_name(qn.as_ref());
                match ln {
                    b"tbl" => {
                        if tbl_stack.is_empty() {
                            flush_list(&mut in_list, &mut html);
                        }
                        tbl_stack.push(DocxTableState::default());
                    }
                    b"tblPr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_tblpr = true;
                        }
                    }
                    b"tblBorders" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            if t.in_tblpr {
                                t.in_tbl_borders = true;
                            }
                        }
                    }
                    b"tr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.cur_row.clear();
                        }
                    }
                    b"tc" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_cell = true;
                            t.cur_cell = ParsedDocxCell {
                                colspan: 1,
                                rowspan: 1,
                                ..Default::default()
                            };
                        }
                    }
                    b"tcPr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            if t.in_cell && in_ppr_depth == 0 && in_rpr_depth == 0 {
                                t.in_tcpr = true;
                            }
                        }
                    }
                    b"tcBorders" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            if t.in_tcpr {
                                t.in_tc_borders = true;
                            }
                        }
                    }
                    b"p" => {
                        p_stack.push(DocxParagraph::default());
                    }
                    b"pPr" if !p_stack.is_empty() && in_rpr_depth == 0 => {
                        in_ppr_depth += 1;
                    }
                    b"pBdr" if in_ppr_depth > 0 => {
                        in_pbdr = true;
                    }
                    b"r" if !p_stack.is_empty() => {
                        run_stack.push(DocxRun::default());
                    }
                    b"rPr" if !run_stack.is_empty() => {
                        in_rpr_depth += 1;
                    }
                    b"t" if !run_stack.is_empty() => {
                        in_t_depth += 1;
                    }
                    b"extent" => {
                        if let (Some(cx), Some(cy)) = (
                            attr_value_by_local(&e, b"cx").and_then(|v| v.parse::<f32>().ok()),
                            attr_value_by_local(&e, b"cy").and_then(|v| v.parse::<f32>().ok()),
                        ) {
                            if cx > 0.0 && cy > 0.0 {
                                pending_extent_pt = Some((cx / 12700.0, cy / 12700.0));
                            }
                        }
                    }
                    b"blip" => {
                        if let Some(rid) = attr_value_by_local(&e, b"embed") {
                            if let Some(url) =
                                load_docx_media_data_url(&mut zip, &rels, &mut media_cache, &rid)
                            {
                                let (wpt, hpt) = match pending_extent_pt.take() {
                                    Some((w, h)) => (Some(w), Some(h)),
                                    None => (None, None),
                                };
                                let img_run = DocxRun {
                                    image_data_url: Some(url),
                                    image_w_pt: wpt,
                                    image_h_pt: hpt,
                                    ..Default::default()
                                };
                                if let Some(p) = p_stack.last_mut() {
                                    p.runs.push(img_run);
                                }
                            }
                        }
                    }
                    b"imagedata" => {
                        if let Some(rid) = attr_value_by_local(&e, b"id") {
                            if let Some(url) =
                                load_docx_media_data_url(&mut zip, &rels, &mut media_cache, &rid)
                            {
                                let img_run = DocxRun {
                                    image_data_url: Some(url),
                                    ..Default::default()
                                };
                                if let Some(p) = p_stack.last_mut() {
                                    p.runs.push(img_run);
                                }
                            }
                        }
                    }
                    b"br" if !run_stack.is_empty() => {
                        let is_page = attr_value_by_local(&e, b"type")
                            .map(|t| t.eq_ignore_ascii_case("page"))
                            .unwrap_or(false);
                        if is_page {
                            let cur_run_has_text = run_stack
                                .last()
                                .map(|r| !r.text.is_empty() || r.image_data_url.is_some())
                                .unwrap_or(false);
                            if let Some(p) = p_stack.last_mut() {
                                if !p.is_empty() || cur_run_has_text {
                                    p.page_break_after = true;
                                } else {
                                    p.page_break_before = true;
                                }
                            }
                        } else if let Some(run) = run_stack.last_mut() {
                            run.text.push('\n');
                        }
                    }
                    b"pgSz" | b"pgMar" => {
                        apply_sect_elem(ln, &e, &mut page_meta);
                    }
                    _ => {
                        if in_rpr_depth > 0 {
                            if let Some(run) = run_stack.last_mut() {
                                apply_rpr_elem(ln, &e, run);
                            }
                        } else if in_ppr_depth > 0 {
                            if let Some(p) = p_stack.last_mut() {
                                apply_ppr_elem(ln, &e, p, in_pbdr);
                            }
                        } else if let Some(t) = tbl_stack.last_mut() {
                            if t.in_tbl_borders {
                                apply_border_flag(ln, &e, t);
                            } else if t.in_tcpr {
                                let in_tcb = t.in_tc_borders;
                                apply_tcpr_elem(ln, &e, &mut t.cur_cell, in_tcb);
                            }
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let qn = e.name();
                let ln = local_name(qn.as_ref());
                match ln {
                    b"gridCol" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            if let Some(w) = attr_value_by_local(&e, b"w").and_then(|v| v.parse::<f32>().ok()) {
                                t.grid_cols_twips.push(w);
                            }
                        }
                    }
                    b"pgSz" | b"pgMar" => {
                        apply_sect_elem(ln, &e, &mut page_meta);
                    }
                    b"extent" => {
                        if let (Some(cx), Some(cy)) = (
                            attr_value_by_local(&e, b"cx").and_then(|v| v.parse::<f32>().ok()),
                            attr_value_by_local(&e, b"cy").and_then(|v| v.parse::<f32>().ok()),
                        ) {
                            if cx > 0.0 && cy > 0.0 {
                                pending_extent_pt = Some((cx / 12700.0, cy / 12700.0));
                            }
                        }
                    }
                    b"br" if !run_stack.is_empty() => {
                        let is_page = attr_value_by_local(&e, b"type")
                            .map(|t| t.eq_ignore_ascii_case("page"))
                            .unwrap_or(false);
                        if is_page {
                            let cur_run_has_text = run_stack
                                .last()
                                .map(|r| !r.text.is_empty() || r.image_data_url.is_some())
                                .unwrap_or(false);
                            if let Some(p) = p_stack.last_mut() {
                                if !p.is_empty() || cur_run_has_text {
                                    p.page_break_after = true;
                                } else {
                                    p.page_break_before = true;
                                }
                            }
                        } else if let Some(run) = run_stack.last_mut() {
                            run.text.push('\n');
                        }
                    }
                    b"tab" if !run_stack.is_empty() => {
                        if let Some(run) = run_stack.last_mut() {
                            run.text.push('\t');
                        }
                    }
                    b"blip" => {
                        if let Some(rid) = attr_value_by_local(&e, b"embed") {
                            if let Some(url) =
                                load_docx_media_data_url(&mut zip, &rels, &mut media_cache, &rid)
                            {
                                let (wpt, hpt) = match pending_extent_pt.take() {
                                    Some((w, h)) => (Some(w), Some(h)),
                                    None => (None, None),
                                };
                                let img_run = DocxRun {
                                    image_data_url: Some(url),
                                    image_w_pt: wpt,
                                    image_h_pt: hpt,
                                    ..Default::default()
                                };
                                if let Some(p) = p_stack.last_mut() {
                                    p.runs.push(img_run);
                                }
                            }
                        }
                    }
                    b"imagedata" => {
                        if let Some(rid) = attr_value_by_local(&e, b"id") {
                            if let Some(url) =
                                load_docx_media_data_url(&mut zip, &rels, &mut media_cache, &rid)
                            {
                                let img_run = DocxRun {
                                    image_data_url: Some(url),
                                    ..Default::default()
                                };
                                if let Some(p) = p_stack.last_mut() {
                                    p.runs.push(img_run);
                                }
                            }
                        }
                    }
                    _ => {
                        if in_rpr_depth > 0 {
                            if let Some(run) = run_stack.last_mut() {
                                apply_rpr_elem(ln, &e, run);
                            }
                        } else if in_ppr_depth > 0 {
                            if let Some(p) = p_stack.last_mut() {
                                apply_ppr_elem(ln, &e, p, in_pbdr);
                            }
                        } else if let Some(t) = tbl_stack.last_mut() {
                            if t.in_tbl_borders {
                                apply_border_flag(ln, &e, t);
                            } else if t.in_tcpr {
                                let in_tcb = t.in_tc_borders;
                                apply_tcpr_elem(ln, &e, &mut t.cur_cell, in_tcb);
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if in_t_depth > 0 {
                    if let Ok(t) = e.unescape() {
                        if let Some(run) = run_stack.last_mut() {
                            run.text.push_str(&t);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let qn = e.name();
                let ln = local_name(qn.as_ref());
                match ln {
                    b"t" => {
                        in_t_depth = in_t_depth.saturating_sub(1);
                    }
                    b"rPr" => {
                        in_rpr_depth = in_rpr_depth.saturating_sub(1);
                    }
                    b"pBdr" => {
                        in_pbdr = false;
                    }
                    b"pPr" => {
                        in_ppr_depth = in_ppr_depth.saturating_sub(1);
                    }
                    b"tblBorders" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_tbl_borders = false;
                        }
                    }
                    b"tblPr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_tblpr = false;
                        }
                    }
                    b"tcBorders" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_tc_borders = false;
                        }
                    }
                    b"tcPr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            t.in_tcpr = false;
                            t.in_tc_borders = false;
                        }
                    }
                    b"r" => {
                        if let Some(run) = run_stack.pop() {
                            if let Some(p) = p_stack.last_mut() {
                                p.runs.push(run);
                            }
                        }
                    }
                    b"p" => {
                        if let Some(finished_p) = p_stack.pop() {
                            if let Some(parent_p) = p_stack.last_mut() {
                                if !finished_p.is_empty() {
                                    if !parent_p.is_empty() {
                                        parent_p.runs.push(DocxRun {
                                            text: "\n".to_string(),
                                            ..Default::default()
                                        });
                                    }
                                    parent_p.runs.extend(finished_p.runs);
                                }
                            } else if let Some(t) = tbl_stack.last_mut() {
                                if t.in_cell {
                                    let p_plain = finished_p.plain();
                                    let p_html = finished_p.to_inner_html();
                                    if t.cur_cell.align.is_none() && finished_p.align.is_some() {
                                        t.cur_cell.align = finished_p.align.clone();
                                    }
                                    if !p_html.is_empty() {
                                        t.cur_cell.paras.push(p_html);
                                    }
                                    if !p_plain.trim().is_empty() {
                                        plain.push_str(p_plain.trim());
                                        plain.push('\t');
                                    }
                                }
                            } else {
                                if finished_p.page_break_before && has_emitted_content && !last_was_page_break {
                                    flush_list(&mut in_list, &mut html);
                                    html.push_str("<hr data-page-break=\"true\" />\n");
                                    last_was_page_break = true;
                                }
                                if finished_p.is_divider_rule && finished_p.plain().trim().is_empty() {
                                    flush_list(&mut in_list, &mut html);
                                    html.push_str("<hr />\n");
                                    has_emitted_content = true;
                                    last_was_page_break = false;
                                    continue;
                                }
                                let p_plain = finished_p.plain();
                                let p_html = finished_p.to_inner_html();
                                let style_attr = finished_p.block_style_attr();
                                if finished_p.is_list_item {
                                    let is_ord = finished_p.list_ordered;
                                    if in_list != Some(is_ord) {
                                        flush_list(&mut in_list, &mut html);
                                        html.push_str(if is_ord { "<ol>\n" } else { "<ul>\n" });
                                        in_list = Some(is_ord);
                                    }
                                    html.push_str(&format!("<li{style_attr}>{p_html}</li>\n"));
                                    has_emitted_content = true;
                                    last_was_page_break = false;
                                    if !p_plain.trim().is_empty() {
                                        plain.push_str(if is_ord { "1. " } else { "- " });
                                        plain.push_str(p_plain.trim());
                                        plain.push('\n');
                                    }
                                } else {
                                    flush_list(&mut in_list, &mut html);
                                    if let Some(lvl) = finished_p.heading_level {
                                        html.push_str(&format!(
                                            "<h{lvl}{style_attr}>{p_html}</h{lvl}>\n"
                                        ));
                                        has_emitted_content = true;
                                        last_was_page_break = false;
                                    } else if !p_html.is_empty() {
                                        html.push_str(&format!("<p{style_attr}>{p_html}</p>\n"));
                                        has_emitted_content = true;
                                        last_was_page_break = false;
                                    }
                                    if !p_plain.trim().is_empty() {
                                        plain.push_str(p_plain.trim());
                                        plain.push('\n');
                                    }
                                }
                                if finished_p.page_break_after && has_emitted_content && !last_was_page_break {
                                    flush_list(&mut in_list, &mut html);
                                    html.push_str("<hr data-page-break=\"true\" />\n");
                                    last_was_page_break = true;
                                }
                            }
                        }
                    }
                    b"tc" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            if t.in_cell {
                                let finished_cell = std::mem::take(&mut t.cur_cell);
                                t.cur_row.push(finished_cell);
                                t.in_cell = false;
                                t.in_tcpr = false;
                                t.in_tc_borders = false;
                            }
                        }
                    }
                    b"tr" => {
                        if let Some(t) = tbl_stack.last_mut() {
                            let row = std::mem::take(&mut t.cur_row);
                            if !row.is_empty() {
                                t.rows.push(row);
                                plain.push('\n');
                            }
                        }
                    }
                    b"tbl" => {
                        if let Some(t) = tbl_stack.pop() {
                            if !t.rows.is_empty() {
                                let table_html = render_table_html(t);
                                if let Some(parent_t) = tbl_stack.last_mut() {
                                    if parent_t.in_cell {
                                        parent_t.cur_cell.paras.push(table_html);
                                    }
                                } else {
                                    html.push_str(&table_html);
                                    has_emitted_content = true;
                                    last_was_page_break = false;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML parse error in DOCX: {e}")),
            _ => {}
        }
        buf.clear();
    }

    flush_list(&mut in_list, &mut html);
    if html.trim().is_empty() {
        html = "<p></p>".to_string();
    }
    Ok((html, plain.trim().to_string(), page_meta))
}

fn map_heading_style(style: &str) -> Option<u8> {
    let s = style.trim().to_lowercase();
    match s.as_str() {
        "title" | "heading1" | "heading 1" | "h1" | "titulo1" | "ttulo1" => Some(1),
        "subtitle" | "heading2" | "heading 2" | "h2" | "titulo2" | "ttulo2" => Some(2),
        "heading3" | "heading 3" | "h3" | "titulo3" | "ttulo3" => Some(3),
        "heading4" | "heading 4" | "h4" => Some(4),
        "heading5" | "heading 5" | "h5" => Some(5),
        "heading6" | "heading 6" | "h6" => Some(6),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// DOCX writer (HTML -> full-fidelity valid OOXML .docx)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct RunStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    sup: bool,
    sub: bool,
    color: Option<String>,
    bg_color: Option<String>,
    font_size_pt: Option<f32>,
    font_family: Option<String>,
}

struct StyleFrame {
    tag: String,
    style: RunStyle,
}

#[derive(Default, Clone)]
struct DocxCell {
    runs: Vec<DocxRun>,
    inner_html: Option<String>,
    bg_color: Option<String>,
    colspan: usize,
    rowspan: usize,
    align: Option<String>,
    is_header: bool,
}

#[derive(Default, Clone)]
struct DocxTableData {
    rows: Vec<Vec<DocxCell>>,
    col_widths_pct: Vec<f32>,
    border_style: String, // "none" | "horizontal" | "grid"
    border_color: String, // uppercase RRGGBB
}

enum DocxBlock {
    Paragraph {
        style: Option<&'static str>,
        ordered: Option<bool>,
        align: Option<String>,
        bg_color: Option<String>,
        margin_left_pt: Option<f32>,
        margin_top_pt: Option<f32>,
        margin_bottom_pt: Option<f32>,
        line_height: Option<f32>,
        is_divider: bool,
        runs: Vec<DocxRun>,
    },
    Table(DocxTableData),
    Callout {
        bg_color: Option<String>,
        border_color: Option<String>,
        border_width_pt: f32,
        inner_html: String,
    },
    PageBreak,
}

struct EmbeddedImage {
    rid: String,
    ext: &'static str,
    mime: &'static str,
    zip_path: String,
    rel_target: String,
    bytes: Vec<u8>,
}

fn parse_html_to_docx_blocks(html: &str) -> Vec<DocxBlock> {
    let mut blocks: Vec<DocxBlock> = Vec::new();
    let mut cur_runs: Vec<DocxRun> = Vec::new();
    let mut cur_style: Option<&'static str> = None;
    let mut cur_ordered: Option<bool> = None;
    let mut cur_align: Option<String> = None;
    let mut cur_bg_color: Option<String> = None;
    let mut cur_ml: Option<f32> = None;
    let mut cur_mt: Option<f32> = None;
    let mut cur_mb: Option<f32> = None;
    let mut cur_lh: Option<f32> = None;
    let mut list_stack: Vec<bool> = Vec::new();

    let mut style_stack: Vec<StyleFrame> = vec![StyleFrame {
        tag: "__root__".to_string(),
        style: RunStyle::default(),
    }];

    let mut in_table = false;
    let mut cur_table = DocxTableData::default();
    let mut cur_row: Vec<DocxCell> = Vec::new();
    let mut in_cell = false;
    let mut cur_cell = DocxCell::default();

    // Callout capture state (<div data-callout="true" ...>...</div>)
    let mut in_callout = false;
    let mut callout_depth = 0usize;
    let mut callout_bg: Option<String> = None;
    let mut callout_bc: Option<String> = None;
    let mut callout_bw: f32 = 1.0;
    let mut callout_inner = String::new();
    let mut capture_cell_inner = false;
    let mut cell_inner_buf = String::new();

    let current_style = |stack: &[StyleFrame]| -> RunStyle {
        stack.last().map(|f| f.style.clone()).unwrap_or_default()
    };

    let push_style_frame = |stack: &mut Vec<StyleFrame>, tag: &str, new_style: RunStyle| {
        stack.push(StyleFrame {
            tag: tag.to_string(),
            style: new_style,
        });
    };

    let pop_style_frame = |stack: &mut Vec<StyleFrame>, tag: &str| {
        if let Some(pos) = stack.iter().rposition(|f| f.tag == tag && f.tag != "__root__") {
            stack.remove(pos);
        }
    };

    let flush_para = |blocks: &mut Vec<DocxBlock>,
                      runs: &mut Vec<DocxRun>,
                      style: &mut Option<&'static str>,
                      ordered: &mut Option<bool>,
                      align: &mut Option<String>,
                      bg_color: &mut Option<String>,
                      ml: &mut Option<f32>,
                      mt: &mut Option<f32>,
                      mb: &mut Option<f32>,
                      lh: &mut Option<f32>| {
        if !runs.is_empty() || style.is_some() || ordered.is_some() {
            blocks.push(DocxBlock::Paragraph {
                style: style.take(),
                ordered: ordered.take(),
                align: align.take(),
                bg_color: bg_color.take(),
                margin_left_pt: ml.take(),
                margin_top_pt: mt.take(),
                margin_bottom_pt: mb.take(),
                line_height: lh.take(),
                is_divider: false,
                runs: std::mem::take(runs),
            });
        } else {
            *align = None;
            *bg_color = None;
            *ml = None;
            *mt = None;
            *mb = None;
            *lh = None;
        }
    };

    let push_text = |txt: &str,
                     in_cell: bool,
                     cell_runs: &mut Vec<DocxRun>,
                     cur_runs: &mut Vec<DocxRun>,
                     st: &RunStyle| {
        if txt.is_empty() {
            return;
        }
        let target = if in_cell { cell_runs } else { cur_runs };
        target.push(DocxRun {
            text: txt.to_string(),
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            strike: st.strike,
            sup: st.sup,
            sub: st.sub,
            color: st.color.clone(),
            bg_color: st.bg_color.clone(),
            font_size_pt: st.font_size_pt,
            font_family: st.font_family.clone(),
            image_data_url: None,
            image_w_pt: None,
            image_h_pt: None,
        });
    };

    let apply_inline_to_run_style = |mut st: RunStyle, inline: &InlineStyle, apply_bg: bool| {
        if let Some(ref c) = inline.color {
            st.color = Some(c.clone());
        }
        if apply_bg {
            if let Some(ref bg) = inline.bg_color {
                st.bg_color = Some(bg.clone());
            }
        }
        if let Some(sz) = inline.font_size_pt {
            st.font_size_pt = Some(sz);
        }
        if let Some(ref ff) = inline.font_family {
            st.font_family = Some(ff.clone());
        }
        if let Some(b) = inline.bold {
            st.bold = b;
        }
        if let Some(i) = inline.italic {
            st.italic = i;
        }
        st
    };

    let token_re = Regex::new(r"(?s)<(/?)([a-zA-Z0-9]+)((?:\s+[^>]*)?)(/?)>|([^<]+)").unwrap();
    for cap in token_re.captures_iter(html) {
        let raw_match = cap.get(0).map(|m| m.as_str()).unwrap_or("");
        if in_callout {
            if let Some(tag_m) = cap.get(2) {
                let tn = tag_m.as_str().to_lowercase();
                let is_c = cap.get(1).map(|m| m.as_str() == "/").unwrap_or(false);
                let is_sc = cap.get(4).map(|m| m.as_str() == "/").unwrap_or(false);
                if tn == "div" && !is_sc {
                    if is_c {
                        callout_depth = callout_depth.saturating_sub(1);
                        if callout_depth == 0 {
                            blocks.push(DocxBlock::Callout {
                                bg_color: callout_bg.take(),
                                border_color: callout_bc.take(),
                                border_width_pt: callout_bw,
                                inner_html: std::mem::take(&mut callout_inner),
                            });
                            in_callout = false;
                            continue;
                        }
                    } else {
                        callout_depth += 1;
                    }
                }
            }
            callout_inner.push_str(raw_match);
            continue;
        }

        // Capture full raw inner HTML for multi-block table cells (e.g. 2-column layout sidebars!)
        if capture_cell_inner {
            let is_end_cell = cap.get(1).map(|m| m.as_str() == "/").unwrap_or(false)
                && cap
                    .get(2)
                    .map(|m| {
                        let t = m.as_str().to_lowercase();
                        t == "td" || t == "th"
                    })
                    .unwrap_or(false);
            if is_end_cell {
                cur_cell.inner_html = Some(std::mem::take(&mut cell_inner_buf));
                capture_cell_inner = false;
                cur_row.push(std::mem::take(&mut cur_cell));
                in_cell = false;
                continue;
            }
            cell_inner_buf.push_str(raw_match);
            continue;
        }

        if let Some(txt_m) = cap.get(5) {
            let decoded = unescape_html(txt_m.as_str());
            if decoded.trim().is_empty() && !in_cell && cur_runs.is_empty() {
                continue;
            }
            let st = current_style(&style_stack);
            push_text(&decoded, in_cell, &mut cur_cell.runs, &mut cur_runs, &st);
            continue;
        }

        let is_close = cap.get(1).map(|m| m.as_str() == "/").unwrap_or(false);
        let tag = cap.get(2).map(|m| m.as_str().to_lowercase()).unwrap_or_default();
        let attrs = cap.get(3).map(|m| m.as_str()).unwrap_or("");
        let is_self_closing = cap.get(4).map(|m| m.as_str() == "/").unwrap_or(false);

        match (is_close, tag.as_str()) {
            (false, "hr") => {
                if !in_cell {
                    flush_para(
                        &mut blocks,
                        &mut cur_runs,
                        &mut cur_style,
                        &mut cur_ordered,
                        &mut cur_align,
                        &mut cur_bg_color,
                        &mut cur_ml,
                        &mut cur_mt,
                        &mut cur_mb,
                        &mut cur_lh,
                    );
                    if extract_html_attr(attrs, "data-page-break")
                        .map(|v| v == "true")
                        .unwrap_or(false)
                    {
                        blocks.push(DocxBlock::PageBreak);
                    } else {
                        blocks.push(DocxBlock::Paragraph {
                            style: None,
                            ordered: None,
                            align: None,
                            bg_color: None,
                            margin_left_pt: None,
                            margin_top_pt: Some(6.0),
                            margin_bottom_pt: Some(6.0),
                            line_height: None,
                            is_divider: true,
                            runs: Vec::new(),
                        });
                    }
                }
            }
            (false, "img") => {
                if let Some(src) = extract_html_attr(attrs, "src") {
                    if src.trim().starts_with("data:image/") {
                        let wpt = extract_html_attr(attrs, "data-pdf-w-pt")
                            .and_then(|v| v.parse::<f32>().ok())
                            .or_else(|| {
                                parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default()).width_pt
                            });
                        let hpt = extract_html_attr(attrs, "data-pdf-h-pt")
                            .and_then(|v| v.parse::<f32>().ok());
                        let target = if in_cell { &mut cur_cell.runs } else { &mut cur_runs };
                        target.push(DocxRun {
                            image_data_url: Some(src),
                            image_w_pt: wpt,
                            image_h_pt: hpt,
                            ..Default::default()
                        });
                    }
                }
            }
            (false, "div") if !in_cell && extract_html_attr(attrs, "data-callout").map(|v| v == "true").unwrap_or(false) => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                in_callout = true;
                callout_depth = 1;
                callout_bg = inline.bg_color;
                callout_bc = inline.border_color;
                callout_bw = inline.border_width_pt.unwrap_or(1.0);
                callout_inner.clear();
            }
            (false, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                if in_cell {
                    if !cur_cell.runs.is_empty() {
                        let st = current_style(&style_stack);
                        push_text("\n", true, &mut cur_cell.runs, &mut cur_runs, &st);
                    }
                    let mut st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                    st.bold = true;
                    if let Some(ref al) = inline.text_align {
                        cur_cell.align = Some(al.clone());
                    }
                    if let Some(ref bg) = inline.bg_color {
                        cur_cell.bg_color = Some(bg.clone());
                    }
                    push_style_frame(&mut style_stack, &tag, st);
                } else {
                    flush_para(
                        &mut blocks,
                        &mut cur_runs,
                        &mut cur_style,
                        &mut cur_ordered,
                        &mut cur_align,
                        &mut cur_bg_color,
                        &mut cur_ml,
                        &mut cur_mt,
                        &mut cur_mb,
                        &mut cur_lh,
                    );
                    cur_style = Some(match tag.as_str() {
                        "h1" => "Heading1",
                        "h2" => "Heading2",
                        _ => "Heading3",
                    });
                    cur_align = inline.text_align.clone();
                    cur_bg_color = inline.bg_color.clone();
                    cur_ml = inline.margin_left_pt;
                    cur_mt = inline.margin_top_pt;
                    cur_mb = inline.margin_bottom_pt;
                    cur_lh = inline.line_height;
                    let st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                    push_style_frame(&mut style_stack, &tag, st);
                }
            }
            (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                pop_style_frame(&mut style_stack, &tag);
                if !in_cell {
                    flush_para(
                        &mut blocks,
                        &mut cur_runs,
                        &mut cur_style,
                        &mut cur_ordered,
                        &mut cur_align,
                        &mut cur_bg_color,
                        &mut cur_ml,
                        &mut cur_mt,
                        &mut cur_mb,
                        &mut cur_lh,
                    );
                }
            }
            (false, "p" | "div") => {
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                if in_cell {
                    if !cur_cell.runs.is_empty() && tag == "p" {
                        let st = current_style(&style_stack);
                        push_text("\n", true, &mut cur_cell.runs, &mut cur_runs, &st);
                    }
                    let st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                    if let Some(ref al) = inline.text_align {
                        cur_cell.align = Some(al.clone());
                    }
                    if let Some(ref bg) = inline.bg_color {
                        cur_cell.bg_color = Some(bg.clone());
                    }
                    push_style_frame(&mut style_stack, &tag, st);
                } else {
                    flush_para(
                        &mut blocks,
                        &mut cur_runs,
                        &mut cur_style,
                        &mut cur_ordered,
                        &mut cur_align,
                        &mut cur_bg_color,
                        &mut cur_ml,
                        &mut cur_mt,
                        &mut cur_mb,
                        &mut cur_lh,
                    );
                    cur_align = inline.text_align.clone();
                    cur_bg_color = inline.bg_color.clone();
                    cur_ml = inline.margin_left_pt;
                    cur_mt = inline.margin_top_pt;
                    cur_mb = inline.margin_bottom_pt;
                    cur_lh = inline.line_height;
                    let st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                    push_style_frame(&mut style_stack, &tag, st);
                }
            }
            (true, "p" | "div") => {
                pop_style_frame(&mut style_stack, &tag);
                if !in_cell {
                    flush_para(
                        &mut blocks,
                        &mut cur_runs,
                        &mut cur_style,
                        &mut cur_ordered,
                        &mut cur_align,
                        &mut cur_bg_color,
                        &mut cur_ml,
                        &mut cur_mt,
                        &mut cur_mb,
                        &mut cur_lh,
                    );
                }
            }
            (false, "ul") => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                list_stack.push(false);
            }
            (false, "ol") => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                list_stack.push(true);
            }
            (true, "ul" | "ol") => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                list_stack.pop();
            }
            (false, "li") => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                cur_ordered = Some(*list_stack.last().unwrap_or(&false));
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                cur_align = inline.text_align.clone();
                cur_bg_color = inline.bg_color.clone();
                let st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "li") => {
                pop_style_frame(&mut style_stack, &tag);
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
            }
            (false, "table") => {
                flush_para(
                    &mut blocks,
                    &mut cur_runs,
                    &mut cur_style,
                    &mut cur_ordered,
                    &mut cur_align,
                    &mut cur_bg_color,
                    &mut cur_ml,
                    &mut cur_mt,
                    &mut cur_mb,
                    &mut cur_lh,
                );
                in_table = true;
                let border_style = extract_html_attr(attrs, "data-border-style")
                    .map(|v| v.to_lowercase())
                    .unwrap_or_else(|| "grid".to_string());
                let border_color = extract_html_attr(attrs, "data-border-color")
                    .and_then(|v| normalize_css_color_hex(&v))
                    .unwrap_or_else(|| "CBD5E1".to_string());
                cur_table = DocxTableData {
                    rows: Vec::new(),
                    col_widths_pct: Vec::new(),
                    border_style,
                    border_color,
                };
            }
            (false, "col") if in_table => {
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                if let Some(wp) = inline.width_pct {
                    cur_table.col_widths_pct.push(wp);
                }
            }
            (true, "table") if in_table => {
                if !cur_table.rows.is_empty() {
                    blocks.push(DocxBlock::Table(std::mem::take(&mut cur_table)));
                }
                in_table = false;
            }
            (false, "tr") if in_table => {
                cur_row.clear();
            }
            (true, "tr") if in_table => {
                if !cur_row.is_empty() {
                    cur_table.rows.push(std::mem::take(&mut cur_row));
                }
            }
            (false, "td" | "th") if in_table => {
                in_cell = true;
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                let colspan = extract_html_attr(attrs, "colspan")
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(1);
                let rowspan = extract_html_attr(attrs, "rowspan")
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(1);
                cur_cell = DocxCell {
                    runs: Vec::new(),
                    inner_html: None,
                    bg_color: inline.bg_color.clone(),
                    colspan,
                    rowspan,
                    align: inline.text_align.clone(),
                    is_header: tag == "th",
                };
                if cur_table.border_style == "none" {
                    // Preserve each heading/paragraph/list as a real separate <w:p> inside borderless layout columns
                    capture_cell_inner = true;
                    cell_inner_buf.clear();
                    continue;
                }
                let mut st = apply_inline_to_run_style(current_style(&style_stack), &inline, false);
                if tag == "th" {
                    st.bold = true;
                }
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "td" | "th") if in_table => {
                pop_style_frame(&mut style_stack, &tag);
                cur_row.push(std::mem::take(&mut cur_cell));
                in_cell = false;
            }
            (false, "span" | "font") if !is_self_closing => {
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                let mut st = apply_inline_to_run_style(current_style(&style_stack), &inline, true);
                if tag == "font" {
                    if let Some(c) = extract_html_attr(attrs, "color").and_then(|v| normalize_css_color_hex(&v)) {
                        st.color = Some(c);
                    }
                    if let Some(f) = extract_html_attr(attrs, "face").and_then(|v| clean_css_font_family(&v)) {
                        st.font_family = Some(f);
                    }
                }
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "span" | "font") => pop_style_frame(&mut style_stack, &tag),
            (false, "mark") if !is_self_closing => {
                let inline = parse_inline_style(&extract_html_attr(attrs, "style").unwrap_or_default());
                let mut st = apply_inline_to_run_style(current_style(&style_stack), &inline, true);
                if st.bg_color.is_none() {
                    if let Some(dc) = extract_html_attr(attrs, "data-color")
                        .and_then(|v| normalize_css_color_hex(&v))
                    {
                        st.bg_color = Some(dc);
                    }
                }
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "mark") => pop_style_frame(&mut style_stack, &tag),
            (false, "strong" | "b") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.bold = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "strong" | "b") => pop_style_frame(&mut style_stack, &tag),
            (false, "em" | "i") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.italic = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "em" | "i") => pop_style_frame(&mut style_stack, &tag),
            (false, "u") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.underline = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "u") => pop_style_frame(&mut style_stack, &tag),
            (false, "s" | "del" | "strike") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.strike = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "s" | "del" | "strike") => pop_style_frame(&mut style_stack, &tag),
            (false, "sup") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.sup = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "sup") => pop_style_frame(&mut style_stack, &tag),
            (false, "sub") if !is_self_closing => {
                let mut st = current_style(&style_stack);
                st.sub = true;
                push_style_frame(&mut style_stack, &tag, st);
            }
            (true, "sub") => pop_style_frame(&mut style_stack, &tag),
            (false, "br") => {
                let st = current_style(&style_stack);
                push_text("\n", in_cell, &mut cur_cell.runs, &mut cur_runs, &st);
            }
            _ => {}
        }
    }

    flush_para(
        &mut blocks,
        &mut cur_runs,
        &mut cur_style,
        &mut cur_ordered,
        &mut cur_align,
        &mut cur_bg_color,
        &mut cur_ml,
        &mut cur_mt,
        &mut cur_mb,
        &mut cur_lh,
    );
    if blocks.is_empty() {
        blocks.push(DocxBlock::Paragraph {
            style: None,
            ordered: None,
            align: None,
            bg_color: None,
            margin_left_pt: None,
            margin_top_pt: None,
            margin_bottom_pt: None,
            line_height: None,
            is_divider: false,
            runs: Vec::new(),
        });
    }
    blocks
}

fn register_embedded_image(
    data_url: &str,
    pdf_w_pt: Option<f32>,
    pdf_h_pt: Option<f32>,
    max_content_w_pt: f32,
    images: &mut Vec<EmbeddedImage>,
    next_rid: &mut usize,
) -> Option<(String, usize, &'static str, u64, u64)> {
    let (ext, mime, bytes) = parse_data_image_url(data_url)?;
    const EMU_PER_PT: f64 = 12700.0;
    const EMU_PER_PX_96DPI: f64 = 9525.0;
    let max_width_emu = (max_content_w_pt.max(72.0) as f64) * EMU_PER_PT;

    let (mut cx, mut cy) = if let Some(wpt) = pdf_w_pt.filter(|v| *v > 1.0) {
        let hpt = pdf_h_pt.filter(|v| *v > 1.0).unwrap_or_else(|| {
            match image::load_from_memory(&bytes) {
                Ok(img) if img.width() > 0 => wpt * (img.height() as f32 / img.width() as f32),
                _ => wpt * 0.625,
            }
        });
        ((wpt as f64) * EMU_PER_PT, (hpt as f64) * EMU_PER_PT)
    } else {
        let (w_px, h_px) = match image::load_from_memory(&bytes) {
            Ok(img) => (img.width().max(1) as f64, img.height().max(1) as f64),
            Err(_) => (320.0, 200.0),
        };
        (w_px * EMU_PER_PX_96DPI, h_px * EMU_PER_PX_96DPI)
    };
    if cx > max_width_emu {
        let scale = max_width_emu / cx;
        cx = max_width_emu;
        cy *= scale;
    }
    let cx_emu = cx.round().max(1.0) as u64;
    let cy_emu = cy.round().max(1.0) as u64;

    let img_idx = images.len() + 1;
    let rid = format!("rId{}", *next_rid);
    *next_rid += 1;
    let zip_path = format!("word/media/image{img_idx}.{ext}");
    let rel_target = format!("media/image{img_idx}.{ext}");
    images.push(EmbeddedImage {
        rid: rid.clone(),
        ext,
        mime,
        zip_path,
        rel_target,
        bytes,
    });
    Some((rid, img_idx, ext, cx_emu, cy_emu))
}

fn render_docx_runs(
    runs: &[DocxRun],
    max_content_w_pt: f32,
    images: &mut Vec<EmbeddedImage>,
    next_rid: &mut usize,
) -> String {
    let mut xml = String::new();
    for r in runs {
        if let Some(ref url) = r.image_data_url {
            if let Some((rid, doc_pr_id, ext, cx, cy)) = register_embedded_image(
                url,
                r.image_w_pt,
                r.image_h_pt,
                max_content_w_pt,
                images,
                next_rid,
            ) {
                xml.push_str(&format!(
                    r#"<w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{cx}" cy="{cy}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:docPr id="{doc_pr_id}" name="Picture {doc_pr_id}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{doc_pr_id}" name="image{doc_pr_id}.{ext}"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"#
                ));
            }
        }
        if r.text.is_empty() {
            continue;
        }
        let mut rpr = String::new();
        if let Some(ref ff) = r.font_family {
            let eff = escape_xml(ff);
            rpr.push_str(&format!(
                r#"<w:rFonts w:ascii="{eff}" w:hAnsi="{eff}" w:cs="{eff}"/>"#
            ));
        }
        if r.bold {
            rpr.push_str("<w:b/>");
        }
        if r.italic {
            rpr.push_str("<w:i/>");
        }
        if r.underline {
            rpr.push_str(r#"<w:u w:val="single"/>"#);
        }
        if r.strike {
            rpr.push_str("<w:strike/>");
        }
        if r.sup {
            rpr.push_str(r#"<w:vertAlign w:val="superscript"/>"#);
        } else if r.sub {
            rpr.push_str(r#"<w:vertAlign w:val="subscript"/>"#);
        }
        if let Some(ref c) = r.color {
            rpr.push_str(&format!(r#"<w:color w:val="{c}"/>"#));
        }
        if let Some(sz) = r.font_size_pt {
            let halfpts = (sz.clamp(6.0, 144.0) * 2.0).round() as u32;
            rpr.push_str(&format!(
                r#"<w:sz w:val="{halfpts}"/><w:szCs w:val="{halfpts}"/>"#
            ));
        }
        if let Some(ref bg) = r.bg_color {
            rpr.push_str(&format!(
                r#"<w:shd w:val="clear" w:color="auto" w:fill="{bg}"/>"#
            ));
        }
        let rpr_xml = if rpr.is_empty() {
            String::new()
        } else {
            format!("<w:rPr>{rpr}</w:rPr>")
        };
        let parts: Vec<&str> = r.text.split('\n').collect();
        xml.push_str("<w:r>");
        xml.push_str(&rpr_xml);
        for (pi, part) in parts.iter().enumerate() {
            if pi > 0 {
                xml.push_str("<w:br/>");
            }
            if !part.is_empty() {
                xml.push_str(&format!(
                    r#"<w:t xml:space="preserve">{}</w:t>"#,
                    escape_xml(part)
                ));
            }
        }
        xml.push_str("</w:r>");
    }
    xml
}

fn jc_xml_val(align: &str) -> Option<&'static str> {
    match align {
        "center" => Some("center"),
        "right" => Some("right"),
        "justify" => Some("both"),
        "left" => Some("left"),
        _ => None,
    }
}

fn render_docx_blocks(
    blocks: Vec<DocxBlock>,
    content_w_pt: f32,
    images: &mut Vec<EmbeddedImage>,
    next_rid: &mut usize,
) -> String {
    let mut body_xml = String::new();
    let content_w_twips = (content_w_pt * 20.0).round().max(1440.0) as u32;

    for block in blocks {
        match block {
            DocxBlock::PageBreak => {
                body_xml.push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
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
                runs,
            } => {
                body_xml.push_str("<w:p>");
                let mut ppr = String::new();
                if let Some(st) = style {
                    ppr.push_str(&format!(r#"<w:pStyle w:val="{st}"/>"#));
                }
                if let Some(is_ord) = ordered {
                    let num_id = if is_ord { 2 } else { 1 };
                    ppr.push_str(&format!(
                        r#"<w:numPr><w:ilvl w:val="0"/><w:numId w:val="{num_id}"/></w:numPr>"#
                    ));
                }
                if let Some(ref al) = align {
                    if let Some(jc) = jc_xml_val(al) {
                        ppr.push_str(&format!(r#"<w:jc w:val="{jc}"/>"#));
                    }
                }
                if let Some(ml) = margin_left_pt {
                    if ml >= 1.0 {
                        ppr.push_str(&format!(r#"<w:ind w:left="{}"/>"#, (ml * 20.0).round() as u32));
                    }
                }
                let mut spacing_attrs = String::new();
                if let Some(mt) = margin_top_pt {
                    spacing_attrs.push_str(&format!(r#" w:before="{}""#, (mt * 20.0).round() as u32));
                }
                if let Some(mb) = margin_bottom_pt {
                    spacing_attrs.push_str(&format!(r#" w:after="{}""#, (mb * 20.0).round() as u32));
                } else {
                    spacing_attrs.push_str(r#" w:after="80""#);
                }
                if let Some(lh) = line_height {
                    spacing_attrs.push_str(&format!(
                        r#" w:line="{}" w:lineRule="auto""#,
                        (lh * 240.0).round() as u32
                    ));
                }
                ppr.push_str(&format!("<w:spacing{spacing_attrs}/>"));
                if is_divider {
                    ppr.push_str(
                        r#"<w:pBdr><w:bottom w:val="single" w:sz="6" w:space="1" w:color="CBD5E1"/></w:pBdr>"#,
                    );
                }
                if let Some(ref bg) = bg_color {
                    ppr.push_str(&format!(
                        r#"<w:shd w:val="clear" w:color="auto" w:fill="{bg}"/>"#
                    ));
                }
                body_xml.push_str(&format!("<w:pPr>{ppr}</w:pPr>"));
                body_xml.push_str(&render_docx_runs(&runs, content_w_pt, images, next_rid));
                body_xml.push_str("</w:p>");
            }
            DocxBlock::Callout {
                bg_color,
                border_color,
                border_width_pt,
                inner_html,
            } => {
                let shd = bg_color
                    .as_deref()
                    .map(|c| format!(r#"<w:shd w:val="clear" w:color="auto" w:fill="{c}"/>"#))
                    .unwrap_or_default();
                let borders = if let Some(ref bc) = border_color {
                    let sz = (border_width_pt * 8.0).round().clamp(6.0, 24.0) as u32;
                    format!(
                        r#"<w:tcBorders><w:top w:val="single" w:sz="{sz}" w:color="{bc}"/><w:left w:val="single" w:sz="{sz}" w:color="{bc}"/><w:bottom w:val="single" w:sz="{sz}" w:color="{bc}"/><w:right w:val="single" w:sz="{sz}" w:color="{bc}"/></w:tcBorders>"#
                    )
                } else {
                    r#"<w:tcBorders><w:top w:val="none"/><w:left w:val="none"/><w:bottom w:val="none"/><w:right w:val="none"/></w:tcBorders>"#
                        .to_string()
                };
                let inner_blocks = parse_html_to_docx_blocks(&inner_html);
                let inner_xml = render_docx_blocks(
                    inner_blocks,
                    (content_w_pt - 24.0).max(72.0),
                    images,
                    next_rid,
                );
                let tbl_bdr = if let Some(ref bc) = border_color {
                    let sz = (border_width_pt * 8.0).round().clamp(6.0, 24.0) as u32;
                    format!(
                        r#"<w:tblBorders><w:top w:val="single" w:sz="{sz}" w:color="{bc}"/><w:left w:val="single" w:sz="{sz}" w:color="{bc}"/><w:bottom w:val="single" w:sz="{sz}" w:color="{bc}"/><w:right w:val="single" w:sz="{sz}" w:color="{bc}"/><w:insideH w:val="none"/><w:insideV w:val="none"/></w:tblBorders>"#
                    )
                } else {
                    r#"<w:tblBorders><w:top w:val="none"/><w:left w:val="none"/><w:bottom w:val="none"/><w:right w:val="none"/><w:insideH w:val="none"/><w:insideV w:val="none"/></w:tblBorders>"#.to_string()
                };
                body_xml.push_str(&format!(
                    r#"<w:tbl><w:tblPr><w:tblW w:w="{content_w_twips}" w:type="dxa"/>{tbl_bdr}<w:tblCellMar><w:top w:w="70" w:type="dxa"/><w:left w:w="160" w:type="dxa"/><w:bottom w:w="70" w:type="dxa"/><w:right w:w="160" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid><w:gridCol w:w="{content_w_twips}"/></w:tblGrid><w:tr><w:tc><w:tcPr><w:tcW w:w="{content_w_twips}" w:type="dxa"/>{borders}{shd}</w:tcPr>{inner_xml}</w:tc></w:tr></w:tbl><w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="60" w:lineRule="exact"/></w:pPr></w:p>"#
                ));
            }
            DocxBlock::Table(tbl) => {
                // Determine total column count from col_widths_pct or widest row
                let ncols = tbl
                    .col_widths_pct
                    .len()
                    .max(
                        tbl.rows
                            .iter()
                            .map(|r| r.iter().map(|c| c.colspan.max(1)).sum::<usize>())
                            .max()
                            .unwrap_or(1),
                    )
                    .max(1);
                let grid_twips: Vec<u32> = if tbl.col_widths_pct.len() == ncols {
                    let sum: f32 = tbl.col_widths_pct.iter().sum::<f32>().max(1.0);
                    tbl.col_widths_pct
                        .iter()
                        .map(|wp| (((*wp / sum) * content_w_twips as f32).round().max(240.0)) as u32)
                        .collect()
                } else {
                    vec![(content_w_twips / ncols as u32).max(240); ncols]
                };

                let tbl_grid_xml: String = grid_twips
                    .iter()
                    .map(|w| format!(r#"<w:gridCol w:w="{w}"/>"#))
                    .collect();

                let bc = &tbl.border_color;
                let borders_xml = match tbl.border_style.as_str() {
                    "none" => {
                        r#"<w:top w:val="none"/><w:left w:val="none"/><w:bottom w:val="none"/><w:right w:val="none"/><w:insideH w:val="none"/><w:insideV w:val="none"/>"#.to_string()
                    }
                    "horizontal" => {
                        format!(
                            r#"<w:top w:val="single" w:sz="6" w:color="{bc}"/><w:left w:val="none"/><w:bottom w:val="single" w:sz="6" w:color="{bc}"/><w:right w:val="none"/><w:insideH w:val="single" w:sz="6" w:color="{bc}"/><w:insideV w:val="none"/>"#
                        )
                    }
                    _ => {
                        format!(
                            r#"<w:top w:val="single" w:sz="6" w:color="{bc}"/><w:left w:val="single" w:sz="6" w:color="{bc}"/><w:bottom w:val="single" w:sz="6" w:color="{bc}"/><w:right w:val="single" w:sz="6" w:color="{bc}"/><w:insideH w:val="single" w:sz="6" w:color="{bc}"/><w:insideV w:val="single" w:sz="6" w:color="{bc}"/>"#
                        )
                    }
                };

                body_xml.push_str(&format!(
                    r#"<w:tbl><w:tblPr><w:tblW w:w="{content_w_twips}" w:type="dxa"/><w:tblLayout w:type="fixed"/><w:tblBorders>{borders_xml}</w:tblBorders><w:tblCellMar><w:top w:w="70" w:type="dxa"/><w:left w:w="100" w:type="dxa"/><w:bottom w:w="70" w:type="dxa"/><w:right w:w="100" w:type="dxa"/></w:tblCellMar></w:tblPr><w:tblGrid>{tbl_grid_xml}</w:tblGrid>"#
                ));

                // Track active rowspans so continuation <w:vMerge/> cells are emitted cleanly
                let mut active_vmerge: Vec<usize> = vec![0; ncols];

                for (ri, row) in tbl.rows.into_iter().enumerate() {
                    let is_header_row = ri == 0 && row.iter().any(|c| c.is_header);
                    body_xml.push_str("<w:tr>");
                    if is_header_row {
                        body_xml.push_str("<w:trPr><w:tblHeader/></w:trPr>");
                    }
                    let mut c_idx = 0usize;
                    let mut cell_iter = row.into_iter();
                    while c_idx < ncols {
                        if active_vmerge[c_idx] > 0 {
                            let cw = grid_twips.get(c_idx).copied().unwrap_or(1000);
                            body_xml.push_str(&format!(
                                r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/><w:vMerge/></w:tcPr><w:p/></w:tc>"#
                            ));
                            active_vmerge[c_idx] -= 1;
                            c_idx += 1;
                            continue;
                        }
                        let Some(cell) = cell_iter.next() else {
                            let cw = grid_twips.get(c_idx).copied().unwrap_or(1000);
                            body_xml.push_str(&format!(
                                r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/></w:tcPr><w:p/></w:tc>"#
                            ));
                            c_idx += 1;
                            continue;
                        };
                        let cs = cell.colspan.max(1).min(ncols - c_idx);
                        let rs = cell.rowspan.max(1);
                        let cw: u32 = grid_twips.iter().skip(c_idx).take(cs).sum();
                        let mut tcpr = format!(r#"<w:tcW w:w="{cw}" w:type="dxa"/>"#);
                        if cs > 1 {
                            tcpr.push_str(&format!(r#"<w:gridSpan w:val="{cs}"/>"#));
                        }
                        if rs > 1 {
                            tcpr.push_str(r#"<w:vMerge w:val="restart"/>"#);
                            for k in c_idx..(c_idx + cs) {
                                active_vmerge[k] = rs - 1;
                            }
                        }
                        if tbl.border_style == "grid" {
                            tcpr.push_str(&format!(
                                r#"<w:tcBorders><w:top w:val="single" w:sz="6" w:color="{bc}"/><w:left w:val="single" w:sz="6" w:color="{bc}"/><w:bottom w:val="single" w:sz="6" w:color="{bc}"/><w:right w:val="single" w:sz="6" w:color="{bc}"/></w:tcBorders>"#
                            ));
                        } else if tbl.border_style == "horizontal" {
                            tcpr.push_str(&format!(
                                r#"<w:tcBorders><w:top w:val="single" w:sz="6" w:color="{bc}"/><w:left w:val="none"/><w:bottom w:val="single" w:sz="6" w:color="{bc}"/><w:right w:val="none"/></w:tcBorders>"#
                            ));
                        }
                        if let Some(ref bg) = cell.bg_color {
                            tcpr.push_str(&format!(
                                r#"<w:shd w:val="clear" w:color="auto" w:fill="{bg}"/>"#
                            ));
                        }
                        let cell_w_pt = (cw as f32 / 20.0).max(24.0);
                        if let Some(ref inner_html) = cell.inner_html {
                            let inner_blocks = parse_html_to_docx_blocks(inner_html);
                            let inner_xml = render_docx_blocks(
                                inner_blocks,
                                (cell_w_pt - 16.0).max(24.0),
                                images,
                                next_rid,
                            );
                            body_xml.push_str(&format!("<w:tc><w:tcPr>{tcpr}</w:tcPr>{inner_xml}</w:tc>"));
                        } else {
                            body_xml.push_str(&format!("<w:tc><w:tcPr>{tcpr}</w:tcPr><w:p>"));
                            let mut ppr = String::from(r#"<w:spacing w:before="0" w:after="40"/>"#);
                            if let Some(ref al) = cell.align {
                                if let Some(jc) = jc_xml_val(al) {
                                    ppr.push_str(&format!(r#"<w:jc w:val="{jc}"/>"#));
                                }
                            }
                            body_xml.push_str(&format!("<w:pPr>{ppr}</w:pPr>"));
                            body_xml.push_str(&render_docx_runs(
                                &cell.runs,
                                cell_w_pt,
                                images,
                                next_rid,
                            ));
                            body_xml.push_str("</w:p></w:tc>");
                        }
                        c_idx += cs;
                    }
                    body_xml.push_str("</w:tr>");
                }
                body_xml.push_str("</w:tbl><w:p><w:pPr><w:spacing w:before=\"0\" w:after=\"80\"/></w:pPr></w:p>");
            }
        }
    }
    body_xml
}

fn build_docx_bytes(html: &str, page_meta: Option<&PageLayoutMeta>) -> Result<Vec<u8>, String> {
    let default_meta = PageLayoutMeta::default();
    let meta = page_meta.unwrap_or(&default_meta);
    let pg_w_twips = (meta.width_pt * 20.0).round().max(4000.0) as u32;
    let pg_h_twips = (meta.height_pt * 20.0).round().max(4000.0) as u32;
    let m_top = (meta.margin_top_pt * 20.0).round().clamp(360.0, 2880.0) as u32;
    let m_right = (meta.margin_right_pt * 20.0).round().clamp(360.0, 2880.0) as u32;
    let m_bottom = (meta.margin_bottom_pt * 20.0).round().clamp(360.0, 2880.0) as u32;
    let m_left = (meta.margin_left_pt * 20.0).round().clamp(360.0, 2880.0) as u32;
    let orient_attr = if meta.width_pt > meta.height_pt {
        r#" w:orient="landscape""#
    } else {
        ""
    };
    let content_w_pt = (meta.width_pt - meta.margin_left_pt - meta.margin_right_pt).max(180.0);

    let blocks = parse_html_to_docx_blocks(html);
    let mut images: Vec<EmbeddedImage> = Vec::new();
    let mut next_rid: usize = 3; // rId1 = styles, rId2 = numbering
    let body_xml = render_docx_blocks(blocks, content_w_pt, &mut images, &mut next_rid);

    let document_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    {body_xml}
    <w:sectPr><w:pgSz w:w="{pg_w_twips}" w:h="{pg_h_twips}"{orient_attr}/><w:pgMar w:top="{m_top}" w:right="{m_right}" w:bottom="{m_bottom}" w:left="{m_left}"/></w:sectPr>
  </w:body>
</w:document>"#
    );

    let mut seen_exts: HashSet<&'static str> = HashSet::new();
    let mut media_defaults = String::new();
    let mut media_rels = String::new();
    for img in &images {
        if seen_exts.insert(img.ext) {
            media_defaults.push_str(&format!(
                r#"  <Default Extension="{}" ContentType="{}"/>
"#,
                img.ext, img.mime
            ));
        }
        media_rels.push_str(&format!(
            r#"  <Relationship Id="{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="{}"/>
"#,
            img.rid, img.rel_target
        ));
    }

    let content_types = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
{media_defaults}  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
  <Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/>
</Types>"#
    );

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

    let doc_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
{media_rels}</Relationships>"#
    );

    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
  <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="36"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="28"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="24"/></w:rPr></w:style>
</w:styles>"#;

    let numbering_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="•"/><w:lvlJc w:val="left"/></w:lvl></w:abstractNum>
  <w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/><w:lvlJc w:val="left"/></w:lvl></w:abstractNum>
  <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
  <w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#;

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in [
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("word/_rels/document.xml.rels", doc_rels.as_bytes()),
            ("word/styles.xml", styles_xml.as_bytes()),
            ("word/numbering.xml", numbering_xml.as_bytes()),
            ("word/document.xml", document_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("ZIP entry error for {name}: {e}"))?;
            zip.write_all(data)
                .map_err(|e| format!("ZIP write error for {name}: {e}"))?;
        }
        for img in &images {
            zip.start_file(&img.zip_path, opts)
                .map_err(|e| format!("ZIP entry error for {}: {e}", img.zip_path))?;
            zip.write_all(&img.bytes)
                .map_err(|e| format!("ZIP write error for {}: {e}", img.zip_path))?;
        }
        zip.finish()
            .map_err(|e| format!("ZIP finish error: {e}"))?;
    }
    Ok(cursor.into_inner())
}

// ---------------------------------------------------------------------------
// PPTX reader & writer
// ---------------------------------------------------------------------------

fn parse_pptx_slides(path: &str) -> Result<Vec<SlideData>, String> {
    let file = fs::File::open(path).map_err(|e| format!("Failed to open PPTX '{path}': {e}"))?;
    let mut zip = ZipArchive::new(file).map_err(|e| format!("Invalid PPTX archive '{path}': {e}"))?;
    let slide_re = Regex::new(r"^ppt/slides/slide(\d+)\.xml$").unwrap();

    let mut indexed_names: BTreeMap<usize, String> = BTreeMap::new();
    for i in 0..zip.len() {
        let name = zip
            .by_index(i)
            .map_err(|e| format!("ZIP index error: {e}"))?
            .name()
            .to_string();
        if let Some(caps) = slide_re.captures(&name) {
            if let Ok(n) = caps[1].parse::<usize>() {
                indexed_names.insert(n, name);
            }
        }
    }

    let mut slides = Vec::new();
    for (order_idx, (_num, name)) in indexed_names.into_iter().enumerate() {
        let mut xml = String::new();
        zip.by_name(&name)
            .map_err(|e| format!("Failed to read {name}: {e}"))?
            .read_to_string(&mut xml)
            .map_err(|e| format!("Failed to decode {name}: {e}"))?;

        let mut reader = XmlReader::from_str(&xml);
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();

        let mut shapes: Vec<(bool, Vec<String>)> = Vec::new();
        let mut in_sp = false;
        let mut is_title_shape = false;
        let mut cur_paras: Vec<String> = Vec::new();
        let mut cur_para = String::new();
        let mut in_p = false;
        let mut in_t = false;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    match local_name(e.name().as_ref()) {
                        b"sp" => {
                            in_sp = true;
                            is_title_shape = false;
                            cur_paras.clear();
                        }
                        b"ph" if in_sp => {
                            if let Some(t) = attr_value_by_local(&e, b"type") {
                                let tl = t.to_lowercase();
                                if tl == "title" || tl == "ctrtitle" {
                                    is_title_shape = true;
                                }
                            }
                        }
                        b"p" if in_sp => {
                            in_p = true;
                            cur_para.clear();
                        }
                        b"t" if in_p => {
                            in_t = true;
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => {
                    if in_sp && local_name(e.name().as_ref()) == b"ph" {
                        if let Some(t) = attr_value_by_local(&e, b"type") {
                            let tl = t.to_lowercase();
                            if tl == "title" || tl == "ctrtitle" {
                                is_title_shape = true;
                            }
                        }
                    }
                }
                Ok(Event::Text(e)) => {
                    if in_t {
                        if let Ok(t) = e.unescape() {
                            cur_para.push_str(&t);
                        }
                    }
                }
                Ok(Event::End(e)) => {
                    match local_name(e.name().as_ref()) {
                        b"t" => in_t = false,
                        b"p" if in_p => {
                            let trimmed = cur_para.trim();
                            if !trimmed.is_empty() {
                                cur_paras.push(trimmed.to_string());
                            }
                            in_p = false;
                        }
                        b"sp" if in_sp => {
                            if !cur_paras.is_empty() {
                                shapes.push((is_title_shape, std::mem::take(&mut cur_paras)));
                            }
                            in_sp = false;
                        }
                        _ => {}
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }

        let mut title = String::new();
        let mut body_parts = Vec::new();
        for (is_title, paras) in shapes {
            if is_title && title.is_empty() {
                title = paras.join(" ");
            } else {
                body_parts.push(paras.join("\n"));
            }
        }
        if title.is_empty() && !body_parts.is_empty() {
            title = body_parts.remove(0);
        }
        slides.push(SlideData {
            index: order_idx + 1,
            title,
            body: body_parts.join("\n\n"),
        });
    }

    Ok(slides)
}

fn build_pptx_bytes(slides: &[SlideData]) -> Result<Vec<u8>, String> {
    let effective: Vec<SlideData> = if slides.is_empty() {
        vec![SlideData {
            index: 1,
            title: String::new(),
            body: String::new(),
        }]
    } else {
        slides.to_vec()
    };

    let mut content_overrides = String::new();
    let mut sld_ids = String::new();
    let mut pres_rels = String::from(
        r#"  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
"#,
    );

    for (i, _s) in effective.iter().enumerate() {
        let n = i + 1;
        let rid = format!("rId{}", n + 2);
        let sld_id = 256 + i;
        content_overrides.push_str(&format!(
            r#"  <Override PartName="/ppt/slides/slide{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
"#
        ));
        sld_ids.push_str(&format!(r#"    <p:sldId id="{sld_id}" r:id="{rid}"/>"#));
        sld_ids.push('\n');
        pres_rels.push_str(&format!(
            r#"  <Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{n}.xml"/>
"#
        ));
    }

    let content_types = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
{content_overrides}</Types>"#
    );

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

    let presentation_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
  <p:sldIdLst>
{sld_ids}  </p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000" type="screen16x9"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#
    );

    let pres_rels_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
{pres_rels}</Relationships>"#
    );

    let master_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
</p:sldMaster>"#;

    let master_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;

    let layout_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="obj">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
</p:sldLayout>"#;

    let layout_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;

    let theme_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="AlvahTheme">
  <a:themeElements>
    <a:clrScheme name="Alvah">
      <a:dk1><a:srgbClr val="111111"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="334155"/></a:dk2><a:lt2><a:srgbClr val="F8FAFC"/></a:lt2>
      <a:accent1><a:srgbClr val="3B82F6"/></a:accent1><a:accent2><a:srgbClr val="6366F1"/></a:accent2>
      <a:accent3><a:srgbClr val="10B981"/></a:accent3><a:accent4><a:srgbClr val="F59E0B"/></a:accent4>
      <a:accent5><a:srgbClr val="EF4444"/></a:accent5><a:accent6><a:srgbClr val="8B5CF6"/></a:accent6>
      <a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="7C3AED"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="Alvah">
      <a:majorFont><a:latin typeface="Calibri"/></a:majorFont>
      <a:minorFont><a:latin typeface="Calibri"/></a:minorFont>
    </a:fontScheme>
    <a:fmtScheme name="Alvah"><a:fillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:fillStyleLst><a:lnStyleLst><a:ln w="9525"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln></a:lnStyleLst><a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst><a:bgFillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:bgFillStyleLst></a:fmtScheme>
  </a:themeElements>
</a:theme>"#;

    let slide_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#;

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        for (name, data) in [
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("ppt/presentation.xml", presentation_xml.as_bytes()),
            ("ppt/_rels/presentation.xml.rels", pres_rels_xml.as_bytes()),
            ("ppt/slideMasters/slideMaster1.xml", master_xml.as_bytes()),
            ("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels.as_bytes()),
            ("ppt/slideLayouts/slideLayout1.xml", layout_xml.as_bytes()),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels.as_bytes()),
            ("ppt/theme/theme1.xml", theme_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("ZIP error {name}: {e}"))?;
            zip.write_all(data)
                .map_err(|e| format!("ZIP write error {name}: {e}"))?;
        }

        for (i, slide) in effective.iter().enumerate() {
            let n = i + 1;
            let body_paras: String = slide
                .body
                .replace("\r\n", "\n")
                .lines()
                .map(|line| {
                    format!(
                        r#"<a:p><a:r><a:rPr lang="es-ES" sz="2000"/><a:t>{}</a:t></a:r></a:p>"#,
                        escape_xml(line)
                    )
                })
                .collect();
            let body_xml = if body_paras.is_empty() {
                r#"<a:p><a:endParaRPr lang="es-ES"/></a:p>"#.to_string()
            } else {
                body_paras
            };

            let slide_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr><a:spLocks noGrp="1"/></p:cNvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="609600" y="457200"/><a:ext cx="10972800" cy="1143000"/></a:xfrm></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="es-ES" sz="3600" b="1"/><a:t>{}</a:t></a:r></a:p></p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Content"/><p:cNvSpPr><a:spLocks noGrp="1"/></p:cNvSpPr><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="609600" y="1828800"/><a:ext cx="10972800" cy="4572000"/></a:xfrm></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/>{body_xml}</p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
</p:sld>"#,
                escape_xml(&slide.title)
            );

            let sname = format!("ppt/slides/slide{n}.xml");
            zip.start_file(&sname, opts)
                .map_err(|e| format!("ZIP error {sname}: {e}"))?;
            zip.write_all(slide_xml.as_bytes())
                .map_err(|e| format!("ZIP write error {sname}: {e}"))?;

            let rname = format!("ppt/slides/_rels/slide{n}.xml.rels");
            zip.start_file(&rname, opts)
                .map_err(|e| format!("ZIP error {rname}: {e}"))?;
            zip.write_all(slide_rels.as_bytes())
                .map_err(|e| format!("ZIP write error {rname}: {e}"))?;
        }
        zip.finish()
            .map_err(|e| format!("ZIP finish error: {e}"))?;
    }
    Ok(cursor.into_inner())
}

// ---------------------------------------------------------------------------
// Spreadsheet reader & writer
// ---------------------------------------------------------------------------

fn cell_to_string(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{:.0}", f)
            } else {
                f.to_string()
            }
        }
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => dt.to_string(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("{e:?}"),
    }
}

fn load_spreadsheet_calamine(path: &str, format: &str) -> Result<EditableDocument, String> {
    let mut wb = open_workbook_auto(path)
        .map_err(|e| format!("Failed to open spreadsheet '{path}': {e}"))?;
    let names = wb.sheet_names().to_vec();
    let mut sheets = Vec::with_capacity(names.len());
    for name in names {
        if let Ok(range) = wb.worksheet_range(&name) {
            let rows = range
                .rows()
                .map(|r| r.iter().map(cell_to_string).collect())
                .collect();
            sheets.push(SheetData { name, rows });
        }
    }
    Ok(EditableDocument::Spreadsheet {
        format: format.to_string(),
        sheets,
    })
}

fn build_xlsx_bytes(sheets: &[SheetData]) -> Result<Vec<u8>, String> {
    let mut wb = Workbook::new();
    let effective: Vec<SheetData> = if sheets.is_empty() {
        vec![SheetData {
            name: "Sheet1".to_string(),
            rows: Vec::new(),
        }]
    } else {
        sheets.to_vec()
    };

    for (idx, sheet) in effective.iter().enumerate() {
        let ws = wb.add_worksheet();
        let safe_name = sanitize_sheet_name(&sheet.name, idx + 1);
        let _ = ws.set_name(&safe_name);
        for (ri, row) in sheet.rows.iter().enumerate() {
            for (ci, val) in row.iter().enumerate() {
                let trimmed = val.trim();
                let is_leading_zero_code =
                    trimmed.len() > 1 && trimmed.starts_with('0') && !trimmed.starts_with("0.");
                if !is_leading_zero_code && !trimmed.is_empty() {
                    if let Ok(num) = trimmed.parse::<f64>() {
                        if num.is_finite() {
                            ws.write_number(ri as u32, ci as u16, num)
                                .map_err(|e| format!("XLSX write number error: {e}"))?;
                            continue;
                        }
                    }
                }
                ws.write_string(ri as u32, ci as u16, val)
                    .map_err(|e| format!("XLSX write string error: {e}"))?;
            }
        }
    }

    wb.save_to_buffer()
        .map_err(|e| format!("Failed to serialize XLSX workbook: {e}"))
}

fn sanitize_sheet_name(name: &str, fallback_idx: usize) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':'))
        .take(31)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        format!("Sheet{fallback_idx}")
    } else {
        trimmed.to_string()
    }
}

// ---------------------------------------------------------------------------
// Public Document Loading / Saving
// ---------------------------------------------------------------------------

pub fn load_editable_document(path: &str) -> Result<EditableDocument, String> {
    if !Path::new(path).is_file() {
        return Err(format!("File not found: '{path}'"));
    }
    let ext = file_ext_lower(path);
    match ext.as_str() {
        "txt" => {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("Failed to read text file '{path}': {e}"))?;
            Ok(EditableDocument::RichText {
                format: "txt".to_string(),
                html: plain_text_to_html(&text),
                plain_text: text,
                page_meta: None,
            })
        }
        "md" | "markdown" => {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("Failed to read markdown file '{path}': {e}"))?;
            Ok(EditableDocument::RichText {
                format: "md".to_string(),
                html: markdown_to_html(&text),
                plain_text: text,
                page_meta: None,
            })
        }
        "html" | "htm" => {
            let raw = fs::read_to_string(path)
                .map_err(|e| format!("Failed to read HTML file '{path}': {e}"))?;
            let script_re = Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap();
            let safe = script_re.replace_all(&raw, "").to_string();
            let body_re = Regex::new(r"(?is)<body[^>]*>(.*?)</body>").unwrap();
            let mut html = body_re
                .captures(&safe)
                .map(|c| c[1].trim().to_string())
                .unwrap_or_else(|| safe.trim().to_string());
            let page_wrap_re = Regex::new(r#"(?is)^\s*<div\s+class=["']page["']\s*>(.*)</div>\s*$"#).unwrap();
            if let Some(caps) = page_wrap_re.captures(&html) {
                html = caps[1].trim().to_string();
            }
            let hr_pb_re = Regex::new(r#"(?is)<hr[^>]*page-break[^>]*>"#).unwrap();
            html = hr_pb_re.replace_all(&html, r#"<hr data-page-break="true" />"#).to_string();
            let div_pb_re = Regex::new(r#"(?is)<div[^>]*page-break-(?:after|before)\s*:\s*always[^>]*>\s*</div>"#).unwrap();
            html = div_pb_re.replace_all(&html, r#"<hr data-page-break="true" />"#).to_string();
            let plain_text = strip_html_tags(&html);
            Ok(EditableDocument::RichText {
                format: ext,
                html,
                plain_text,
                page_meta: None,
            })
        }
        "docx" => {
            let (html, plain_text, page_meta) = parse_docx_bytes(path)?;
            Ok(EditableDocument::RichText {
                format: "docx".to_string(),
                html,
                plain_text,
                page_meta,
            })
        }
        "doc" | "odt" | "rtf" => {
            let tmp_dir = std::env::temp_dir().join(format!("ralvah_doc_{}", Uuid::new_v4()));
            fs::create_dir_all(&tmp_dir)
                .map_err(|e| format!("Failed to create temp dir: {e}"))?;
            run_libreoffice(&[
                "--convert-to".to_string(),
                "docx".to_string(),
                "--outdir".to_string(),
                tmp_dir.to_string_lossy().to_string(),
                path.to_string(),
            ])?;
            let stem = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("doc");
            let tmp_docx = tmp_dir.join(format!("{stem}.docx"));
            let res = parse_docx_bytes(&tmp_docx.to_string_lossy());
            let _ = fs::remove_dir_all(&tmp_dir);
            let (html, plain_text, page_meta) = res?;
            Ok(EditableDocument::RichText {
                format: ext,
                html,
                plain_text,
                page_meta,
            })
        }
        "xlsx" | "xls" | "ods" => load_spreadsheet_calamine(path, &ext),
        "csv" => {
            let mut rdr = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .from_path(path)
                .map_err(|e| format!("Failed to open CSV '{path}': {e}"))?;
            let mut rows = Vec::new();
            for rec in rdr.records() {
                let record = rec.map_err(|e| format!("CSV parse error: {e}"))?;
                rows.push(record.iter().map(|s| s.to_string()).collect());
            }
            let name = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Sheet1")
                .to_string();
            Ok(EditableDocument::Spreadsheet {
                format: "csv".to_string(),
                sheets: vec![SheetData { name, rows }],
            })
        }
        "pptx" => {
            let slides = parse_pptx_slides(path)?;
            Ok(EditableDocument::Presentation {
                format: "pptx".to_string(),
                slides,
            })
        }
        "ppt" | "odp" => {
            let tmp_dir = std::env::temp_dir().join(format!("ralvah_ppt_{}", Uuid::new_v4()));
            fs::create_dir_all(&tmp_dir)
                .map_err(|e| format!("Failed to create temp dir: {e}"))?;
            run_libreoffice(&[
                "--convert-to".to_string(),
                "pptx".to_string(),
                "--outdir".to_string(),
                tmp_dir.to_string_lossy().to_string(),
                path.to_string(),
            ])?;
            let stem = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("pres");
            let tmp_pptx = tmp_dir.join(format!("{stem}.pptx"));
            let res = parse_pptx_slides(&tmp_pptx.to_string_lossy());
            let _ = fs::remove_dir_all(&tmp_dir);
            let slides = res?;
            Ok(EditableDocument::Presentation {
                format: ext,
                slides,
            })
        }
        other => Err(format!("Unsupported editable document format '.{other}'")),
    }
}

pub fn save_editable_document(path: &str, doc: &EditableDocument) -> Result<String, String> {
    let ext = file_ext_lower(path);
    match doc {
        EditableDocument::RichText {
            html,
            plain_text,
            page_meta,
            ..
        } => match ext.as_str() {
            "txt" => {
                let text = if !plain_text.is_empty() {
                    plain_text.clone()
                } else {
                    strip_html_tags(html)
                };
                write_bytes_atomic(path, text.as_bytes())
            }
            "md" | "markdown" => {
                let md = html_to_markdown(html);
                write_bytes_atomic(path, md.as_bytes())
            }
            "html" | "htm" => {
                let doc_html = format!(
                    "<!DOCTYPE html>\n<html lang=\"es\">\n<head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Document</title></head>\n<body>\n{html}\n</body>\n</html>\n"
                );
                write_bytes_atomic(path, doc_html.as_bytes())
            }
            "docx" => {
                let bytes = build_docx_bytes(html, page_meta.as_ref())?;
                write_bytes_atomic(path, &bytes)
            }
            other => Err(format!("Cannot save RichText document as '.{other}'")),
        },
        EditableDocument::Spreadsheet { sheets, .. } => match ext.as_str() {
            "xlsx" => {
                let bytes = build_xlsx_bytes(sheets)?;
                write_bytes_atomic(path, &bytes)
            }
            "csv" => {
                let mut wtr = csv::Writer::from_writer(Vec::new());
                if let Some(sheet) = sheets.first() {
                    for row in &sheet.rows {
                        wtr.write_record(row)
                            .map_err(|e| format!("CSV write error: {e}"))?;
                    }
                }
                let data = wtr
                    .into_inner()
                    .map_err(|e| format!("CSV flush error: {e}"))?;
                write_bytes_atomic(path, &data)
            }
            other => Err(format!("Cannot save Spreadsheet document as '.{other}'")),
        },
        EditableDocument::Presentation { slides, .. } => match ext.as_str() {
            "pptx" => {
                let bytes = build_pptx_bytes(slides)?;
                write_bytes_atomic(path, &bytes)
            }
            other => Err(format!("Cannot save Presentation document as '.{other}'")),
        },
    }
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

fn convert_via_libreoffice(
    input_path: &str,
    filter: &str,
    target_ext: &str,
    output_path: &str,
) -> Result<String, String> {
    let tmp_dir = std::env::temp_dir().join(format!("ralvah_conv_{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("Failed to create temp conversion dir: {e}"))?;

    let args = vec![
        "--convert-to".to_string(),
        filter.to_string(),
        "--outdir".to_string(),
        tmp_dir.to_string_lossy().to_string(),
        input_path.to_string(),
    ];
    let run_res = run_libreoffice(&args);
    if let Err(e) = run_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }

    let stem = Path::new(input_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let expected = tmp_dir.join(format!("{stem}.{target_ext}"));
    let produced = if expected.is_file() {
        expected
    } else {
        fs::read_dir(&tmp_dir)
            .ok()
            .and_then(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case(target_ext)).unwrap_or(false))
            })
            .ok_or_else(|| {
                let _ = fs::remove_dir_all(&tmp_dir);
                format!("LibreOffice did not produce a .{target_ext} output file")
            })?
    };

    let bytes = fs::read(&produced).map_err(|e| {
        let _ = fs::remove_dir_all(&tmp_dir);
        format!("Failed to read converted output: {e}")
    })?;
    let _ = fs::remove_dir_all(&tmp_dir);
    write_bytes_atomic(output_path, &bytes)
}

pub fn office_to_pdf(input_path: &str, output_path: Option<&str>) -> Result<String, String> {
    let default_out = Path::new(input_path).with_extension("pdf");
    let out = output_path
        .map(PathBuf::from)
        .unwrap_or(default_out)
        .to_string_lossy()
        .to_string();
    convert_via_libreoffice(input_path, "pdf", "pdf", &out)
}

pub fn html_to_pdf(input_path: &str, output_path: &str) -> Result<String, String> {
    convert_via_libreoffice(input_path, "pdf", "pdf", output_path)
}

pub fn pdf_to_pdfa(input_path: &str, output_path: &str) -> Result<String, String> {
    let ext = file_ext_lower(input_path);
    let pdfa2b_json = r#"{"SelectPdfVersion":{"type":"long","value":"2"}}"#;
    let primary_filter = match ext.as_str() {
        "xls" | "xlsx" | "ods" | "csv" | "tsv" => format!("pdf:calc_pdf_Export:{pdfa2b_json}"),
        "ppt" | "pptx" | "odp" => format!("pdf:impress_pdf_Export:{pdfa2b_json}"),
        "pdf" => format!("pdf:draw_pdf_Export:{pdfa2b_json}"),
        _ => format!("pdf:writer_pdf_Export:{pdfa2b_json}"),
    };

    if let Ok(saved) = convert_via_libreoffice(input_path, &primary_filter, "pdf", output_path) {
        return Ok(saved);
    }

    // Fallback for slimmed LibreOffice without pdfimport: reconstruct visual DOCX, then export PDF/A-2b via Writer
    if ext == "pdf" {
        let vis = extract_pdf_visual_document(input_path)?;
        let docx_bytes = build_docx_bytes(&vis.html, Some(&vis.page_meta))?;
        let tmp_docx = std::env::temp_dir().join(format!("ralvah_pdfa_stage_{}.docx", Uuid::new_v4()));
        fs::write(&tmp_docx, &docx_bytes)
            .map_err(|e| format!("Failed to stage temp DOCX for PDF/A: {e}"))?;
        let tmp_docx_str = tmp_docx.to_string_lossy().to_string();
        let writer_pdfa = format!("pdf:writer_pdf_Export:{pdfa2b_json}");
        let res = convert_via_libreoffice(&tmp_docx_str, &writer_pdfa, "pdf", output_path)
            .or_else(|_| convert_via_libreoffice(&tmp_docx_str, "pdf", "pdf", output_path));
        let _ = fs::remove_file(&tmp_docx);
        return res;
    }

    convert_via_libreoffice(input_path, "pdf", "pdf", output_path)
}

fn extract_pdf_page_texts(pdf_path: &str) -> Result<Vec<String>, String> {
    let pdfium = bind_pdfium()?;
    let doc = pdfium
        .load_pdf_from_file(pdf_path, None)
        .map_err(|e| format!("Failed to open PDF '{pdf_path}': {e}"))?;
    let count = doc.pages().len();
    let mut pages = Vec::with_capacity(count as usize);
    for i in 0..count {
        let page = doc
            .pages()
            .get(i)
            .map_err(|e| format!("Failed to read page {}: {e}", i + 1))?;
        let text = page
            .text()
            .map(|t| t.all().replace("\r\n", "\n"))
            .unwrap_or_default();
        pages.push(text);
    }
    Ok(pages)
}

// ---------------------------------------------------------------------------
// Styled XLSX & Visual PPTX Writers (powered by pdf_layout IR)
// ---------------------------------------------------------------------------

fn hex_to_xl_color(hex: &str) -> Option<XlColor> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() != 6 {
        return None;
    }
    let val = u32::from_str_radix(clean, 16).ok()?;
    Some(XlColor::RGB(val))
}

fn build_visual_xlsx_bytes(pdf_path: &str) -> Result<Vec<u8>, String> {
    let pages = extract_pdf_tables_for_xlsx(pdf_path)?;
    let mut wb = Workbook::new();

    for page in pages {
        let ws = wb.add_worksheet();
        let _ = ws.set_name(&sanitize_sheet_name(
            &format!("Page {}", page.page_index + 1),
            page.page_index + 1,
        ));

        if page.tables.is_empty() {
            for (ri, row) in page.fallback_rows.iter().enumerate() {
                for (ci, val) in row.iter().enumerate() {
                    let fmt = XlFormat::new().set_text_wrap();
                    let _ = ws.write_string_with_format(ri as u32, ci as u16, val, &fmt);
                }
            }
            continue;
        }

        let mut row_cursor: u32 = 0;
        let mut max_col_widths: HashMap<u16, f64> = HashMap::new();

        for tbl in &page.tables {
            for row in &tbl.rows {
                let mut col_cursor: u16 = 0;
                let mut max_lines: usize = 1;
                for cell in row {
                    let mut fmt = XlFormat::new().set_text_wrap().set_align(FormatAlign::Top);
                    if cell.is_header || cell.bold {
                        fmt = fmt.set_bold();
                    }
                    if let Some(ref bg) = cell.bg_color_hex {
                        if let Some(c) = hex_to_xl_color(bg) {
                            fmt = fmt.set_background_color(c);
                        }
                    }
                    if let Some(ref tc) = cell.text_color_hex {
                        if let Some(c) = hex_to_xl_color(tc) {
                            fmt = fmt.set_font_color(c);
                        }
                    }
                    match cell.align {
                        "center" => fmt = fmt.set_align(FormatAlign::Center),
                        "right" => fmt = fmt.set_align(FormatAlign::Right),
                        _ => {}
                    }
                    match tbl.border_style {
                        TableBorderStyle::Grid => {
                            fmt = fmt.set_border(FormatBorder::Thin);
                        }
                        TableBorderStyle::HorizontalOnly => {
                            fmt = fmt
                                .set_border_top(FormatBorder::Thin)
                                .set_border_bottom(FormatBorder::Thin);
                        }
                        TableBorderStyle::None => {}
                    }

                    let line_count = cell.text.lines().count().max(1);
                    max_lines = max_lines.max(line_count);
                    let longest_line = cell
                        .text
                        .lines()
                        .map(|l| l.chars().count())
                        .max()
                        .unwrap_or(8);
                    let est_w = (longest_line as f64 + 3.0).clamp(12.0, 52.0);
                    let entry = max_col_widths.entry(col_cursor).or_insert(12.0);
                    if est_w > *entry {
                        *entry = est_w;
                    }

                    let trimmed = cell.text.trim();
                    let is_num_str = !trimmed.is_empty()
                        && !(trimmed.len() > 1
                            && trimmed.starts_with('0')
                            && !trimmed.starts_with("0."))
                        && trimmed.parse::<f64>().is_ok();

                    if cell.colspan > 1 {
                        let end_col = col_cursor + cell.colspan as u16 - 1;
                        let _ = ws.merge_range(
                            row_cursor,
                            col_cursor,
                            row_cursor,
                            end_col,
                            &cell.text,
                            &fmt,
                        );
                    } else if is_num_str {
                        let num = trimmed.parse::<f64>().unwrap();
                        let _ = ws.write_number_with_format(row_cursor, col_cursor, num, &fmt);
                    } else {
                        let _ = ws.write_string_with_format(
                            row_cursor,
                            col_cursor,
                            &cell.text,
                            &fmt,
                        );
                    }
                    col_cursor += cell.colspan.max(1) as u16;
                }
                if max_lines > 1 {
                    let _ = ws.set_row_height(row_cursor, (max_lines as f64) * 15.0 + 4.0);
                }
                row_cursor += 1;
            }
            row_cursor += 1; // blank separator row between tables
        }

        for (ci, w) in max_col_widths {
            let _ = ws.set_column_width(ci, w);
        }
    }

    wb.save_to_buffer()
        .map_err(|e| format!("Failed to serialize XLSX workbook: {e}"))
}

fn build_visual_pptx_bytes(slides: &[PptxPageSlide]) -> Result<Vec<u8>, String> {
    const EMU_PER_PT: f32 = 12700.0;
    let first_w_pt = slides.first().map(|s| s.width_pt).unwrap_or(612.0).max(200.0);
    let first_h_pt = slides.first().map(|s| s.height_pt).unwrap_or(792.0).max(200.0);
    let sld_cx = (first_w_pt * EMU_PER_PT).round() as u64;
    let sld_cy = (first_h_pt * EMU_PER_PT).round() as u64;

    let mut content_overrides = String::new();
    let mut sld_ids = String::new();
    let mut pres_rels = String::from(
        r#"  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
"#,
    );

    for (i, _s) in slides.iter().enumerate() {
        let n = i + 1;
        let rid = format!("rId{}", n + 2);
        let sld_id = 256 + i;
        content_overrides.push_str(&format!(
            r#"  <Override PartName="/ppt/slides/slide{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
"#
        ));
        sld_ids.push_str(&format!(r#"    <p:sldId id="{sld_id}" r:id="{rid}"/>"#));
        sld_ids.push('\n');
        pres_rels.push_str(&format!(
            r#"  <Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{n}.xml"/>
"#
        ));
    }

    let content_types = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
{content_overrides}</Types>"#
    );

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

    let presentation_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
  <p:sldIdLst>
{sld_ids}  </p:sldIdLst>
  <p:sldSz cx="{sld_cx}" cy="{sld_cy}"/>
  <p:notesSz cx="{sld_cy}" cy="{sld_cx}"/>
</p:presentation>"#
    );

    let pres_rels_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
{pres_rels}</Relationships>"#
    );

    let master_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
</p:sldMaster>"#;
    let master_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;
    let layout_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="blank">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
</p:sldLayout>"#;
    let layout_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;
    let theme_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="RAlvahTheme">
  <a:themeElements>
    <a:clrScheme name="RAlvah">
      <a:dk1><a:srgbClr val="111111"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="334155"/></a:dk2><a:lt2><a:srgbClr val="F8FAFC"/></a:lt2>
      <a:accent1><a:srgbClr val="3B82F6"/></a:accent1><a:accent2><a:srgbClr val="6366F1"/></a:accent2>
      <a:accent3><a:srgbClr val="10B981"/></a:accent3><a:accent4><a:srgbClr val="F59E0B"/></a:accent4>
      <a:accent5><a:srgbClr val="EF4444"/></a:accent5><a:accent6><a:srgbClr val="8B5CF6"/></a:accent6>
      <a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="7C3AED"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="RAlvah"><a:majorFont><a:latin typeface="Arial"/></a:majorFont><a:minorFont><a:latin typeface="Arial"/></a:minorFont></a:fontScheme>
    <a:fmtScheme name="RAlvah"><a:fillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:fillStyleLst><a:lnStyleLst><a:ln w="9525"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln></a:lnStyleLst><a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst><a:bgFillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:bgFillStyleLst></a:fmtScheme>
  </a:themeElements>
</a:theme>"#;

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in [
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("ppt/presentation.xml", presentation_xml.as_bytes()),
            ("ppt/_rels/presentation.xml.rels", pres_rels_xml.as_bytes()),
            ("ppt/slideMasters/slideMaster1.xml", master_xml.as_bytes()),
            ("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels.as_bytes()),
            ("ppt/slideLayouts/slideLayout1.xml", layout_xml.as_bytes()),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels.as_bytes()),
            ("ppt/theme/theme1.xml", theme_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("ZIP error {name}: {e}"))?;
            zip.write_all(data)
                .map_err(|e| format!("ZIP write error {name}: {e}"))?;
        }

        let mut media_counter = 1usize;
        for (si, slide) in slides.iter().enumerate() {
            let n = si + 1;
            let mut shapes_xml = String::new();
            let mut rels_extra = String::new();
            let mut media_entries: Vec<(String, Vec<u8>)> = Vec::new();
            let mut obj_id = 2usize;
            let mut next_rid = 2usize;

            for el in &slide.elements {
                match el {
                    PptxElement::Rect { x_pt, y_top_pt, w_pt, h_pt, fill_hex, stroke_hex, stroke_pt } => {
                        let x = (*x_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let y = (*y_top_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let cx = (*w_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let cy = (*h_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let fill_xml = match fill_hex {
                            Some(h) => format!(r#"<a:solidFill><a:srgbClr val="{}"/></a:solidFill>"#, h.trim_start_matches('#')),
                            None => "<a:noFill/>".to_string(),
                        };
                        let ln_xml = match stroke_hex {
                            Some(h) => format!(
                                r#"<a:ln w="{}"><a:solidFill><a:srgbClr val="{}"/></a:solidFill></a:ln>"#,
                                (*stroke_pt * EMU_PER_PT).round().max(6350.0) as u64,
                                h.trim_start_matches('#')
                            ),
                            None => r#"<a:ln><a:noFill/></a:ln>"#.to_string(),
                        };
                        shapes_xml.push_str(&format!(
                            r#"<p:sp><p:nvSpPr><p:cNvPr id="{obj_id}" name="Rect {obj_id}"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom>{fill_xml}{ln_xml}</p:spPr></p:sp>"#
                        ));
                        obj_id += 1;
                    }
                    PptxElement::Image { x_pt, y_top_pt, w_pt, h_pt, png_bytes } => {
                        let x = (*x_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let y = (*y_top_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let cx = (*w_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let cy = (*h_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let rid = format!("rId{next_rid}");
                        next_rid += 1;
                        let mname = format!("ppt/media/slide_img{media_counter}.png");
                        let rel_target = format!("../media/slide_img{media_counter}.png");
                        media_counter += 1;
                        rels_extra.push_str(&format!(
                            r#"  <Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="{rel_target}"/>
"#
                        ));
                        media_entries.push((mname, png_bytes.clone()));
                        shapes_xml.push_str(&format!(
                            r#"<p:pic><p:nvPicPr><p:cNvPr id="{obj_id}" name="Image {obj_id}"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr></p:pic>"#
                        ));
                        obj_id += 1;
                    }
                    PptxElement::TextBox {
                        x_pt, y_top_pt, w_pt, h_pt, text, font_size_pt, font_family, color_hex, bold, italic, align
                    } => {
                        let x = (*x_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let y = (*y_top_pt * EMU_PER_PT).round().max(0.0) as u64;
                        let cx = (*w_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let cy = (*h_pt * EMU_PER_PT).round().max(1.0) as u64;
                        let sz_hundredths = (*font_size_pt * 100.0).round().clamp(600.0, 14400.0) as u32;
                        let b_attr = if *bold { r#" b="1""# } else { "" };
                        let i_attr = if *italic { r#" i="1""# } else { "" };
                        let algn = match *align {
                            "center" => "ctr",
                            "right" => "r",
                            _ => "l",
                        };
                        let col = color_hex.trim_start_matches('#');
                        let ff = if font_family.is_empty() { "Arial" } else { font_family.as_str() };
                        shapes_xml.push_str(&format!(
                            r#"<p:sp><p:nvSpPr><p:cNvPr id="{obj_id}" name="Text {obj_id}"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/></p:spPr><p:txBody><a:bodyPr lIns="0" tIns="0" rIns="0" bIns="0" wrap="square"/><a:lstStyle/><a:p><a:pPr algn="{algn}"/><a:r><a:rPr lang="es-ES" sz="{sz_hundredths}"{b_attr}{i_attr}><a:solidFill><a:srgbClr val="{col}"/></a:solidFill><a:latin typeface="{}"/></a:rPr><a:t>{}</a:t></a:r></a:p></p:txBody></p:sp>"#,
                            escape_xml(ff),
                            escape_xml(text)
                        ));
                        obj_id += 1;
                    }
                }
            }

            let slide_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{shapes_xml}</p:spTree></p:cSld>
</p:sld>"#
            );
            let sname = format!("ppt/slides/slide{n}.xml");
            zip.start_file(&sname, opts)
                .map_err(|e| format!("ZIP error {sname}: {e}"))?;
            zip.write_all(slide_xml.as_bytes())
                .map_err(|e| format!("ZIP write error {sname}: {e}"))?;

            let srels = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
{rels_extra}</Relationships>"#
            );
            let rname = format!("ppt/slides/_rels/slide{n}.xml.rels");
            zip.start_file(&rname, opts)
                .map_err(|e| format!("ZIP error {rname}: {e}"))?;
            zip.write_all(srels.as_bytes())
                .map_err(|e| format!("ZIP write error {rname}: {e}"))?;

            for (mpath, mbytes) in media_entries {
                zip.start_file(&mpath, opts)
                    .map_err(|e| format!("ZIP error {mpath}: {e}"))?;
                zip.write_all(&mbytes)
                    .map_err(|e| format!("ZIP write error {mpath}: {e}"))?;
            }
        }
        zip.finish()
            .map_err(|e| format!("ZIP finish error: {e}"))?;
    }
    Ok(cursor.into_inner())
}

pub fn extract_pdf_visual_html(pdf_path: &str) -> Result<String, String> {
    Ok(extract_pdf_visual_document(pdf_path)?.html)
}

pub fn convert_pdf_for_edit(
    pdf_path: &str,
    target_format: &str,
    output_path: Option<&str>,
) -> Result<String, String> {
    let fmt = target_format.trim().trim_start_matches('.').to_lowercase();
    let out = output_path
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(pdf_path).with_extension(&fmt))
        .to_string_lossy()
        .to_string();

    match fmt.as_str() {
        "txt" => {
            let pages = extract_pdf_page_texts(pdf_path)?;
            let joined = pages.join("\n\n--- Page Break ---\n\n");
            write_bytes_atomic(&out, joined.as_bytes())
        }
        "md" | "markdown" => {
            let pages = extract_pdf_page_texts(pdf_path)?;
            let md = pages
                .iter()
                .enumerate()
                .map(|(i, t)| format!("## Page {}\n\n{}", i + 1, t.trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            write_bytes_atomic(&out, md.as_bytes())
        }
        "html" | "htm" => {
            let vis = extract_pdf_visual_document(pdf_path)?;
            let pw = vis.page_meta.width_pt;
            let ml = vis.page_meta.margin_left_pt;
            let mr = vis.page_meta.margin_right_pt;
            let mt = vis.page_meta.margin_top_pt;
            let mb = vis.page_meta.margin_bottom_pt;
            let doc_html = format!(
                "<!DOCTYPE html>\n<html lang=\"es\">\n<head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Converted PDF</title><style>body{{font-family:Arial,sans-serif;line-height:1.42;color:#111;background:#e2e8f0;margin:0;padding:24px;}}.page{{max-width:{pw:.1}pt;margin:0 auto;background:#fff;padding:{mt:.1}pt {mr:.1}pt {mb:.1}pt {ml:.1}pt;box-shadow:0 8px 30px rgba(0,0,0,.14);border-radius:4px;}}table{{border-collapse:collapse;width:100%;margin:8pt 0;table-layout:fixed;}}th,td{{padding:4pt 6pt;vertical-align:top;}}table[data-border-style=\"grid\"] th,table[data-border-style=\"grid\"] td{{border:1px solid var(--tbl-border,#cbd5e1);}}table[data-border-style=\"horizontal\"]{{border-top:1px solid var(--tbl-border,#cbd5e1);border-bottom:1px solid var(--tbl-border,#cbd5e1);}}table[data-border-style=\"horizontal\"] tr{{border-bottom:1px solid var(--tbl-border,#cbd5e1);}}table[data-border-style=\"horizontal\"] th,table[data-border-style=\"horizontal\"] td{{border:none;}}table[data-border-style=\"none\"] th,table[data-border-style=\"none\"] td{{border:none;}}[data-callout=\"true\"]{{border-radius:4pt;margin:8pt 0;}}hr[data-page-break=\"true\"]{{border:0;border-top:2px dashed #94a3b8;margin:24px 0;page-break-after:always;}}img{{max-width:100%;height:auto;}}</style></head>\n<body><div class=\"page\">\n{}\n</div></body>\n</html>\n",
                vis.html
            );
            write_bytes_atomic(&out, doc_html.as_bytes())
        }
        "docx" => {
            let vis = extract_pdf_visual_document(pdf_path)?;
            let bytes = build_docx_bytes(&vis.html, Some(&vis.page_meta))?;
            write_bytes_atomic(&out, &bytes)
        }
        "odt" => {
            let vis = extract_pdf_visual_document(pdf_path)?;
            let docx_bytes = build_docx_bytes(&vis.html, Some(&vis.page_meta))?;
            let tmp_docx = std::env::temp_dir().join(format!("ralvah_odt_stage_{}.docx", Uuid::new_v4()));
            fs::write(&tmp_docx, &docx_bytes)
                .map_err(|e| format!("Failed to stage temp DOCX for ODT: {e}"))?;
            let res = convert_via_libreoffice(&tmp_docx.to_string_lossy(), "odt", "odt", &out);
            let _ = fs::remove_file(&tmp_docx);
            res.map_err(|e| format!("PDF to ODT conversion failed: {e}"))
        }
        "xlsx" => {
            let bytes = build_visual_xlsx_bytes(pdf_path)?;
            write_bytes_atomic(&out, &bytes)
        }
        "pptx" => {
            let slides = extract_pdf_slides_for_pptx(pdf_path)?;
            let bytes = build_visual_pptx_bytes(&slides)?;
            write_bytes_atomic(&out, &bytes)
        }
        other => Err(format!("Unsupported target format '{other}' for convert_pdf_for_edit")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ralvah_pdf::ops::create_sample_pdf;

    fn temp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ralvah_office_test_{}", Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_txt_md_html_roundtrips() {
        let d = temp_dir();

        // TXT
        let txt_path = d.join("note.txt");
        let txt_doc = EditableDocument::RichText {
            format: "txt".into(),
            html: "<p>Hello</p><p>World</p>".into(),
            plain_text: "Hello\n\nWorld".into(),
            page_meta: None,
        };
        save_editable_document(&txt_path.to_string_lossy(), &txt_doc).unwrap();
        let loaded_txt = load_editable_document(&txt_path.to_string_lossy()).unwrap();
        match loaded_txt {
            EditableDocument::RichText { plain_text, html, .. } => {
                assert!(plain_text.contains("Hello"));
                assert!(html.contains("<p>Hello</p>"));
            }
            _ => panic!("Expected RichText"),
        }

        // MD
        let md_path = d.join("doc.md");
        fs::write(&md_path, "# Title\n\nSome **bold** and *italic* text.\n\n- Item A\n- Item B\n")
            .unwrap();
        let loaded_md = load_editable_document(&md_path.to_string_lossy()).unwrap();
        match &loaded_md {
            EditableDocument::RichText { html, .. } => {
                assert!(html.contains("<h1>Title</h1>"));
                assert!(html.contains("<strong>bold</strong>"));
                assert!(html.contains("<em>italic</em>"));
                assert!(html.contains("<li>Item A</li>"));
            }
            _ => panic!("Expected RichText"),
        }
        let md_out = d.join("doc_out.md");
        save_editable_document(&md_out.to_string_lossy(), &loaded_md).unwrap();
        let md_saved = fs::read_to_string(&md_out).unwrap();
        assert!(md_saved.contains("# Title"));
        assert!(md_saved.contains("**bold**"));

        // HTML (verify <script> stripped on load)
        let html_path = d.join("page.html");
        fs::write(
            &html_path,
            "<html><body><script>alert(1)</script><p>Safe content</p></body></html>",
        )
        .unwrap();
        let loaded_html = load_editable_document(&html_path.to_string_lossy()).unwrap();
        match &loaded_html {
            EditableDocument::RichText { html, .. } => {
                assert!(!html.contains("<script"));
                assert!(html.contains("Safe content"));
            }
            _ => panic!("Expected RichText"),
        }
        let html_out = d.join("page_out.html");
        save_editable_document(&html_out.to_string_lossy(), &loaded_html).unwrap();
        assert!(fs::read_to_string(&html_out).unwrap().contains("<!DOCTYPE html>"));

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_docx_roundtrip_headings_bold_list_table() {
        let d = temp_dir();
        let docx_path = d.join("rich.docx");
        let original_html = "<h1>Report</h1><p>This is <strong>bold</strong> and <em>italic</em> and <u>under</u>.</p><ul><li>First</li><li>Second</li></ul><table><tr><th>Name</th><th>Score</th></tr><tr><td>Ana</td><td>98</td></tr></table>";

        let doc = EditableDocument::RichText {
            format: "docx".into(),
            html: original_html.into(),
            plain_text: String::new(),
            page_meta: None,
        };
        save_editable_document(&docx_path.to_string_lossy(), &doc).unwrap();
        let loaded = load_editable_document(&docx_path.to_string_lossy()).unwrap();
        match loaded {
            EditableDocument::RichText { html, plain_text, .. } => {
                assert!(html.contains("<h1") && html.contains(">Report</h1>"), "got: {html}");
                assert!(html.contains("<strong>bold</strong>"), "got: {html}");
                assert!(html.contains("<em>italic</em>"), "got: {html}");
                assert!(html.contains("<u>under</u>"), "got: {html}");
                assert!(html.contains("<li") && html.contains(">First</li>"), "got: {html}");
                assert!(html.contains("<table"), "got: {html}");
                assert!(html.contains("Ana") && html.contains("98"), "got: {html}");
                assert!(plain_text.contains("Report"));
            }
            _ => panic!("Expected RichText"),
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_xlsx_and_csv_roundtrips() {
        let d = temp_dir();
        let sheets = vec![
            SheetData {
                name: "Sales".into(),
                rows: vec![
                    vec!["Item".into(), "Qty".into(), "Code".into()],
                    vec!["Widget".into(), "42".into(), "00123".into()],
                ],
            },
            SheetData {
                name: "Summary".into(),
                rows: vec![vec!["Total".into(), "42.5".into()]],
            },
        ];
        let xlsx_path = d.join("data.xlsx");
        save_editable_document(
            &xlsx_path.to_string_lossy(),
            &EditableDocument::Spreadsheet {
                format: "xlsx".into(),
                sheets: sheets.clone(),
            },
        )
        .unwrap();

        let loaded_xlsx = load_editable_document(&xlsx_path.to_string_lossy()).unwrap();
        match loaded_xlsx {
            EditableDocument::Spreadsheet { sheets: s, .. } => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].name, "Sales");
                assert_eq!(s[0].rows[1][1], "42");
                assert_eq!(s[0].rows[1][2], "00123"); // leading zero preserved as string
                assert_eq!(s[1].rows[0][1], "42.5");
            }
            _ => panic!("Expected Spreadsheet"),
        }

        let csv_path = d.join("data.csv");
        save_editable_document(
            &csv_path.to_string_lossy(),
            &EditableDocument::Spreadsheet {
                format: "csv".into(),
                sheets: vec![sheets[0].clone()],
            },
        )
        .unwrap();
        let loaded_csv = load_editable_document(&csv_path.to_string_lossy()).unwrap();
        match loaded_csv {
            EditableDocument::Spreadsheet { sheets: s, .. } => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].rows[1][0], "Widget");
                assert_eq!(s[0].rows[1][1], "42");
            }
            _ => panic!("Expected Spreadsheet"),
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_pptx_roundtrip_multiple_slides() {
        let d = temp_dir();
        let pptx_path = d.join("deck.pptx");
        let slides = vec![
            SlideData {
                index: 1,
                title: "Welcome".into(),
                body: "First line\nSecond line".into(),
            },
            SlideData {
                index: 2,
                title: "Results".into(),
                body: "Revenue grew 35%".into(),
            },
        ];
        save_editable_document(
            &pptx_path.to_string_lossy(),
            &EditableDocument::Presentation {
                format: "pptx".into(),
                slides: slides.clone(),
            },
        )
        .unwrap();
        let loaded = load_editable_document(&pptx_path.to_string_lossy()).unwrap();
        match loaded {
            EditableDocument::Presentation { slides: s, .. } => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].title, "Welcome");
                assert!(s[0].body.contains("First line"));
                assert_eq!(s[1].title, "Results");
                assert!(s[1].body.contains("35%"));
            }
            _ => panic!("Expected Presentation"),
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_convert_pdf_for_edit_txt_and_docx() {
        let d = temp_dir();
        let pdf = d.join("sample.pdf");
        create_sample_pdf(&pdf, &["Chapter One\nHello PDF Edit", "Chapter Two\nPage two body"]);

        let txt_out = d.join("sample.txt");
        convert_pdf_for_edit(&pdf.to_string_lossy(), "txt", Some(&txt_out.to_string_lossy()))
            .unwrap();
        let txt_content = fs::read_to_string(&txt_out).unwrap();
        assert!(txt_content.contains("Hello PDF Edit"));
        assert!(txt_content.contains("Page two body"));

        let docx_out = d.join("sample.docx");
        convert_pdf_for_edit(&pdf.to_string_lossy(), "docx", Some(&docx_out.to_string_lossy()))
            .unwrap();
        let loaded_docx = load_editable_document(&docx_out.to_string_lossy()).unwrap();
        match loaded_docx {
            EditableDocument::RichText { plain_text, .. } => {
                assert!(plain_text.contains("Hello PDF Edit"));
            }
            _ => panic!("Expected RichText from converted DOCX"),
        }

        let xlsx_out = d.join("sample.xlsx");
        convert_pdf_for_edit(&pdf.to_string_lossy(), "xlsx", Some(&xlsx_out.to_string_lossy()))
            .unwrap();
        let loaded_xlsx = load_editable_document(&xlsx_out.to_string_lossy()).unwrap();
        assert!(matches!(loaded_xlsx, EditableDocument::Spreadsheet { .. }));

        let pptx_out = d.join("sample.pptx");
        convert_pdf_for_edit(&pdf.to_string_lossy(), "pptx", Some(&pptx_out.to_string_lossy()))
            .unwrap();
        let loaded_pptx = load_editable_document(&pptx_out.to_string_lossy()).unwrap();
        match loaded_pptx {
            EditableDocument::Presentation { slides, .. } => {
                assert_eq!(slides.len(), 2);
                assert!(slides[0].title.contains("Chapter One"));
            }
            _ => panic!("Expected Presentation from converted PPTX"),
        }

        let _ = fs::remove_dir_all(&d);
    }

    fn contains_hex_near(haystack: &str, target: (u8, u8, u8), tol: i16) -> bool {
        let re = Regex::new(r"#([0-9A-Fa-f]{6})").unwrap();
        for cap in re.captures_iter(haystack) {
            let h = &cap[1];
            let r = u8::from_str_radix(&h[0..2], 16).unwrap() as i16;
            let g = u8::from_str_radix(&h[2..4], 16).unwrap() as i16;
            let b = u8::from_str_radix(&h[4..6], 16).unwrap() as i16;
            if (r - target.0 as i16).abs() <= tol
                && (g - target.1 as i16).abs() <= tol
                && (b - target.2 as i16).abs() <= tol
            {
                return true;
            }
        }
        false
    }

    fn build_rich_synthetic_pdf(path: &Path) {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let font_regular = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let font_bold = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica-Bold",
        });

        // Create a 40x24 colorful RGB image XObject
        let w: u32 = 40;
        let h: u32 = 24;
        let mut rgb_bytes = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w) as u8;
                let g = ((y * 255) / h) as u8;
                let b = 180u8;
                rgb_bytes.extend_from_slice(&[r, g, b]);
            }
        }
        let img_stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => w as i64,
                "Height" => h as i64,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            rgb_bytes,
        );
        let img_id = doc.add_object(img_stream);

        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_regular,
                "F2" => font_bold,
            },
            "XObject" => dictionary! {
                "Im1" => img_id,
            },
        });

        let ops = vec![
            // Large blue heading (0, 0.25, 0.85) -> ~(0, 64, 217) #0040D9
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![0.0.into(), 0.25.into(), 0.85.into()]),
            Operation::new("Tf", vec!["F2".into(), 24.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new("Tj", vec![Object::string_literal("Project Report")]),
            Operation::new("ET", vec![]),
            // Red body text (0.85, 0.1, 0.1) -> ~(217, 26, 26) #D91A1A
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![0.85.into(), 0.1.into(), 0.1.into()]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 680.into()]),
            Operation::new("Tj", vec![Object::string_literal("Critical status update in red.")]),
            Operation::new("ET", vec![]),
            // Solid dark-blue banner rectangle (0.06, 0.20, 0.45) -> ~(15, 51, 115) #0F3373
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.06.into(), 0.20.into(), 0.45.into()]),
            Operation::new("re", vec![72.into(), 620.into(), 468.into(), 28.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
            // White text inside banner
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]),
            Operation::new("Tf", vec!["F2".into(), 13.into()]),
            Operation::new("Td", vec![82.into(), 629.into()]),
            Operation::new("Tj", vec![Object::string_literal("Executive Summary Banner")]),
            Operation::new("ET", vec![]),
            // Embedded image XObject placed at (72, 500) scaled to 160x96 pt
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    160.into(),
                    0.into(),
                    0.into(),
                    96.into(),
                    72.into(),
                    500.into(),
                ],
            ),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
        ];

        let content_bytes = Content { operations: ops }.encode().unwrap();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.compress();
        doc.save(path).unwrap();
    }

    #[test]
    fn test_pdf_to_docx_preserves_colors_shading_fonts_and_images() {
        let d = temp_dir();
        let pdf_path = d.join("rich_visual.pdf");
        build_rich_synthetic_pdf(&pdf_path);

        let docx_out = d.join("rich_visual.docx");
        convert_pdf_for_edit(
            &pdf_path.to_string_lossy(),
            "docx",
            Some(&docx_out.to_string_lossy()),
        )
        .unwrap();

        let loaded = load_editable_document(&docx_out.to_string_lossy()).unwrap();
        let html = match &loaded {
            EditableDocument::RichText { html, plain_text, .. } => {
                assert!(plain_text.contains("Project Report"), "plain: {plain_text}");
                assert!(plain_text.contains("Critical status update"), "plain: {plain_text}");
                assert!(plain_text.contains("Executive Summary Banner"), "plain: {plain_text}");
                html.clone()
            }
            _ => panic!("Expected RichText from converted DOCX"),
        };

        assert!(
            contains_hex_near(&html, (0, 64, 217), 3),
            "expected blue heading color in HTML: {html}"
        );
        assert!(
            contains_hex_near(&html, (217, 26, 26), 3),
            "expected red body color in HTML: {html}"
        );
        assert!(
            html.contains("background-color:#") && contains_hex_near(&html, (15, 51, 115), 3),
            "expected dark-blue banner background shading in HTML: {html}"
        );
        assert!(
            html.contains("font-size:24pt") && html.contains("font-size:12pt"),
            "expected font sizes in pt in HTML: {html}"
        );
        assert!(
            html.contains(r#"<img src="data:image/png;base64,"#),
            "expected embedded PNG data URL image in HTML: {html}"
        );

        // Save -> load roundtrip confirming styles, shading, fonts, and inline image all survive!
        let docx_rt = d.join("rich_visual_rt.docx");
        save_editable_document(&docx_rt.to_string_lossy(), &loaded).unwrap();
        let reloaded = load_editable_document(&docx_rt.to_string_lossy()).unwrap();
        let rt_html = match reloaded {
            EditableDocument::RichText { html, .. } => html,
            _ => panic!("Expected RichText from roundtripped DOCX"),
        };

        assert!(
            contains_hex_near(&rt_html, (0, 64, 217), 3),
            "roundtrip lost blue color: {rt_html}"
        );
        assert!(
            contains_hex_near(&rt_html, (217, 26, 26), 3),
            "roundtrip lost red color: {rt_html}"
        );
        assert!(
            rt_html.contains("background-color:#") && contains_hex_near(&rt_html, (15, 51, 115), 3),
            "roundtrip lost banner background shading: {rt_html}"
        );
        assert!(
            rt_html.contains("font-size:24pt") && rt_html.contains("font-size:12pt"),
            "roundtrip lost font sizes: {rt_html}"
        );
        assert!(
            rt_html.contains(r#"<img src="data:image/png;base64,"#),
            "roundtrip lost embedded PNG image: {rt_html}"
        );

        // Also verify HTML export preserves the same rich output.
        let html_out = d.join("rich_visual.html");
        convert_pdf_for_edit(
            &pdf_path.to_string_lossy(),
            "html",
            Some(&html_out.to_string_lossy()),
        )
        .unwrap();
        let html_file = fs::read_to_string(&html_out).unwrap();
        assert!(html_file.contains("<!DOCTYPE html>"));
        assert!(html_file.contains(r#"<img src="data:image/png;base64,"#));
        assert!(contains_hex_near(&html_file, (15, 51, 115), 3));

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_benchmarks_docx_xlsx_pptx_roundtrip() {
        use ralvah_pdf::layout::test_helpers::*;
        let d = temp_dir();

        // Benchmark 1: Horizontal-only 5-col table -> DOCX roundtrip
        let b1_pdf = d.join("b1.pdf");
        build_benchmark1_exam_pdf(&b1_pdf);
        let b1_docx = d.join("b1.docx");
        convert_pdf_for_edit(&b1_pdf.to_string_lossy(), "docx", Some(&b1_docx.to_string_lossy())).unwrap();
        let b1_loaded = load_editable_document(&b1_docx.to_string_lossy()).unwrap();
        match &b1_loaded {
            EditableDocument::RichText { html, page_meta, .. } => {
                assert!(page_meta.is_some(), "expected page_meta on converted DOCX");
                assert!(html.contains(r#"data-border-style="horizontal""#), "expected horizontal border style: {html}");
                assert!(html.contains("Pures o mazamorras") && html.contains("aceite"), "expected merged cell text: {html}");
                assert!(html.contains("<ul>"), "expected bullet list: {html}");
            }
            _ => panic!("Expected RichText"),
        }

        // Benchmark 1 -> styled XLSX
        let b1_xlsx = d.join("b1.xlsx");
        convert_pdf_for_edit(&b1_pdf.to_string_lossy(), "xlsx", Some(&b1_xlsx.to_string_lossy())).unwrap();
        let b1_xl_loaded = load_editable_document(&b1_xlsx.to_string_lossy()).unwrap();
        match b1_xl_loaded {
            EditableDocument::Spreadsheet { sheets, .. } => {
                assert_eq!(sheets.len(), 1);
                assert_eq!(sheets[0].rows.len(), 3, "expected 3 structured rows in XLSX: {:?}", sheets[0].rows);
                assert_eq!(sheets[0].rows[0].len(), 5, "expected 5 columns in XLSX");
            }
            _ => panic!("Expected Spreadsheet"),
        }

        // Benchmark 2: Invoice -> DOCX roundtrip (grid + colspan + callout + underline + strike + image)
        let b2_pdf = d.join("b2.pdf");
        build_benchmark2_invoice_pdf(&b2_pdf);
        let b2_docx = d.join("b2.docx");
        convert_pdf_for_edit(&b2_pdf.to_string_lossy(), "docx", Some(&b2_docx.to_string_lossy())).unwrap();
        let b2_loaded = load_editable_document(&b2_docx.to_string_lossy()).unwrap();
        match &b2_loaded {
            EditableDocument::RichText { html, .. } => {
                assert!(html.contains(r#"data-border-style="grid""#), "expected grid table: {html}");
                assert!(html.contains(r#"colspan="2""#), "expected colspan=2: {html}");
                assert!(html.contains(r#"data-callout="true""#), "expected callout roundtrip: {html}");
                assert!(html.contains("<u>"), "expected underline roundtrip: {html}");
                assert!(html.contains("<s>"), "expected strike roundtrip: {html}");
                assert!(html.contains("data-pdf-w-pt=\"96\""), "expected exact image width roundtrip: {html}");
            }
            _ => panic!("Expected RichText"),
        }

        // Benchmark 2 -> visual PPTX
        let b2_pptx = d.join("b2.pptx");
        convert_pdf_for_edit(&b2_pdf.to_string_lossy(), "pptx", Some(&b2_pptx.to_string_lossy())).unwrap();
        let zip_file = fs::File::open(&b2_pptx).unwrap();
        let mut archive = ZipArchive::new(zip_file).unwrap();
        let mut slide_xml = String::new();
        archive.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut slide_xml).unwrap();
        assert!(slide_xml.contains("<p:pic>"), "expected embedded image in visual PPTX");
        assert!(slide_xml.contains("INVOICE #2026-0042"), "expected title in visual PPTX");

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_docx_page_break_before_and_after_positioning() {
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pageBreakBefore/></w:pPr><w:r><w:t>First page</w:t></w:r></w:p>
    <w:p><w:r><w:t>End of first</w:t><w:br w:type="page"/></w:r></w:p>
    <w:p><w:r><w:br w:type="page"/></w:r></w:p>
    <w:p><w:r><w:t>Second page</w:t></w:r></w:p>
    <w:p><w:pPr><w:pageBreakBefore/></w:pPr><w:r><w:t>Third page</w:t></w:r></w:p>
  </w:body>
</w:document>"#;

        let tmp = std::env::temp_dir().join(format!("ralvah_pb_test_{}.docx", Uuid::new_v4()));
        {
            let file = fs::File::create(&tmp).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(doc_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let (html, _plain, _meta) = parse_docx_bytes(&tmp.to_string_lossy()).unwrap();
        let _ = fs::remove_file(&tmp);

        assert!(!html.trim_start().starts_with("<hr"), "Must not emit leading page break: {html}");
        let pb_count = html.matches(r#"<hr data-page-break="true" />"#).count();
        assert_eq!(pb_count, 2, "Expected exactly 2 non-duplicate page breaks, got {pb_count}: {html}");

        let pos_first = html.find("First page").unwrap();
        let pos_end_first = html.find("End of first").unwrap();
        let pos_pb1 = html.find(r#"<hr data-page-break="true" />"#).unwrap();
        let pos_second = html.find("Second page").unwrap();
        let pos_pb2 = html.rfind(r#"<hr data-page-break="true" />"#).unwrap();
        let pos_third = html.find("Third page").unwrap();

        assert!(pos_first < pos_end_first && pos_end_first < pos_pb1 && pos_pb1 < pos_second,
            "Break 1 should sit AFTER 'End of first' and BEFORE 'Second page': {html}");
        assert!(pos_second < pos_pb2 && pos_pb2 < pos_third,
            "Break 2 should sit BEFORE 'Third page': {html}");
    }

    #[test]
    fn test_docx_landscape_pgsz_parsed() {
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Landscape sheet</w:t></w:r></w:p>
    <w:sectPr><w:pgSz w:w="11906" w:h="16838" w:orient="landscape"/></w:sectPr>
  </w:body>
</w:document>"#;

        let tmp = std::env::temp_dir().join(format!("ralvah_land_test_{}.docx", Uuid::new_v4()));
        {
            let file = fs::File::create(&tmp).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(doc_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let (_html, _plain, meta) = parse_docx_bytes(&tmp.to_string_lossy()).unwrap();
        let _ = fs::remove_file(&tmp);
        let m = meta.expect("page_meta should be parsed");
        assert!(m.width_pt > m.height_pt, "Expected landscape width > height, got {m:?}");
        assert!((m.width_pt - 841.9).abs() < 1.0);
        assert!((m.height_pt - 595.3).abs() < 1.0);
    }
}
