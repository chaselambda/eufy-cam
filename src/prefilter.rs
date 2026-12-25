//! Change detector with a cached verdict (ported from lib/pre-filter.js).
//!
//! We store the doorstep crop of the last frame the model actually
//! classified, plus the model's answer for it. A new frame that looks the
//! same reuses the answer and skips the API call; a changed frame triggers a
//! real classification, which then becomes the new reference.

use crate::detector::Detection;
use anyhow::{bail, Result};
use base64::Engine;
use image::DynamicImage;
use serde_json::{json, Value};
use std::path::Path;

const SMALL_WIDTH: u32 = 160;
// Fraction of pixels that must differ (by > PIXEL_DIFF_STDDEVS after
// brightness normalization) to count as a scene change. Tuned on a week of
// labeled frames: looser settings missed small envelopes.
const PIXEL_DIFF_STDDEVS: f32 = 0.5;
const CHANGED_FRACTION_THRESHOLD: f64 = 0.01;
// Safety valve: force a real classification if the reference is older than
// this, so any stuck state self-corrects.
const MAX_REFERENCE_AGE_MS: i64 = 60 * 60 * 1000;
const REFERENCE_FILE: &str = "./data/prefilter-reference.json";

pub struct Crop {
    pub pixels: Vec<f32>,
    pub width: u32,
    pub height: u32,
}

pub struct Check {
    pub score: Option<f64>,
    pub reason: &'static str,
    pub cached: Option<Detection>,
    pub crop: Option<Crop>,
}

/// Small grayscale doorstep crop with brightness/contrast normalized.
pub fn normalized_crop(img: &DynamicImage) -> Result<Crop> {
    let g = crate::image_proc::small_gray_crop(img, SMALL_WIDTH)?;
    let data = g.as_raw();
    let n = data.len() as f64;
    let mean = data.iter().map(|&v| v as f64).sum::<f64>() / n;
    let var = data.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / n;
    // Floor the contrast so a washed-out frame (fog, IR washout) doesn't
    // amplify sensor noise past the change threshold and defeat all caching.
    let std = var.sqrt().max(8.0);
    let pixels = data.iter().map(|&v| ((v as f64 - mean) / std) as f32).collect();
    Ok(Crop { pixels, width: g.width(), height: g.height() })
}

fn fail_open(reason: &'static str, crop: Option<Crop>) -> Check {
    Check { score: None, reason, cached: None, crop }
}

/// Compare the frame against the stored reference. Fails open: any error,
/// missing reference, or stale reference means "changed".
pub fn check_change(img: &DynamicImage) -> Check {
    match try_check(img) {
        Ok(c) => c,
        Err(e) => {
            crate::warn!(format!("Pre-filter check failed, calling model: {e}"));
            fail_open("prefilter_error", None)
        }
    }
}

fn try_check(img: &DynamicImage) -> Result<Check> {
    let Ok(text) = std::fs::read_to_string(REFERENCE_FILE) else {
        return Ok(fail_open("no_reference", None));
    };
    let meta: Value = serde_json::from_str(&text)?;
    let ts = meta["timestamp"].as_str().unwrap_or_default();
    let Ok(ts) = chrono::DateTime::parse_from_rfc3339(ts) else { bail!("bad reference timestamp") };
    let age = chrono::Utc::now().timestamp_millis() - ts.timestamp_millis();
    // A future timestamp (clock stepped backward) must count as stale too.
    if !(0..MAX_REFERENCE_AGE_MS).contains(&age) {
        return Ok(fail_open("reference_stale", None));
    }
    let current = normalized_crop(img)?;
    if meta["width"].as_u64() != Some(current.width as u64) || meta["height"].as_u64() != Some(current.height as u64) {
        return Ok(fail_open("dimension_mismatch", Some(current)));
    }
    let raw = base64::engine::general_purpose::STANDARD.decode(meta["pixels"].as_str().unwrap_or_default())?;
    if raw.len() != current.pixels.len() * 4 {
        return Ok(fail_open("size_mismatch", Some(current)));
    }
    let changed = raw
        .chunks_exact(4)
        .zip(&current.pixels)
        .filter(|(b, &c)| (c - f32::from_le_bytes([b[0], b[1], b[2], b[3]])).abs() > PIXEL_DIFF_STDDEVS)
        .count();
    let score = changed as f64 / current.pixels.len() as f64;
    if score > CHANGED_FRACTION_THRESHOLD {
        return Ok(Check { score: Some(score), reason: "scene_changed", cached: None, crop: Some(current) });
    }
    let cached: Detection = serde_json::from_value(meta["result"].clone())?;
    Ok(Check { score: Some(score), reason: "unchanged", cached: Some(cached), crop: Some(current) })
}

/// Store this frame's crop and verdict as the new reference. Failures only
/// cost an extra model call next frame, so they are logged, not raised.
pub fn save_reference(img: &DynamicImage, result: &Detection, crop: Option<Crop>) {
    let r = (|| -> Result<()> {
        let crop = match crop {
            Some(c) => c,
            None => normalized_crop(img)?,
        };
        let bytes: Vec<u8> = crop.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let body = json!({
            "timestamp": crate::util::iso_now(),
            "width": crop.width,
            "height": crop.height,
            "result": result,
            "pixels": base64::engine::general_purpose::STANDARD.encode(bytes),
        });
        std::fs::create_dir_all("./data")?;
        // Single file, written atomically, so verdict and pixels can't tear.
        let tmp = Path::new(REFERENCE_FILE).with_extension("json.tmp");
        std::fs::write(&tmp, body.to_string())?;
        std::fs::rename(tmp, REFERENCE_FILE)?;
        Ok(())
    })();
    if let Err(e) = r {
        crate::warn!(format!("Could not save pre-filter reference: {e}"));
    }
}
