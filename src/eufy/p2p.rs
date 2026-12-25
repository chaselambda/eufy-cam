//! Eufy P2P (PPCS) session over UDP: address lookup through Eufy's cloud
//! servers, NAT hole punching to the station, ordered/acknowledged command
//! channel, and livestream video reassembly + decryption.
//!
//! Ported from eufy-security-client 3.2.0 `build/p2p/session.js` and
//! `build/p2p/utils.js`, keeping only what a camera livestream needs. Left out
//! on purpose: locks/safes/smart-drop payloads, talkback, video downloads,
//! RTSP, energy-saving keepalive, and the LAN broadcast lookup (the server is
//! never on the camera's LAN; the camera punches through to us from the WAN).
//!
//! The session runs as one task that owns the socket. Callers talk to it via
//! [`P2pHandle`]. When the connection drops the task exits; the caller makes a
//! new session.

use super::api::Api;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyInit};
use anyhow::{anyhow, bail, Result};
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::{Pkcs1v15Encrypt, RsaPrivateKey};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, Mutex};

// ---------------------------------------------------------------------------
// Protocol constants (p2p/types.js)

mod req {
    pub const LOOKUP_WITH_KEY: [u8; 2] = [0xF1, 0x26];
    pub const LOOKUP_WITH_KEY2: [u8; 2] = [0xF1, 0x6a];
    pub const TURN_LOOKUP_WITH_KEY: [u8; 2] = [0xF1, 0x80];
    pub const TURN_SERVER_INIT: [u8; 2] = [0xF1, 0x70];
    pub const TURN_CLIENT_OK: [u8; 2] = [0xF1, 0x72];
    pub const CHECK_CAM2: [u8; 2] = [0xF1, 0x83];
    pub const PING: [u8; 2] = [0xF1, 0xE0];
    pub const PONG: [u8; 2] = [0xF1, 0xE1];
    pub const CHECK_CAM: [u8; 2] = [0xF1, 0x41];
    pub const DATA: [u8; 2] = [0xF1, 0xD0];
    pub const ACK: [u8; 2] = [0xF1, 0xD1];
    pub const END: [u8; 2] = [0xF1, 0xF0];
}

mod resp {
    pub const LOOKUP_ADDR: [u8; 2] = [0xF1, 0x40];
    /// Same code as a CHECK_CAM request: this is what the camera sends while
    /// punching through its NAT towards us.
    pub const LOCAL_LOOKUP_RESP: [u8; 2] = [0xF1, 0x41];
    pub const TURN_SERVER_OK: [u8; 2] = [0xF1, 0x71];
    pub const TURN_SERVER_TOKEN: [u8; 2] = [0xF1, 0x73];
    pub const LOOKUP_ADDR2: [u8; 2] = [0xF1, 0x82];
    pub const TURN_SERVER_CAM_ID: [u8; 2] = [0xF1, 0x84];
    pub const END: [u8; 2] = [0xF1, 0xF0];
    pub const PONG: [u8; 2] = [0xF1, 0xE1];
    pub const PING: [u8; 2] = [0xF1, 0xE0];
    pub const CAM_ID: [u8; 2] = [0xF1, 0x42];
    pub const ACK: [u8; 2] = [0xF1, 0xD1];
    pub const DATA: [u8; 2] = [0xF1, 0xD0];
}

const DT_DATA: usize = 0;
const DT_VIDEO: usize = 1;
const DT_CONTROL: usize = 2;
const DT_BINARY: usize = 3;

pub const CMD_START_REALTIME_MEDIA: u16 = 1003;
pub const CMD_STOP_REALTIME_MEDIA: u16 = 1004;
const CMD_GATEWAYINFO: u16 = 1100;
const CMD_PING: u16 = 1139;
const CMD_GET_DEVICE_PING: u16 = 1152;
const CMD_VIDEO_FRAME: u16 = 1300;
const CMD_AUDIO_FRAME: u16 = 1301;
pub const CMD_SET_PAYLOAD: u16 = 1350;

const ERROR_FAILED_TO_REQUEST: i32 = 503;

pub const STATION_CHANNEL: u8 = 255;
const MAGIC_WORD: &[u8; 4] = b"XZYH";

const MAX_RETRIES: u32 = 10;
const MAX_COMMAND_RESULT_WAIT: Duration = Duration::from_secs(30);
const MAX_GATEWAY_COMMAND_RESULT_WAIT: Duration = Duration::from_secs(5);
const MAX_CONNECTION_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_AKNOWLEDGE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const LOOKUP_RETRY_TIMEOUT: Duration = Duration::from_secs(1);
const LOOKUP2_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_EXPECTED_SEQNO_WAIT: Duration = Duration::from_secs(20);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_COMMAND_QUEUE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_STREAM_DATA_WAIT: Duration = Duration::from_secs(5);
const RESEND_NOT_ACKNOWLEDGED_COMMAND: Duration = Duration::from_millis(100);
const UDP_RECVBUFFERSIZE_BYTES: usize = 1_048_576;
const MAX_VIDEO_PACKET_BYTES: usize = 655_360;
const P2P_DATA_HEADER_BYTES: usize = 16;
const SEQUENCE_PROCESSING_BOUNDARY: i32 = 20_000;
const MAX_SEQUENCE_NUMBER: i32 = 65_535;
const LOOP_RUNAWAY_LIMIT: u32 = 1000;

/// Commands whose payload is AES-encrypted once a key is negotiated.
const ENCRYPTED_COMMANDS: &[u16] = &[
    1001, 1002, 1004, 1005, 1006, 1007, 1008, 1009, 1010, 1011, 1015, 1017, 1019, 1035, 1045, 1056, 1145, 1146,
    1152, 1200, 1207, 1210, 1213, 1214, 1226, 1227, 1229, 1230, 1233, 1236, 1240, 1241, 1243, 1246, 1272, 1273,
    1275, 1400, 1401, 1402, 1403, 1408, 1409, 1410, 1412, 1413, 1506, 1507, 1607, 1609, 1610, 1611, 1702, 1703,
    1704, 1705, 1706, 1707, 1708, 1709, 1013, 1202, 1205, 1206, 1024, 1025, 1132, 1215, 1216, 1217, 1414, 1026,
    1164, 1201, 1027, 1047, 1048, 1029, 1034, 1036, 1043, 1057, 1203, 1218, 1219, 1220, 1221, 1222, 1223, 1224,
    1232, 1234, 1235, 1237, 1238, 1248, 1253, 1257, 1269, 1800, 1037, 1040, 1038, 1049, 1050, 1051, 1054, 1060,
    1204, 1254, 1255, 1256, 1258, 1259, 1260, 1261, 1262, 1264, 1271, 1350, 1404, 1101, 1106, 1108, 1110, 1111,
    1112, 1113, 1114, 1116, 1117, 1118, 1119, 1121, 1103, 1129, 1211, 1228, 1231, 1242, 1249, 1250, 1251, 1252,
    1405, 1406, 1407, 1700,
];

