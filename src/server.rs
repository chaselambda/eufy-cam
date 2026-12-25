//! MQTT broker + LED state + HTTP healthcheck (ported from webserver/server.js).

use crate::broker::{Broker, Event};
use crate::mqtt::{TOPIC_LED_FLASHING, TOPIC_PACKAGE_EXISTS, TOPIC_USER_HANDLED};

use anyhow::Result;
use rumqttc::QoS;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DATA_DIR: &str = "./data";
const HEALTHCHECK_WINDOW: Duration = Duration::from_secs(10 * 60);
const COOLDOWN_DURATION: Duration = Duration::from_secs(2 * 60);
// led_flashing is retained, so the last value sticks until something
// replaces it. If the capture loop stops publishing package_exists (crash,
// P2P stall, vision API outage) a retained `true` would flash the LED forever
// on a verdict nobody can confirm. Past this age we stop trusting it.
const LED_STALE_AFTER: Duration = HEALTHCHECK_WINDOW;
const LED_WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);
const MIN_ESP_CLIENTS: usize = 3;
const ESP_GRACE_PERIOD: Duration = Duration::from_secs(20);

struct State {
    broker: Broker,
    package_exists: bool,
    cooldown_until: Option<Instant>,
    last_package_exists_at: Option<(Instant, chrono::DateTime<chrono::Utc>)>,
    last_published_flashing: Option<bool>,
    started: Instant,
    /// ESP8266 client id -> broker connection id (so a stale disconnect of a
    /// replaced connection does not drop the live one).
    esp_clients: HashMap<String, u64>,
    esp_below_min_since: Option<Instant>,
}

fn write_cooldown_state(active: bool) {
    let _ = std::fs::create_dir_all(DATA_DIR);
    let state = json!({ "inCooldown": active, "startedAt": crate::util::pst_timestamp() });
    let path = PathBuf::from(DATA_DIR).join("cooldown-state.json");
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&state).unwrap()) {
        warn!("Failed to write cooldown state", json!({"error": e.to_string()}));
    }
    info!("Cooldown state written", json!({"inCooldown": active}));
}

fn read_image_state() -> Option<Value> {
    let path = PathBuf::from(DATA_DIR).join("image-state.json");
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            warn!("Failed to read image state", json!({"error": e.to_string()}));
            None
        }
    }
}

impl State {
    fn in_cooldown(&self) -> bool {
        self.cooldown_until.is_some()
    }

    /// True when no package_exists has arrived recently enough to trust; the
    /// capture loop publishes every cycle, so silence means it is broken.
    fn stale(&self) -> bool {
        let base = self.last_package_exists_at.map_or(self.started, |(i, _)| i);
        base.elapsed() > LED_STALE_AFTER
    }

    fn should_flash(&self) -> bool {
        self.package_exists && !self.in_cooldown() && !self.stale()
    }

    fn publish_led(&mut self, flashing: bool) {
        let payload = json!({ "flashing": flashing }).to_string();
        self.broker.publish(TOPIC_LED_FLASHING, payload.into_bytes(), QoS::AtLeastOnce, true);
        self.last_published_flashing = Some(flashing);
        info!("Published led_flashing", json!({"flashing": flashing}));
    }

    fn update_led(&mut self) {
        let f = self.should_flash();
        self.publish_led(f);
    }

    fn start_cooldown(&mut self) {
        write_cooldown_state(true);
        self.cooldown_until = Some(Instant::now() + COOLDOWN_DURATION);
        self.update_led(); // LED off during cooldown
        info!("Cooldown started", json!({"durationSeconds": COOLDOWN_DURATION.as_secs()}));
    }

