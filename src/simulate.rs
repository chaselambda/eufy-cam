//! Simulated ESP8266 button (ported from scripts/simulate-led-button.js).
//! Type `b` + Enter to press the button, `q` + Enter to quit.

use crate::mqtt::{Config, TOPIC_LED_FLASHING, TOPIC_USER_HANDLED};
use anyhow::Result;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%-I:%M:%S %p"));
}

pub async fn led_button() -> Result<()> {
    let cfg = Config::from_env();
    let id = format!("simulated-mcu-{}", chrono::Utc::now().timestamp_millis());
    let mut opts = MqttOptions::new(id, cfg.host, cfg.port);
    opts.set_credentials(cfg.user, cfg.password);
    opts.set_keep_alive(Duration::from_secs(15));
    let (client, mut eventloop) = AsyncClient::new(opts, 10);
    client.subscribe(TOPIC_LED_FLASHING, QoS::AtMostOnce).await?;

    println!("===========================================");
    println!("  Simulated Microcontroller");
    println!("===========================================");
    println!("Controls (then Enter):\n  b - Simulate button press\n  q - Quit");
    println!("===========================================\n");

    let mut flashing = false;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            ev = eventloop.poll() => match ev {
                Ok(Event::Incoming(Packet::ConnAck(_))) => log(&format!("Connected; subscribed to: {TOPIC_LED_FLASHING}")),
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    let text = String::from_utf8_lossy(&p.payload).to_string();
                    log(&format!("Received on {}: {text}", p.topic));
                    match serde_json::from_str::<Value>(&text) {
                        Ok(d) => {
                            let now = d["flashing"] == json!(true);
                            if now != flashing {
                                flashing = now;
                                println!("\n>>> LED {} <<<\n", if flashing { "FLASHING" } else { "OFF" });
                            }
                        }
                        Err(_) => log(&format!("Failed to parse message: {text}")),
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("MQTT Error: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
            line = lines.next_line() => match line?.as_deref().map(|l: &str| l.trim()) {
                Some("b") => {
                    if !flashing {
                        log("Button press ignored - LED not flashing");
                        continue;
                    }
                    log("Publishing user_handled...");
                    // Stop flashing right away; the server confirms with led_flashing: false.
                    flashing = false;
                    println!("\n>>> LED OFF <<<\n");
                    let msg = json!({"handled": true, "timestamp": crate::util::iso_now(), "source": "simulated-mcu"});
                    client.publish(TOPIC_USER_HANDLED, QoS::AtLeastOnce, false, msg.to_string()).await?;
                }
                Some("q") | None => break,
                _ => {}
            },
        }
    }
    println!("\nShutting down...");
    let _ = client.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), eventloop.poll()).await;
    Ok(())
}
