//! MQTT topics/config and a one-shot publisher (ported from lib/mqtt-client.js).

use anyhow::{anyhow, bail, Result};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use std::time::Duration;

pub const TOPIC_PACKAGE_EXISTS: &str = "package_exists";
pub const TOPIC_USER_HANDLED: &str = "user_handled";
pub const TOPIC_LED_FLASHING: &str = "led_flashing";

pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

impl Config {
    pub fn from_env() -> Config {
        Config {
            host: crate::util::env_or("MQTT_HOST", "localhost"),
            port: crate::util::env_or("MQTT_PORT", "2000").parse().unwrap_or(2000),
            user: crate::util::env_or("MQTT_USER", "user"),
            password: crate::util::env_or("MQTT_PASSWORD", "pass"),
        }
    }
}

/// Connect, publish one QoS 1 message, wait for its PUBACK, disconnect.
pub async fn publish_once(client_prefix: &str, topic: &str, payload: String, retain: bool) -> Result<()> {
    let cfg = Config::from_env();
    let client_id = format!(
        "{client_prefix}-{}-{:06x}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>() & 0xFF_FFFF
    );
    crate::info!(format!("Connecting to MQTT broker at {}:{}", cfg.host, cfg.port));
    let mut opts = MqttOptions::new(client_id.clone(), cfg.host, cfg.port);
    opts.set_credentials(cfg.user, cfg.password);
    opts.set_keep_alive(Duration::from_secs(30));
    let (client, mut eventloop) = AsyncClient::new(opts, 10);

    let run = async {
        let mut published = false;
        loop {
            match eventloop.poll().await.map_err(|e| anyhow!("MQTT connection error: {e}"))? {
                Event::Incoming(Packet::ConnAck(ack)) => {
                    if ack.code != rumqttc::ConnectReturnCode::Success {
                        bail!("MQTT connection refused: {:?}", ack.code);
                    }
                    crate::info!("Connected to MQTT broker", serde_json::json!({"clientId": client_id}));
                    if !published {
                        published = true;
                        client.publish(topic, QoS::AtLeastOnce, retain, payload.clone()).await?;
                    }
                }
                Event::Incoming(Packet::PubAck(_)) => return Ok::<_, anyhow::Error>(()),
                _ => {}
            }
        }
    };
    let r = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .map_err(|_| anyhow!("MQTT connection timeout"))
        .and_then(|r| r);
    // Best-effort clean disconnect; the broker treats a dropped socket the same.
    let _ = client.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), eventloop.poll()).await;
    crate::info!("Disconnected from MQTT broker");
    r
}

pub async fn publish_package_status(exists: bool) -> Result<()> {
    let msg = serde_json::json!({ "exists": exists, "timestamp": crate::util::iso_now() }).to_string();
    crate::info!(format!("Publishing to {TOPIC_PACKAGE_EXISTS}"), serde_json::json!({"packageExists": exists}));
    publish_once("capture", TOPIC_PACKAGE_EXISTS, msg, true).await.map_err(|e| {
        crate::error!("Failed to publish package status", serde_json::json!({"error": e.to_string()}));
        e
    })?;
    crate::info!("Package status published successfully", serde_json::json!({"packageExists": exists}));
    Ok(())
}
