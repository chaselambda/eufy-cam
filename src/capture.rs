//! Capture loop (ported from capture.js): grab a few seconds of livestream,
//! extract frames with ffmpeg, classify the latest one, publish the verdict.

use crate::detector::{Detection, Detector};
use crate::eufy::{p2p::VideoCodec, AuthError, Eufy};
use crate::{error, event, info, warn};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OUTPUT_ROOT: &str = "./captured";
const SNAPSHOTS_DIR: &str = "./captured/snapshots";
const VIDEOS_DIR: &str = "./captured/videos";
const COOLDOWN_STATE_FILE: &str = "./data/cooldown-state.json";
const IMAGE_STATE_FILE: &str = "./data/image-state.json";
const DATA_DIR: &str = "./data";
const CAPTURE_DURATION: Duration = Duration::from_millis(3000);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(30);
const RUN_ONCE_TIMEOUT: Duration = Duration::from_secs(90);
const AUTH_BACKOFF: Duration = Duration::from_secs(30 * 60);
const RECYCLE_AFTER_FAILURES: u32 = 5;
const MAX_FILE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const FFMPEG_QUALITY: &str = "2";
const SAVE_RAW_VIDEO: bool = true;
const TARGET_CAMERA_NAME: &str = "775";

struct State {
    eufy: Option<Eufy>,
    auth_error: Option<String>,
    consecutive_failures: u32,
    detector: Detector,
    username: String,
    password: String,
}

fn in_cooldown() -> bool {
    let text = match std::fs::read_to_string(COOLDOWN_STATE_FILE) {
        Ok(t) => t,
        Err(_) => {
            warn!("Cooldown state file not found, continuing with capture");
            return false;
        }
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(s) if s["inCooldown"] == json!(true) => {
            info!("In cooldown period, skipping capture", json!({"startedAt": s["startedAt"]}));
            true
        }
        Ok(_) => false,
        Err(e) => {
            warn!(format!("Error reading cooldown state: {e}, continuing with capture"));
            false
        }
    }
}

impl State {
    async fn ensure_connected(&mut self) -> Result<()> {
        let recycle = self.eufy.is_none()
            || self.auth_error.is_some()
            || self.consecutive_failures >= RECYCLE_AFTER_FAILURES;
        if recycle {
            if let Some(mut old) = self.eufy.take() {
                info!("Recycling Eufy client", json!({"consecutiveFailures": self.consecutive_failures}));
                old.close().await;
            }
            self.auth_error = None;
            self.consecutive_failures = 0;
            self.eufy = Some(Eufy::new(Path::new(DATA_DIR), &self.username, &self.password).await?);
        }
        let eufy = self.eufy.as_mut().unwrap();
        if !eufy.is_connected() {
            info!("Logging in to Eufy...");
            if let Err(e) = eufy.connect(TARGET_CAMERA_NAME).await {
                if let Some(a) = e.downcast_ref::<AuthError>() {
                    event!("capture_auth_failure", a.to_string());
                    if let AuthError::Captcha { id, image_data_url } = a {
                        save_captcha(id, image_data_url);
                    }
                    self.auth_error = Some(a.to_string());
                }
                return Err(e);
            }
            info!("Connected successfully!");
        }
        Ok(())
    }

