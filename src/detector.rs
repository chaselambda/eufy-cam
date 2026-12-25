//! Package detection with Claude or Gemini (ported from lib/package-detector.js).

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

const CLAUDE_MODEL: &str = "claude-haiku-4-5";
const GEMINI_MODEL: &str = "gemini-3.1-flash-lite";
const MAX_RETRIES: u32 = 3;
const RETRY_DELAY_MS: u64 = 1000;

pub const DETECTION_PROMPT: &str = r#"
Determine if there's a package on the doorstep in the provided image and no human exists. The package needs to be obvious. I.e. if there's some dark object that might be a package or might be a shadow and it's not clear, the answer should be no.

The camera will be facing down, so you may just see the legs of a person. If a person is there (i.e. their legs), return false because the package is not left unattended.

First, respond with a description of the image, and focus on describing anything that is a delivery (a package, food, a paper bag with something clearly in it, a box, etc). Only mention these things if they are clearly visible. If you see something that is i.e. a dark object that is hard to distinguish the details, don't mention it. Only describe objects that are clearly visible. If you don't see any object, mention that. Something like "there is no clearly package-like object" Then, respond with true/false for if there is a package and no human present. Respond with ONLY valid JSON (no markdown, no explanation). Here's an example response:
{"description": "Brief description", "package_detected": true}"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Detection {
    pub package_detected: bool,
    #[serde(default = "unknown")]
    pub confidence: String,
    #[serde(default)]
    pub description: String,
    /// True when the crop failed and the model saw the whole frame: a verdict
    /// about a different region than the doorstep crop.
    #[serde(default)]
    pub used_full_frame: bool,
}

fn unknown() -> String {
    "unknown".into()
}

#[derive(Clone, Copy, PartialEq)]
pub enum Provider {
    Claude,
    Gemini,
}

impl Provider {
    pub fn from_env() -> Provider {
        match std::env::var("MODEL").unwrap_or_default().to_lowercase().as_str() {
            "gemini" => Provider::Gemini,
            _ => Provider::Claude,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Anthropic",
            Provider::Gemini => "Gemini",
        }
    }
}

pub struct Detector {
    http: reqwest::Client,
    provider: Provider,
}

fn parse_json_response(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| serde_json::from_str(&text[start..=end]).ok()).flatten()
}

fn env(key: &str) -> Result<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("{key} is not configured"))
}

fn gemini_contents(b64: &str) -> Value {
    json!([{ "role": "user", "parts": [
        { "inlineData": { "mimeType": "image/jpeg", "data": b64 } },
        { "text": DETECTION_PROMPT },
    ]}])
}

impl Detector {
    pub fn new() -> Detector {
        Detector {
            http: reqwest::Client::builder().timeout(Duration::from_secs(60)).build().expect("http client"),
            provider: Provider::from_env(),
        }
    }

