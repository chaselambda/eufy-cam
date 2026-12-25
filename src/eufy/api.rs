//! Eufy cloud HTTP API: login (with the v2 ECDH-encrypted protocol), station and
//! device lists, DSK keys and P2P ciphers.
//!
//! Ported from eufy-security-client 3.2.0 (`build/http/api.js`,
//! `build/eufysecurity.js`). Session state lives in `data/persistent.json` in
//! the same shape that library writes, so a saved token carries over between
//! the Node and Rust implementations and no fresh password login is needed.

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use md5::{Digest, Md5};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const API_DOMAIN_BASE: &str = "https://extend.eufylife.com";
const SERVER_PUBLIC_KEY: &str = "04c5c00c4f8d1197cc7c3167c52bf7acb054d722f0ef08dcd7e0883236e0d72a3868d9750cb47fa4619248f3d83f0f662671dadc6e2d31c2f41db0161651c7c076";
/// Recorded in persistent.json; the Node library treats an older value as an
/// upgrade and may wipe the token, so keep claiming the version it wrote.
const PERSISTENT_VERSION: &str = "3.2.0";

const CODE_OK: i64 = 0;
const CODE_NEED_VERIFY_CODE: i64 = 26052;
const LOGIN_NEED_CAPTCHA: i64 = 100032;
const LOGIN_CAPTCHA_ERROR: i64 = 100033;
const VERIFY_CODE_TYPE_EMAIL: i64 = 2;

/// Why authentication did not complete. Captcha and 2FA need a human (see
/// `eufy-cam auth`); retrying automatically only makes Eufy stricter.
#[derive(Debug)]
pub enum AuthError {
    Captcha { id: String, image_data_url: String },
    TwoFactor,
    Other(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Captcha { id, .. } => write!(f, "Eufy login requires CAPTCHA (id={id}). Run: eufy-cam auth"),
            AuthError::TwoFactor => write!(f, "Eufy login requires 2FA. Run: eufy-cam auth --tfa <CODE>"),
            AuthError::Other(m) => write!(f, "Eufy connection error: {m}"),
        }
    }
}
impl std::error::Error for AuthError {}

pub struct LoginOptions {
    pub verify_code: Option<String>,
    pub captcha: Option<(String, String)>,
    pub force: bool,
}

pub struct Api {
    http: reqwest::Client,
    base: String,
    username: String,
    password: String,
    persistent_path: PathBuf,
    persistent: Map<String, Value>,
    secret_key: p256::SecretKey,
    token: Option<String>,
    token_expiration_ms: i64,
    headers: Vec<(String, String)>,
    connected: bool,
}

fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn shared_secret(sk: &p256::SecretKey, peer_hex: &str) -> Result<[u8; 32]> {
    let peer = p256::PublicKey::from_sec1_bytes(&hex::decode(peer_hex)?)
        .map_err(|e| anyhow!("invalid ECDH public key: {e}"))?;
    let shared = p256::ecdh::diffie_hellman(sk.to_nonzero_scalar(), peer.as_affine());
    let mut out = [0u8; 32];
    out.copy_from_slice(shared.raw_secret_bytes());
    Ok(out)
}

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

pub fn encrypt_api_data(plain: &str, key: &[u8; 32]) -> String {
    let enc = Aes256CbcEnc::new(key.into(), key[..16].into());
    let ct = enc.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(ct)
}

pub fn decrypt_api_data(data_b64: &str, key: &[u8; 32]) -> Result<Vec<u8>> {
    let ct = base64::engine::general_purpose::STANDARD.decode(data_b64)?;
    let dec = Aes256CbcDec::new(key.into(), key[..16].into());
    dec.decrypt_padded_vec_mut::<Pkcs7>(&ct)
        .map_err(|_| anyhow!("API data decryption failed"))
}

fn null_terminated(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(i) => &bytes[..i],
        None => bytes,
    }
}

