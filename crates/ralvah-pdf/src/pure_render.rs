//! Pure-Rust PDF page rasterization powered by `hayro` (no C/C++ binaries required).

use crate::error::{PdfError, PdfResult};
use crate::ops::{MAX_RENDER_DIM, MAX_RENDER_PIXELS};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use image::{Rgb, RgbImage};
use std::fs;
use std::path::Path;

fn compute_clamped_scale(w_pt: f32, h_pt: f32, dpi: u32) -> (f32, f32) {
    let base_scale = (dpi.clamp(36, 600) as f32) / 72.0;
    let safe_w = w_pt.max(1.0);
    let safe_h = h_pt.max(1.0);
    let mut target_w = (safe_w * base_scale).round().max(16.0);
    let mut target_h = (safe_h * base_scale).round().max(16.0);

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

    (target_w / safe_w, target_h / safe_h)
}

/// Render all pages of an in-memory PDF into white-backed RGB images using pure-Rust `hayro`.
/// Returns `(image, width_pt, height_pt)` per page.
pub fn render_pdf_bytes_to_rgb_pure(
    pdf_bytes: &[u8],
    dpi: u32,
) -> PdfResult<Vec<(RgbImage, f32, f32)>> {
    let pdf = Pdf::new(pdf_bytes.to_vec())
        .map_err(|e| PdfError::Render(format!("Failed to parse PDF with hayro: {e:?}")))?;
    let cache = RenderCache::new();
    let interp_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();

    let pages = pdf.pages();
    let mut out = Vec::with_capacity(pages.len());
    for page in pages.iter() {
        let (w_pt, h_pt) = page.render_dimensions();
        let (x_scale, y_scale) = compute_clamped_scale(w_pt, h_pt, dpi);
        let pixmap_settings = PixmapSettings {
            x_scale,
            y_scale,
            bg_color: WHITE,
        };
        let pixmap = hayro::render(
            page,
            &cache,
            &interp_settings,
            &render_settings,
            &pixmap_settings,
        );
        let w = u32::from(pixmap.width());
        let h = u32::from(pixmap.height());
        let mut rgb = RgbImage::new(w, h);
        for (dst, px) in rgb.pixels_mut().zip(pixmap.data().iter()) {
            // Composite premultiplied RGBA8 onto white in case any pixel stays translucent.
            let inv_a = 255u8.saturating_sub(px.a);
            *dst = Rgb([
                px.r.saturating_add(inv_a),
                px.g.saturating_add(inv_a),
                px.b.saturating_add(inv_a),
            ]);
        }
        out.push((rgb, w_pt.max(1.0), h_pt.max(1.0)));
    }
    Ok(out)
}

/// Render all pages of a PDF file into white-backed RGB images using pure-Rust `hayro`.
/// Returns `(image, width_pt, height_pt)` per page.
pub fn render_pdf_pages_to_rgb_pure(
    path: impl AsRef<Path>,
    dpi: u32,
) -> PdfResult<Vec<(RgbImage, f32, f32)>> {
    let path = path.as_ref();
    let bytes = fs::read(path)
        .map_err(|e| PdfError::Io(format!("Failed to read PDF '{}': {e}", path.display())))?;
    render_pdf_bytes_to_rgb_pure(&bytes, dpi)
}
