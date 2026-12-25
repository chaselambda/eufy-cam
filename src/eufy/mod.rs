//! Eufy client: cloud login + device discovery ([`api`]) and the P2P
//! livestream to one station ([`p2p`]).
//!
//! Unlike eufy-security-client, this only ever opens a P2P session to the
//! station that hosts the target camera. The library connected to every
//! station in the account, which is what flooded the journal with lookup
//! failures for the offline `Doorbell` station.

pub mod api;
pub mod p2p;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};

pub use api::{AuthError, LoginOptions};

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub serial: String,
    pub name: String,
    pub station_serial: String,
    pub channel: u8,
    pub device_type: i64,
}

pub struct Eufy {
    pub api: Arc<Mutex<Api>>,
    session: Option<p2p::P2pHandle>,
    target: Option<(DeviceInfo, p2p::StationInfo, String)>,
    dsk: Option<(String, i64)>,
}

use api::Api;

/// `isGreaterEqualMinVersion(min, current)` from http/utils.js.
fn version_at_least(min: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<i64> { v.trim().split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    let (x, y) = (parse(min), parse(current));
    for i in 0..x.len().min(y.len()) {
        if x[i] != y[i] {
            return x[i] < y[i];
        }
    }
    x.len() <= y.len()
}

fn is_integrated_device_by_sn(sn: &str) -> bool {
    const P: [&str; 17] = [
        "T8420", "T820", "T8410", "T8400", "T8401", "T8411", "T8414", "T8130", "T8131", "T8171", "T8422", "T8423",
        "T8424", "T8426", "T8440", "T8441", "T8442",
    ];
    P.iter().any(|p| sn.starts_with(p))
}

impl Eufy {
    pub async fn new(data_dir: &Path, username: &str, password: &str) -> Result<Eufy> {
        let api = Api::new(data_dir, username, password, "US").await?;
        Ok(Eufy { api: Arc::new(Mutex::new(api)), session: None, target: None, dsk: None })
    }

    pub fn is_connected(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_connected())
    }

    pub fn target(&self) -> Option<&DeviceInfo> {
        self.target.as_ref().map(|t| &t.0)
    }

    /// Log in (reusing the saved token), find the camera whose name contains
    /// `target_name`, and open a P2P session to its station.
    pub async fn connect(&mut self, target_name: &str) -> Result<()> {
        if let Some(s) = self.session.take() {
            s.close().await;
        }
        {
            let mut api = self.api.lock().await;
            if !api.is_connected() {
                api.login(LoginOptions { verify_code: None, captcha: None, force: false })
                    .await
                    .map_err(anyhow::Error::new)?;
            }
        }
        if self.target.is_none() {
            self.target = Some(self.find_target(target_name).await?);
        }
        let (_, station, _) = self.target.clone().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        if self.dsk.as_ref().map_or(true, |(_, exp)| now >= *exp) {
            let dsk = self.api.lock().await.dsk_key(&station.serial).await?;
            self.dsk = Some(dsk);
        }
        let dsk = self.dsk.clone().unwrap().0;
        crate::info!(format!("Connecting to station {} over P2P...", station.serial));
        let session = p2p::connect(station, self.api.clone(), dsk).await?;
        self.session = Some(session);
        Ok(())
    }

    async fn find_target(&mut self, target_name: &str) -> Result<(DeviceInfo, p2p::StationInfo, String)> {
        let mut api = self.api.lock().await;
        let devices = api.devices().await.context("device list")?;
        let stations = api.stations().await.context("station list")?;
        drop(api);
        for s in &stations {
            crate::info!(format!(
                "Station found: {} ({})",
                s["station_name"].as_str().unwrap_or(""),
                s["station_sn"].as_str().unwrap_or("")
            ));
        }
        let names: Vec<String> = devices
            .iter()
            .map(|d| d["device_name"].as_str().unwrap_or("").to_string())
            .collect();
        for d in &devices {
            crate::info!(format!(
                "Device found: {} ({})",
                d["device_name"].as_str().unwrap_or(""),
                d["device_sn"].as_str().unwrap_or("")
            ));
        }
        let needle = target_name.to_lowercase();
        let dev = devices
            .iter()
            .find(|d| d["device_name"].as_str().unwrap_or("").to_lowercase().contains(&needle))
            .ok_or_else(|| anyhow!("Target camera \"{target_name}\" not found. Instead found: {}", names.join(", ")))?;
        let info = DeviceInfo {
            serial: dev["device_sn"].as_str().unwrap_or_default().to_string(),
            name: dev["device_name"].as_str().unwrap_or_default().to_string(),
            station_serial: dev["station_sn"].as_str().unwrap_or_default().to_string(),
            channel: dev["device_channel"].as_u64().unwrap_or(0) as u8,
            device_type: dev["device_type"].as_i64().unwrap_or(-1),
        };
        let st: &Value = stations
            .iter()
            .find(|s| s["station_sn"].as_str() == Some(info.station_serial.as_str()))
            .ok_or_else(|| anyhow!("station {} for camera {} not in station list", info.station_serial, info.name))?;
        let station = p2p::StationInfo {
            serial: info.station_serial.clone(),
            p2p_did: st["p2p_did"].as_str().unwrap_or_default().to_string(),
            app_conn: st["app_conn"].as_str().unwrap_or_default().to_string(),
            admin_user_id: st["member"]["admin_user_id"].as_str().unwrap_or_default().to_string(),
        };
        if station.p2p_did.is_empty() {
            bail!("station {} has no p2p_did", station.serial);
        }
        let sw = st["main_sw_version"].as_str().unwrap_or_default().to_string();
        crate::info!(format!("Using camera: {}", info.name), json!({"deviceType": info.device_type, "firmware": sw}));
        Ok((info, station, sw))
    }

    /// Start the camera's livestream. Mirrors the generic branch of
    /// Station.startLivestream (the one this camera, a T8203, takes); the
    /// device-family-specific variants in the library are not ported.
    pub async fn start_livestream(&self) -> Result<(mpsc::Receiver<Vec<u8>>, oneshot::Receiver<i32>)> {
        let session = self.session.as_ref().ok_or_else(|| anyhow!("not connected"))?;
        let (dev, station, sw) = self.target.as_ref().ok_or_else(|| anyhow!("no target"))?;
        let legacy = (is_integrated_device_by_sn(&station.serial) || !version_at_least("2.0.9.7", sw))
            && (!station.serial.starts_with("T8420") || !version_at_least("1.0.0.25", sw));
        if legacy {
            session
                .start_livestream(dev.channel, p2p::CMD_START_REALTIME_MEDIA, p2p::LivestreamPayload::Int {
                    value: dev.channel as u32,
                })
                .await
        } else {
            let body = json!({
                "account_id": station.admin_user_id,
                "cmd": p2p::CMD_START_REALTIME_MEDIA,
                "mValue3": p2p::CMD_START_REALTIME_MEDIA,
                "payload": { "ClientOS": "Android", "key": session.rsa_public_hex, "streamtype": 1 },
            });
            session
                .start_livestream(dev.channel, p2p::CMD_SET_PAYLOAD, p2p::LivestreamPayload::Json(body.to_string()))
                .await
        }
    }

    pub async fn stop_livestream(&self) {
        if let (Some(s), Some((dev, _, _))) = (&self.session, &self.target) {
            s.stop_livestream(dev.channel).await;
        }
    }

    pub async fn close(&mut self) {
        if let Some(s) = self.session.take() {
            s.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_compare() {
        assert!(super::version_at_least("2.0.9.7", "2.1.0.6"));
        assert!(super::version_at_least("2.0.9.7", "2.0.9.7"));
        assert!(!super::version_at_least("2.0.9.7", "2.0.9.6"));
    }
}
