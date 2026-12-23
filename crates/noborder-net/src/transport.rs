use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use noborder_core::{
    decode_control, decode_datagram, encode_control, encode_datagram, ControlPacket,
    DatagramPacket, DisplayInfo, OsKind, PeerId, PROTOCOL_VERSION,
};
use parking_lot::RwLock;
use quinn::{Connection, ConnectionError, Endpoint, RecvStream};
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::tls::{generate_self_signed_identity, make_client_config, make_server_config};

pub const DEFAULT_PORT: u16 = 29483;
const USER_DISCONNECT: &[u8] = b"user_disconnect";
const MAX_FRAME: usize = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Covers the time a human needs to click "Allow" on the other machine.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(40);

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
        /// True when the other side pressed "Disconnect" (don't auto-reconnect).
        user_initiated: bool,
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

/// One live connection to a peer.
struct PeerLink {
    conn: Connection,
    /// Ordered input lane: a single long-lived QUIC stream, so key down/up and
    /// clicks always arrive in the exact order they were produced.
    ctrl_tx: mpsc::UnboundedSender<ControlPacket>,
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
    links: RwLock<HashMap<PeerId, PeerLink>>,
    endpoint: Endpoint,
    events_tx: mpsc::UnboundedSender<NetEvent>,
}

struct PeerHello {
    peer_id: PeerId,
    name: String,
    os: OsKind,
    displays: Vec<DisplayInfo>,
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

        let inner = Arc::new(NetNodeInner {
            self_id,
            self_name: RwLock::new(self_name),
            self_os: OsKind::current(),
            self_displays: RwLock::new(self_displays),
            local_pin: RwLock::new(generate_pin()),
            trusted_peers: RwLock::new(trusted_peers),
            pending_approvals: RwLock::new(HashMap::new()),
            links: RwLock::new(HashMap::new()),
            endpoint,
            events_tx,
        });

