use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use noborder_core::{
    decode_control, decode_datagram, encode_control, encode_datagram, ControlPacket,
    DatagramPacket, DisplayInfo, OsKind, PeerId, PROTOCOL_VERSION,
};
use parking_lot::RwLock;
use quinn::{Connection, Endpoint};
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::tls::{generate_self_signed_identity, make_client_config, make_server_config};

pub const DEFAULT_PORT: u16 = 29483;

#[derive(Debug, Clone)]
pub enum NetEvent {
    PeerConnected {
        peer_id: PeerId,
        name: String,
        os: OsKind,
        displays: Vec<DisplayInfo>,
        addr: SocketAddr,
    },
    PeerDisconnected {
        peer_id: PeerId,
    },
    PairSuccess {
        peer_id: PeerId,
    },
    PairRejected {
        peer_id: PeerId,
        reason: String,
    },
    IncomingPairRequest {
        peer_id: PeerId,
        name: String,
        os: OsKind,
        addr: SocketAddr,
    },
    Datagram {
        from: PeerId,
        packet: DatagramPacket,
    },
    Control {
        from: PeerId,
        packet: ControlPacket,
    },
    LatencyMs {
        peer_id: PeerId,
        rtt_ms: f32,
    },
}

pub fn generate_pin() -> String {
    let mut rng = rand::thread_rng();
    format!("{:06}", rng.gen_range(0..1_000_000))
}

pub fn compute_pin_hmac(pin: &str, a: PeerId, b: PeerId) -> [u8; 32] {
    let (first, second) = if a.0 < b.0 { (a.0, b.0) } else { (b.0, a.0) };
    let mut hasher = Sha256::new();
    hasher.update(b"noborder-pair-v1:");
    hasher.update(pin.as_bytes());
    hasher.update(first.as_bytes());
    hasher.update(second.as_bytes());
    hasher.finalize().into()
}

#[derive(Clone)]
pub struct NetNode {
    inner: Arc<NetNodeInner>,
}

struct NetNodeInner {
    self_id: PeerId,
    self_name: RwLock<String>,
    self_os: OsKind,
    self_displays: RwLock<Vec<DisplayInfo>>,
    local_pin: RwLock<String>,
    trusted_peers: RwLock<HashSet<PeerId>>,
    pending_approvals: RwLock<HashMap<PeerId, oneshot::Sender<bool>>>,
    connections: RwLock<HashMap<PeerId, Connection>>,
    endpoint: Endpoint,
    events_tx: mpsc::UnboundedSender<NetEvent>,
}

impl NetNode {
    pub async fn start(
        self_id: PeerId,
        self_name: String,
        self_displays: Vec<DisplayInfo>,
        port: u16,
        trusted_peers: HashSet<PeerId>,
        events_tx: mpsc::UnboundedSender<NetEvent>,
    ) -> Result<(Self, u16)> {
        let (cert, key, _fp) = generate_self_signed_identity(&self_name)?;
        let server_config = make_server_config(cert, key)?;
        let client_config = make_client_config()?;

        let bind_addr: SocketAddr = format!("0.0.0.0:{}", port).parse()?;
        let mut endpoint = Endpoint::server(server_config, bind_addr)
            .with_context(|| format!("Failed to bind QUIC endpoint on {}", bind_addr))?;
        endpoint.set_default_client_config(client_config);

        let actual_port = endpoint.local_addr()?.port();
        let pin = generate_pin();

        let inner = Arc::new(NetNodeInner {
            self_id,
            self_name: RwLock::new(self_name),
            self_os: OsKind::current(),
            self_displays: RwLock::new(self_displays),
            local_pin: RwLock::new(pin),
            trusted_peers: RwLock::new(trusted_peers),
            pending_approvals: RwLock::new(HashMap::new()),
            connections: RwLock::new(HashMap::new()),
            endpoint,
            events_tx,
        });

        let node = Self { inner };
        node.spawn_accept_loop();
        node.spawn_ping_loop();

        info!("NoBorder QUIC node listening on port {}", actual_port);
        Ok((node, actual_port))
    }

    pub fn pin(&self) -> String {
        self.inner.local_pin.read().clone()
    }

    pub fn regenerate_pin(&self) -> String {
        let new_pin = generate_pin();
        *self.inner.local_pin.write() = new_pin.clone();
        new_pin
    }

    pub fn update_displays(&self, displays: Vec<DisplayInfo>) {
        *self.inner.self_displays.write() = displays;
    }

    pub fn trusted_peers(&self) -> Vec<PeerId> {
        self.inner.trusted_peers.read().iter().copied().collect()
    }

    pub fn connected_peers(&self) -> Vec<PeerId> {
        self.inner.connections.read().keys().copied().collect()
    }

    pub fn respond_to_pair(&self, peer_id: PeerId, accept: bool) {
        if let Some(tx) = self.inner.pending_approvals.write().remove(&peer_id) {
            let _ = tx.send(accept);
        }
    }

