//! Frame geometry shared by the vision model input and the pre-filter, plus
//! the annotated-image overlay. Ported from lib/image-processor.js (sharp).

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use anyhow::{bail, Context, Result};
use image::{codecs::jpeg::JpegEncoder, imageops, DynamicImage, GrayImage, Rgb, RgbImage};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Proportions based on the 1600x2300 frame: the bottom camera of the dual
/// lens, minus part of the sidewalk.
pub const CROP_START_RATIO: f64 = 1500.0 / 2300.0;

const TEXT_PADDING: i32 = 20;
const LINE_HEIGHT: i32 = 24;
const FONT_SIZE: f32 = 18.0;
const MAX_CHARS_PER_LINE: usize = 50;
const JPEG_QUALITY: u8 = 80;

/// Width the doorstep crop is scaled to before it goes to the vision model.
/// Gemini bills 258 tokens per 768x768 tile but only 258 total when both
/// dimensions are <= 384, so width drives the per-call input cost.
pub fn target_width() -> u32 {
    std::env::var("DETECT_TARGET_WIDTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&w| w > 0)
        .unwrap_or(480)
}

pub fn load(path: &Path) -> Result<DynamicImage> {
    image::open(path).with_context(|| format!("decoding {}", path.display()))
}

/// The doorstep region the model classifies. Both the model input and the
/// pre-filter build on this so their geometry cannot diverge.
pub fn bottom_crop(img: &DynamicImage) -> Result<DynamicImage> {
    let (w, h) = (img.width(), img.height());
    let start = (h as f64 * CROP_START_RATIO).round() as u32;
    if start >= h {
        bail!("Image height ({h}) results in no crop area");
    }
    Ok(img.crop_imm(0, start, w, h - start))
}

fn resize_to_width(img: &DynamicImage, width: u32) -> DynamicImage {
    let height = ((img.height() as f64 * width as f64 / img.width() as f64).round() as u32).max(1);
    img.resize_exact(width, height, imageops::FilterType::Lanczos3)
}

pub fn encode_jpeg(img: &RgbImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(img)?;
    Ok(out)
}

/// Model input: doorstep crop scaled to `target_width()`, as JPEG.
pub fn crop_and_scale(img: &DynamicImage) -> Result<(Vec<u8>, u32, u32)> {
    let scaled = resize_to_width(&bottom_crop(img)?, target_width()).to_rgb8();
    Ok((encode_jpeg(&scaled)?, scaled.width(), scaled.height()))
}

/// Small grayscale doorstep crop for the pre-filter.
pub fn small_gray_crop(img: &DynamicImage, width: u32) -> Result<GrayImage> {
    Ok(resize_to_width(&bottom_crop(img)?, width).to_luma8())
}

fn wrap_text(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        let candidate = format!("{cur} {word}").trim().to_string();
        if candidate.chars().count() <= MAX_CHARS_PER_LINE {
            cur = candidate;
        } else {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn load_font(candidates: &[&str]) -> Option<FontVec> {
    candidates
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .and_then(|b| FontVec::try_from_vec(b).ok())
}

/// DejaVu is what fontconfig gave sharp for "Arial, sans-serif" on the server.
fn fonts() -> &'static (Option<FontVec>, Option<FontVec>) {
    static F: OnceLock<(Option<FontVec>, Option<FontVec>)> = OnceLock::new();
    F.get_or_init(|| {
        let regular = load_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/Library/Fonts/Arial.ttf",
        ]);
        let bold = load_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ]);
        (regular, bold)
    })
}

fn draw_text(img: &mut RgbImage, font: &FontVec, x: i32, baseline: i32, color: [u8; 3], text: &str) {
    // SVG font-size is the em size; convert to ab_glyph's ascent-descent scale.
    let em = font.units_per_em().unwrap_or(2048.0);
    let scale = PxScale::from(FONT_SIZE * font.height_unscaled() / em);
    let sf = font.as_scaled(scale);
    let mut caret = x as f32;
    let mut prev = None;
    for ch in text.chars() {
        let id = font.glyph_id(ch);
        if let Some(p) = prev {
            caret += sf.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, ab_glyph::point(caret, baseline as f32));
        caret += sf.h_advance(id);
        prev = Some(id);
        if let Some(outline) = font.outline_glyph(glyph) {
            let b = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                let px = b.min.x as i32 + gx as i32;
                let py = b.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= img.width() as i32 || py >= img.height() as i32 {
                    return;
                }
                let p = img.get_pixel_mut(px as u32, py as u32);
                for c in 0..3 {
                    p.0[c] = (p.0[c] as f32 * (1.0 - cov) + color[c] as f32 * cov).round() as u8;
                }
            });
        }
    }
}

pub struct Verdict<'a> {
    pub package_detected: bool,
    pub confidence: &'a str,
    pub description: &'a str,
}

/// Darken the top of the frame and print the verdict on it; saved to the
/// sibling `snapshots_annotated` folder. Returns the output path.
pub fn add_text_overlay(img: &DynamicImage, input_path: &Path, v: &Verdict) -> Result<PathBuf> {
    let dir = input_path.parent().unwrap_or(Path::new("."));
    let annotated_dir = dir.parent().unwrap_or(Path::new(".")).join("snapshots_annotated");
    std::fs::create_dir_all(&annotated_dir)?;
    let stem = input_path.file_stem().and_then(|s| s.to_str()).unwrap_or("frame");
    let out_path = annotated_dir.join(format!("{stem}_annotated.jpg"));

    let mut rgb = img.to_rgb8();
    let overlay_h = ((rgb.height() as f64 * CROP_START_RATIO).round() as u32).min(rgb.height());
    for y in 0..overlay_h {
        for x in 0..rgb.width() {
            let p = rgb.get_pixel_mut(x, y);
            *p = Rgb([
                (p.0[0] as f32 * 0.3).round() as u8,
                (p.0[1] as f32 * 0.3).round() as u8,
                (p.0[2] as f32 * 0.3).round() as u8,
            ]);
        }
    }
    let (regular, bold) = fonts();
    if let Some(regular) = regular {
        let bold = bold.as_ref().unwrap_or(regular);
        let (decision, color) = if v.package_detected {
            ("PACKAGE DETECTED", [0x00, 0xFF, 0x00])
        } else {
            ("NO PACKAGE", [0xFF, 0x66, 0x00])
        };
        let mut y = TEXT_PADDING + LINE_HEIGHT;
        draw_text(&mut rgb, bold, TEXT_PADDING, y, color, decision);
        y += LINE_HEIGHT;
        draw_text(&mut rgb, regular, TEXT_PADDING, y, [0xFF; 3], &format!("({} confidence)", v.confidence));
        y += LINE_HEIGHT;
        for line in wrap_text(v.description) {
            draw_text(&mut rgb, regular, TEXT_PADDING, y, [0xCC; 3], &line);
            y += LINE_HEIGHT - 5;
        }
    } else {
        crate::warn!("No font found for overlay text; saving darkened frame only");
    }
    std::fs::write(&out_path, encode_jpeg(&rgb)?)?;
    Ok(out_path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn wrap() {
        let l = super::wrap_text("a b c");
        assert_eq!(l, vec!["a b c"]);
        let long = "word ".repeat(20);
        let l = super::wrap_text(long.trim());
        assert!(l.iter().all(|s| s.len() <= 50));
        assert_eq!(l.join(" "), long.trim());
    }
}