        let node = Self { inner };
        node.spawn_accept_loop();
        node.spawn_ping_loop();
        info!("NoBorder QUIC node listening on UDP {}", actual_port);
        Ok((node, actual_port))
    }

    pub fn self_id(&self) -> PeerId {
        self.inner.self_id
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

    pub fn forget_peer(&self, peer_id: PeerId) {
        self.inner.trusted_peers.write().remove(&peer_id);
    }

    pub fn connected_peers(&self) -> Vec<PeerId> {
        self.inner.links.read().keys().copied().collect()
    }

    pub fn is_connected(&self, peer_id: PeerId) -> bool {
        self.inner.links.read().contains_key(&peer_id)
    }

    pub fn respond_to_pair(&self, peer_id: PeerId, accept: bool) {
        if let Some(tx) = self.inner.pending_approvals.write().remove(&peer_id) {
            let _ = tx.send(accept);
        }
    }

    /// Closes the connection and tells the other side it was intentional.
    pub fn disconnect_peer(&self, peer_id: PeerId) {
        let link = self.inner.links.write().remove(&peer_id);
        if let Some(link) = link {
            link.conn.close(0u32.into(), USER_DISCONNECT);
            let _ = self.inner.events_tx.send(NetEvent::PeerDisconnected {
                peer_id,
                user_initiated: true,
            });
        }
    }

    /// Connects to `addr`, authenticates (trusted / PIN / interactive approval)
    /// and registers the link. Returns the remote peer id.
    pub async fn connect_and_pair(&self, addr: SocketAddr, pin: Option<String>) -> Result<PeerId> {
        let connecting = self.inner.endpoint.connect(addr, "localhost")?;
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .map_err(|_| {
                anyhow!(
                    "No answer from {} — is NoBorder running there and allowed through its firewall (UDP {})?",
                    addr,
                    addr.port()
                )
            })?
            .with_context(|| format!("QUIC connect to {} failed", addr))?;

        match tokio::time::timeout(HANDSHAKE_TIMEOUT, self.client_handshake(&conn, pin)).await {
            Ok(Ok(peer_id)) => Ok(peer_id),
            Ok(Err(e)) => {
                conn.close(1u32.into(), b"handshake_failed");
                Err(e)
            }
            Err(_) => {
                conn.close(1u32.into(), b"handshake_timeout");
                Err(anyhow!("The other machine did not respond in time"))
            }
        }
    }

    async fn client_handshake(&self, conn: &Connection, pin: Option<String>) -> Result<PeerId> {
        let hello = self.hello();
        send_framed_packet(conn, &hello).await?;
        let mut stream = conn.accept_uni().await?;
        let peer = parse_hello(read_framed_packet(&mut stream).await?)?;
        if peer.peer_id == self.inner.self_id {
            return Err(anyhow!("That address is this machine"));
        }

        let pin_hmac = match pin.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(pin_code) => compute_pin_hmac(pin_code, self.inner.self_id, peer.peer_id),
            None => [0u8; 32], // trusted reconnect or 1-click approval
        };
        let self_name = self.inner.self_name.read().clone();
        let pair_req = ControlPacket::PairRequest {
            peer_id: self.inner.self_id,
            name: self_name,
            os: self.inner.self_os,
            pin_hmac,
        };
        send_framed_packet(conn, &pair_req).await?;

        let mut resp_stream = conn.accept_uni().await?;
        match read_framed_packet(&mut resp_stream).await? {
            ControlPacket::PairResponse { accepted: true, .. } => {
                if self.inner.trusted_peers.write().insert(peer.peer_id) {
                    let _ = self.inner.events_tx.send(NetEvent::PairSuccess {
                        peer_id: peer.peer_id,
                    });
                }
            }
            ControlPacket::PairResponse {
                accepted: false,
                reason,
            } => {
                let msg = reason.unwrap_or_else(|| "Rejected".into());
                let _ = self.inner.events_tx.send(NetEvent::PairRejected {
                    peer_id: peer.peer_id,
                    reason: msg.clone(),
                });
                return Err(anyhow!("{}", msg));
            }
            other => return Err(anyhow!("Unexpected pairing response: {:?}", other)),
        }

        let peer_id = peer.peer_id;
        self.register_connection(peer, conn.clone());
        Ok(peer_id)
    }

    async fn server_handshake(&self, conn: Connection) -> Result<()> {
        let hello_pkt = self.hello();
        send_framed_packet(&conn, &hello_pkt).await?;
        let mut stream = conn.accept_uni().await?;
        let hello = read_framed_packet(&mut stream).await?;
        let version_ok = matches!(&hello, ControlPacket::Hello { protocol_version, .. } if *protocol_version == PROTOCOL_VERSION);
        let peer = match parse_hello(hello) {
            Ok(p) => p,
            Err(e) if !version_ok => {
                // Old/new client: tell it why before hanging up.
                let _ = send_framed_packet(
                    &conn,
                    &ControlPacket::PairResponse {
                        accepted: false,
                        reason: Some(e.to_string()),
                    },
                )
                .await;
                return Err(e);
            }
            Err(e) => return Err(e),
        };

        let mut pair_stream = conn.accept_uni().await?;
        let pin_hmac = match read_framed_packet(&mut pair_stream).await? {
            ControlPacket::PairRequest { pin_hmac, .. } => pin_hmac,
            other => return Err(anyhow!("Expected PairRequest, got {:?}", other)),
        };

        let inner = &self.inner;
        let accepted = if peer.peer_id == inner.self_id {
            false
        } else if inner.trusted_peers.read().contains(&peer.peer_id) {
            true
        } else if pin_hmac == [0u8; 32] {
            let (tx, rx) = oneshot::channel();
            inner.pending_approvals.write().insert(peer.peer_id, tx);
            let _ = inner.events_tx.send(NetEvent::IncomingPairRequest {
                peer_id: peer.peer_id,
                name: peer.name.clone(),
                os: peer.os,
                addr: conn.remote_address(),
            });
            let decision = tokio::time::timeout(APPROVAL_TIMEOUT, rx)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(false);
            inner.pending_approvals.write().remove(&peer.peer_id);
            decision
        } else {
            pin_hmac == compute_pin_hmac(&inner.local_pin.read(), inner.self_id, peer.peer_id)
        };

        if !accepted {
            let _ = send_framed_packet(
                &conn,
                &ControlPacket::PairResponse {
                    accepted: false,
                    reason: Some("Connection denied (wrong PIN or not approved)".into()),
                },
            )
            .await;
            return Err(anyhow!("pairing denied"));
        }

        if inner.trusted_peers.write().insert(peer.peer_id) {
            let _ = inner.events_tx.send(NetEvent::PairSuccess {
                peer_id: peer.peer_id,
            });
        }
        send_framed_packet(
            &conn,
            &ControlPacket::PairResponse {
                accepted: true,
                reason: None,
            },
        )
        .await?;
        self.register_connection(peer, conn);
        Ok(())
    }

    fn hello(&self) -> ControlPacket {
        ControlPacket::Hello {
            peer_id: self.inner.self_id,
            name: self.inner.self_name.read().clone(),
            os: self.inner.self_os,
            displays: self.inner.self_displays.read().clone(),
            protocol_version: PROTOCOL_VERSION,
        }
    }

    /// Low-latency, unreliable lane (pointer motion / scroll).
    pub fn send_datagram(&self, peer_id: PeerId, pkt: &DatagramPacket) -> Result<()> {
        let conn = {
            let links = self.inner.links.read();
            links
                .get(&peer_id)
                .map(|l| l.conn.clone())
                .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?
        };
        conn.send_datagram(Bytes::from(encode_datagram(pkt)?))?;
        Ok(())
    }

    /// Reliable, strictly ordered input lane (keys, clicks, screen switches).
    pub fn send_control(&self, peer_id: PeerId, pkt: ControlPacket) -> Result<()> {
        let links = self.inner.links.read();
        let link = links
            .get(&peer_id)
            .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?;
        link.ctrl_tx
            .send(pkt)
            .map_err(|_| anyhow!("Peer {:?} control lane closed", peer_id))
    }

    /// Reliable bulk lane (files): the packets share one stream, so they arrive
    /// in order, separate from the input lane so they never delay keystrokes.
    pub async fn send_bulk(&self, peer_id: PeerId, packets: &[ControlPacket]) -> Result<()> {
        let conn = {
            let links = self.inner.links.read();
            links
                .get(&peer_id)
                .map(|l| l.conn.clone())
                .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?
        };
        send_framed_packets(&conn, packets).await
    }

    pub async fn broadcast_bulk(&self, pkt: &ControlPacket) {
        let conns: Vec<Connection> = self
            .inner
            .links
            .read()
            .values()
            .map(|l| l.conn.clone())
            .collect();
        for conn in conns {
            if let Err(e) = send_framed_packet(&conn, pkt).await {
                debug!("bulk broadcast error: {}", e);
            }
        }
    }

    fn spawn_accept_loop(&self) {
        let node = self.clone();
        tokio::spawn(async move {
            while let Some(incoming) = node.inner.endpoint.accept().await {
                let node_c = node.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    let remote = conn.remote_address();
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, node_c.server_handshake(conn.clone()))
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            debug!("Inbound handshake from {} failed: {}", remote, e);
                            conn.close(1u32.into(), b"handshake_failed");
                        }
                        Err(_) => conn.close(1u32.into(), b"handshake_timeout"),
                    }
                });
            }
        });
    }

    fn register_connection(&self, peer: PeerHello, conn: Connection) {
        let PeerHello {
            peer_id,
            name,
            os,
            displays,
        } = peer;
        let addr = conn.remote_address();

        // Writer task for the ordered input lane.
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlPacket>();
        let conn_w = conn.clone();
        tokio::spawn(async move {
            let Ok(mut send) = conn_w.open_uni().await else {
                return;
            };
            while let Some(pkt) = ctrl_rx.recv().await {
                let Ok(payload) = encode_control(&pkt) else {
                    continue;
                };
                if send.write_all(&(payload.len() as u32).to_be_bytes()).await.is_err()
                    || send.write_all(&payload).await.is_err()
                {
                    break;
                }
            }
            let _ = send.finish();
        });

        // Replacing an older link drops its sender, which gracefully ends that
        // writer. The old connection is left open: the peer may still be using
        // it, and its readers keep delivering whatever arrives on it.
        self.inner.links.write().insert(
            peer_id,
            PeerLink {
                conn: conn.clone(),
                ctrl_tx,
            },
        );

        let _ = self.inner.events_tx.send(NetEvent::PeerConnected {
            peer_id,
            name,
            os,
            displays,
            addr,
        });

        // Datagram reader.
        let events_dg = self.inner.events_tx.clone();
        let conn_dg = conn.clone();
        tokio::spawn(async move {
            while let Ok(bytes) = conn_dg.read_datagram().await {
                if let Ok(packet) = decode_datagram(&bytes) {
                    let _ = events_dg.send(NetEvent::Datagram {
                        from: peer_id,
                        packet,
                    });
                }
            }
        });

        // Stream acceptor: every incoming uni stream is read frame-by-frame in
        // order until it ends (the input lane never ends; bulk streams end after their last frame).
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            while let Ok(recv) = conn.accept_uni().await {
                let inner_s = Arc::clone(&inner);
                tokio::spawn(read_stream_loop(inner_s, peer_id, recv));
            }

            let user_initiated = matches!(
                conn.close_reason(),
                Some(ConnectionError::ApplicationClosed(ref c)) if c.reason.as_ref() == USER_DISCONNECT
            );
            let conn_id = conn.stable_id();
            let was_current = {
                let mut links = inner.links.write();
                if links.get(&peer_id).map(|l| l.conn.stable_id()) == Some(conn_id) {
                    links.remove(&peer_id);
                    true
                } else {
                    false
                }
            };
            if was_current {
                let _ = inner.events_tx.send(NetEvent::PeerDisconnected {
                    peer_id,
                    user_initiated,
                });
            }
        });
    }

    fn spawn_ping_loop(&self) {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let ts_micros = now_micros();
                for link in inner.links.read().values() {
                    let _ = link.ctrl_tx.send(ControlPacket::Ping { ts_micros });
                }
            }
        });
    }
}