    pub fn disconnect_peer(&self, peer_id: PeerId) {
        if let Some(conn) = self.inner.connections.write().remove(&peer_id) {
            conn.close(0u32.into(), b"user_disconnect");
            let _ = self
                .inner
                .events_tx
                .send(NetEvent::PeerDisconnected { peer_id });
        }
    }

    pub async fn connect_and_pair(&self, addr: SocketAddr, pin: Option<String>) -> Result<PeerId> {
        let connecting = self
            .inner
            .endpoint
            .connect(addr, "localhost")?;
        let conn = tokio::time::timeout(std::time::Duration::from_secs(5), connecting)
            .await
            .map_err(|_| anyhow!("Connection to {} timed out (check Firewall for UDP :{})", addr, addr.port()))?
            .with_context(|| format!("QUIC connect to {} failed", addr))?;

        let hello = ControlPacket::Hello {
            peer_id: self.inner.self_id,
            name: self.inner.self_name.read().clone(),
            os: self.inner.self_os,
            displays: self.inner.self_displays.read().clone(),
            protocol_version: PROTOCOL_VERSION,
        };
        send_framed_packet(&conn, &hello).await?;

        // Wait for peer's Hello on first incoming uni stream
        let mut stream = conn.accept_uni().await?;
        let peer_hello = read_framed_packet(&mut stream).await?;
        let (peer_id, peer_name, peer_os, peer_displays) = match peer_hello {
            ControlPacket::Hello {
                peer_id,
                name,
                os,
                displays,
                ..
            } => (peer_id, name, os, displays),
            other => return Err(anyhow!("Expected Hello, got {:?}", other)),
        };

        let hmac = match pin.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(pin_code) => compute_pin_hmac(pin_code, self.inner.self_id, peer_id),
            None => [0u8; 32], // 1-Click interactive approval or already-trusted
        };
        let pair_req = ControlPacket::PairRequest {
            peer_id: self.inner.self_id,
            name: self.inner.self_name.read().clone(),
            os: self.inner.self_os,
            pin_hmac: hmac,
        };
        send_framed_packet(&conn, &pair_req).await?;

        let mut resp_stream = conn.accept_uni().await?;
        match read_framed_packet(&mut resp_stream).await? {
            ControlPacket::PairResponse { accepted: true, .. } => {
                if self.inner.trusted_peers.write().insert(peer_id) {
                    let _ = self.inner.events_tx.send(NetEvent::PairSuccess { peer_id });
                }
            }
            ControlPacket::PairResponse {
                accepted: false,
                reason,
            } => {
                let msg = reason.unwrap_or_else(|| "Rejected or invalid PIN".into());
                let _ = self.inner.events_tx.send(NetEvent::PairRejected {
                    peer_id,
                    reason: msg.clone(),
                });
                return Err(anyhow!("Pairing rejected: {}", msg));
            }
            _ => return Err(anyhow!("Unexpected pairing response")),
        }

