use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use noborder_core::{
    decode_control, decode_datagram, encode_control, encode_datagram, ControlPacket,
    DatagramPacket, DisplayInfo, OsKind, PeerId, PROTOCOL_VERSION,
};
use parking_lot::RwLock;
use quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream};
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::tls::{make_client_config, make_server_config, peer_fingerprint, Fingerprint, Identity};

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
}

/// A clipboard or file packet, delivered apart from [`NetEvent`] so that a
/// large transfer never queues ahead of input.
#[derive(Debug)]
pub struct BulkPacket {
    pub from: PeerId,
    pub packet: ControlPacket,
}

/// Packets held in memory before a slow receiver pushes back on the sender.
pub const BULK_QUEUE: usize = 8;

pub fn generate_pin() -> String {
    let mut rng = rand::thread_rng();
    format!("{:06}", rng.gen_range(0..1_000_000))
}

/// Proof that the connecting side knows the listener's PIN. It covers both
/// certificates, so a machine in the middle cannot replay it to the real one.
pub fn pin_proof(
    pin: &str,
    client: (PeerId, &Fingerprint),
    server: (PeerId, &Fingerprint),
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"noborder-pair-v2:");
    hasher.update(pin.as_bytes());
    for (peer_id, fingerprint) in [client, server] {
        hasher.update(peer_id.0.as_bytes());
        hasher.update(fingerprint);
    }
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
    fingerprint: Fingerprint,
    /// Paired machines and the certificate each one must present.
    trusted_peers: RwLock<HashMap<PeerId, Fingerprint>>,
    pending_approvals: RwLock<HashMap<PeerId, oneshot::Sender<bool>>>,
    links: RwLock<HashMap<PeerId, PeerLink>>,
    endpoint: Endpoint,
    events_tx: mpsc::UnboundedSender<NetEvent>,
    bulk_tx: mpsc::Sender<BulkPacket>,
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
        identity: &Identity,
        trusted_peers: HashMap<PeerId, Fingerprint>,
        events_tx: mpsc::UnboundedSender<NetEvent>,
        bulk_tx: mpsc::Sender<BulkPacket>,
    ) -> Result<(Self, u16)> {
        let server_config = make_server_config(identity)?;
        let client_config = make_client_config(identity)?;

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
            fingerprint: identity.fingerprint(),
            trusted_peers: RwLock::new(trusted_peers),
            pending_approvals: RwLock::new(HashMap::new()),
            links: RwLock::new(HashMap::new()),
            endpoint,
            events_tx,
            bulk_tx,
        });

        let node = Self { inner };
        node.spawn_accept_loop();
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

    pub fn trusted_peers(&self) -> HashMap<PeerId, Fingerprint> {
        self.inner.trusted_peers.read().clone()
    }

    pub fn is_trusted(&self, peer_id: PeerId) -> bool {
        self.inner.trusted_peers.read().contains_key(&peer_id)
    }

    /// Round-trip time QUIC measured on the live connection.
    pub fn rtt_ms(&self, peer_id: PeerId) -> Option<f32> {
        let links = self.inner.links.read();
        links.get(&peer_id).map(|l| l.conn.rtt().as_secs_f32() * 1000.0)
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
        let peer_fp = peer_fingerprint(conn)?;
        self.check_pinned(&peer, &peer_fp)?;

        let pin_hmac = match pin.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(pin_code) => pin_proof(
                pin_code,
                (self.inner.self_id, &self.inner.fingerprint),
                (peer.peer_id, &peer_fp),
            ),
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
            ControlPacket::PairResponse { accepted: true, .. } => self.trust(peer.peer_id, peer_fp),
            ControlPacket::PairResponse {
                accepted: false,
                reason,
            } => return Err(anyhow!("{}", reason.unwrap_or_else(|| "Rejected".into()))),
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
                reject(&conn, e.to_string()).await;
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
        let peer_fp = peer_fingerprint(&conn)?;
        if let Err(e) = self.check_pinned(&peer, &peer_fp) {
            reject(&conn, e.to_string()).await;
            return Err(e);
        }
        let accepted = if peer.peer_id == inner.self_id {
            false
        } else if inner.trusted_peers.read().contains_key(&peer.peer_id) {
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
            pin_hmac
                == pin_proof(
                    &inner.local_pin.read(),
                    (peer.peer_id, &peer_fp),
                    (inner.self_id, &inner.fingerprint),
                )
        };

        if !accepted {
            reject(&conn, "Connection denied (wrong PIN or not approved)".into()).await;
            return Err(anyhow!("pairing denied"));
        }

        self.trust(peer.peer_id, peer_fp);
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

    /// A paired machine must show the certificate it was paired with. Anyone
    /// can claim its peer id, which is broadcast on the LAN.
    fn check_pinned(&self, peer: &PeerHello, presented: &Fingerprint) -> Result<()> {
        match self.inner.trusted_peers.read().get(&peer.peer_id) {
            Some(pinned) if pinned != presented => Err(anyhow!(
                "'{}' does not match the device that was paired under this identity. \
                 Forget the device and pair again if it was reinstalled.",
                peer.name
            )),
            _ => Ok(()),
        }
    }

    fn trust(&self, peer_id: PeerId, fingerprint: Fingerprint) {
        if self.inner.trusted_peers.write().insert(peer_id, fingerprint).is_none() {
            let _ = self.inner.events_tx.send(NetEvent::PairSuccess { peer_id });
        }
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

    /// Opens a reliable stream for clipboard or file packets. They arrive in
    /// the order sent, and apart from the input lane so they never delay keys.
    pub async fn open_bulk(&self, peer_id: PeerId) -> Result<BulkStream> {
        let conn = {
            let links = self.inner.links.read();
            links
                .get(&peer_id)
                .map(|l| l.conn.clone())
                .ok_or_else(|| anyhow!("Peer {:?} not connected", peer_id))?
        };
        Ok(BulkStream {
            stream: conn.open_uni().await?,
        })
    }

    pub async fn send_bulk(&self, peer_id: PeerId, packets: &[ControlPacket]) -> Result<()> {
        let mut stream = self.open_bulk(peer_id).await?;
        for packet in packets {
            stream.send(packet).await?;
        }
        stream.finish()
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
                if write_frame(&mut send, &pkt).await.is_err() {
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
}

/// An open bulk stream. Dropping it without [`BulkStream::finish`] aborts the transfer.
pub struct BulkStream {
    stream: SendStream,
}

impl BulkStream {
    /// Returns once the packet is handed to QUIC, which waits for a slow receiver.
    pub async fn send(&mut self, packet: &ControlPacket) -> Result<()> {
        write_frame(&mut self.stream, packet).await
    }

    pub fn finish(mut self) -> Result<()> {
        self.stream.finish()?;
        Ok(())
    }
}

async fn read_stream_loop(inner: Arc<NetNodeInner>, peer_id: PeerId, mut recv: RecvStream) {
    loop {
        let packet = match read_framed_packet(&mut recv).await {
            Ok(p) => p,
            Err(_) => return, // stream finished or connection gone
        };
        if packet.is_bulk() {
            let bulk = BulkPacket { from: peer_id, packet };
            if inner.bulk_tx.send(bulk).await.is_err() {
                return;
            }
        } else {
            let _ = inner.events_tx.send(NetEvent::Control {
                from: peer_id,
                packet,
            });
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

/// Tells the peer why it was refused, and gives it time to read that before
/// the connection is torn down (closing discards data still in flight).
async fn reject(conn: &Connection, reason: String) {
    let refusal = ControlPacket::PairResponse {
        accepted: false,
        reason: Some(reason),
    };
    if send_framed_packet(conn, &refusal).await.is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    }
}

async fn write_frame(stream: &mut SendStream, pkt: &ControlPacket) -> Result<()> {
    let payload = encode_control(pkt)?;
    stream.write_all(&(payload.len() as u32).to_be_bytes()).await?;
    stream.write_all(&payload).await?;
    Ok(())
}

async fn send_framed_packet(conn: &Connection, pkt: &ControlPacket) -> Result<()> {
    let mut stream = conn.open_uni().await?;
    write_frame(&mut stream, pkt).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use noborder_core::{KeyCode, Modifiers};

    struct TestNode {
        node: NetNode,
        addr: SocketAddr,
        events: mpsc::UnboundedReceiver<NetEvent>,
        bulk: mpsc::Receiver<BulkPacket>,
    }

    async fn start(id: PeerId, identity: &Identity, trusted: HashMap<PeerId, Fingerprint>) -> TestNode {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (bulk_tx, bulk) = mpsc::channel(BULK_QUEUE);
        let (node, port) = NetNode::start(id, "Machine".into(), vec![], 0, identity, trusted, events_tx, bulk_tx)
            .await
            .unwrap();
        let addr = format!("127.0.0.1:{}", port).parse().unwrap();
        TestNode { node, addr, events, bulk }
    }

    async fn start_new() -> (PeerId, Identity, TestNode) {
        let (id, identity) = (PeerId::new(), Identity::generate().unwrap());
        let node = start(id, &identity, HashMap::new()).await;
        (id, identity, node)
    }

    #[tokio::test]
    async fn loopback_pin_pair_datagram_control_and_disconnect() {
        let (id_a, _, a) = start_new().await;
        let (id_b, _, mut b) = start_new().await;

        let connected_id = a.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap();
        assert_eq!(connected_id, id_b);
        assert!(a.node.is_connected(id_b));
        assert!(a.node.rtt_ms(id_b).is_some());

        a.node
            .send_datagram(id_b, &DatagramPacket::MouseMoveAbs { seq: 1, x: 420.0, y: 310.0 })
            .unwrap();
        a.node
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

        let (mut got_connect, mut got_dg, mut got_key) = (false, false, false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !(got_connect && got_dg && got_key) {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), b.events.recv()).await {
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

        a.node.disconnect_peer(id_b);
        assert!(!a.node.is_connected(id_b));
    }

    #[tokio::test]
    async fn wrong_pin_is_refused() {
        let (_, _, a) = start_new().await;
        let (id_b, _, b) = start_new().await;
        let wrong = if b.node.pin() == "000000" { "000001" } else { "000000" };
        assert!(a.node.connect_and_pair(b.addr, Some(wrong.into())).await.is_err());
        assert!(!a.node.is_connected(id_b));
        assert!(!b.node.is_trusted(a.node.self_id()));
    }

    #[tokio::test]
    async fn paired_machine_reconnects_without_a_pin_after_restart() {
        let (id_a, identity_a, a) = start_new().await;
        let (id_b, _, b) = start_new().await;
        a.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap();
        let trusted_by_a = a.node.trusted_peers();
        a.node.disconnect_peer(id_b);
        drop(a);

        let a = start(id_a, &identity_a, trusted_by_a).await;
        assert_eq!(a.node.connect_and_pair(b.addr, None).await.unwrap(), id_b);
    }

    #[tokio::test]
    async fn impostor_claiming_a_paired_peer_id_is_refused() {
        let (id_a, _, a) = start_new().await;
        let (id_b, _, b) = start_new().await;
        a.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap();
        a.node.disconnect_peer(id_b);

        // Same peer id, but not the certificate B paired with. Even B's PIN doesn't help.
        let impostor = start(id_a, &Identity::generate().unwrap(), HashMap::new()).await;
        let err = impostor.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
        assert!(!impostor.node.is_connected(id_b));

        // And A refuses to talk to something that only claims to be B.
        let fake_b = start(id_b, &Identity::generate().unwrap(), HashMap::new()).await;
        let err = a.node.connect_and_pair(fake_b.addr, None).await.unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }

    #[tokio::test]
    async fn forgotten_machine_has_to_pair_again() {
        let (id_a, _, a) = start_new().await;
        let (id_b, _, b) = start_new().await;
        a.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap();
        a.node.disconnect_peer(id_b);
        b.node.forget_peer(id_a);
        let wrong = if b.node.pin() == "000000" { "000001" } else { "000000" };
        assert!(a.node.connect_and_pair(b.addr, Some(wrong.into())).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bulk_packets_arrive_in_order_on_their_own_channel() {
        let (_, _, a) = start_new().await;
        let (id_b, _, mut b) = start_new().await;
        a.node.connect_and_pair(b.addr, Some(b.node.pin())).await.unwrap();

        const CHUNKS: usize = 64;
        let transfer_id = uuid::Uuid::new_v4();
        let packets: Vec<_> = (0..CHUNKS)
            .map(|i| ControlPacket::FileChunk {
                transfer_id,
                // Uneven sizes let a later chunk finish first if they can race.
                data: vec![i as u8; if i % 2 == 0 { 256 * 1024 } else { 16 }],
            })
            .collect();
        let sender = a.node.clone();
        tokio::spawn(async move { sender.send_bulk(id_b, &packets).await });

        for i in 0..CHUNKS {
            let bulk = tokio::time::timeout(Duration::from_secs(10), b.bulk.recv()).await.unwrap().unwrap();
            let ControlPacket::FileChunk { data, .. } = bulk.packet else {
                panic!("unexpected {:?}", bulk.packet);
            };
            assert_eq!(data[0], i as u8);
        }
        while let Ok(ev) = b.events.try_recv() {
            assert!(!matches!(ev, NetEvent::Control { packet, .. } if packet.is_bulk()));
        }
    }
}