async fn read_stream_loop(inner: Arc<NetNodeInner>, peer_id: PeerId, mut recv: RecvStream) {
    loop {
        let pkt = match read_framed_packet(&mut recv).await {
            Ok(p) => p,
            Err(_) => return, // stream finished or connection gone
        };
        match pkt {
            ControlPacket::Ping { ts_micros } => {
                if let Some(link) = inner.links.read().get(&peer_id) {
                    let _ = link.ctrl_tx.send(ControlPacket::Pong { ts_micros });
                }
            }
            ControlPacket::Pong { ts_micros } => {
                let now = now_micros();
                if now >= ts_micros {
                    let _ = inner.events_tx.send(NetEvent::LatencyMs {
                        peer_id,
                        rtt_ms: (now - ts_micros) as f32 / 1000.0,
                    });
                }
            }
            packet => {
                let _ = inner.events_tx.send(NetEvent::Control {
                    from: peer_id,
                    packet,
                });
            }
        }
    }
}

fn parse_hello(pkt: ControlPacket) -> Result<PeerHello> {
    match pkt {
        ControlPacket::Hello {
            peer_id,
            name,
            os,
            displays,
            protocol_version,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                warn!(
                    "Peer {} speaks protocol v{}, we speak v{}",
                    name, protocol_version, PROTOCOL_VERSION
                );
                return Err(anyhow!(
                    "Version mismatch with '{}' — update NoBorder on both machines to the same version",
                    name
                ));
            }
            Ok(PeerHello {
                peer_id,
                name,
                os,
                displays,
            })
        }
        other => Err(anyhow!("Expected Hello, got {:?}", other)),
    }
}