    async fn claude(&self, b64: &str) -> Result<String> {
        let body = json!({
            "model": CLAUDE_MODEL,
            "max_tokens": 256,
            "messages": [{ "role": "user", "content": [
                { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": b64 } },
                { "type": "text", "text": DETECTION_PROMPT },
            ]}],
        });
        let resp = self
            .http
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", env("ANTHROPIC_API_KEY")?)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await?;
        if !status.is_success() {
            bail!("Anthropic API {status}: {}", v["error"]["message"].as_str().unwrap_or(&v.to_string()));
        }
        Ok(match v["content"][0]["type"].as_str() {
            Some("text") => v["content"][0]["text"].as_str().unwrap_or_default().to_string(),
            _ => String::new(),
        })
    }

    async fn gemini_call(&self, method: &str, b64: &str) -> Result<Value> {
        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{GEMINI_MODEL}:{method}");
        let resp = self
            .http
            .post(url)
            .header("x-goog-api-key", env("GOOGLE_AI_API_KEY")?)
            .json(&json!({ "contents": gemini_contents(b64) }))
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await?;
        if !status.is_success() {
            bail!("Gemini API {status}: {}", v["error"]["message"].as_str().unwrap_or(&v.to_string()));
        }
        Ok(v)
    }

    async fn gemini(&self, b64: &str) -> Result<String> {
        let v = self.gemini_call("generateContent", b64).await?;
        // Image tokens dominate this call and scale with the crop width, so
        // keep the real counts in the journal.
        let u = &v["usageMetadata"];
        if u.is_object() {
            crate::info!("Gemini token usage", json!({
                "promptTokens": u["promptTokenCount"],
                "outputTokens": u["candidatesTokenCount"],
                "totalTokens": u["totalTokenCount"],
            }));
        }
        let text: String = v["candidates"][0]["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .collect();
        if text.is_empty() {
            bail!("Gemini returned no text: {}", v["candidates"][0]["finishReason"]);
        }
        Ok(text)
    }

    /// Prompt-token cost of one detection call as measured by the API
    /// (countTokens is not billed). Used by `eufy-cam eval`.
    pub async fn count_tokens(&self, img: &DynamicImage) -> Result<(u64, u32, u32)> {
        let (jpeg, w, h) = crate::image_proc::crop_and_scale(img)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let v = self.gemini_call("countTokens", &b64).await?;
        Ok((v["totalTokens"].as_u64().unwrap_or(0), w, h))
    }

    /// Classify a frame. Falls back to the full frame when it cannot be
    /// cropped, and retries the API up to MAX_RETRIES times.
    pub async fn detect(&self, img: &DynamicImage, label: &str) -> Result<Detection> {
        crate::info!("Starting package detection", json!({"image": label}));
        let (jpeg, used_full_frame) = match crate::image_proc::crop_and_scale(img) {
            Ok((j, _, _)) => (j, false),
            Err(e) => {
                crate::warn!(format!("Could not crop image, using original: {e}"));
                (crate::image_proc::encode_jpeg(&img.to_rgb8())?, true)
            }
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let name = self.provider.name();
        let mut last_err = anyhow!("Package detection failed after all retries");
        for attempt in 1..=MAX_RETRIES {
            crate::info!(format!("Calling {name} API (attempt {attempt}/{MAX_RETRIES})"));
            let r = match self.provider {
                Provider::Claude => self.claude(&b64).await,
                Provider::Gemini => self.gemini(&b64).await,
            };
            let outcome = r.and_then(|text| {
                crate::info!(format!("Received response from {name}"), json!({"rawResponse": text}));
                parse_json_response(&text).ok_or_else(|| anyhow!("Failed to parse JSON response: {text}"))
            });
            match outcome {
                Ok(p) => {
                    let d = Detection {
                        package_detected: p["package_detected"] == json!(true),
                        confidence: p["confidence"].as_str().filter(|s| !s.is_empty()).unwrap_or("unknown").to_string(),
                        description: p["description"].as_str().unwrap_or_default().to_string(),
                        used_full_frame,
                    };
                    crate::info!("Package detection result", json!({
                        "detected": d.package_detected, "confidence": p["confidence"], "description": d.description,
                    }));
                    return Ok(d);
                }
                Err(e) => {
                    crate::warn!(format!("Attempt {attempt} failed"), json!({"error": e.to_string()}));
                    last_err = e;
                    if attempt < MAX_RETRIES {
                        let delay = RETRY_DELAY_MS * attempt as u64;
                        crate::info!(format!("Retrying in {delay}ms..."));
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }
        }
        crate::error!("All retry attempts failed", json!({"error": last_err.to_string()}));
        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_wrapped_json() {
        let v = super::parse_json_response("```json\n{\"package_detected\": true, \"description\": \"box\"}\n```").unwrap();
        assert_eq!(v["package_detected"], true);
        assert!(super::parse_json_response("nope").is_none());
    }
}
