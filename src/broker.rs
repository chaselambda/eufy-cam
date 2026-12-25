//! Minimal MQTT 3.1.1 broker (replaces Aedes): username/password auth,
//! QoS 0/1, retained messages, wildcard subscriptions, keepalive, last will.
//! Clean sessions only, which is all the ESP8266 buttons (PubSubClient) and
//! the capture loop use. Packet encoding comes from rumqttc's codec.
//!
//! Connection lifecycle and publishes are reported as [`Event`]s so the
//! LED/cooldown logic in `server.rs` can react to them.

use bytes::{Bytes, BytesMut};
use rumqttc::mqttbytes::{self, v4, QoS};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

const MAX_PACKET_SIZE: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub enum Event {
    Connected { client_id: String, conn_id: u64 },
    Disconnected { client_id: String, conn_id: u64 },
    Subscribed { client_id: String, topics: Vec<String> },
    Published { client_id: String, topic: String, payload: Bytes },
}

struct Conn {
    client_id: String,
    tx: mpsc::UnboundedSender<Bytes>,
    subs: Vec<(String, QoS)>,
    next_pkid: u16,
    kick: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Inner {
    conns: HashMap<u64, Conn>,
    retained: BTreeMap<String, (Bytes, QoS)>,
    next_conn: u64,
}

#[derive(Clone)]
pub struct Broker {
    inner: Arc<Mutex<Inner>>,
    events: mpsc::UnboundedSender<Event>,
}

fn encode(p: v4::Packet) -> Option<Bytes> {
    let mut b = BytesMut::new();
    let r = match &p {
        v4::Packet::ConnAck(x) => x.write(&mut b),
        v4::Packet::Publish(x) => x.write(&mut b),
        v4::Packet::PubAck(x) => x.write(&mut b),
        v4::Packet::PubRec(x) => x.write(&mut b),
        v4::Packet::PubComp(x) => x.write(&mut b),
        v4::Packet::SubAck(x) => x.write(&mut b),
        v4::Packet::UnsubAck(x) => x.write(&mut b),
        v4::Packet::PingResp => v4::PingResp.write(&mut b),
        _ => return None,
    };
    r.ok().map(|_| b.freeze())
}

fn min_qos(a: QoS, b: QoS) -> QoS {
    if (a as u8) <= (b as u8) { a } else { b }
}

impl Inner {
    fn deliver(&mut self, conn_id: u64, topic: &str, payload: &Bytes, qos: QoS, retain: bool) {
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        let mut p = v4::Publish::from_bytes(topic, qos, payload.clone());
        p.retain = retain;
        if qos != QoS::AtMostOnce {
            c.next_pkid = if c.next_pkid == u16::MAX { 1 } else { c.next_pkid + 1 };
            p.pkid = c.next_pkid;
        }
        if let Some(bytes) = encode(v4::Packet::Publish(p)) {
            let _ = c.tx.send(bytes);
        }
    }

    fn route(&mut self, topic: &str, payload: &Bytes, qos: QoS, retain: bool) {
        if retain {
            if payload.is_empty() {
                self.retained.remove(topic);
            } else {
                self.retained.insert(topic.to_string(), (payload.clone(), qos));
            }
        }
        let targets: Vec<(u64, QoS)> = self
            .conns
            .iter()
            .filter_map(|(id, c)| {
                c.subs
                    .iter()
                    .filter(|(f, _)| mqttbytes::matches(topic, f))
                    .map(|(_, q)| *q)
                    .max_by_key(|q| *q as u8)
                    .map(|q| (*id, min_qos(q, qos)))
            })
            .collect();
        for (id, q) in targets {
            self.deliver(id, topic, payload, q, false);
        }
    }
}

impl Broker {
    pub fn new(events: mpsc::UnboundedSender<Event>) -> Broker {
        Broker { inner: Arc::new(Mutex::new(Inner::default())), events }
    }