async fn send_framed_packet(conn: &Connection, pkt: &ControlPacket) -> Result<()> {
    send_framed_packets(conn, std::slice::from_ref(pkt)).await
}

async fn send_framed_packets(conn: &Connection, packets: &[ControlPacket]) -> Result<()> {
    let mut stream = conn.open_uni().await?;
    for pkt in packets {
        let payload = encode_control(pkt)?;
        stream.write_all(&(payload.len() as u32).to_be_bytes()).await?;
        stream.write_all(&payload).await?;
    }
    stream.finish()?;
    Ok(())
}

async fn read_framed_packet(stream: &mut RecvStream) -> Result<ControlPacket> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME {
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

#[cfg(test)]
mod tests {
    use super::*;
    use noborder_core::{KeyCode, Modifiers};

    #[tokio::test]
    async fn loopback_pin_pair_datagram_control_and_disconnect() {
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel();

        let id_a = PeerId::new();
        let id_b = PeerId::new();

        let (node_a, _port_a) = NetNode::start(id_a, "MachineA".into(), vec![], 0, HashSet::new(), tx_a)
            .await
            .unwrap();
        let (node_b, port_b) = NetNode::start(id_b, "MachineB".into(), vec![], 0, HashSet::new(), tx_b)
            .await
            .unwrap();

        let pin_b = node_b.pin();
        let addr_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse().unwrap();
        let connected_id = node_a.connect_and_pair(addr_b, Some(pin_b)).await.unwrap();
        assert_eq!(connected_id, id_b);
        assert!(node_a.is_connected(id_b));

        // Send datagram MouseMoveAbs
        node_a
            .send_datagram(id_b, &DatagramPacket::MouseMoveAbs { seq: 1, x: 420.0, y: 310.0 })
            .unwrap();

        // Send ordered ControlPacket KeyEvent
        node_a
            .send_control(
                id_b,
                ControlPacket::KeyEvent {
                    key: KeyCode::KeyA,
                    pressed: true,
                    modifiers: Modifiers::default(),
                    source_os: OsKind::Windows,
                },
            )
            .unwrap();

        let mut got_connect = false;
        let mut got_dg = false;
        let mut got_key = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !(got_connect && got_dg && got_key) {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx_b.recv()).await {
                match ev {
                    NetEvent::PeerConnected { peer_id, .. } if peer_id == id_a => got_connect = true,
                    NetEvent::Datagram { packet: DatagramPacket::MouseMoveAbs { x, y, .. }, .. } => {
                        assert_eq!((x, y), (420.0, 310.0));
                        got_dg = true;
                    }
                    NetEvent::Control { packet: ControlPacket::KeyEvent { key: KeyCode::KeyA, pressed: true, .. }, .. } => {
                        got_key = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_connect && got_dg && got_key);

        node_a.disconnect_peer(id_b);
        assert!(!node_a.is_connected(id_b));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bulk_packets_arrive_in_the_order_sent() {
        let (tx_a, _rx_a) = mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel();
        let id_b = PeerId::new();
        let (node_a, _) = NetNode::start(PeerId::new(), "A".into(), vec![], 0, HashSet::new(), tx_a)
            .await
            .unwrap();
        let (node_b, port_b) = NetNode::start(id_b, "B".into(), vec![], 0, HashSet::new(), tx_b)
            .await
            .unwrap();
        let addr_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse().unwrap();
        node_a.connect_and_pair(addr_b, Some(node_b.pin())).await.unwrap();

        const CHUNKS: u64 = 64;
        let transfer_id = uuid::Uuid::new_v4();
        let packets: Vec<_> = (0..CHUNKS)
            .map(|offset| ControlPacket::FileChunk {
                transfer_id,
                offset,
                // Uneven sizes let a later chunk finish first if they can race.
                data: vec![0; if offset % 2 == 0 { 256 * 1024 } else { 16 }],
                is_last: offset + 1 == CHUNKS,
            })
            .collect();
        let sender = node_a.clone();
        tokio::spawn(async move { sender.send_bulk(id_b, &packets).await });

        let mut offsets = Vec::new();
        while offsets.len() < CHUNKS as usize {
            let ev = tokio::time::timeout(Duration::from_secs(10), rx_b.recv()).await.unwrap();
            if let Some(NetEvent::Control { packet: ControlPacket::FileChunk { offset, .. }, .. }) = ev {
                offsets.push(offset);
            }
        }
        assert_eq!(offsets, (0..CHUNKS).collect::<Vec<_>>());
    }
}