// ---------------------------------------------------------------------------
// Packet builders and crypto (p2p/utils.js)

fn string_with_length(input: &str, chunk: usize) -> Vec<u8> {
    let b = input.as_bytes();
    let size = if b.len() < chunk { chunk } else { b.len().div_ceil(chunk) * chunk };
    let mut out = vec![0u8; size];
    out[..b.len()].copy_from_slice(b);
    out
}

fn p2p_did_to_buffer(did: &str) -> Vec<u8> {
    let parts: Vec<&str> = did.split('-').collect();
    let mut out = string_with_length(parts.first().copied().unwrap_or(""), 8);
    let num: u32 = parts.get(1).and_then(|p| p.parse().ok()).unwrap_or(0);
    out.extend_from_slice(&num.to_be_bytes());
    out.extend(string_with_length(parts.get(2).copied().unwrap_or(""), 8));
    out.truncate(20);
    out.resize(20, 0);
    out
}

/// Cloud lookup servers are stored obfuscated in the station's `app_conn`.
pub fn decode_p2p_cloud_ips(data: &str) -> Vec<SocketAddr> {
    let lut = hex::decode(
        "4959433db5bf6da347534f6165e371e9677f02030badb3892b2f35c16b8b959711e5a70deff1050783fb9d3bc5c713171d1f2529d3df",
    )
    .expect("static table");
    let encoded = data.split(':').next().unwrap_or("");
    let chars = data.as_bytes();
    let mut out = vec![0u8; encoded.len() / 2];
    for i in 0..out.len() {
        let mut z: i32 = 0x39;
        for &b in &out[..i] {
            z ^= b as i32;
        }
        let x = chars.get(i * 2 + 1).map_or(0, |&c| c as i32 - 'A' as i32);
        let y = chars.get(i * 2).map_or(0, |&c| (c as i32 - 'A' as i32) * 0x10);
        out[i] = (z ^ lut[i % lut.len()] as i32 ^ (x + y)) as u8;
    }
    String::from_utf8_lossy(&out)
        .split(',')
        .filter_map(|ip| ip.trim_end_matches('\0').parse::<Ipv4Addr>().ok())
        .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, 32100)))
        .collect()
}

fn build_message(msg_id: [u8; 2], payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(4 + payload.len());
    m.extend_from_slice(&msg_id);
    m.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    m.extend_from_slice(payload);
    m
}

fn build_command_header(seq: u16, command_type: u16) -> Vec<u8> {
    let mut h = vec![0xD1, DT_DATA as u8];
    h.extend_from_slice(&seq.to_be_bytes());
    h.extend_from_slice(MAGIC_WORD);
    h.extend_from_slice(&command_type.to_le_bytes());
    h
}

fn pad16(mut data: Vec<u8>) -> Vec<u8> {
    let size = if data.len() < 16 { 16 } else { data.len().div_ceil(16) * 16 };
    data.resize(size, 0);
    data
}

fn aes128_ecb_encrypt(data: &[u8], key: &[u8]) -> Vec<u8> {
    let mut enc = ecb::Encryptor::<aes::Aes128>::new(key.into());
    let mut out = data.to_vec();
    for block in out.chunks_exact_mut(16) {
        enc.encrypt_block_mut(block.into());
    }
    out
}

/// AES-ECB without padding. Returns None when the input is not whole blocks
/// (the library then falls back to the raw bytes).
fn aes_ecb_decrypt(data: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    if data.len() % 16 != 0 {
        return None;
    }
    let mut out = data.to_vec();
    macro_rules! run {
        ($c:ty) => {{
            let mut dec = ecb::Decryptor::<$c>::new_from_slice(key).ok()?;
            for block in out.chunks_exact_mut(16) {
                dec.decrypt_block_mut(block.into());
            }
        }};
    }
    match key.len() {
        16 => run!(aes::Aes128),
        24 => run!(aes::Aes192),
        32 => run!(aes::Aes256),
        _ => return None,
    }
    Some(out)
}

fn level1_key(station_sn: &str, p2p_did: &str) -> Vec<u8> {
    let sn_tail = &station_sn[station_sn.len().saturating_sub(7)..];
    let i = p2p_did.find('-').unwrap_or(0);
    let did_part = &p2p_did[i..(i + 9).min(p2p_did.len())];
    format!("{sn_tail}{did_part}").into_bytes()
}

/// Header + payload for a command; `body` is the command-specific data.
fn build_payload(encryption: u8, key: Option<&[u8]>, command_type: u16, channel: u8, body: Vec<u8>) -> Vec<u8> {
    let encrypted = ENCRYPTED_COMMANDS.contains(&command_type)
        && encryption != 0
        && key.is_some_and(|k| k.len() == 16);
    let data = if encrypted { pad16(body) } else { body };
    let mut p = Vec::with_capacity(10 + data.len());
    p.extend_from_slice(&(data.len() as u16).to_le_bytes());
    p.extend_from_slice(&[0, 0, 1, 0, channel, if encrypted { encryption } else { 0 }, 0, 0]);
    if encrypted {
        p.extend(aes128_ecb_encrypt(&data, key.unwrap()));
    } else {
        p.extend(data);
    }
    p
}

fn void_payload(channel: u8) -> Vec<u8> {
    vec![0, 0, 0, 0, 1, 0, channel, 0, 0, 0]
}

pub fn find_start_code(d: &[u8]) -> bool {
    (d.len() >= 4 && ((d[0] == 0 && d[1] == 0 && d[2] == 1) || (d[0] == 0 && d[1] == 0 && d[2] == 0 && d[3] == 1)))
        || (d.len() == 3 && d[0] == 0 && d[1] == 0 && d[2] == 1)
}

