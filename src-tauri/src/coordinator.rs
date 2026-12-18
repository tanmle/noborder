use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::Result;
use noborder_clipboard::{ClipboardEvent, ClipboardManager, FileTransferManager};
use noborder_core::{
    translate_key_for_os, ControlPacket, DatagramPacket, OsKind, PeerId,
    PeerLayoutNode, VirtualLayout,
};
use noborder_input::{
    get_displays, has_input_permissions, inject_key, inject_mouse_button, inject_mouse_move_abs,
    inject_mouse_move_delta, inject_mouse_scroll, park_cursor_center, release_all_modifiers,
    start_capture, LocalInputEvent,
};
use noborder_net::{
    get_primary_lan_ip, DiscoveredPeer, MdnsDiscovery, NetEvent, NetNode, DEFAULT_PORT,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub device_name: String,
    pub swap_cmd_ctrl: bool,
    pub sync_clipboard: bool,
    pub corner_deadzone_px: f32,
    pub lock_to_current_screen: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "My-Computer".into());
        Self {
            device_name: hostname,
            swap_cmd_ctrl: true,
            sync_clipboard: true,
            corner_deadzone_px: 24.0,
            lock_to_current_screen: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    self_id: Uuid,
    trusted_peers: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerStatusDto {
    pub peer_id: String,
    pub name: String,
    pub os: OsKind,
    pub connected: bool,
    pub rtt_ms: Option<f32>,
    pub addr: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingPairDto {
    pub peer_id: String,
    pub name: String,
    pub os: OsKind,
    pub addr: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardStateDto {
    pub self_id: String,
    pub self_name: String,
    pub self_os: OsKind,
    pub local_ip: Option<String>,
    pub pin: String,
    pub port: u16,
    pub has_permissions: bool,
    pub active_peer_id: String,
    pub layout: VirtualLayout,
    pub discovered: Vec<DiscoveredPeer>,
    pub peers: Vec<PeerStatusDto>,
    pub pending_pairs: Vec<PendingPairDto>,
    pub settings: AppSettings,
}

pub struct Coordinator {
    self_id: PeerId,
    net: NetNode,
    _mdns: Option<MdnsDiscovery>,
    clipboard: Arc<ClipboardManager>,
    files: Arc<FileTransferManager>,
    layout: Arc<RwLock<VirtualLayout>>,
    settings: Arc<RwLock<AppSettings>>,
    discovered: Arc<RwLock<Vec<DiscoveredPeer>>>,
    peer_statuses: Arc<RwLock<HashMap<PeerId, PeerStatusDto>>>,
    pending_pairs: Arc<RwLock<Vec<PendingPairDto>>>,
    active_peer: Arc<RwLock<PeerId>>,
    remote_cursor: Arc<RwLock<(f32, f32)>>,
    last_switch: Arc<RwLock<std::time::Instant>>,
    manually_disconnected: Arc<RwLock<HashSet<PeerId>>>,
    swallow_local: Arc<AtomicBool>,
    remote_controlled: Arc<AtomicBool>,
    seq: AtomicU32,
    port: u16,
    state_path: PathBuf,
}

impl Coordinator {
    pub async fn init(app: AppHandle) -> Result<Arc<Self>> {
        let state_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder");
        let _ = std::fs::create_dir_all(&state_dir);
        let state_path = state_dir.join("state.json");

        let (self_id, trusted_set) = load_persisted_state(&state_path);
        let settings = AppSettings::default();
        let displays = get_displays();
        let self_os = OsKind::current();

        let (net_tx, mut net_rx) = mpsc::unbounded_channel::<NetEvent>();
        let (net, port) = match NetNode::start(
            self_id,
            settings.device_name.clone(),
            displays.clone(),
            DEFAULT_PORT,
            trusted_set,
            net_tx.clone(),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                NetNode::start(
                    self_id,
                    settings.device_name.clone(),
                    displays.clone(),
                    0,
                    HashSet::new(),
                    net_tx,
                )
                .await?
            }
        };

        let (mdns_tx, mut mdns_rx) = mpsc::unbounded_channel::<Vec<DiscoveredPeer>>();
        let mdns = match MdnsDiscovery::start(
            self_id,
            &settings.device_name,
            self_os,
            port,
            mdns_tx,
        ) {
            Ok(m) => Some(m),
            Err(e) => {
                warn!("Discovery unavailable: {}", e);
                None
            }
        };

        let mut layout = VirtualLayout::new();
        layout.upsert_node(PeerLayoutNode {
            peer_id: self_id,
            name: settings.device_name.clone(),
            os: self_os,
            offset_x: 0.0,
            offset_y: 0.0,
            displays,
        });

        let download_dir = dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder");
        let clipboard = Arc::new(ClipboardManager::new());
        let files = Arc::new(FileTransferManager::new(download_dir));

        let swallow_local = Arc::new(AtomicBool::new(false));
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<LocalInputEvent>();
        if let Err(e) = start_capture(Arc::clone(&swallow_local), input_tx) {
            warn!("Input capture failed to start: {}", e);
        }

        let (cb_tx, mut cb_rx) = mpsc::unbounded_channel::<ClipboardEvent>();
        clipboard.start_watcher(cb_tx);

        let coord = Arc::new(Self {
            self_id,
            net,
            _mdns: mdns,
            clipboard,
            files,
            layout: Arc::new(RwLock::new(layout)),
            settings: Arc::new(RwLock::new(settings)),
            discovered: Arc::new(RwLock::new(Vec::new())),
            peer_statuses: Arc::new(RwLock::new(HashMap::new())),
            pending_pairs: Arc::new(RwLock::new(Vec::new())),
            active_peer: Arc::new(RwLock::new(self_id)),
            remote_cursor: Arc::new(RwLock::new((0.0, 0.0))),
            last_switch: Arc::new(RwLock::new(std::time::Instant::now() - std::time::Duration::from_secs(5))),
            manually_disconnected: Arc::new(RwLock::new(HashSet::new())),
            swallow_local,
            remote_controlled: Arc::new(AtomicBool::new(false)),
            seq: AtomicU32::new(1),
            port,
            state_path,
        });

        // 1. Discovery updates + auto-connect to already-trusted peers
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(list) = mdns_rx.recv().await {
                    *c.discovered.write() = list.clone();
                    let trusted = c.net.trusted_peers();
                    let connected = c.net.connected_peers();
                    for d in &list {
                        if trusted.contains(&d.peer_id)
                            && !connected.contains(&d.peer_id)
                            && !c.manually_disconnected.read().contains(&d.peer_id)
                        {
                            let net_c = c.net.clone();
                            let addr = SocketAddr::new(d.addr, d.port);
                            tokio::spawn(async move {
                                let _ = net_c.connect_and_pair(addr, None).await;
                            });
                        }
                    }
                    let _ = app_c.emit("noborder://state", c.snapshot());
                }
            });
        }

        // 2. Local input -> edge crossing + non-blocking remote forwarding
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = input_rx.recv().await {
                    c.handle_local_input(ev, &app_c);
                }
            });
        }

        // 3. Network events -> inject remote input / handle transitions / clipboard / files
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = net_rx.recv().await {
                    c.handle_net_event(ev, &app_c);
                }
            });
        }

        // 4. Local clipboard -> broadcast to connected peers
        {
            let c = Arc::clone(&coord);
            tokio::spawn(async move {
                while let Some(ev) = cb_rx.recv().await {
                    if !c.settings.read().sync_clipboard {
                        continue;
                    }
                    let seq = c.clipboard.next_seq();
                    let pkt = match ev {
                        ClipboardEvent::TextChanged(text) => {
                            ControlPacket::ClipboardText { seq, text }
                        }
                        ClipboardEvent::ImageChanged { width, height, rgba } => {
                            ControlPacket::ClipboardImage {
                                seq,
                                width,
                                height,
                                rgba,
                            }
                        }
                    };
                    c.net.broadcast_control(&pkt).await;
                }
            });
        }

        info!("NoBorder Coordinator ready (peer_id={})", self_id.0);
        Ok(coord)
    }

    pub fn snapshot(&self) -> DashboardStateDto {
        let settings = self.settings.read().clone();
        DashboardStateDto {
            self_id: self.self_id.0.to_string(),
            self_name: settings.device_name.clone(),
            self_os: OsKind::current(),
            local_ip: get_primary_lan_ip(),
            pin: self.net.pin(),
            port: self.port,
            has_permissions: has_input_permissions(),
            active_peer_id: self.active_peer.read().0.to_string(),
            layout: self.layout.read().clone(),
            discovered: self.discovered.read().clone(),
            peers: self.peer_statuses.read().values().cloned().collect(),
            pending_pairs: self.pending_pairs.read().clone(),
            settings,
        }
    }

    pub async fn pair_with_peer(&self, addr: SocketAddr, pin: Option<String>) -> Result<String> {
        let peer_id = self.net.connect_and_pair(addr, pin).await?;
        self.manually_disconnected.write().remove(&peer_id);
        Ok(peer_id.0.to_string())
    }

    pub fn disconnect_peer(&self, peer_id: PeerId) {
        self.manually_disconnected.write().insert(peer_id);
        if *self.active_peer.read() == peer_id {
            *self.active_peer.write() = self.self_id;
            self.swallow_local.store(false, Ordering::Relaxed);
            release_all_modifiers();
        }
        self.net.disconnect_peer(peer_id);
    }

    pub fn respond_to_pair(&self, peer_id: PeerId, accept: bool) {
        self.pending_pairs
            .write()
            .retain(|p| p.peer_id != peer_id.0.to_string());
        self.net.respond_to_pair(peer_id, accept);
    }

    pub fn move_layout_node(&self, peer_id: PeerId, offset_x: f32, offset_y: f32) {
        self.layout.write().move_node(peer_id, offset_x, offset_y);
    }

    pub fn update_settings(&self, new_settings: AppSettings) {
        self.layout.write().corner_deadzone_px = new_settings.corner_deadzone_px;
        *self.settings.write() = new_settings;
    }

    pub fn regenerate_pin(&self) -> String {
        self.net.regenerate_pin()
    }

    pub async fn send_file(&self, peer_id: PeerId, path: PathBuf) -> Result<()> {
        let packets = self.files.prepare_outgoing(&path)?;
        for pkt in packets {
            self.net.send_control(peer_id, &pkt).await?;
        }
        Ok(())
    }

    fn save_trusted(&self) {
        let state = PersistedState {
            self_id: self.self_id.0,
            trusted_peers: self.net.trusted_peers().into_iter().map(|p| p.0).collect(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&state) {
            let _ = std::fs::write(&self.state_path, json);
        }
    }

    fn switch_back_to_self(&self, from_peer: PeerId, lx: Option<f32>, ly: Option<f32>, app: &AppHandle) {
        *self.last_switch.write() = std::time::Instant::now();
        *self.active_peer.write() = self.self_id;
        self.swallow_local.store(false, Ordering::Relaxed);
        release_all_modifiers();
        if let (Some(x), Some(y)) = (lx, ly) {
            inject_mouse_move_abs(x, y);
        }
        let net = self.net.clone();
        tokio::spawn(async move {
            let _ = net.send_control(from_peer, &ControlPacket::LeaveScreen).await;
        });
        let _ = app.emit("noborder://state", self.snapshot());
    }

    fn handle_local_input(&self, ev: LocalInputEvent, app: &AppHandle) {
        let active = *self.active_peer.read();
        let locked = self.settings.read().lock_to_current_screen;

        if active == self.self_id {
            if locked || self.remote_controlled.load(Ordering::Relaxed) || self.last_switch.read().elapsed().as_millis() < 250 {
                return;
            }
            if let LocalInputEvent::MouseMove { x, y, dx, dy } = ev {
                let layout = self.layout.read();
                if let Some(t) = layout.check_edge_crossing(self.self_id, x, y, dx, dy) {
                    if let Some((rx, ry)) = layout.landing_coords(t.target_peer, t.entry_edge, t.pos_norm) {
                        *self.remote_cursor.write() = (rx, ry);
                    }
                    drop(layout);

                    *self.last_switch.write() = std::time::Instant::now();
                    *self.active_peer.write() = t.target_peer;
                    self.swallow_local.store(true, Ordering::Relaxed);
                    park_cursor_center();
                    let net = self.net.clone();
                    let self_id = self.self_id;
                    tokio::spawn(async move {
                        let _ = net
                            .send_control(
                                t.target_peer,
                                &ControlPacket::EnterScreen {
                                    from_peer: self_id,
                                    edge: t.entry_edge,
                                    pos_norm: t.pos_norm,
                                },
                            )
                            .await;
                    });
                    let _ = app.emit("noborder://state", self.snapshot());
                }
            }
            return;
        }

        // Controlling a remote peer
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        match ev {
            LocalInputEvent::MouseMove { dx, dy, .. } => {
                if dx.abs() < 0.01 && dy.abs() < 0.01 {
                    return;
                }
                let (rx, ry) = *self.remote_cursor.read();
                let layout = self.layout.read();

                // Check if remote cursor crossed back into our screen (0 deadzone so corners never trap the cursor!)
                if self.last_switch.read().elapsed().as_millis() >= 250 {
                    if let Some(t) = layout.check_edge_crossing_with_deadzone(active, rx, ry, dx, dy, 0.0) {
                        if t.target_peer == self.self_id {
                            let landing = layout.landing_coords(self.self_id, t.entry_edge, t.pos_norm);
                            drop(layout);
                            self.switch_back_to_self(
                                active,
                                landing.map(|p| p.0),
                                landing.map(|p| p.1),
                                app,
                            );
                            return;
                        }
                    }
                }

                // Clamp remote_cursor inside active peer's bounds
                if let Some(node) = layout.nodes.iter().find(|n| n.peer_id == active) {
                    let (min_x, min_y, max_x, max_y) = node.bounds();
                    let nx = (node.offset_x + rx + dx).clamp(min_x, max_x - 1.0) - node.offset_x;
                    let ny = (node.offset_y + ry + dy).clamp(min_y, max_y - 1.0) - node.offset_y;
                    *self.remote_cursor.write() = (nx, ny);
                }
                drop(layout);

                let _ = self
                    .net
                    .send_datagram(active, &DatagramPacket::MouseMoveDelta { seq, dx, dy });
            }
            LocalInputEvent::MouseScroll { dx, dy, is_pixel } => {
                let _ = self
                    .net
                    .send_datagram(active, &DatagramPacket::MouseScroll { seq, dx, dy, is_pixel });
            }
            LocalInputEvent::MouseButton { button, pressed } => {
                let net = self.net.clone();
                tokio::spawn(async move {
                    let _ = net
                        .send_control(active, &ControlPacket::MouseButton { button, pressed })
                        .await;
                });
            }
            LocalInputEvent::Key {
                key,
                pressed,
                modifiers,
            } => {
                // Ctrl+Alt+Esc failsafe returns control to local machine immediately
                if pressed
                    && key == noborder_core::KeyCode::Escape
                    && modifiers.ctrl
                    && modifiers.alt
                {
                    self.switch_back_to_self(active, None, None, app);
                    return;
                }

                let net = self.net.clone();
                tokio::spawn(async move {
                    let _ = net
                        .send_control(
                            active,
                            &ControlPacket::KeyEvent {
                                key,
                                pressed,
                                modifiers,
                                source_os: OsKind::current(),
                            },
                        )
                        .await;
                });
            }
        }
    }

    fn handle_net_event(&self, ev: NetEvent, app: &AppHandle) {
        match ev {
            NetEvent::IncomingPairRequest {
                peer_id,
                name,
                os,
                addr,
            } => {
                let mut list = self.pending_pairs.write();
                let pid_str = peer_id.0.to_string();
                if !list.iter().any(|p| p.peer_id == pid_str) {
                    list.push(PendingPairDto {
                        peer_id: pid_str,
                        name,
                        os,
                        addr: addr.to_string(),
                    });
                }
                drop(list);
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PairSuccess { .. } => {
                self.save_trusted();
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PeerConnected {
                peer_id,
                name,
                os,
                displays,
                addr,
            } => {
                self.layout.write().upsert_node(PeerLayoutNode {
                    peer_id,
                    name: name.clone(),
                    os,
                    offset_x: 0.0,
                    offset_y: 0.0,
                    displays,
                });
                self.peer_statuses.write().insert(
                    peer_id,
                    PeerStatusDto {
                        peer_id: peer_id.0.to_string(),
                        name,
                        os,
                        connected: true,
                        rtt_ms: None,
                        addr: Some(addr.to_string()),
                    },
                );
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PeerDisconnected { peer_id } => {
                if *self.active_peer.read() == peer_id {
                    *self.active_peer.write() = self.self_id;
                    self.swallow_local.store(false, Ordering::Relaxed);
                    release_all_modifiers();
                }
                self.remote_controlled.store(false, Ordering::Relaxed);
                self.layout.write().remove_node(peer_id);
                self.peer_statuses.write().remove(&peer_id);
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::LatencyMs { peer_id, rtt_ms } => {
                if let Some(st) = self.peer_statuses.write().get_mut(&peer_id) {
                    st.rtt_ms = Some(rtt_ms);
                }
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::Datagram { packet, .. } => match packet {
                DatagramPacket::MouseMoveDelta { dx, dy, .. } => {
                    inject_mouse_move_delta(dx, dy);
                }
                DatagramPacket::MouseScroll { dx, dy, is_pixel, .. } => {
                    inject_mouse_scroll(dx, dy, is_pixel);
                }
            },
            NetEvent::Control { packet, .. } => match packet {
                ControlPacket::EnterScreen { edge, pos_norm, .. } => {
                    self.remote_controlled.store(true, Ordering::Relaxed);
                    if let Some((lx, ly)) =
                        self.layout.read().landing_coords(self.self_id, edge, pos_norm)
                    {
                        inject_mouse_move_abs(lx, ly);
                    }
                }
                ControlPacket::LeaveScreen => {
                    self.remote_controlled.store(false, Ordering::Relaxed);
                    *self.active_peer.write() = self.self_id;
                    self.swallow_local.store(false, Ordering::Relaxed);
                    release_all_modifiers();
                    let _ = app.emit("noborder://state", self.snapshot());
                }
                ControlPacket::MouseButton { button, pressed } => {
                    inject_mouse_button(button, pressed);
                }
                ControlPacket::KeyEvent {
                    key,
                    pressed,
                    modifiers,
                    source_os,
                } => {
                    let swap = self.settings.read().swap_cmd_ctrl;
                    let (mapped_key, mapped_mods) =
                        translate_key_for_os(key, modifiers, source_os, OsKind::current(), swap);
                    inject_key(mapped_key, pressed, mapped_mods);
                }
                ControlPacket::ClipboardText { text, .. } => {
                    if self.settings.read().sync_clipboard {
                        let _ = self.clipboard.set_remote_text(&text);
                    }
                }
                ControlPacket::ClipboardImage {
                    width, height, rgba, ..
                } => {
                    if self.settings.read().sync_clipboard {
                        let _ = self.clipboard.set_remote_image(width, height, rgba);
                    }
                }
                ControlPacket::FileOffer {
                    transfer_id,
                    filename,
                    size,
                    sha256,
                } => {
                    self.files.handle_offer(transfer_id, filename, size, sha256);
                }
                ControlPacket::FileChunk {
                    transfer_id,
                    data,
                    is_last,
                    ..
                } => {
                    if let Some(progress) = self.files.handle_chunk(transfer_id, &data, is_last) {
                        let _ = app.emit("noborder://file-progress", progress);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn load_persisted_state(path: &PathBuf) -> (PeerId, HashSet<PeerId>) {
    if let Ok(raw) = std::fs::read_to_string(path) {
        if let Ok(st) = serde_json::from_str::<PersistedState>(&raw) {
            return (
                PeerId(st.self_id),
                st.trusted_peers.into_iter().map(PeerId).collect(),
            );
        }
    }
    (PeerId::new(), HashSet::new())
}