    fn clear_cooldown(&mut self) {
        if self.cooldown_until.take().is_some() {
            write_cooldown_state(false);
            info!("Cooldown cleared early (package removed)");
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Connected { client_id, conn_id } => {
                info!("MQTT client connected", json!({"clientId": client_id}));
                if client_id.starts_with("ESP8266") {
                    self.esp_clients.insert(client_id, conn_id);
                    if self.esp_clients.len() >= MIN_ESP_CLIENTS {
                        self.esp_below_min_since = None;
                    }
                }
            }
            Event::Disconnected { client_id, conn_id } => {
                info!("MQTT client disconnected", json!({"clientId": client_id}));
                if self.esp_clients.get(&client_id) == Some(&conn_id) {
                    self.esp_clients.remove(&client_id);
                }
                if self.esp_clients.len() < MIN_ESP_CLIENTS && self.esp_below_min_since.is_none() {
                    self.esp_below_min_since = Some(Instant::now());
                }
            }
            Event::Subscribed { client_id, topics } => {
                info!("MQTT client subscribed", json!({"clientId": client_id, "topics": topics.join(", ")}));
            }
            Event::Published { client_id, topic, payload } => {
                let text = String::from_utf8_lossy(&payload).to_string();
                info!("MQTT message received", json!({"clientId": client_id, "topic": topic, "payload": text}));
                let Ok(p) = serde_json::from_str::<Value>(&text) else { return };
                if topic == TOPIC_PACKAGE_EXISTS {
                    self.last_package_exists_at = Some((Instant::now(), chrono::Utc::now()));
                    let new = p["exists"] == json!(true);
                    let prev = self.package_exists;
                    self.package_exists = new;
                    if new != prev {
                        info!("Package state changed", json!({"packageExists": new}));
                        if new {
                            match read_image_state().filter(|s| s["imagePath"].is_string()) {
                                Some(s) => {
                                    info!("Sending Slack notification for package detected");
                                    let path = PathBuf::from(s["imagePath"].as_str().unwrap());
                                    let desc = s["description"]
                                        .as_str()
                                        .filter(|d| !d.is_empty())
                                        .unwrap_or("Package detected on doorstep")
                                        .to_string();
                                    tokio::spawn(async move { crate::slack::notify_package_detected(&path, &desc).await });
                                }
                                None => warn!("No image state available for Slack notification"),
                            }
                        } else {
                            info!("Package removed - clearing cooldown and notifying");
                            self.clear_cooldown();
                            tokio::spawn(crate::slack::notify_package_picked_up());
                        }
                    }
                    // Always: handles the case where cooldown ended and the
                    // capture loop confirms the package is still there.
                    self.update_led();
                } else if topic == TOPIC_USER_HANDLED && p["handled"] == json!(true) {
                    if self.package_exists {
                        info!("User handled package - starting cooldown and notifying");
                        tokio::spawn(crate::slack::notify_package_acknowledged());
                        self.start_cooldown();
                    } else {
                        info!("User button press ignored - no package present");
                    }
                }
            }
        }
    }

    fn tick(&mut self) {
        if self.cooldown_until.is_some_and(|t| Instant::now() >= t) {
            self.cooldown_until = None;
            write_cooldown_state(false);
            // No led_flashing here: the next package_exists re-arms the LED.
            info!("Cooldown period ended - waiting for next capture check");
        }
    }

    /// Nothing but the capture loop publishes package_exists, so this is the
    /// only place that can notice its silence and clear a latched LED.
    fn watchdog(&mut self) {
        let desired = self.should_flash();
        if Some(desired) == self.last_published_flashing {
            return;
        }
        warn!("LED state drifted from retained value - republishing", json!({
            "packageExists": self.package_exists,
            "inCooldown": self.in_cooldown(),
            "stale": self.stale(),
            "retained": self.last_published_flashing,
            "desired": desired,
        }));
        self.update_led();
    }

    fn health(&mut self) -> (bool, Value) {
        // Capture
        let since = self.last_package_exists_at.map_or(self.started, |(i, _)| i).elapsed();
        let last_iso = self.last_package_exists_at.map(|(_, t)| crate::util::iso(t));
        let (cap_ok, cap_reason, cap_secs) = if since <= HEALTHCHECK_WINDOW {
            (true, None, Some(since.as_secs()))
        } else if last_iso.is_none() {
            (false, Some("No package_exists message received since startup".to_string()), None)
        } else {
            (false, Some(format!("Last package_exists was {} minutes ago", since.as_secs() / 60)), None)
        };
        // ESP8266 clients
        let count = self.esp_clients.len();
        let mut below_for = None;
        let mut esp_ok = true;
        if count < MIN_ESP_CLIENTS {
            let since = *self.esp_below_min_since.get_or_insert_with(Instant::now);
            let d = since.elapsed();
            below_for = Some(d);
            esp_ok = d < ESP_GRACE_PERIOD;
        }
        let healthy = cap_ok && esp_ok;
        let mut reasons = Vec::new();
        if let Some(r) = cap_reason {
            reasons.push(r);
        }
        if !esp_ok {
            let mins = below_for.map_or(0, |d| d.as_secs() / 60);
            reasons.push(format!("Only {count}/{MIN_ESP_CLIENTS} ESP8266 clients for {mins}+ min"));
        }
        let mut capture = Map::new();
        capture.insert("lastMessageAt".into(), json!(last_iso));
        if let Some(s) = cap_secs {
            capture.insert("secondsAgo".into(), json!(s));
        }
        let mut body = Map::new();
        body.insert("healthy".into(), json!(healthy));
        if !reasons.is_empty() {
            body.insert("reason".into(), json!(reasons.join("; ")));
        }
        body.insert("capture".into(), Value::Object(capture));
        body.insert("espClients".into(), json!({
            "count": count,
            "required": MIN_ESP_CLIENTS,
            "belowForSec": below_for.map(|d| d.as_secs()).filter(|&s| s > 0),
        }));
        (healthy, Value::Object(body))
    }
}