fn is_iframe_bytes(d: &[u8]) -> bool {
    const VALID: [u8; 6] = [64, 66, 68, 78, 101, 103];
    d.len() >= 5 && (VALID.contains(&d[3]) || VALID.contains(&d[4]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

/// Codec from the first NAL of a keyframe (p2p/utils.js getVideoCodec).
pub fn video_codec(d: &[u8]) -> VideoCodec {
    const H265: [u8; 5] = [38, 64, 66, 68, 78];
    if d.len() >= 5 && (H265.contains(&d[3]) || H265.contains(&d[4])) {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    }
}

/// Station serials whose frame header flag is trusted for keyframes.
fn header_keyframe_station(sn: &str) -> bool {
    const P: [&str; 16] = [
        "T8410", "T8400", "T8401", "T8411", "T8202", "T8422", "T8424", "T8423", "T8130", "T8131", "T8420", "T8440",
        "T8171", "T8426", "T8441", "T8442",
    ];
    P.iter().any(|p| sn.starts_with(p))
}

fn local_ipv4() -> Ipv4Addr {
    // The address of the interface that routes to the internet; same as the
    // library's "first non-internal IPv4" on a single-NIC server.
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("8.8.8.8:80").map(|_| s))
        .and_then(|s| s.local_addr())
        .ok()
        .and_then(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => Some(v4),
            _ => None,
        })
        .unwrap_or(Ipv4Addr::UNSPECIFIED)
}

fn ipv4_le(b: &[u8]) -> Ipv4Addr {
    Ipv4Addr::new(b[3], b[2], b[1], b[0])
}

// ---------------------------------------------------------------------------
// Session

#[derive(Clone, Debug)]
pub struct StationInfo {
    pub serial: String,
    pub p2p_did: String,
    pub app_conn: String,
    pub admin_user_id: String,
}

struct MsgState {
    sequence: u16,
    command_type: u16,
    channel: u8,
    data: Vec<u8>,
    retries: u32,
    acknowledged: bool,
    return_code: Option<i32>,
    next_resend: Instant,
    ack_deadline: Instant,
    result_deadline: Option<Instant>,
    reply: Option<oneshot::Sender<i32>>,
}

struct QueuedCmd {
    command_type: u16,
    channel: u8,
    body: CmdBody,
    queued_at: Instant,
    reply: Option<oneshot::Sender<i32>>,
}

enum CmdBody {
    Void,
    Int { value: u32, str_value: String },
    StringPayload(String),
}

#[derive(Default)]
struct Builder {
    command_id: u16,
    bytes_to_read: usize,
    channel: u8,
    sign_code: u8,
    msg_type: u8,
    bytes_read: usize,
    buf: Vec<u8>,
}

struct DataMsg {
    data: Vec<u8>,
}

#[derive(Default)]
struct StreamState {
    leftover: Vec<u8>,
    queued: BTreeMap<u16, DataMsg>,
    wait_for_seq_deadline: Option<Instant>,
    streaming: bool,
    stream_channel: i32,
    received_first_iframe: bool,
    pre_frame: Vec<u8>,
    data_deadline: Option<Instant>,
    invalid: bool,
}

enum Ctl {
    Start { channel: u8, body: CmdBody, command_type: u16, frames: mpsc::Sender<Vec<u8>>, reply: oneshot::Sender<i32> },
    Stop { channel: u8 },
    Close,
}

/// Cheap handle to a running P2P session task.
#[derive(Clone)]
pub struct P2pHandle {
    tx: mpsc::Sender<Ctl>,
    connected: Arc<AtomicBool>,
    pub rsa_public_hex: String,
}

impl P2pHandle {
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst) && !self.tx.is_closed()
    }

    /// Ask the station to stream `channel`. Frames (Annex-B access units,
    /// starting at the first keyframe) arrive on the returned receiver, which
    /// closes when the stream ends. The oneshot resolves to the station's
    /// return code for the start command (0 = success).
    pub async fn start_livestream(
        &self,
        channel: u8,
        command_type: u16,
        payload: LivestreamPayload,
    ) -> Result<(mpsc::Receiver<Vec<u8>>, oneshot::Receiver<i32>)> {
        let (ftx, frx) = mpsc::channel(256);
        let (rtx, rrx) = oneshot::channel();
        let body = match payload {
            LivestreamPayload::Int { value } => CmdBody::Int { value, str_value: self.rsa_public_hex.clone() },
            LivestreamPayload::Json(s) => CmdBody::StringPayload(s),
        };
        self.tx
            .send(Ctl::Start { channel, body, command_type, frames: ftx, reply: rtx })
            .await
            .map_err(|_| anyhow!("P2P session closed"))?;
        Ok((frx, rrx))
    }

    pub async fn stop_livestream(&self, channel: u8) {
        let _ = self.tx.send(Ctl::Stop { channel }).await;
    }

    pub async fn close(&self) {
        let _ = self.tx.send(Ctl::Close).await;
    }
}

pub enum LivestreamPayload {
    /// CMD_START_REALTIME_MEDIA with the channel as value and our RSA key.
    Int { value: u32 },
    /// CMD_SET_PAYLOAD / CMD_DOORBELL_SET_PAYLOAD JSON body.
    Json(String),
}

#[derive(PartialEq)]
enum Phase {
    Lookup,
    Connecting,
    Connected,
}

struct Session {
    sock: UdpSocket,
    station: StationInfo,
    api: Arc<Mutex<Api>>,
    dsk_key: String,
    cloud: Vec<SocketAddr>,
    phase: Phase,
    connected_flag: Arc<AtomicBool>,
    lookup_started: Instant,
    last_lookup: Option<Instant>,
    last_lookup2: Option<Instant>,
    connect_deadline: Option<Instant>,
    turn_handshaking: Vec<Ipv4Addr>,
    turn_confirmed: bool,
    connect_addr: Option<SocketAddr>,
    connect_time: Option<Instant>,
    last_pong: Option<Instant>,
    last_pong_data: Vec<u8>,
    next_ping: Instant,
    seq_number: u16,
    encryption: u8,
    p2p_key: Option<Vec<u8>>,
    states: BTreeMap<u16, MsgState>,
    queue: VecDeque<QueuedCmd>,
    expected_seq: [u16; 4],
    builders: [Builder; 4],
    streams: [StreamState; 4],
    rsa: RsaPrivateKey,
    frames: Option<mpsc::Sender<Vec<u8>>>,
    done: bool,
}

fn inc(seq: u16) -> u16 {
    if (seq as i32) < MAX_SEQUENCE_NUMBER { seq + 1 } else { 0 }
}

fn between(n: i32, lo: i32, hi: i32) -> bool {
    n >= lo && n < hi
}

fn already_processed(expected: u16, received: u16) -> bool {
    let (e, r) = (expected as i32, received as i32);
    if e - SEQUENCE_PROCESSING_BOUNDARY > 0 {
        between(r, e - SEQUENCE_PROCESSING_BOUNDARY, e)
    } else {
        between(r, 0, e) || between(r, MAX_SEQUENCE_NUMBER + (e - SEQUENCE_PROCESSING_BOUNDARY), MAX_SEQUENCE_NUMBER)
    }
}