fn timezone_gmt_string() -> String {
    // Server runs in UTC; Node formats the local offset the same way.
    let offset_min = chrono::Local::now().offset().local_minus_utc() / 60;
    let sign = if offset_min >= 0 { '+' } else { '-' };
    let a = offset_min.abs();
    format!("GMT{sign}{:02}:{:02}", a / 60, a % 60)
}

fn tz_offset_ms() -> i64 {
    chrono::Local::now().offset().local_minus_utc() as i64 * 1000
}

impl Api {
    /// Load persisted session state and resolve the regional API host.
    pub async fn new(data_dir: &Path, username: &str, password: &str, country: &str) -> Result<Api> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let persistent_path = data_dir.join("persistent.json");
        let mut persistent: Map<String, Value> = std::fs::read_to_string(&persistent_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        // Same invalidation rules as EufySecurity._initializeInternals.
        let login_hash = md5_hex(&format!("{username}:{password}"));
        let mut invalidate = persistent.get("login_hash").and_then(Value::as_str) != Some(login_hash.as_str());
        if let Some(c) = persistent.get("country").and_then(Value::as_str) {
            if !c.is_empty() && c != country {
                invalidate = true;
            }
        }
        if let Some(h) = persistent.get("httpApi") {
            let empty = |k: &str| h.get(k).and_then(Value::as_str).map_or(true, str::is_empty);
            if empty("clientPrivateKey") || empty("serverPublicKey") {
                invalidate = true;
            }
        }
        if invalidate {
            persistent.insert("cloud_token".into(), json!(""));
            persistent.insert("cloud_token_expiration".into(), json!(0));
            persistent.remove("httpApi");
        }

        let mut http_api = persistent
            .get("httpApi")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let secret_key = http_api
            .get("clientPrivateKey")
            .and_then(Value::as_str)
            .and_then(|h| hex::decode(h).ok())
            .and_then(|b| p256::SecretKey::from_slice(&b).ok())
            .unwrap_or_else(|| p256::SecretKey::random(&mut rand::rngs::OsRng));
        http_api.insert("clientPrivateKey".into(), json!(hex::encode(secret_key.to_bytes())));
        let spk_ok = http_api
            .get("serverPublicKey")
            .and_then(Value::as_str)
            .is_some_and(|k| shared_secret(&secret_key, k).is_ok());
        if !spk_ok {
            http_api.insert("serverPublicKey".into(), json!(SERVER_PUBLIC_KEY));
        }
        for k in ["user_id", "email", "nick_name"] {
            http_api.entry(k).or_insert(json!(""));
        }
        http_api.entry("device_public_keys").or_insert(json!({}));
        persistent.insert("httpApi".into(), Value::Object(http_api));

        let openudid = match persistent.get("openudid").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => format!("{:x}", rand::random::<u64>()),
        };
        persistent.insert("openudid".into(), json!(openudid));
        let serial = match persistent.get("serial_number").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => hex::encode(rand::random::<[u8; 6]>()),
        };
        persistent.insert("serial_number".into(), json!(serial));
        let phone_model = match persistent.get("fallbackTrustedDeviceName").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => "GT-I8200".to_string(),
        };
        persistent.insert("fallbackTrustedDeviceName".into(), json!(phone_model));

        let token = persistent
            .get("cloud_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let token_expiration_ms = persistent.get("cloud_token_expiration").and_then(Value::as_i64).unwrap_or(0);

        let base = Self::api_base(&http, country).await?;
        let headers = vec![
            ("app_version", "v4.6.0_1630".to_string()),
            ("os_type", "android".to_string()),
            ("os_version", "31".to_string()),
            ("phone_model", phone_model.to_uppercase()),
            ("country", country.to_uppercase()),
            ("language", "en".to_string()),
            ("openudid", openudid),
            ("net_type", "wifi".to_string()),
            ("mnc", "02".to_string()),
            ("mcc", "262".to_string()),
            ("sn", serial),
            ("model_type", "PHONE".to_string()),
            ("timezone", timezone_gmt_string()),
            ("cache-control", "no-cache".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        Ok(Api {
            http,
            base,
            username: username.to_string(),
            password: password.to_string(),
            persistent_path,
            persistent,
            secret_key,
            token,
            token_expiration_ms,
            headers,
            connected: false,
        })
    }

    async fn api_base(http: &reqwest::Client, country: &str) -> Result<String> {
        let v: Value = http
            .get(format!("{API_DOMAIN_BASE}/domain/{country}"))
            .send()
            .await
            .context("fetching Eufy API base")?
            .json()
            .await?;
        match (v["code"].as_i64(), v["data"]["domain"].as_str()) {
            (Some(0), Some(domain)) => Ok(format!("https://{domain}")),
            _ => bail!("Error identifying API base from cloud: {v}"),
        }
    }

    fn server_public_key(&self) -> String {
        self.persistent["httpApi"]["serverPublicKey"]
            .as_str()
            .unwrap_or(SERVER_PUBLIC_KEY)
            .to_string()
    }

    fn set_http_api(&mut self, key: &str, value: Value) {
        if let Some(Value::Object(h)) = self.persistent.get_mut("httpApi") {
            h.insert(key.to_string(), value);
        }
    }

    fn save_persistent(&mut self) {
        self.persistent.insert("login_hash".into(), json!(md5_hex(&format!("{}:{}", self.username, self.password))));
        self.persistent.insert("country".into(), json!("US"));
        self.persistent.insert("version".into(), json!(PERSISTENT_VERSION));
        self.persistent.insert("cloud_token".into(), json!(self.token.clone().unwrap_or_default()));
        self.persistent.insert("cloud_token_expiration".into(), json!(self.token_expiration_ms));
        let body = Value::Object(self.persistent.clone()).to_string();
        // Write-then-rename so a crash never leaves a torn token file.
        let tmp = self.persistent_path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &self.persistent_path)) {
            crate::error!("Failed to write Eufy persistent data", json!({"error": e.to_string()}));
        }
    }

    fn invalidate_token(&mut self) {
        self.connected = false;
        self.token = None;
        self.token_expiration_ms = 0;
        self.set_http_api("serverPublicKey", json!(SERVER_PUBLIC_KEY));
    }

    /// POST/GET an endpoint and return the JSON body. A 401 invalidates the
    /// token (as the Node client does) and is reported as an error.
    pub async fn request(&mut self, method: reqwest::Method, endpoint: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(method, format!("{}/{}", self.base, endpoint));
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(t) = &self.token {
            req = req.header("x-auth-token", t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.with_context(|| format!("Eufy API {endpoint}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.invalidate_token();
            bail!("Eufy API {endpoint}: 401 unauthorized, token invalidated");
        }
        if !status.is_success() {
            bail!("Eufy API {endpoint}: HTTP {status}");
        }
        Ok(resp.json().await?)
    }

    pub fn decrypt(&mut self, data: &str) -> Result<Value> {
        let key = shared_secret(&self.secret_key, &self.server_public_key())?;
        match decrypt_api_data(data, &key) {
            Ok(bytes) => Ok(serde_json::from_slice(null_terminated(&bytes)).unwrap_or(Value::Null)),
            Err(e) => {
                // Same recovery as the library: the server key is stale, so
                // drop the session and make the next call log in again.
                self.invalidate_token();
                Err(e)
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Reuse the saved token when it is still valid; otherwise log in with the
    /// password. Mirrors HTTPApi.login + EufySecurity.connect.
    pub async fn login(&mut self, opts: LoginOptions) -> std::result::Result<(), AuthError> {
        let token_valid = self.token.is_some() && now_ms() < self.token_expiration_ms;
        if token_valid && !opts.force && opts.verify_code.is_none() && opts.captcha.is_none() {
            match self.passport_profile().await {
                Ok(()) => {
                    self.connected = true;
                    self.save_persistent();
                    return Ok(());
                }
                Err(e) => {
                    crate::warn!("Saved Eufy token rejected, logging in again", json!({"error": e.to_string()}));
                    self.invalidate_token();
                }
            }
        }
        self.password_login(&opts).await?;
        if let Some(code) = &opts.verify_code {
            self.trust_this_device(code).await;
        }
        Ok(())
    }

    async fn passport_profile(&mut self) -> Result<()> {
        let r = self.request(reqwest::Method::GET, "v2/passport/profile", None).await?;
        if r["code"].as_i64() != Some(CODE_OK) {
            bail!("passport profile: code {} {}", r["code"], r["msg"]);
        }
        let data = r["data"].as_str().ok_or_else(|| anyhow!("passport profile: no data"))?.to_string();
        let profile = self.decrypt(&data)?;
        for k in ["user_id", "nick_name", "email"] {
            if let Some(v) = profile.get(k) {
                self.set_http_api(k, v.clone());
            }
        }
        Ok(())
    }

    async fn password_login(&mut self, opts: &LoginOptions) -> std::result::Result<(), AuthError> {
        let other = |e: anyhow::Error| AuthError::Other(e.to_string());
        let server_secret = shared_secret(&self.secret_key, SERVER_PUBLIC_KEY).map_err(other)?;
        let public_key = hex::encode(self.secret_key.public_key().to_encoded_point(false).as_bytes());
        let mut data = json!({
            "ab": "US",
            "client_secret_info": { "public_key": public_key },
            "enc": 0,
            "email": self.username,
            "password": encrypt_api_data(&self.password, &server_secret),
            "time_zone": tz_offset_ms(),
            "transaction": now_ms().to_string(),
        });
        if let Some(code) = &opts.verify_code {
            data["verify_code"] = json!(code);
        } else if let Some((id, answer)) = &opts.captcha {
            data["captcha_id"] = json!(id);
            data["answer"] = json!(answer);
        }
        crate::info!("Logging in to Eufy with password");
        let r = self
            .request(reqwest::Method::POST, "v2/passport/login_sec", Some(data))
            .await
            .map_err(other)?;
        let code = r["code"].as_i64().unwrap_or(-1);
        let d = &r["data"];
        match code {
            CODE_OK => {
                if let Some(pk) = d["server_secret_info"]["public_key"].as_str() {
                    self.set_http_api("serverPublicKey", json!(pk));
                }
                let user_id = d["user_id"].as_str().unwrap_or_default().to_string();
                self.set_http_api("user_id", json!(user_id));
                self.set_http_api("nick_name", d["nick_name"].clone());
                if let Some(email) = d["email"].as_str() {
                    let key = shared_secret(&self.secret_key, &self.server_public_key()).map_err(other)?;
                    if let Ok(b) = decrypt_api_data(email, &key) {
                        self.set_http_api("email", json!(String::from_utf8_lossy(null_terminated(&b))));
                    }
                }
                self.token = d["auth_token"].as_str().map(str::to_string);
                self.token_expiration_ms = d["token_expires_at"].as_i64().unwrap_or(0) * 1000;
                self.headers.retain(|(k, _)| k != "gtoken");
                self.headers.push(("gtoken".into(), md5_hex(&user_id)));
                self.connected = true;
                self.save_persistent();
                Ok(())
            }
            CODE_NEED_VERIFY_CODE => {
                self.token = d["auth_token"].as_str().map(str::to_string);
                self.token_expiration_ms = d["token_expires_at"].as_i64().unwrap_or(0) * 1000;
                let body = json!({"message_type": VERIFY_CODE_TYPE_EMAIL, "transaction": now_ms().to_string()});
                if let Err(e) = self.request(reqwest::Method::POST, "v1/sms/send/verify_code", Some(body)).await {
                    crate::error!("Send verify code failed", json!({"error": e.to_string()}));
                }
                Err(AuthError::TwoFactor)
            }
            LOGIN_NEED_CAPTCHA | LOGIN_CAPTCHA_ERROR => Err(AuthError::Captcha {
                id: d["captcha_id"].as_str().unwrap_or_default().to_string(),
                image_data_url: d["item"].as_str().unwrap_or_default().to_string(),
            }),
            _ => Err(AuthError::Other(format!("login response code {code}: {}", r["msg"]))),
        }
    }

    async fn trust_this_device(&mut self, code: &str) {
        let list = self.request(reqwest::Method::GET, "v1/app/trust_device/list", None).await;
        let trusted = list.ok().is_some_and(|r| {
            r["data"]["list"]
                .as_array()
                .is_some_and(|l| l.iter().any(|d| d["is_current_device"].as_i64() == Some(1)))
        });
        if !trusted {
            let body = json!({"verify_code": code, "transaction": now_ms().to_string()});
            match self.request(reqwest::Method::POST, "v1/app/trust_device/add", Some(body)).await {
                Ok(r) if r["code"].as_i64() == Some(CODE_OK) => crate::info!("2FA done, device trusted"),
                Ok(r) => crate::error!("Add trust device failed", json!({"code": r["code"], "msg": r["msg"]})),
                Err(e) => crate::error!("Add trust device failed", json!({"error": e.to_string()})),
            }
        }
    }

    async fn list(&mut self, endpoint: &str) -> Result<Vec<Value>> {
        let body = json!({
            "device_sn": "", "num": 1000, "orderby": "", "page": 0, "station_sn": "",
            "time_zone": tz_offset_ms(), "transaction": now_ms().to_string(),
        });
        let r = self.request(reqwest::Method::POST, endpoint, Some(body)).await?;
        if r["code"].as_i64() != Some(CODE_OK) {
            bail!("{endpoint}: code {} {}", r["code"], r["msg"]);
        }
        let data = r["data"].as_str().ok_or_else(|| anyhow!("{endpoint}: no data"))?.to_string();
        match self.decrypt(&data)? {
            Value::Array(a) => Ok(a),
            _ => Ok(Vec::new()),
        }
    }

    pub async fn stations(&mut self) -> Result<Vec<Value>> {
        self.list("v2/house/station_list").await
    }

    pub async fn devices(&mut self) -> Result<Vec<Value>> {
        self.list("v2/house/device_list").await
    }

    /// DSK key used in P2P lookup packets: (key, expiration in ms).
    pub async fn dsk_key(&mut self, station_sn: &str) -> Result<(String, i64)> {
        let body = json!({
            "invalid_dsks": { station_sn: "" },
            "station_sns": [station_sn],
            "transaction": now_ms().to_string(),
        });
        let r = self
            .request(reqwest::Method::POST, "v1/app/equipment/get_dsk_keys", Some(body))
            .await?;
        if r["code"].as_i64() != Some(CODE_OK) {
            bail!("get_dsk_keys: code {} {}", r["code"], r["msg"]);
        }
        r["data"]["dsk_keys"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|k| k["station_sn"].as_str() == Some(station_sn))
            .map(|k| {
                (
                    k["dsk_key"].as_str().unwrap_or_default().to_string(),
                    k["expiration"].as_i64().unwrap_or(0) * 1000,
                )
            })
            .ok_or_else(|| anyhow!("get_dsk_keys: no key for {station_sn}"))
    }

    /// PEM private key for a P2P cipher id, if the cloud has one.
    pub async fn cipher_private_key(&mut self, cipher_id: u16, user_id: &str) -> Result<Option<String>> {
        let body = json!({
            "cipher_ids": [cipher_id],
            "user_id": user_id,
            "transaction": now_ms().to_string(),
        });
        let r = self
            .request(reqwest::Method::POST, "v2/app/cipher/get_ciphers", Some(body))
            .await?;
        if r["code"].as_i64() != Some(CODE_OK) {
            bail!("get_ciphers: code {} {}", r["code"], r["msg"]);
        }
        let Some(data) = r["data"].as_str().map(str::to_string) else { return Ok(None) };
        let list = self.decrypt(&data)?;
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["cipher_id"].as_u64() == Some(cipher_id as u64))
            .and_then(|c| c["private_key"].as_str().map(str::to_string)))
    }
}