    /// Publish from the broker itself (like `aedes.publish`).
    pub fn publish(&self, topic: &str, payload: impl Into<Bytes>, qos: QoS, retain: bool) {
        self.inner.lock().unwrap().route(topic, &payload.into(), qos, retain);
    }

    pub async fn serve(self, listener: TcpListener, user: String, password: String) {
        let creds = Arc::new((user, password));
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let b = self.clone();
                    let creds = creds.clone();
                    tokio::spawn(async move { b.handle(stream, &creds.0, &creds.1).await });
                }
                Err(e) => {
                    crate::warn!("MQTT accept failed", serde_json::json!({"error": e.to_string()}));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    async fn handle(&self, mut stream: TcpStream, user: &str, password: &str) {
        let mut buf = BytesMut::with_capacity(4096);
        let connect = match tokio::time::timeout(CONNECT_TIMEOUT, read_packet(&mut stream, &mut buf)).await {
            Ok(Some(v4::Packet::Connect(c))) => c,
            _ => return,
        };
        let ok = connect.login.as_ref().is_some_and(|l| l.username == user && l.password == password);
        if !ok {
            crate::warn!("MQTT auth failed", serde_json::json!({"clientId": connect.client_id}));
            if let Some(b) = encode(v4::Packet::ConnAck(v4::ConnAck::new(v4::ConnectReturnCode::NotAuthorized, false))) {
                let _ = stream.write_all(&b).await;
            }
            return;
        }
        crate::info!("MQTT auth success", serde_json::json!({"clientId": connect.client_id}));
        let client_id = connect.client_id.clone();
        if let Some(b) = encode(v4::Packet::ConnAck(v4::ConnAck::new(v4::ConnectReturnCode::Success, false))) {
            if stream.write_all(&b).await.is_err() {
                return;
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
        let (kick_tx, mut kick_rx) = oneshot::channel();
        let conn_id = {
            let mut inner = self.inner.lock().unwrap();
            // A reconnect with the same client id takes over (MQTT 3.1.1 §3.1.4).
            for c in inner.conns.values_mut().filter(|c| c.client_id == client_id) {
                if let Some(k) = c.kick.take() {
                    let _ = k.send(());
                }
            }
            inner.next_conn += 1;
            let id = inner.next_conn;
            inner.conns.insert(id, Conn { client_id: client_id.clone(), tx, subs: Vec::new(), next_pkid: 0, kick: Some(kick_tx) });
            id
        };
        let _ = self.events.send(Event::Connected { client_id: client_id.clone(), conn_id });

        // Spec: drop the client after 1.5x its keepalive with no traffic.
        let idle = match connect.keep_alive {
            0 => Duration::from_secs(24 * 3600),
            k => Duration::from_millis(k as u64 * 1500),
        };
        let (mut rd, mut wr) = stream.into_split();
        let mut clean = false;
        loop {
            tokio::select! {
                out = rx.recv() => match out {
                    Some(b) => if wr.write_all(&b).await.is_err() { break },
                    None => break,
                },
                _ = &mut kick_rx => break,
                pkt = tokio::time::timeout(idle, read_packet(&mut rd, &mut buf)) => {
                    let Ok(Some(pkt)) = pkt else { break };
                    match pkt {
                        v4::Packet::Publish(p) => {
                            match p.qos {
                                QoS::AtLeastOnce => {
                                    if let Some(b) = encode(v4::Packet::PubAck(v4::PubAck::new(p.pkid))) {
                                        let _ = wr.write_all(&b).await;
                                    }
                                }
                                QoS::ExactlyOnce => {
                                    if let Some(b) = encode(v4::Packet::PubRec(v4::PubRec::new(p.pkid))) {
                                        let _ = wr.write_all(&b).await;
                                    }
                                }
                                QoS::AtMostOnce => {}
                            }
                            if mqttbytes::valid_topic(&p.topic) {
                                self.inner.lock().unwrap().route(&p.topic, &p.payload, min_qos(p.qos, QoS::AtLeastOnce), p.retain);
                                let _ = self.events.send(Event::Published {
                                    client_id: client_id.clone(), topic: p.topic.clone(), payload: p.payload.clone(),
                                });
                            }
                        }
                        v4::Packet::PubRel(r) => {
                            if let Some(b) = encode(v4::Packet::PubComp(v4::PubComp::new(r.pkid))) {
                                let _ = wr.write_all(&b).await;
                            }
                        }
                        v4::Packet::Subscribe(s) => {
                            let mut codes = Vec::new();
                            let mut topics = Vec::new();
                            {
                                let mut inner = self.inner.lock().unwrap();
                                for f in &s.filters {
                                    if !mqttbytes::valid_filter(&f.path) {
                                        codes.push(v4::SubscribeReasonCode::Failure);
                                        continue;
                                    }
                                    let q = min_qos(f.qos, QoS::AtLeastOnce);
                                    if let Some(c) = inner.conns.get_mut(&conn_id) {
                                        c.subs.retain(|(p, _)| p != &f.path);
                                        c.subs.push((f.path.clone(), q));
                                    }
                                    codes.push(v4::SubscribeReasonCode::Success(q));
                                    topics.push(f.path.clone());
                                }
                            }
                            if let Some(b) = encode(v4::Packet::SubAck(v4::SubAck::new(s.pkid, codes))) {
                                let _ = wr.write_all(&b).await;
                            }
                            // Retained messages for the new subscriptions, after the SUBACK.
                            let mut inner = self.inner.lock().unwrap();
                            let matches: Vec<(String, Bytes, QoS)> = inner
                                .retained
                                .iter()
                                .filter_map(|(t, (p, q))| {
                                    let sub_q = s.filters.iter().filter(|f| mqttbytes::matches(t, &f.path)).map(|f| f.qos).max_by_key(|q| *q as u8)?;
                                    Some((t.clone(), p.clone(), min_qos(min_qos(*q, sub_q), QoS::AtLeastOnce)))
                                })
                                .collect();
                            for (t, p, q) in matches {
                                inner.deliver(conn_id, &t, &p, q, true);
                            }
                            drop(inner);
                            let _ = self.events.send(Event::Subscribed { client_id: client_id.clone(), topics });
                        }
                        v4::Packet::Unsubscribe(u) => {
                            if let Some(c) = self.inner.lock().unwrap().conns.get_mut(&conn_id) {
                                c.subs.retain(|(p, _)| !u.topics.contains(p));
                            }
                            if let Some(b) = encode(v4::Packet::UnsubAck(v4::UnsubAck::new(u.pkid))) {
                                let _ = wr.write_all(&b).await;
                            }
                        }
                        v4::Packet::PingReq => {
                            if let Some(b) = encode(v4::Packet::PingResp) {
                                let _ = wr.write_all(&b).await;
                            }
                        }
                        v4::Packet::Disconnect => { clean = true; break; }
                        _ => {}
                    }
                }
            }
        }
        let _ = wr.shutdown().await;
        {
            let mut inner = self.inner.lock().unwrap();
            inner.conns.remove(&conn_id);
            if !clean {
                if let Some(w) = &connect.last_will {
                    inner.route(&w.topic, &w.message, min_qos(w.qos, QoS::AtLeastOnce), w.retain);
                }
            }
        }
        let _ = self.events.send(Event::Disconnected { client_id, conn_id });
    }
}

/// Read one packet; None on EOF, I/O error or a malformed stream.
async fn read_packet<R: AsyncReadExt + Unpin>(rd: &mut R, buf: &mut BytesMut) -> Option<v4::Packet> {
    loop {
        if !buf.is_empty() {
            match v4::read(buf, MAX_PACKET_SIZE) {
                Ok(p) => return Some(p),
                Err(mqttbytes::Error::InsufficientBytes(_)) => {}
                Err(e) => {
                    crate::debug!("MQTT protocol error", serde_json::json!({"error": e.to_string()}));
                    return None;
                }
            }
        }
        if rd.read_buf(buf).await.ok()? == 0 {
            return None;
        }
    }
}