/// Look the station up through Eufy's servers and open a P2P session.
/// Resolves once the station answers our CHECK_CAM, or fails on timeout.
pub async fn connect(station: StationInfo, api: Arc<Mutex<Api>>, dsk_key: String) -> Result<P2pHandle> {
    let cloud = decode_p2p_cloud_ips(&station.app_conn);
    if cloud.is_empty() {
        bail!("station {} has no P2P cloud addresses", station.serial);
    }
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = s.set_recv_buffer_size(UDP_RECVBUFFERSIZE_BYTES);
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
    let sock = UdpSocket::from_std(s.into())?;

    // A fresh 1024-bit key per session, like the library's _initialize().
    // The station encrypts each stream's AES key with it.
    let rsa = tokio::task::spawn_blocking(|| RsaPrivateKey::new(&mut rand::rngs::OsRng, 1024)).await??;
    let rsa_public_hex = hex::encode(rsa.n().to_bytes_be());

    let connected = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel(16);
    let (ready_tx, ready_rx) = oneshot::channel();
    let now = Instant::now();
    let session = Session {
        sock,
        station,
        api,
        dsk_key,
        cloud,
        phase: Phase::Lookup,
        connected_flag: connected.clone(),
        lookup_started: now,
        last_lookup: None,
        last_lookup2: None,
        connect_deadline: None,
        turn_handshaking: Vec::new(),
        turn_confirmed: false,
        connect_addr: None,
        connect_time: None,
        last_pong: None,
        last_pong_data: Vec::new(),
        next_ping: now,
        seq_number: 0,
        encryption: 0,
        p2p_key: None,
        states: BTreeMap::new(),
        queue: VecDeque::new(),
        expected_seq: [0; 4],
        builders: Default::default(),
        streams: Default::default(),
        rsa,
        frames: None,
        done: false,
    };
    tokio::spawn(session.run(rx, ready_tx));
    match ready_rx.await {
        Ok(Ok(addr)) => {
            crate::info!(format!("Connected to station over P2P on {addr}"));
            Ok(P2pHandle { tx, connected, rsa_public_hex })
        }
        Ok(Err(e)) => Err(e),
        Err(_) => bail!("P2P session ended before connecting"),
    }
}

impl Session {
    async fn run(mut self, mut rx: mpsc::Receiver<Ctl>, ready: oneshot::Sender<Result<SocketAddr>>) {
        let mut ready = Some(ready);
        let mut buf = vec![0u8; 2048];
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let sn = self.station.serial.clone();
        while !self.done {
            tokio::select! {
                r = self.sock.recv_from(&mut buf) => {
                    match r {
                        Ok((n, from)) => {
                            let msg = buf[..n].to_vec();
                            self.handle_msg(&msg, from).await;
                        }
                        Err(e) => crate::debug!("P2P socket error", json!({"error": e.to_string(), "stationSN": sn})),
                    }
                }
                ctl = rx.recv() => match ctl {
                    Some(Ctl::Start { channel, body, command_type, frames, reply }) => {
                        self.frames = Some(frames);
                        self.enqueue(command_type, channel, body, Some(reply)).await;
                    }
                    Some(Ctl::Stop { channel }) => {
                        self.enqueue(CMD_STOP_REALTIME_MEDIA, channel,
                            CmdBody::Int { value: channel as u32, str_value: String::new() }, None).await;
                    }
                    Some(Ctl::Close) | None => {
                        if let Some(a) = self.connect_addr {
                            self.send(a, req::END, &[]).await;
                        }
                        self.disconnected("closed");
                    }
                },
                _ = tick.tick() => self.on_tick().await,
            }
            if self.phase == Phase::Connected {
                if let Some(r) = ready.take() {
                    let _ = r.send(Ok(self.connect_addr.unwrap()));
                }
            }
        }
        if let Some(r) = ready.take() {
            let _ = r.send(Err(anyhow!("No P2P connection could be established to station {sn}")));
        }
    }

    async fn send(&self, to: SocketAddr, msg_id: [u8; 2], payload: &[u8]) {
        if let Err(e) = self.sock.send_to(&build_message(msg_id, payload), to).await {
            crate::debug!("P2P send failed", json!({"error": e.to_string(), "to": to.to_string()}));
        }
    }

    fn disconnected(&mut self, why: &str) {
        if self.phase == Phase::Connected {
            let msg = format!("P2P connection to station {} closed: {why}", self.station.serial);
            if why == "closed" {
                crate::info!(msg); // we asked for it
            } else {
                crate::warn!(msg);
            }
        }
        self.connected_flag.store(false, Ordering::SeqCst);
        self.end_stream(DT_VIDEO, false);
        for (_, s) in std::mem::take(&mut self.states) {
            if let Some(r) = s.reply {
                let _ = r.send(-134); // ERROR_CONNECT_TIMEOUT
            }
        }
        self.done = true;
    }

    // -- periodic work: lookup retries, timeouts, retransmits, heartbeat ------

    async fn on_tick(&mut self) {
        let now = Instant::now();
        match self.phase {
            Phase::Lookup | Phase::Connecting => {
                if self.phase == Phase::Lookup {
                    if now.duration_since(self.lookup_started) >= MAX_LOOKUP_TIMEOUT {
                        crate::error!("All address lookup tentatives failed.", json!({"stationSN": self.station.serial}));
                        self.disconnected("lookup timeout");
                        return;
                    }
                    if self.last_lookup.map_or(true, |t| now.duration_since(t) >= LOOKUP_RETRY_TIMEOUT) {
                        self.last_lookup = Some(now);
                        self.cloud_lookup().await;
                    }
                    if now.duration_since(self.lookup_started) >= LOOKUP2_TIMEOUT
                        && self.last_lookup2.map_or(true, |t| now.duration_since(t) >= LOOKUP_RETRY_TIMEOUT)
                    {
                        self.last_lookup2 = Some(now);
                        self.cloud_lookup2().await;
                    }
                }
                if self.connect_deadline.is_some_and(|d| now >= d) {
                    crate::warn!(format!(
                        "Tried all hosts, no connection could be established to station {}.",
                        self.station.serial
                    ));
                    self.disconnected("connect timeout");
                }
            }
            Phase::Connected => {
                if now >= self.next_ping {
                    self.next_ping = now + HEARTBEAT_INTERVAL;
                    let lost = match (self.last_pong, self.connect_time) {
                        (Some(p), _) => now.duration_since(p) >= HEARTBEAT_INTERVAL * MAX_RETRIES,
                        (None, Some(c)) => now.duration_since(c) >= HEARTBEAT_INTERVAL * MAX_RETRIES,
                        _ => false,
                    };
                    if lost {
                        crate::warn!(format!(
                            "Heartbeat check failed for station {}. Connection seems lost.",
                            self.station.serial
                        ));
                        self.disconnected("heartbeat");
                        return;
                    }
                    let data = self.last_pong_data.clone();
                    self.send(self.connect_addr.unwrap(), req::PING, &data).await;
                }
                self.check_states(now).await;
                for dt in [DT_DATA, DT_VIDEO, DT_CONTROL, DT_BINARY] {
                    if self.streams[dt].wait_for_seq_deadline.is_some_and(|d| now >= d) {
                        self.streams[dt].wait_for_seq_deadline = None;
                        self.end_stream(dt, true);
                    }
                    if self.streams[dt].data_deadline.is_some_and(|d| now >= d) {
                        crate::info!(format!(
                            "Stopping the station stream, because we haven't received any data for {} seconds",
                            MAX_STREAM_DATA_WAIT.as_secs()
                        ));
                        self.streams[dt].data_deadline = None;
                        self.end_stream(dt, true);
                    }
                }
                self.send_queued().await;
            }
        }
    }