        self.register_connection(peer_id, peer_name, peer_os, peer_displays, conn);
        Ok(peer_id)
    }

    pub fn send_datagram(&self, peer_id: PeerId, pkt: &DatagramPacket) -> Result<()> {
        let conns = self.inner.connections.read();
        let conn = conns
            .get(&peer_id)
            .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?;
        let bytes = encode_datagram(pkt)?;
        conn.send_datagram(Bytes::from(bytes))?;
        Ok(())
    }

    pub async fn send_control(&self, peer_id: PeerId, pkt: &ControlPacket) -> Result<()> {
        let conn = {
            let conns = self.inner.connections.read();
            conns
                .get(&peer_id)
                .cloned()
                .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?
        };
        send_framed_packet(&conn, pkt).await
    }

    pub async fn broadcast_control(&self, pkt: &ControlPacket) {
        let conns: Vec<Connection> = self.inner.connections.read().values().cloned().collect();
        for conn in conns {
            if let Err(e) = send_framed_packet(&conn, pkt).await {
                debug!("Broadcast control error: {}", e);
            }
        }
    }

    fn spawn_accept_loop(&self) {
        let inner = Arc::clone(&self.inner);
        let node = self.clone();
        tokio::spawn(async move {
            while let Some(incoming) = inner.endpoint.accept().await {
                let node_c = node.clone();
                let inner_c = Arc::clone(&inner);
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };

                    // Send our Hello
                    let hello = ControlPacket::Hello {
                        peer_id: inner_c.self_id,
                        name: inner_c.self_name.read().clone(),
                        os: inner_c.self_os,
                        displays: inner_c.self_displays.read().clone(),
                        protocol_version: PROTOCOL_VERSION,
                    };
                    if send_framed_packet(&conn, &hello).await.is_err() {
                        return;
                    }

                    // Read peer Hello
                    let Ok(mut stream) = conn.accept_uni().await else {
                        return;
                    };
                    let Ok(ControlPacket::Hello {
                        peer_id,
                        name,
                        os,
                        displays,
                        ..
                    }) = read_framed_packet(&mut stream).await
                    else {
                        return;
                    };

                    // Read PairRequest and verify trust / PIN / approval
                    let Ok(mut pair_stream) = conn.accept_uni().await else {
                        return;
                    };
                    let Ok(ControlPacket::PairRequest { pin_hmac, .. }) =
                        read_framed_packet(&mut pair_stream).await
                    else {
                        return;
                    };

                    let already_trusted = inner_c.trusted_peers.read().contains(&peer_id);
                    let expected =
                        compute_pin_hmac(&inner_c.local_pin.read(), inner_c.self_id, peer_id);
                    let accepted = if already_trusted {
                        true
                    } else if pin_hmac == [0u8; 32] {
                        let (tx, rx) = oneshot::channel();
                        inner_c.pending_approvals.write().insert(peer_id, tx);
                        let _ = inner_c.events_tx.send(NetEvent::IncomingPairRequest {
                            peer_id,
                            name: name.clone(),
                            os,
                            addr: conn.remote_address(),
                        });
                        tokio::time::timeout(std::time::Duration::from_secs(30), rx)
                            .await
                            .ok()
                            .and_then(|r| r.ok())
                            .unwrap_or(false)
                    } else {
                        pin_hmac == expected
                    };

                    if accepted {
                        if inner_c.trusted_peers.write().insert(peer_id) {
                            let _ = inner_c.events_tx.send(NetEvent::PairSuccess { peer_id });
                        }
                        let _ = send_framed_packet(
                            &conn,
                            &ControlPacket::PairResponse {
                                accepted: true,
                                reason: None,
                            },
                        )
                        .await;
                    } else {
                        inner_c.pending_approvals.write().remove(&peer_id);
                        let _ = send_framed_packet(
                            &conn,
                            &ControlPacket::PairResponse {
                                accepted: false,
                                reason: Some("Denied or incorrect PIN".into()),
                            },
                        )
                        .await;
                        return;
                    }

                    node_c.register_connection(peer_id, name, os, displays, conn);
                });
            }
        });
    }

    fn register_connection(
        &self,
        peer_id: PeerId,
        name: String,
        os: OsKind,
        displays: Vec<DisplayInfo>,
        conn: Connection,
    ) {
        let addr = conn.remote_address();
        self.inner.connections.write().insert(peer_id, conn.clone());

        let _ = self.inner.events_tx.send(NetEvent::PeerConnected {
            peer_id,
            name,
            os,
            displays,
            addr,
        });

        // Datagram reader task (mouse moves & scroll)
        let events_tx_dg = self.inner.events_tx.clone();
        let conn_dg = conn.clone();
        tokio::spawn(async move {
            while let Ok(bytes) = conn_dg.read_datagram().await {
                if let Ok(packet) = decode_datagram(&bytes) {
                    let _ = events_tx_dg.send(NetEvent::Datagram {
                        from: peer_id,
                        packet,
                    });
                }
            }
        });

        // Control stream reader task
        let inner_ctrl = Arc::clone(&self.inner);
        tokio::spawn(async move {
            while let Ok(mut stream) = conn.accept_uni().await {
                match read_framed_packet(&mut stream).await {
                    Ok(ControlPacket::Ping { ts_micros }) => {
                        let _ =
                            send_framed_packet(&conn, &ControlPacket::Pong { ts_micros }).await;
                    }
                    Ok(ControlPacket::Pong { ts_micros }) => {
                        let now = now_micros();
                        if now >= ts_micros {
                            let rtt_ms = (now - ts_micros) as f32 / 1000.0;
                            let _ = inner_ctrl.events_tx.send(NetEvent::LatencyMs {
                                peer_id,
                                rtt_ms,
                            });
                        }
                    }
                    Ok(packet) => {
                        let _ = inner_ctrl.events_tx.send(NetEvent::Control {
                            from: peer_id,
                            packet,
                        });
                    }
                    Err(e) => {
                        warn!("Control stream decode error from {:?}: {}", peer_id, e);
                    }
                }
            }

            let conn_id = conn.stable_id();
            let should_emit = {
                let mut conns = inner_ctrl.connections.write();
                if conns.get(&peer_id).map(|c| c.stable_id()) == Some(conn_id) {
                    conns.remove(&peer_id);
                    true
                } else {
                    false
                }
            };
            if should_emit {
                let _ = inner_ctrl
                    .events_tx
                    .send(NetEvent::PeerDisconnected { peer_id });
            }
        });
    }

    fn spawn_ping_loop(&self) {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                interval.tick().await;
                let conns: Vec<Connection> = inner.connections.read().values().cloned().collect();
                let ts_micros = now_micros();
                for conn in conns {
                    let _ = send_framed_packet(&conn, &ControlPacket::Ping { ts_micros }).await;
                }
            }
        });
    }
}

async fn send_framed_packet(conn: &Connection, pkt: &ControlPacket) -> Result<()> {
    let payload = encode_control(pkt)?;
    let len = (payload.len() as u32).to_be_bytes();
    let mut stream = conn.open_uni().await?;
    stream.write_all(&len).await?;
    stream.write_all(&payload).await?;
    stream.finish()?;
    Ok(())
}

async fn read_framed_packet(stream: &mut quinn::RecvStream) -> Result<ControlPacket> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 64 * 1024 * 1024 {
        return Err(anyhow!("Frame too large: {} bytes", len));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(decode_control(&buf)?)
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
