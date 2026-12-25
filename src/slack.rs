//! Slack notifications for package events (ported from lib/slack-notifier.js).
//! Failures are logged and swallowed: a notification must never break the broker.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;

fn config() -> Option<(String, String)> {
    let token = std::env::var("SLACK_BOT_TOKEN").ok().filter(|v| !v.is_empty())?;
    let channel = std::env::var("SLACK_CHANNEL_ID").ok().filter(|v| !v.is_empty())?;
    Some((token, channel))
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("http client")
}

async fn upload(token: &str, channel: &str, image: &Path, message: &str) -> Result<String> {
    let bytes = tokio::fs::read(image).await?;
    let filename = image.file_name().and_then(|f| f.to_str()).unwrap_or("frame.jpg").to_string();
    let http = client();
    let url: Value = http
        .get("https://slack.com/api/files.getUploadURLExternal")
        .query(&[("filename", filename.as_str()), ("length", &bytes.len().to_string())])
        .bearer_auth(token)
        .send()
        .await?
        .json()
        .await?;
    if url["ok"] != json!(true) {
        bail!("getUploadURLExternal: {}", url["error"]);
    }
    let up = http
        .post(url["upload_url"].as_str().unwrap_or_default())
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await?;
    if !up.status().is_success() {
        bail!("File upload failed: {}", up.status().as_u16());
    }
    let done: Value = http
        .post("https://slack.com/api/files.completeUploadExternal")
        .bearer_auth(token)
        .json(&json!({
            "files": [{ "id": url["file_id"], "title": filename }],
            "channel_id": channel,
            "initial_comment": message,
        }))
        .send()
        .await?
        .json()
        .await?;
    if done["ok"] != json!(true) {
        bail!("completeUploadExternal: {}", done["error"]);
    }
    Ok(filename)
}

pub async fn notify_package_detected(image: &Path, description: &str) {
    let Some((token, channel)) = config() else {
        crate::warn!("Slack not configured, skipping notification");
        return;
    };
    let message = format!(":package: *Package detected on doorstep!*\n{description}");
    match upload(&token, &channel, image, &message).await {
        Ok(f) => crate::info!("Slack notification sent", json!({"filename": f})),
        Err(e) => crate::error!("Failed to send Slack notification", json!({"error": e.to_string()})),
    }
}

async fn send_text(message: &str) {
    let Some((token, channel)) = config() else {
        crate::warn!("Slack not configured, skipping notification");
        return;
    };
    let r: Result<()> = async {
        let v: Value = client()
            .post("https://slack.com/api/chat.postMessage")
            .bearer_auth(&token)
            .json(&json!({ "channel": channel, "text": message }))
            .send()
            .await?
            .json()
            .await?;
        if v["ok"] != json!(true) {
            bail!("chat.postMessage: {}", v["error"]);
        }
        Ok(())
    }
    .await;
    match r {
        Ok(()) => crate::info!("Slack text message sent"),
        Err(e) => crate::error!("Failed to send Slack message", json!({"error": e.to_string()})),
    }
}

pub async fn notify_package_picked_up() {
    send_text(":white_check_mark: *Package picked up!*\nThe package is no longer detected on the doorstep.").await;
}

pub async fn notify_package_acknowledged() {
    send_text(":bell: *Package acknowledged*\nButton pressed - entering cooldown period.").await;
}