async fn bind(port: u16) -> Result<TcpListener> {
    // Dual-stack like Node's listen(port); fall back to IPv4-only.
    match TcpListener::bind(("::", port)).await {
        Ok(l) => Ok(l),
        Err(_) => Ok(TcpListener::bind(("0.0.0.0", port)).await?),
    }
}

async fn serve_http(state: Arc<Mutex<State>>, mqtt_port: u16, http_port: u16) -> Result<()> {
    let listener = bind(http_port).await?;
    info!("HTTP healthcheck server running", json!({
        "port": http_port, "endpoint": format!("http://localhost:{http_port}/healthcheck"),
    }));
    loop {
        let Ok((mut sock, _)) = listener.accept().await else { continue };
        let state = state.clone();
        tokio::spawn(async move {
            let mut buf = Vec::with_capacity(1024);
            let mut chunk = [0u8; 1024];
            let read = async {
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return false,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                true
            };
            if !matches!(tokio::time::timeout(Duration::from_secs(5), read).await, Ok(true)) {
                return;
            }
            let line = String::from_utf8_lossy(&buf);
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (status, body) = match path.as_str() {
                "/healthcheck" | "/health" => {
                    let (ok, v) = state.lock().unwrap().health();
                    (if ok { "200 OK" } else { "503 Service Unavailable" }, serde_json::to_string_pretty(&v).unwrap())
                }
                "/" => ("200 OK", serde_json::to_string_pretty(&json!({
                    "service": "eufy-package-detector",
                    "mqtt_port": mqtt_port,
                    "endpoints": { "healthcheck": "/healthcheck" },
                })).unwrap()),
                _ => ("404 Not Found", json!({"error": "Not found"}).to_string()),
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nAccess-Control-Allow-Origin: *\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
    }
}

pub async fn run() -> Result<()> {
    let cfg = crate::mqtt::Config::from_env();
    let http_port: u16 = crate::util::env_or("HTTP_PORT", "3000").parse()?;
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let broker = Broker::new(ev_tx);
    let state = Arc::new(Mutex::new(State {
        broker: broker.clone(),
        package_exists: false,
        cooldown_until: None,
        last_package_exists_at: None,
        last_published_flashing: None,
        started: Instant::now(),
        esp_clients: HashMap::new(),
        esp_below_min_since: None,
    }));

    let listener = bind(cfg.port).await?;
    info!("MQTT broker running", json!({"port": cfg.port}));
    // A retained led_flashing from before a restart would otherwise linger;
    // we start with no verdict, so publish the honest state right away.
    state.lock().unwrap().update_led();
    tokio::spawn(broker.serve(listener, cfg.user, cfg.password));
    tokio::spawn(serve_http(state.clone(), cfg.port, http_port));
    info!("Eufy Package Detection Server Started", json!({
        "mqttBroker": format!("localhost:{}", cfg.port),
        "httpHealth": format!("http://localhost:{http_port}/healthcheck"),
    }));

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut watchdog = tokio::time::interval(LED_WATCHDOG_INTERVAL);
    watchdog.tick().await;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            Some(ev) = ev_rx.recv() => state.lock().unwrap().on_event(ev),
            _ = tick.tick() => state.lock().unwrap().tick(),
            _ = watchdog.tick() => state.lock().unwrap().watchdog(),
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    info!("Shutting down...");
    Ok(())
}