    /// Stream for CAPTURE_DURATION into ffmpeg (and the raw file); returns
    /// the frame-file prefix.
    async fn capture_video(&mut self) -> Result<String> {
        event!("capture_start", "Starting capture process");
        for d in [OUTPUT_ROOT, SNAPSHOTS_DIR, VIDEOS_DIR] {
            std::fs::create_dir_all(d)?;
        }
        self.ensure_connected().await?;
        let eufy = self.eufy.as_ref().unwrap();
        let serial = eufy.target().map(|t| t.serial.clone()).unwrap_or_default();

        info!("Starting livestream to capture video...");
        let (mut frames, start_result) = eufy.start_livestream().await?;
        tokio::spawn(async move {
            if let Ok(code) = start_result.await {
                if code != 0 {
                    warn!("Livestream start command failed", json!({"returnCode": code}));
                }
            }
        });

        let first = match tokio::time::timeout(CAPTURE_TIMEOUT, frames.recv()).await {
            Ok(Some(f)) => f,
            Ok(None) => bail!("Livestream never started (P2P command likely aged out); no frames captured"),
            Err(_) => {
                error!("Capture timeout - stopping livestream");
                eufy.stop_livestream().await;
                bail!("Livestream never started (P2P command likely aged out); no frames captured");
            }
        };
        info!("Livestream started", json!({"device": TARGET_CAMERA_NAME}));
        let codec = crate::eufy::p2p::video_codec(&first);
        let ext = if codec == VideoCodec::H265 { "h265" } else { "h264" };
        let ts = chrono::Utc::now().timestamp_millis();
        let prefix = format!("{SNAPSHOTS_DIR}/frame_{serial}_{ts}_");

        let mut ffmpeg = tokio::process::Command::new("ffmpeg")
            .args(["-f", if codec == VideoCodec::H265 { "hevc" } else { "h264" }, "-i", "pipe:0"])
            .args(["-vf", "fps=1/1", "-q:v", FFMPEG_QUALITY])
            .arg(format!("{prefix}%03d.jpg"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("spawning ffmpeg")?;
        let mut stdin = ffmpeg.stdin.take().unwrap();
        let mut stderr = ffmpeg.stderr.take().unwrap();
        let stderr_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });
        let raw_path = format!("{VIDEOS_DIR}/capture_{serial}_{ts}.{ext}");
        let mut raw = if SAVE_RAW_VIDEO {
            match tokio::fs::File::create(&raw_path).await {
                Ok(f) => Some(f),
                Err(e) => {
                    warn!("Raw video write failed", json!({"error": e.to_string()}));
                    None
                }
            }
        } else {
            None
        };

        write_frame(&mut stdin, &mut raw, first).await;
        let deadline = tokio::time::Instant::now() + CAPTURE_DURATION;
        loop {
            match tokio::time::timeout_at(deadline, frames.recv()).await {
                Ok(Some(f)) => write_frame(&mut stdin, &mut raw, f).await,
                Ok(None) => {
                    warn!("Livestream ended before capture duration elapsed");
                    break;
                }
                Err(_) => break,
            }
        }
        info!(format!("Stopping capture after {} seconds...", CAPTURE_DURATION.as_secs()));
        // Dropping the receiver means late chunks have nowhere to go.
        drop(frames);
        drop(stdin);
        if let Some(mut f) = raw.take() {
            let _ = f.flush().await;
        }
        eufy.stop_livestream().await;

        match tokio::time::timeout(Duration::from_secs(15), ffmpeg.wait()).await {
            Ok(Ok(status)) => debug_ffmpeg(status, stderr_task.await.unwrap_or_default()),
            _ => {
                warn!("ffmpeg did not exit in time, killing it");
                let _ = ffmpeg.kill().await;
            }
        }
        info!("Capture complete!");
        info!(format!("Screenshots saved to: {prefix}*.jpg"));
        if SAVE_RAW_VIDEO {
            info!(format!("Raw video saved to: {raw_path}"));
        }
        Ok(prefix)
    }

    async fn run_once(&mut self) {
        if in_cooldown() {
            event!("capture_skipped", "Capture skipped due to cooldown");
            return;
        }
        crate::util::cleanup_old_files(Path::new(OUTPUT_ROOT), MAX_FILE_AGE);

        match self.capture_and_detect().await {
            Ok(detected) => {
                event!("capture_success", "Capture and detection complete", json!({"packageDetected": detected}));
                self.consecutive_failures = 0;
            }
            Err(e) => {
                self.consecutive_failures += 1;
                error!("Error during capture/detection", json!({
                    "error": format!("{e:#}"), "consecutiveFailures": self.consecutive_failures,
                }));
                event!("capture_error", "Capture or detection failed", json!({"error": format!("{e:#}")}));
            }
        }
        info!("Video capture completed successfully");
    }