    async fn cloud_lookup(&self) {
        let port = self.sock.local_addr().map(|a| a.port()).unwrap_or(0);
        let mut ip = local_ipv4().octets();
        ip.reverse();
        let mut p = p2p_did_to_buffer(&self.station.p2p_did);
        p.extend_from_slice(&[0x00, 0x02]);
        p.extend_from_slice(&port.to_le_bytes());
        p.extend_from_slice(&ip);
        p.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0x02, 0x04, 0, 0]);
        p.extend_from_slice(self.dsk_key.as_bytes());
        p.extend_from_slice(&[0, 0, 0, 0]);
        for a in &self.cloud {
            self.send(*a, req::LOOKUP_WITH_KEY, &p).await;
        }
    }

    async fn cloud_lookup2(&self) {
        let mut p = p2p_did_to_buffer(&self.station.p2p_did);
        p.extend_from_slice(self.dsk_key.as_bytes());
        p.extend_from_slice(&[0, 0, 0, 0]);
        for a in &self.cloud {
            self.send(*a, req::LOOKUP_WITH_KEY2, &p).await;
        }
    }

    async fn send_cam_check(&self, to: SocketAddr) {
        let mut p = p2p_did_to_buffer(&self.station.p2p_did);
        p.extend_from_slice(&[0, 0, 0]);
        self.send(to, req::CHECK_CAM, &p).await;
    }

    async fn send_cam_check2(&self, to: SocketAddr, data: &[u8]) {
        let mut p = data.to_vec();
        p.extend(p2p_did_to_buffer(&self.station.p2p_did));
        p.extend_from_slice(&[0, 0, 0, 0]);
        self.send(to, req::CHECK_CAM2, &p).await;
    }

    /// CHECK_CAM to the port and its neighbours (NATs often shift by a few).
    async fn connect_to(&mut self, addr: SocketAddrV4) {
        crate::debug!(format!("Connecting to host {} on port {} (CHECK_CAM)", addr.ip(), addr.port()));
        let port = addr.port();
        for p in port.saturating_sub(3)..=port.saturating_add(3) {
            self.send_cam_check(SocketAddr::V4(SocketAddrV4::new(*addr.ip(), p))).await;
        }
        if self.connect_deadline.is_none() {
            self.connect_deadline = Some(Instant::now() + MAX_CONNECTION_TIMEOUT);
        }
        if self.phase == Phase::Lookup {
            self.phase = Phase::Connecting;
        }
    }

    // -- incoming packets -----------------------------------------------------

    async fn handle_msg(&mut self, msg: &[u8], from: SocketAddr) {
        if msg.len() < 4 {
            return;
        }
        let h = [msg[0], msg[1]];
        let connected = self.phase == Phase::Connected;
        match h {
            resp::LOCAL_LOOKUP_RESP if !connected && msg.len() >= 24 => {
                let s = |b: &[u8]| String::from_utf8_lossy(b).trim_end_matches('\0').to_string();
                let did = format!(
                    "{}-{:06}-{}",
                    s(&msg[4..12]),
                    u32::from_be_bytes(msg[12..16].try_into().unwrap()),
                    s(&msg[16..24])
                );
                if did == self.station.p2p_did {
                    if let SocketAddr::V4(a) = from {
                        self.connect_to(a).await;
                    }
                }
            }
            resp::LOOKUP_ADDR if !connected && msg.len() >= 12 => {
                let port = u16::from_le_bytes([msg[6], msg[7]]);
                let ip = ipv4_le(&msg[8..12]);
                if ip.is_unspecified() {
                    return;
                }
                crate::debug!("Trying to connect in QUICKEST mode...", json!({"ip": ip.to_string(), "port": port}));
                self.connect_to(SocketAddrV4::new(ip, port)).await;
            }
            resp::CAM_ID | resp::TURN_SERVER_CAM_ID if !connected => {
                self.phase = Phase::Connected;
                self.connect_addr = Some(from);
                self.connect_time = Some(Instant::now());
                self.last_pong = None;
                self.last_pong_data.clear();
                self.next_ping = Instant::now();
                self.connected_flag.store(true, Ordering::SeqCst);
                // The station's first answer tells us how commands are encrypted.
                self.queue.push_front(QueuedCmd {
                    command_type: CMD_GATEWAYINFO,
                    channel: STATION_CHANNEL,
                    body: CmdBody::Void,
                    queued_at: Instant::now(),
                    reply: None,
                });
                self.send_queued().await;
            }
            resp::PONG => {
                self.last_pong = Some(Instant::now());
                self.last_pong_data = msg[4..].to_vec();
            }
            resp::PING => self.send(from, req::PONG, &[]).await,
            resp::END => {
                crate::debug!("Received message - END");
                self.disconnected("station sent END");
            }
            resp::ACK if msg.len() >= 8 => {
                let dt = msg[5] as usize;
                let n = u16::from_be_bytes([msg[6], msg[7]]) as usize;
                for i in 1..=n {
                    let idx = 6 + i * 2;
                    if idx + 2 > msg.len() {
                        break;
                    }
                    let seq = u16::from_be_bytes([msg[idx], msg[idx + 1]]);
                    if dt == DT_DATA {
                        self.on_ack(seq);
                    }
                }
                self.send_queued().await;
            }
            resp::DATA if connected && msg.len() >= 8 => {
                let dt = msg[5] as usize;
                let seq = u16::from_be_bytes([msg[6], msg[7]]);
                let mut ack = vec![msg[4], msg[5], 0, 1];
                ack.extend_from_slice(&seq.to_be_bytes());
                self.send(from, req::ACK, &ack).await;
                if msg[4] != 0xD1 || dt > DT_BINARY {
                    return;
                }
                let m = DataMsg { data: msg[8..].to_vec() };
                if seq == self.expected_seq[dt] {
                    self.streams[dt].wait_for_seq_deadline = None;
                    self.expected_seq[dt] = inc(self.expected_seq[dt]);
                    self.parse_data_message(dt, m).await;
                    while let Some(q) = self.streams[dt].queued.remove(&self.expected_seq[dt]) {
                        self.expected_seq[dt] = inc(self.expected_seq[dt]);
                        self.parse_data_message(dt, q).await;
                    }
                } else if already_processed(self.expected_seq[dt], seq) {
                    // Retransmission of something we already handled.
                } else {
                    let st = &mut self.streams[dt];
                    if st.wait_for_seq_deadline.is_none() {
                        st.wait_for_seq_deadline = Some(Instant::now() + MAX_EXPECTED_SEQNO_WAIT);
                    }
                    st.queued.entry(seq).or_insert(m);
                }
            }
            resp::LOOKUP_ADDR2 if !connected && msg.len() >= 24 => {
                let port = u16::from_le_bytes([msg[6], msg[7]]);
                let ip = ipv4_le(&msg[8..12]);
                let data = msg[20..24].to_vec();
                let to = SocketAddr::V4(SocketAddrV4::new(ip, port));
                crate::debug!(format!("Connecting to host {ip} on port {port} (CHECK_CAM2)..."));
                for _ in 0..4 {
                    self.send_cam_check2(to, &data).await;
                }
                if self.connect_deadline.is_none() {
                    self.connect_deadline = Some(Instant::now() + MAX_CONNECTION_TIMEOUT);
                }
                self.phase = Phase::Connecting;
                if !self.turn_handshaking.contains(&ip) {
                    self.turn_handshaking.push(ip);
                    self.send(to, req::TURN_SERVER_INIT, &[]).await;
                }
            }
            resp::TURN_SERVER_OK if !connected && !self.turn_confirmed => {
                self.send(from, req::TURN_CLIENT_OK, &[]).await;
                self.turn_confirmed = true;
            }
            resp::TURN_SERVER_TOKEN if !connected && msg.len() >= 10 => {
                let port = u16::from_be_bytes([msg[8], msg[9]]);
                let binary_ip = msg[4..8].to_vec();
                let to = SocketAddr::new(from.ip(), port);
                for _ in 0..4 {
                    self.send_cam_check2(to, &binary_ip).await;
                }
                if let std::net::IpAddr::V4(fip) = from.ip() {
                    let mut p = p2p_did_to_buffer(&self.station.p2p_did);
                    p.extend_from_slice(&[0x00, 0x02]);
                    p.extend_from_slice(&port.to_le_bytes());
                    let mut o = fip.octets();
                    o.reverse();
                    p.extend_from_slice(&o);
                    p.extend_from_slice(&[0; 8]);
                    p.extend_from_slice(&binary_ip);
                    for a in self.cloud.clone() {
                        self.send(a, req::TURN_LOOKUP_WITH_KEY, &p).await;
                    }
                }
            }
            _ => {}
        }
    }

    fn on_ack(&mut self, seq: u16) {
        let Some(st) = self.states.get_mut(&seq) else { return };
        if st.acknowledged {
            return;
        }
        if st.command_type == CMD_PING || st.command_type == CMD_GET_DEVICE_PING {
            self.states.remove(&seq);
            return;
        }
        st.acknowledged = true;
        let wait = if st.command_type == CMD_GATEWAYINFO { MAX_GATEWAY_COMMAND_RESULT_WAIT } else { MAX_COMMAND_RESULT_WAIT };
        st.result_deadline = Some(Instant::now() + wait);
    }

    /// Reassemble a P2P message that may span several DATA packets
    /// (session.js parseDataMessage).
    async fn parse_data_message(&mut self, dt: usize, msg: DataMsg) {
        if (dt == DT_BINARY || dt == DT_VIDEO) && !self.streams[dt].streaming {
            return;
        }
        let mut data = std::mem::take(&mut self.streams[dt].leftover);
        data.extend_from_slice(&msg.data);
        let mut pos = 0usize;
        let mut runaway = 0u32;
        loop {
            let rest = &data[pos..];
            let b = &mut self.builders[dt];
            if rest.len() >= 4 && &rest[..4] == MAGIC_WORD {
                if rest.len() < P2P_DATA_HEADER_BYTES {
                    self.streams[dt].leftover = rest.to_vec();
                    break;
                }
                b.command_id = u16::from_le_bytes([rest[4], rest[5]]);
                b.bytes_to_read = u32::from_le_bytes(rest[6..10].try_into().unwrap()) as usize;
                b.channel = rest[12];
                b.sign_code = rest[13];
                b.msg_type = rest[14];
                b.buf.clear();
                b.bytes_read = 0;
                pos += P2P_DATA_HEADER_BYTES;
                let rest = &data[pos..];
                if rest.len() >= b.bytes_to_read {
                    b.buf.extend_from_slice(&rest[..b.bytes_to_read]);
                    b.bytes_read = b.bytes_to_read;
                    pos += b.bytes_to_read;
                    if data.len() - pos <= P2P_DATA_HEADER_BYTES {
                        self.streams[dt].leftover = data[pos..].to_vec();
                        pos = data.len();
                    }
                } else {
                    if rest.len() <= P2P_DATA_HEADER_BYTES {
                        self.streams[dt].leftover = rest.to_vec();
                    } else {
                        b.buf.extend_from_slice(rest);
                        b.bytes_read = rest.len();
                    }
                    pos = data.len();
                }
            } else {
                let need = b.bytes_to_read.saturating_sub(b.bytes_read);
                if need <= rest.len() {
                    b.buf.extend_from_slice(&rest[..need]);
                    b.bytes_read += need;
                    pos += need;
                    if data.len() - pos <= P2P_DATA_HEADER_BYTES {
                        self.streams[dt].leftover = data[pos..].to_vec();
                        pos = data.len();
                    }
                } else {
                    if rest.len() <= P2P_DATA_HEADER_BYTES {
                        self.streams[dt].leftover = rest.to_vec();
                    } else {
                        b.buf.extend_from_slice(rest);
                        b.bytes_read += rest.len();
                    }
                    pos = data.len();
                }
            }
            let b = &mut self.builders[dt];
            if b.bytes_read == b.bytes_to_read && (b.bytes_to_read > 0 || b.command_id != 0) {
                let complete = std::mem::take(b);
                self.handle_data(dt, complete).await;
            }
            runaway += 1;
            if pos >= data.len() || runaway >= LOOP_RUNAWAY_LIMIT {
                break;
            }
        }
        if runaway >= LOOP_RUNAWAY_LIMIT {
            crate::warn!("Infinite loop detected during parsing of p2p message");
            self.builders[dt] = Builder::default();
        }
    }

    async fn handle_data(&mut self, dt: usize, m: Builder) {
        match dt {
            DT_CONTROL => self.handle_control(m).await,
            DT_DATA => self.handle_result(m),
            DT_VIDEO => self.handle_video(dt, m),
            _ => {}
        }
    }

    fn handle_result(&mut self, m: Builder) {
        if m.msg_type != 1 {
            return;
        }
        let mut data = m.buf;
        if m.bytes_to_read > 0 && m.sign_code > 0 {
            if let Some(d) = self.p2p_key.as_deref().and_then(|k| aes_ecb_decrypt(&data, k)) {
                data = d;
            }
        }
        let return_code = if data.len() >= 4 { i32::from_le_bytes(data[..4].try_into().unwrap()) } else { 0 };
        // Results come back in order; match the oldest open command of this type.
        let Some(seq) = self.states.iter().find(|(_, s)| s.command_type == m.command_id).map(|(k, _)| *k) else {
            return;
        };
        crate::debug!("P2P command result", json!({"commandType": m.command_id, "returnCode": return_code}));
        if return_code == ERROR_FAILED_TO_REQUEST {
            let st = self.states.get_mut(&seq).unwrap();
            st.return_code = Some(return_code);
            st.ack_deadline = Instant::now(); // resend on next tick with a new sequence
            return;
        }
        let st = self.states.remove(&seq).unwrap();
        if st.command_type == CMD_START_REALTIME_MEDIA || st.command_type == CMD_SET_PAYLOAD || st.command_type == 1700 {
            self.streams[DT_VIDEO].data_deadline = Some(Instant::now() + MAX_STREAM_DATA_WAIT);
        }
        if let Some(r) = st.reply {
            let _ = r.send(return_code);
        }
    }

    async fn handle_control(&mut self, m: Builder) {
        let mut data = m.buf;
        if m.sign_code > 0 {
            let key = level1_key(&self.station.serial, &self.station.p2p_did);
            if let Some(d) = aes_ecb_decrypt(&data, &key) {
                data = d;
            }
        }
        match m.command_id {
            CMD_GATEWAYINFO if data.len() >= 4 => {
                let cipher_id = u16::from_le_bytes([data[0], data[1]]);
                let enc_key: Vec<u8> = data[4..].iter().copied().take_while(|&b| b != 0).collect();
                let user = self.station.admin_user_id.clone();
                let pem = self.api.lock().await.cipher_private_key(cipher_id, &user).await;
                let level2 = pem.ok().flatten().and_then(|pem| {
                    let b64: String = pem
                        .replace("-----BEGIN RSA PRIVATE KEY-----", "")
                        .replace("-----END RSA PRIVATE KEY-----", "")
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    let der = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
                    let key = RsaPrivateKey::from_pkcs8_der(&der).ok()?;
                    key.decrypt(Pkcs1v15Encrypt, &enc_key).ok()
                });
                match level2 {
                    Some(k) => {
                        self.encryption = 2;
                        self.p2p_key = Some(k);
                    }
                    None => {
                        self.encryption = 1;
                        self.p2p_key = Some(level1_key(&self.station.serial, &self.station.p2p_did));
                    }
                }
                crate::debug!(format!("P2P command encryption level {}", self.encryption));
                self.states.retain(|_, s| s.command_type != CMD_GATEWAYINFO);
                self.send_queued().await;
            }
            CMD_GET_DEVICE_PING => {
                self.enqueue(CMD_GET_DEVICE_PING, m.channel, CmdBody::Void, None).await;
            }
            _ => {}
        }
    }

    fn handle_video(&mut self, dt: usize, m: Builder) {
        if self.streams[dt].invalid {
            return;
        }
        match m.command_id {
            CMD_VIDEO_FRAME if m.buf.len() >= 22 => {
                self.streams[dt].data_deadline = Some(Instant::now() + MAX_STREAM_DATA_WAIT);
                let d = &m.buf;
                let data_length = u32::from_le_bytes(d[..4].try_into().unwrap()) as usize;
                let is_key_frame = d[4] == 1;
                let mut payload_start = 22;
                let mut aes_key: Option<Vec<u8>> = None;
                if m.sign_code > 0 && data_length >= 128 && d.len() >= 150 {
                    match self.rsa.decrypt(Pkcs1v15Encrypt, &d[22..150]) {
                        Ok(k) => aes_key = Some(k),
                        Err(e) => {
                            crate::warn!(
                                "Error: AES key could not be decrypted! The entire stream is discarded.",
                                json!({"error": e.to_string()})
                            );
                            self.streams[dt].invalid = true;
                            self.end_frames();
                            return;
                        }
                    }
                    payload_start = 151;
                }
                let end = (payload_start + data_length).min(d.len());
                let start = payload_start.min(end);
                let video: Vec<u8> = match &aes_key {
                    Some(k) => {
                        let enc_end = (start + 128).min(end);
                        let enc_end = start + (enc_end - start) / 16 * 16;
                        let mut v = aes_ecb_decrypt(&d[start..enc_end], k).unwrap_or_else(|| d[start..enc_end].to_vec());
                        v.extend_from_slice(&d[enc_end..end]);
                        v
                    }
                    None => d[start..end].to_vec(),
                };
                let st = &mut self.streams[dt];
                if find_start_code(&video) {
                    if !st.received_first_iframe {
                        st.received_first_iframe = if header_keyframe_station(&self.station.serial) {
                            is_key_frame
                        } else {
                            is_iframe_bytes(&video) || is_key_frame
                        };
                    }
                    if st.received_first_iframe {
                        if st.pre_frame.len() > MAX_VIDEO_PACKET_BYTES {
                            st.pre_frame.clear();
                        }
                        let prev = std::mem::replace(&mut st.pre_frame, video);
                        if !prev.is_empty() {
                            if let Some(tx) = &self.frames {
                                // Never block the socket loop on a slow consumer.
                                let _ = tx.try_send(prev);
                            }
                        }
                    }
                } else if !st.pre_frame.is_empty() {
                    st.pre_frame.extend_from_slice(&video);
                }
            }
            CMD_AUDIO_FRAME => {
                self.streams[dt].data_deadline = Some(Instant::now() + MAX_STREAM_DATA_WAIT);
            }
            _ => {}
        }
    }

    fn end_frames(&mut self) {
        self.frames = None;
    }

    /// session.js endStream: stop delivering, optionally tell the station.
    fn end_stream(&mut self, dt: usize, send_stop: bool) {
        if !self.streams[dt].streaming {
            return;
        }
        if send_stop && dt == DT_VIDEO {
            let ch = self.streams[dt].stream_channel.max(0) as u8;
            self.queue.push_back(QueuedCmd {
                command_type: CMD_STOP_REALTIME_MEDIA,
                channel: ch,
                body: CmdBody::Int { value: ch as u32, str_value: String::new() },
                queued_at: Instant::now(),
                reply: None,
            });
        }
        if let Some(last) = self.streams[dt].queued.keys().next_back().copied() {
            self.expected_seq[dt] = inc(last);
        }
        self.streams[dt] = StreamState::default();
        self.builders[dt] = Builder::default();
        if dt == DT_VIDEO {
            self.end_frames();
        }
    }

    // -- outgoing commands ----------------------------------------------------

    async fn enqueue(&mut self, command_type: u16, channel: u8, body: CmdBody, reply: Option<oneshot::Sender<i32>>) {
        self.queue.push_back(QueuedCmd { command_type, channel, body, queued_at: Instant::now(), reply });
        self.send_queued().await;
    }

    /// One command in flight at a time; GATEWAYINFO blocks until answered.
    async fn send_queued(&mut self) {
        if self.phase != Phase::Connected || self.queue.is_empty() {
            return;
        }
        let busy = self
            .states
            .values()
            .any(|s| !s.acknowledged || s.command_type == CMD_GATEWAYINFO);
        if busy {
            return;
        }
        let q = self.queue.pop_front().unwrap();
        if q.queued_at.elapsed() > MAX_COMMAND_QUEUE_TIMEOUT {
            crate::warn!("Command aged out from send queue", json!({"commandType": q.command_type}));
            if let Some(r) = q.reply {
                let _ = r.send(-134);
            }
            return;
        }
        let key = self.p2p_key.clone();
        let payload = match q.body {
            CmdBody::Void => void_payload(q.channel),
            CmdBody::Int { value, str_value } => {
                let mut body = value.to_le_bytes().to_vec();
                if !str_value.is_empty() {
                    body.extend(string_with_length(&str_value, 128));
                }
                build_payload(self.encryption, key.as_deref(), q.command_type, q.channel, body)
            }
            CmdBody::StringPayload(s) => {
                build_payload(self.encryption, key.as_deref(), q.command_type, q.channel, s.into_bytes())
            }
        };
        let seq = self.seq_number;
        self.seq_number = inc(seq);
        let mut data = build_command_header(seq, q.command_type);
        data.extend(payload);
        let now = Instant::now();
        let st = MsgState {
            sequence: seq,
            command_type: q.command_type,
            channel: q.channel,
            data,
            retries: 0,
            acknowledged: false,
            return_code: None,
            next_resend: now + RESEND_NOT_ACKNOWLEDGED_COMMAND,
            ack_deadline: now + MAX_AKNOWLEDGE_TIMEOUT,
            result_deadline: None,
            reply: q.reply,
        };
        crate::debug!("Sending p2p command", json!({"sequence": seq, "commandType": st.command_type, "channel": st.channel}));
        self.send(self.connect_addr.unwrap(), req::DATA, &st.data).await;
        match st.command_type {
            CMD_START_REALTIME_MEDIA | CMD_SET_PAYLOAD | 1700 => {
                let v = &mut self.streams[DT_VIDEO];
                v.streaming = true;
                v.stream_channel = st.channel as i32;
                v.data_deadline = Some(now + MAX_STREAM_DATA_WAIT);
            }
            CMD_STOP_REALTIME_MEDIA => self.end_stream(DT_VIDEO, false),
            _ => {}
        }
        self.states.insert(seq, st);
    }

    async fn check_states(&mut self, now: Instant) {
        let addr = self.connect_addr.unwrap();
        let mut resend = Vec::new();
        let mut expired = Vec::new();
        for (seq, s) in self.states.iter_mut() {
            if !s.acknowledged {
                if now >= s.ack_deadline {
                    if s.retries < MAX_RETRIES {
                        s.retries += 1;
                        s.ack_deadline = now + MAX_AKNOWLEDGE_TIMEOUT;
                        resend.push(*seq);
                    } else {
                        expired.push(*seq);
                    }
                } else if now >= s.next_resend {
                    s.next_resend = now + RESEND_NOT_ACKNOWLEDGED_COMMAND;
                    resend.push(*seq);
                }
            } else if s.return_code == Some(ERROR_FAILED_TO_REQUEST) && s.retries < MAX_RETRIES {
                resend.push(*seq);
            } else if s.result_deadline.is_some_and(|d| now >= d) {
                expired.push(*seq);
            }
        }
        for seq in resend {
            // A 503 from the station means "send again as a new request".
            if self.states.get(&seq).is_some_and(|s| s.return_code == Some(ERROR_FAILED_TO_REQUEST)) {
                let mut s = self.states.remove(&seq).unwrap();
                let new_seq = self.seq_number;
                self.seq_number = inc(new_seq);
                s.sequence = new_seq;
                s.data[2..4].copy_from_slice(&new_seq.to_be_bytes());
                s.return_code = None;
                s.acknowledged = false;
                s.retries += 1;
                s.next_resend = now + RESEND_NOT_ACKNOWLEDGED_COMMAND;
                s.ack_deadline = now + MAX_AKNOWLEDGE_TIMEOUT;
                self.send(addr, req::DATA, &s.data).await;
                self.states.insert(new_seq, s);
            } else if let Some(s) = self.states.get(&seq) {
                self.send(addr, req::DATA, &s.data).await;
            }
        }
        for seq in expired {
            if let Some(s) = self.states.remove(&seq) {
                if s.command_type != CMD_GATEWAYINFO {
                    crate::warn!(
                        "P2P command got no result",
                        json!({"commandType": s.command_type, "acknowledged": s.acknowledged, "retries": s.retries})
                    );
                }
                if s.command_type == CMD_GATEWAYINFO && self.p2p_key.is_none() {
                    // No answer: assume level-1 like the library's fallback.
                    self.encryption = 1;
                    self.p2p_key = Some(level1_key(&self.station.serial, &self.station.p2p_did));
                }
                if s.command_type == CMD_START_REALTIME_MEDIA {
                    self.end_stream(DT_VIDEO, false);
                }
                if let Some(r) = s.reply {
                    let _ = r.send(-133); // ERROR_COMMAND_TIMEOUT
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn did_buffer_layout() {
        let b = p2p_did_to_buffer("USPRBMA-123456-ABCDE");
        assert_eq!(b.len(), 20);
        assert_eq!(&b[..7], b"USPRBMA");
        assert_eq!(b[7], 0);
        assert_eq!(u32::from_be_bytes(b[8..12].try_into().unwrap()), 123456);
        assert_eq!(&b[12..17], b"ABCDE");
    }

    #[test]
    fn level1_key_is_16_bytes() {
        // Expected values produced by eufy-security-client 3.2.0's utils.js.
        let k = level1_key("T8203P1224450F4B", "USPRBMA-123456-ABCDE");
        assert_eq!(k, b"4450F4B-123456-A".to_vec());
    }

    #[test]
    fn matches_js_header_and_encrypted_payload() {
        assert_eq!(hex::encode(build_command_header(5, CMD_START_REALTIME_MEDIA)), "d1000005585a5948eb03");
        let key = level1_key("T8203P1224450F4B", "USPRBMA-123456-ABCDE");
        let p = build_payload(1, Some(&key), CMD_STOP_REALTIME_MEDIA, 0, 0u32.to_le_bytes().to_vec());
        assert_eq!(hex::encode(p), "10000000010000010000d3a6d143b858d5c17949747f653b6e54");
    }

    #[test]
    fn sequence_window() {
        assert!(already_processed(100, 99));
        assert!(!already_processed(100, 100));
        assert!(!already_processed(100, 101));
        assert!(already_processed(5, 65530));
        assert!(already_processed(30000, 15000));
        assert!(!already_processed(30000, 5000));
    }

    #[test]
    fn codec_detection() {
        assert_eq!(video_codec(&[0, 0, 0, 1, 0x40, 1]), VideoCodec::H265);
        assert_eq!(video_codec(&[0, 0, 0, 1, 0x67, 1]), VideoCodec::H264);
    }

    #[test]
    fn int_payload_layout_unencrypted() {
        let p = build_payload(0, None, CMD_START_REALTIME_MEDIA, 0, {
            let mut b = 0u32.to_le_bytes().to_vec();
            b.extend(string_with_length(&"ab".repeat(128), 128));
            b
        });
        // len 260 LE, then 00 00 01 00 <channel> <enc> 00 00
        assert_eq!(&p[..10], &[4, 1, 0, 0, 1, 0, 0, 0, 0, 0]);
        assert_eq!(p.len(), 10 + 260);
    }
}