    async fn capture_and_detect(&mut self) -> Result<bool> {
        // Hard bound so a hang anywhere in the Eufy session produces a
        // capture_error instead of deadlocking the loop.
        let prefix = tokio::time::timeout(RUN_ONCE_TIMEOUT, self.capture_video())
            .await
            .map_err(|_| anyhow!("captureVideo() exceeded {}ms", RUN_ONCE_TIMEOUT.as_millis()))??;
        let frame = find_latest_frame(&prefix).ok_or_else(|| anyhow!("ffmpeg produced no frames from livestream"))?;
        info!(format!("Analyzing latest frame: {}", frame.display()));
        let img = crate::image_proc::load(&frame)?;

        // Skip the model call when the scene is unchanged since the last
        // classified frame; reuse that frame's verdict instead.
        let pre = crate::prefilter::check_change(&img);
        let call_model = pre.cached.is_none();
        let result: Detection = match pre.cached.clone() {
            Some(c) => c,
            None => {
                let r = self.detector.detect(&img, &frame.display().to_string()).await?;
                // A full-frame fallback verdict describes a different region
                // than the doorstep crop the pre-filter compares; never cache it.
                if !r.used_full_frame {
                    crate::prefilter::save_reference(&img, &r, pre.crop);
                }
                r
            }
        };
        let detected = result.package_detected;
        event!("package_detection", "Package detection complete", json!({
            "detected": detected,
            "confidence": result.confidence,
            "description": result.description,
            "frame": frame.display().to_string(),
            "modelCalled": call_model,
            "preFilterScore": pre.score,
            "preFilterReason": pre.reason,
        }));

        let verdict = crate::image_proc::Verdict {
            package_detected: detected,
            confidence: &result.confidence,
            description: &result.description,
        };
        let annotated = match crate::image_proc::add_text_overlay(&img, &frame, &verdict) {
            Ok(p) => {
                info!(format!("Created annotated image: {}", p.display()));
                Some(p)
            }
            Err(e) => {
                warn!(format!("Could not add text overlay: {e}"));
                None
            }
        };
        drop(img);

        // Written on every detected cycle (cached verdicts included) so a
        // Slack notification fired later attaches the frame just captured.
        if detected {
            let send = annotated.unwrap_or_else(|| frame.clone());
            let abs = std::fs::canonicalize(&send).unwrap_or(send);
            let state = json!({
                "imagePath": abs.display().to_string(),
                "timestamp": crate::util::iso_now(),
                "description": result.description,
            });
            std::fs::write(IMAGE_STATE_FILE, serde_json::to_string_pretty(&state)?)?;
            info!("Wrote image state for Slack notification", json!({"imagePath": state["imagePath"]}));
        }

        crate::mqtt::publish_package_status(detected).await?;
        Ok(detected)
    }
}

/// Best-effort: a failed write must never fail the capture.
async fn write_frame(stdin: &mut tokio::process::ChildStdin, raw: &mut Option<tokio::fs::File>, chunk: Vec<u8>) {
    if let Err(e) = stdin.write_all(&chunk).await {
        warn!("FFmpeg stdin write failed", json!({"error": e.to_string()}));
    }
    if let Some(f) = raw.as_mut() {
        if let Err(e) = f.write_all(&chunk).await {
            warn!("Raw video write failed", json!({"error": e.to_string()}));
        }
    }
}

fn debug_ffmpeg(status: std::process::ExitStatus, stderr: String) {
    let frames = stderr
        .rsplit("frame=")
        .next()
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<u32>().ok());
    if let Some(n) = frames {
        info!("Captured frame", json!({"frame": n.to_string()}));
    }
    if !status.success() {
        let tail: String = stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
        warn!("FFmpeg exited with an error", json!({"code": status.code(), "stderr": tail}));
    }
}

fn find_latest_frame(prefix: &str) -> Option<PathBuf> {
    let p = Path::new(prefix);
    let dir = p.parent()?;
    let base = p.file_name()?.to_str()?;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n: u32 = name.strip_prefix(base)?.strip_suffix(".jpg")?.parse().ok()?;
            Some((n, e.path()))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, p)| p)
}

pub fn save_captcha(id: &str, data_url: &str) {
    let b64 = data_url.split_once("base64,").map_or(data_url, |(_, b)| b);
    if let Ok(bytes) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64) {
        let _ = std::fs::create_dir_all(DATA_DIR);
        let _ = std::fs::write(format!("{DATA_DIR}/captcha.png"), bytes);
        let _ = std::fs::write(format!("{DATA_DIR}/captcha-id.txt"), id);
    }
}

pub async fn run(loop_interval: Option<Duration>) -> Result<()> {
    let username = std::env::var("EUFY_USERNAME").ok().filter(|v| !v.is_empty());
    let password = std::env::var("EUFY_PASSWORD").ok().filter(|v| !v.is_empty());
    let (Some(username), Some(password)) = (username, password) else {
        bail!("EUFY_USERNAME and EUFY_PASSWORD environment variables must be set");
    };
    let mut state = State {
        eufy: None,
        auth_error: None,
        consecutive_failures: 0,
        detector: Detector::new(),
        username,
        password,
    };
    let Some(interval) = loop_interval else {
        state.run_once().await;
        if let Some(mut e) = state.eufy.take() {
            e.close().await;
        }
        return Ok(());
    };
    info!(format!("Running in loop mode, interval: {}s", interval.as_secs()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = state.run_once() => {}
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
        let sleep = match &state.auth_error {
            Some(err) => {
                warn!(format!("Auth failure; backing off {}s before next login attempt", AUTH_BACKOFF.as_secs()),
                    json!({"error": err}));
                AUTH_BACKOFF
            }
            None => interval,
        };
        info!(format!("Waiting {}s until next capture...", sleep.as_secs()));
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    info!("Shutting down...");
    if let Some(mut e) = state.eufy.take() {
        e.close().await;
        // Give the session task a moment to send END to the station.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}
